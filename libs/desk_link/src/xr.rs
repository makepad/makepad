//! Desk Link XR: remote rendering for a headset. A desktop app renders its XR view with the
//! headset's predicted eyes and streams the stereo picture back; the headset shows it with the
//! eyes it was rendered with (its compositor reprojects to the current pose). XR uses the same message
//! framing as Desk Link (`type u8 | length u32 | payload`) over TLS on its own port. The viewer proves
//! its device key in the hello. Controllers and hands reach the XR app as pose data.
//!
//! The app's game audio goes down as datagrams of its own ([`audio_datagram`]) from the
//! session's pose socket to the address the poses come from: raw 16-bit stereo PCM at 48 kHz,
//! 5 ms per datagram, each with the time it is due on the desktop's clock (the headset lines it
//! up with the pictures through the link's ping clock).
//!
//! Headset → desktop: `Hello` (eye size, refresh, the decoder's codecs), then one `Pose` per
//! display frame (the `XrFrame` the app draws with: head, both eyes, controllers, hands; a
//! sequence number and the headset's sample and display times), `State` (visible / focused),
//! `Stats` (decode and motion-to-photon per shown picture), `Ping`, `Keyframe`, `Recenter`.
//! Desktop → headset: `Welcome` (the picture size, codec and tiles, the server's caps), then per rendered frame one
//! `Video` per tile (the pose's sequence number, the eyes the picture was rendered with, the
//! server-side stage durations, one Annex-B access unit), `Pong`, `Bye`, `Note`.
//!
//! The picture: per eye a column `w` wide and `h * 3/2` tall, `[w, h]` the eye's encoded size
//! ([`Fovea::encoded`]): the eye's colour (premultiplied on black) on top; below it a band `h / 2`
//! tall whose left half is the eye's coverage (alpha) and right half its inverse depth (`1 / z`
//! scaled, see [`DEPTH_NEAR_M`]; 0 = nothing drawn), both at half resolution in the luma, neutral
//! chroma. Left eye's column first. The column is foveated ([`Fovea`]): full resolution around
//! the eye's optical axis, fewer pixels towards the view's edges (the lens blurs them), the same
//! warp for the colour and the band; the headset samples it back at the eye's own pixels.
//! With two tiles each eye's column is a stream of its own (one encoder each, the GPU's two
//! encode engines); with one tile both columns side by side are one stream.
//! A client with [`codecs::MONO`] gets one column: its view's.

use crate::{In, Out};
use std::io;

mod mesh;
mod split;
pub use mesh::*;
pub use split::*;

/// The protocol's version, checked for equality in `Hello`. From 9 on, additions are additive:
/// a new capability or message gets a bit in [`codecs`] (the client's, in `Hello`) or in
/// [`server_caps`] (the server's, in `Welcome`); a side sends a new message only when the
/// other's bits name it, and skips a message type it does not know ([`is_unknown_message`]).
/// The version changes only when the framing or an existing message's layout changes.
pub const XR_VERSION: u16 = 9;
/// The band's depth: luma `v` (1..255) is `z = DEPTH_NEAR_M * 255 / v` metres (inverse depth,
/// finest near the eye); 0 = no depth (nothing drawn there). 10 cm: things held up to the face
/// keep their depth (at 25 cm everything nearer read as 25 cm, and the room's occlusion hid
/// what was held in front of a hand); a step is ~4 cm at 1 m, ~16 cm at 2 m.
pub const DEPTH_NEAR_M: f32 = 0.1;

/// The foveated encoding of an eye's column: per axis (x, y) a centre `center` of the eye's view
/// (a fraction of its pixels, placed on the eye's optical axis) at full resolution, then the
/// pixel density falls linearly over `ramp` (a fraction of the eye) to `edge` and stays there to
/// the view's edge. Separable: a pixel of the encoded column is an axis-aligned cell of the
/// eye's. The headset and the desktop derive each eye's warp from the fov the picture was
/// rendered with ([`Fovea::axes`]); [`Fovea::OFF`] is the identity.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Fovea {
    pub center: [f32; 2],
    pub ramp: [f32; 2],
    pub edge: [f32; 2],
}

/// One axis of an eye's foveation (fractions of the eye's view, 0..1): the full-resolution
/// centre `a..b`, the ramp and edge density, the encoded length of the part before the centre
/// (`ea`) and of the whole axis (`total`; the encoded axis is `total` of the eye's, scaled to fill
/// the encoded column). The shaders keep the same four values per axis as `[a, b, ea, total]`
/// and `[ramp, edge]`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FoveaAxis {
    pub a: f32,
    pub b: f32,
    pub ramp: f32,
    pub edge: f32,
    pub ea: f32,
    pub total: f32,
}

impl Default for Fovea {
    fn default() -> Self {
        Fovea::OFF
    }
}

impl Fovea {
    /// The stream's foveation: the centre 45% x 40% of the view at full resolution, a density
    /// ramp over 8% of it, the edges at a fifth (x) and a sixth (y): about 36% of the eye's pixels
    /// (an eye of 2016x2112: 1280x1216). Like a reference streamer's defaults that hold 90 Hz on
    /// a Quest (45% x 40% centre, edges at a quarter and a fifth), with a continuous density.
    pub const DEFAULT: Fovea = Fovea { center: [0.45, 0.4], ramp: [0.08, 0.08], edge: [0.2, 0.16] };
    /// No foveation: the encoded column is the eye's.
    pub const OFF: Fovea = Fovea { center: [1.0, 1.0], ramp: [0.0, 0.0], edge: [1.0, 1.0] };

    pub fn is_off(&self) -> bool {
        self.center[0] >= 1.0 && self.center[1] >= 1.0
    }

    /// The encoded size of an eye of `eye` pixels: the axes' length with the centre in the
    /// middle, in whole 32-pixel blocks (the codec's), never more than the eye.
    pub fn encoded(&self, eye: [u32; 2]) -> [u32; 2] {
        if self.is_off() {
            return eye;
        }
        let axis = |i: usize| {
            let t = FoveaAxis::new(0.5, self.center[i], self.ramp[i], self.edge[i]).total;
            let n = (eye[i] as f32 * t / 32.0).ceil() as u32 * 32;
            n.min(eye[i] & !3).max(32)
        };
        [axis(0), axis(1)]
    }

    /// An eye's axes (x, y) for its fov (tangents' angles: left, right, up, down): the centre on
    /// the optical axis, as near it as the view allows.
    pub fn axes(&self, fov: [f32; 4]) -> [FoveaAxis; 2] {
        let [l, r, u, d] = fov.map(f32::tan);
        // where the optical axis is in the eye's picture (0..1; y down); a symmetric view without one
        let ax = if r - l > 1e-6 { -l / (r - l) } else { 0.5 };
        let ay = if u - d > 1e-6 { u / (u - d) } else { 0.5 };
        [FoveaAxis::new(ax.clamp(0.0, 1.0), self.center[0], self.ramp[0], self.edge[0]), FoveaAxis::new(ay.clamp(0.0, 1.0), self.center[1], self.ramp[1], self.edge[1])]
    }
}

impl FoveaAxis {
    fn new(axis: f32, center: f32, ramp: f32, edge: f32) -> FoveaAxis {
        let center = center.clamp(0.0, 1.0);
        let a = (axis - center * 0.5).clamp(0.0, 1.0 - center);
        let mut f = FoveaAxis { a, b: a + center, ramp: ramp.max(0.0), edge: edge.clamp(0.01, 1.0), ea: 0.0, total: 1.0 };
        f.ea = f.squeeze(a);
        f.total = f.ea + center + f.squeeze(1.0 - f.b);
        f
    }

    /// The encoded length of `t` of the eye outwards from the centre's edge.
    fn squeeze(&self, t: f32) -> f32 {
        let (r, d) = (self.ramp, self.edge);
        if t <= r {
            t - (1.0 - d) * t * t / (2.0 * r.max(1e-6))
        } else {
            r * (1.0 + d) * 0.5 + d * (t - r)
        }
    }

    /// The eye's length outwards from the centre's edge of `e` encoded.
    fn unsqueeze(&self, e: f32) -> f32 {
        let (r, d) = (self.ramp, self.edge);
        let er = r * (1.0 + d) * 0.5;
        if e <= er {
            let k = (1.0 - d) / (2.0 * r.max(1e-6));
            if k < 1e-6 { e } else { (1.0 - (1.0 - 4.0 * k * e).max(0.0).sqrt()) / (2.0 * k) }
        } else {
            r + (e - er) / d
        }
    }

    /// The eye's point `u` (0..1) in the encoded axis (0..1).
    pub fn to_encoded(&self, u: f32) -> f32 {
        let e = if u < self.a {
            self.ea - self.squeeze(self.a - u)
        } else if u <= self.b {
            self.ea + u - self.a
        } else {
            self.ea + (self.b - self.a) + self.squeeze(u - self.b)
        };
        e / self.total
    }

    /// The encoded axis' point `v` (0..1) in the eye (0..1).
    pub fn to_eye(&self, v: f32) -> f32 {
        let e = v * self.total;
        if e < self.ea {
            self.a - self.unsqueeze(self.ea - e)
        } else if e <= self.ea + (self.b - self.a) {
            self.a + e - self.ea
        } else {
            self.b + self.unsqueeze(e - self.ea - (self.b - self.a))
        }
    }

    /// The shaders' form: `[a, b, ea, total]`.
    pub fn shape(&self) -> [f32; 4] {
        [self.a, self.b, self.ea, self.total]
    }
}

/// One eye a picture was rendered with: orientation (x, y, z, w), position (m) in the headset's
/// tracking space, fov tangents' angles (left, right, up, down; radians, left and down negative).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct XrRenderEye {
    pub orientation: [f32; 4],
    pub position: [f32; 3],
    pub fov: [f32; 4],
}

/// `Hello::codecs` bits: what the headset decodes.
pub mod codecs {
    pub const H264: u32 = 1;
    pub const HEVC: u32 = 2;
    /// Not a codec: the headset plays `XrServerMsg::Haptic` (a headset without it is never
    /// sent one, so older headsets keep linking).
    pub const HAPTICS: u32 = 1 << 16;
    /// Not a codec: the headset sends its cameras' pictures when asked
    /// (`XrServerMsg::Capture`; a headset without it is never asked).
    pub const CAPTURE: u32 = 1 << 17;
    /// Not a codec: the headset sends its microphone when asked (`XrServerMsg::Mic`; a
    /// headset without it is never asked).
    pub const MIC: u32 = 1 << 18;
    /// Not a codec: the display has ONE view, not two eyes. Its poses carry that view as both
    /// eyes; the server renders, packs and sends one column in one tile, each `Video`'s eyes
    /// both that view. A server that does not leaves [`super::server_caps::MONO`] out of its
    /// `Welcome`, and the client ends the link ("server too old").
    pub const MONO: u32 = 1 << 19;
    /// Not a codec: the display is a held window (a phone or tablet: no lens, touch input, no
    /// hands or controllers, the camera's frame rate), not a worn headset. The server sends it
    /// no foveation ([`super::Fovea::OFF`]) and no `Refresh` asks, and tells the app the
    /// display's kind. Only honoured by a server with [`super::server_caps::HANDHELD`].
    pub const HANDHELD: u32 = 1 << 20;
    /// The viewer can keep its link open on standby and start a stream on a later welcome.
    pub const STANDBY: u32 = 1 << 21;
    /// Not a codec: a handheld that shows its picture through the eyes the `Video` head
    /// carries, wherever they lie in its own view. The server may then narrow each pose's view
    /// to the app's content (an off-axis part of the device's view, the same encode size) and
    /// the device maps the picture back into its view; outside it, nothing. A client without
    /// it gets its own view, as before.
    pub const REFRAME: u32 = 1 << 22;
    /// Local overlays, meshes, lighting, UI events and split telemetry.
    pub const SPLIT_XR: u32 = 1 << 23;
    /// The viewer can reproject at twice the picture rate.
    pub const SPACE_WARP: u32 = 1 << 24;
    /// The viewer supports independent compositor quads for local panels.
    pub const MULTI_QUAD: u32 = 1 << 25;
}

/// `Welcome::caps` bits: what the server honours beyond version 9's base. A client sends a
/// message added after version 9 only when its bit is here; a server sets a bit only when it
/// honours it.
pub mod server_caps {
    /// One view for a [`super::codecs::MONO`] client (one column, one tile).
    pub const MONO: u32 = 1 << 0;
    /// [`super::codecs::HANDHELD`] honoured (no foveation, no `Refresh` asks, the display's
    /// kind told to the app).
    pub const HANDHELD: u32 = 1 << 1;
    /// The server keeps links to viewers that advertise [`super::codecs::STANDBY`].
    pub const STANDBY: u32 = 1 << 2;
    pub const SPLIT_XR: u32 = 1 << 3;
    pub const SPACE_WARP: u32 = 1 << 4;
}

/// `XrClientMsg::Mic::state`: what the headset's microphone is doing.
pub mod mic_state {
    /// Not capturing (the answer to an off, or the link's first word).
    pub const OFF: u8 = 0;
    /// Asked; waiting for the wearer's permission or the device.
    pub const STARTING: u8 = 1;
    /// Capturing: PCM follows.
    pub const LISTENING: u8 = 2;
    /// It cannot capture: the text says why.
    pub const FAILED: u8 = 3;
}

/// The sample rate of `XrClientMsg::Mic` audio (mono, signed 16-bit little endian).
pub const MIC_RATE: u32 = 16_000;
/// `Video::codec`.
pub const CODEC_H264: u8 = 0;
pub const CODEC_HEVC: u8 = 1;

#[derive(Clone, Debug, PartialEq)]
pub enum XrClientMsg {
    /// The viewer's PIN tag binds its instance ID to its key and this connection's certificate.
    Hello { version: u16, name: String, authorization: String, instance: u64, eye: [u32; 2], refresh_mhz: u32, codecs: u32 },
    /// `frame`: one `XrFrame` (makepad_hal `buffers::Wire`) predicted for `display_ns`.
    Pose { seq: u64, sample_ns: u64, display_ns: u64, frame: Vec<u8> },
    State { visible: bool, focused: bool },
    /// For the picture of pose `seq`: its decode, and pose sample to shown (motion to photon).
    Stats { seq: u64, decode_us: u32, m2p_us: u32 },
    Ping { client_ns: u64 },
    Keyframe,
    /// Bricks of the headset's room field (its surfaces as a signed distance field, in its
    /// tracking space): `voxel_size` (m) and `chunk_edge` (voxels) of the grid, then changed
    /// bricks (an empty payload: the brick is gone). Sent in the link's gaps, never ahead of a
    /// pose ([`link::XrLink::send_bulk`]).
    World { voxel_size: f32, chunk_edge: i32, bricks: Vec<WorldBrick> },
    /// The headset's numbers of its last second ([`report`] names them), for the server's
    /// stats panel.
    Report { values: Vec<f32> },
    /// Chunk `part` of `parts` of capture record `seq` (`crate::xr_capture`: what the cameras
    /// see, while the server asks with `XrServerMsg::Capture`). Sent in the link's gaps, like
    /// `World`.
    Capture { seq: u32, part: u32, parts: u32, data: Vec<u8> },
    /// The headset's microphone, while the server asks (`XrServerMsg::Mic`): its `state`
    /// ([`mic_state`]) with a `text` that says why when it failed, and the next `pcm` (mono,
    /// [`MIC_RATE`], 16-bit little endian; empty on a state change). `seq` counts the messages
    /// of one ask. Sent in the link's gaps, like `Capture`.
    Mic { seq: u32, state: u8, text: String, pcm: Vec<u8> },
    /// The wearer recentered: the headset's tracking space moved (its origin, its forward), and
    /// the poses from here on are in the moved space.
    Recenter,
    LocalUiEvent(LocalUiEvent),
    SplitStats(SplitStats),
}

/// `XrClientMsg::Report`: what each value is (index) and its label.
pub mod report {
    pub const DISPLAY: usize = 0;
    pub const SHOWN: usize = 1;
    pub const REPEATS: usize = 2;
    pub const RECEIVED: usize = 3;
    pub const M2P_MS: usize = 4;
    pub const NET_MS: usize = 5;
    pub const DECODE_MS: usize = 6;
    pub const WAIT_MS: usize = 7;
    pub const ENV_AGE_MS: usize = 8;
    pub const UPLINK: usize = 9;
    pub const UPLINK_SD_MS: usize = 10;
    pub const LEAD_MS: usize = 11;
    pub const SKIPPED: usize = 12;
    /// The game audio (`audio_datagram`): due on the desktop to heard (ms: the link, the
    /// jitter buffer, the device's buffer), its parts, the picture's own latency it aims at.
    pub const AUDIO_MS: usize = 13;
    pub const AUDIO_NET_MS: usize = 14;
    pub const AUDIO_BUFFER_MS: usize = 15;
    pub const AUDIO_TARGET_MS: usize = 16;
    pub const AUDIO_DEVICE_MS: usize = 17;
    pub const AUDIO_VIDEO_MS: usize = 18;
    /// Datagrams per second, lost and late ones (this second), dry buffer (underruns) and
    /// concealed frames (this second), the drift nudge (ppm, + faster).
    pub const AUDIO_RECEIVED: usize = 19;
    pub const AUDIO_LOST: usize = 20;
    pub const AUDIO_LATE: usize = 21;
    pub const AUDIO_UNDERRUNS: usize = 22;
    pub const AUDIO_CONCEALED: usize = 23;
    pub const AUDIO_DRIFT_PPM: usize = 24;
    /// The test signal's clicks (`MAKEPAD_XR_REMOTE_AUDIO_TEST`): due to the output buffer
    /// (ms, the device's buffer not included; 0: no click this second).
    pub const AUDIO_CLICK_MS: usize = 25;
    /// The repeats per second by cause: the picture due was not there yet (late: in flight or
    /// decoding), the server never sent it (a newer one came), the headset let it go at its
    /// queue cap, no pose went up for that frame. Then the blank frames per second (a frame
    /// drawn without a picture for an eye) and the lead in display frames.
    /// The headset's battery (percent; -1 not known) and whether it charges (1/0).
    pub const BATTERY_PCT: usize = 32;
    pub const BATTERY_CHARGING: usize = 33;
    pub const REPEAT_LATE: usize = 26;
    pub const REPEAT_SERVER: usize = 27;
    pub const REPEAT_DROPPED: usize = 28;
    pub const REPEAT_NOPOSE: usize = 29;
    pub const BLANK: usize = 30;
    pub const AHEAD: usize = 31;
    /// The headset's own GPU time per frame (the runtime's app GPU time, ms; 0 not measured)
    /// and its eye buffers' size now (percent of their start size): the server decides on them.
    pub const CLIENT_GPU_MS: usize = 34;
    pub const EYE_SCALE_PCT: usize = 35;
    pub const COUNT: usize = 36;
    /// After the numbers: how many display frames the window had, then their codes, 8 to a
    /// value (3 bits each, the first frame lowest: exact in an f32).
    pub const FRAMES: usize = COUNT;
    /// A display frame's code: a new picture, the one before again (repeat), a new one with
    /// pictures skipped to catch up, an odd one (the odd-frame watch: a new picture off its
    /// frame, a jump, not one XR draw), the display having missed a frame before it (late), a
    /// frame without stream content (blank).
    pub const FRAME_NEW: u8 = 1;
    pub const FRAME_REPEAT: u8 = 2;
    pub const FRAME_SKIP: u8 = 3;
    pub const FRAME_ODD: u8 = 4;
    pub const FRAME_LATE: u8 = 5;
    pub const FRAME_BLANK: u8 = 6;
    /// `codes` packed after the numbers (`FRAMES`).
    pub fn pack_frames(values: &mut Vec<f32>, codes: &[u8]) {
        values.truncate(FRAMES);
        values.resize(FRAMES, 0.0);
        values.push(codes.len() as f32);
        for chunk in codes.chunks(8) {
            values.push(chunk.iter().enumerate().fold(0u32, |v, (i, c)| v | ((*c as u32 & 7) << (3 * i))) as f32);
        }
    }
    /// The frame codes of a report (empty from a headset that sends none).
    pub fn frames(values: &[f32]) -> Vec<u8> {
        let Some(&n) = values.get(FRAMES) else { return Vec::new() };
        let n = (n as usize).min(1024);
        (0..n).filter_map(|i| values.get(FRAMES + 1 + i / 8).map(|v| ((*v as u32 >> (3 * (i % 8))) & 7) as u8)).collect()
    }
}

/// One brick of a room field as it travels (see `XrClientMsg::World`).
#[derive(Clone, Debug, PartialEq)]
pub struct WorldBrick {
    pub key: [i32; 3],
    pub version: u32,
    pub payload: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum XrServerMsg {
    /// `size`: the whole picture (both eye columns); `tiles`: 1 (one stream) or 2 (a stream per eye).
    /// `instance`: the server's instance id (saved with its public point); `session`: this
    /// link's id. `eye`: the eye size the pictures are rendered at, `fovea`: how its columns are
    /// foveated into `size`. `caps`: the [`server_caps`] bits. `pin_ok` confirms a PIN used for this hello.
    /// `app`, `test`: the server's app and its test run's label (empty for none), as in its
    /// pairing answer (a device linked by address has no answer to name the host by).
    Welcome { version: u16, server: String, instance: u64, session: u64, size: [u32; 2], codec: u8, tiles: u8, encoder: String, eye: [u32; 2], fovea: Fovea, caps: u32, pin_ok: Vec<u8>, app: String, test: String },
    Refused { reason: String },
    /// Tile `tile` of the picture of pose `seq` (predicted for the headset's `display_ns`),
    /// rendered with `eyes`; `focus_m`: the depth (m) of what the view centres on, for
    /// reprojection without per-pixel depth. Durations on the desktop (µs), `stages`: [`stage`].
    Video { seq: u64, tile: u8, key: bool, display_ns: u64, eyes: [XrRenderEye; 2], focus_m: f32, stages: [u32; 4], size: [u32; 2], codec: u8, data: Vec<u8> },
    Pong { client_ns: u64, server_ns: u64 },
    Bye { reason: String },
    Note { text: String },
    /// Send the poses as datagrams ([`pose_datagram`]) to `port` of the server's address, each
    /// sealed with `key` (32 bytes): no head-of-line blocking, a lost one is replaced by the next.
    Uplink { port: u16, key: Vec<u8> },
    /// Whether the server's app uses the headset's room field (its physics, particles or field
    /// view): only then does the headset integrate its depth into the field and send bricks
    /// (a whole core of its CPU). Sent after the welcome and on every change; off until then.
    RoomField { wanted: bool },
    /// The display rate the server's app asks of the headset (mHz): the headset switches its
    /// display to it; the server then ends the session and the headset links again at it (the
    /// encoders are made for one rate).
    Refresh { mhz: u32 },
    /// The stream runs (pictures and sound) or is off: off, the headset stops every part of it
    /// (decoders released, no stream pass) and shows the room alone. Sent after the welcome
    /// and on every change.
    Streaming { on: bool },
    /// Mixed reality (the room through the picture's empty parts) or VR (the picture opaque,
    /// no passthrough): the server's app's choice. Sent after the welcome and on every change.
    SeeThrough { on: bool },
    /// The desktop forgot this viewer. The viewer forgets the server and the link ends.
    Unpaired,
    /// The server's settings for the headset's own per-frame mechanisms (the headset executes
    /// them; the policy is the server's): its fixed foveation (0 none .. 3 high), the range its
    /// eye buffers may move in on its GPU time (percent of their start size), hands and
    /// controllers tracked at once, the room's depth hiding the picture (occlusion), the poses
    /// at least `ahead` display frames past the headset's newest. Sent after the welcome and on
    /// every change.
    Headset { foveation: u8, eye_min_pct: u8, eye_max_pct: u8, multimodal: bool, occlusion: bool, ahead: u8 },
    /// A short buzz on a controller (`hand` 0 left, 1 right; `amplitude` 0..1), the app's
    /// `Cx::xr_haptic`. Only to a headset whose `Hello::codecs` has [`codecs::HAPTICS`].
    Haptic { hand: u8, amplitude: f32, duration_us: u32 },
    /// Capture the cameras (`crate::xr_capture`) or stop: a keyframe each time the head turned
    /// `step_deg` or moved `step_m` since the last, and a preview of `preview_hz` pictures a
    /// second (0: none). Only to a headset whose `Hello::codecs` has [`codecs::CAPTURE`];
    /// off until asked, and off again when the link ends.
    Capture { on: bool, step_deg: f32, step_m: f32, preview_hz: u8 },
    /// The microphone on or off: while on, the headset sends what its wearer says
    /// (`XrClientMsg::Mic`). Only to a headset whose `Hello::codecs` has [`codecs::MIC`]; off
    /// until asked, and off again when the link ends.
    Mic { on: bool },
    /// Keeps the link open while this device receives no view (only to a client whose hello
    /// has [`codecs::STANDBY`]). `showing` names the device getting the view, or is empty when
    /// none does. `server`, `instance` and `pin_ok` are as in `Welcome`: a device paired by PIN
    /// while another streams confirms its pairing with them. A later `Welcome` and `Uplink`
    /// start a stream on this link; another `Standby` stops it.
    Standby { server: String, instance: u64, showing: String, pin_ok: Vec<u8>, app: String, test: String },
    /// The current local overlay, replacing the previous one.
    Overlay(LocalOverlayFrame),
    /// One part of a compact mesh, in order per mesh on the bulk stream.
    MeshChunk { mesh_id: u64, part: u32, parts: u32, total_bytes: u32, data: Vec<u8> },
    /// Release any pending chunks and cached resources for these meshes.
    MeshDrop { mesh_ids: Vec<u64> },
    LocalInstances { seq: u64, instances: Vec<LocalMeshInstance> },
    LightProbe(LocalLightProbe),
}

/// `Video::stages`: the desktop's durations of a picture (µs).
pub mod stage {
    /// The pose's arrival to the app's frame built (its wait for the frame slot, its CPU work).
    pub const RENDER: usize = 0;
    /// The frame built to its GPU work done (render + NV12 pack).
    pub const GPU: usize = 1;
    /// The encode (the encoder's input to its bitstream).
    pub const ENCODE: usize = 2;
    /// The bitstream to written to the socket.
    pub const SEND: usize = 3;
}

mod tag {
    pub const HELLO: u8 = 1;
    pub const POSE: u8 = 2;
    pub const STATE: u8 = 3;
    pub const STATS: u8 = 4;
    pub const PING: u8 = 5;
    pub const KEYFRAME: u8 = 6;
    pub const WORLD: u8 = 7;
    pub const REPORT: u8 = 8;
    pub const CAPTURE_C: u8 = 9;
    pub const MIC_C: u8 = 10;
    pub const RECENTER: u8 = 11;
    pub const LOCAL_UI_EVENT: u8 = 12;
    pub const SPLIT_STATS: u8 = 13;
    pub const WELCOME: u8 = 100;
    pub const REFUSED: u8 = 101;
    pub const VIDEO: u8 = 102;
    pub const PONG: u8 = 103;
    pub const BYE: u8 = 104;
    pub const NOTE: u8 = 105;
    pub const UPLINK: u8 = 106;
    pub const ROOM_FIELD: u8 = 107;
    pub const REFRESH: u8 = 108;
    pub const STREAMING: u8 = 109;
    pub const SEE_THROUGH: u8 = 110;
    pub const UNPAIRED: u8 = 111;
    pub const HEADSET: u8 = 112;
    pub const HAPTIC: u8 = 113;
    pub const CAPTURE_S: u8 = 114;
    pub const MIC_S: u8 = 115;
    pub const STANDBY: u8 = 116;
    pub const OVERLAY: u8 = 117;
    pub const MESH_CHUNK: u8 = 118;
    pub const MESH_DROP: u8 = 119;
    pub const LOCAL_INSTANCES: u8 = 120;
    pub const LIGHT_PROBE: u8 = 121;
}

fn bad(ty: u8, side: &str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, format!("unknown XR {side} message {ty}"))
}

/// Whether a decode error is a message type this side does not know (a newer peer's): the
/// reader skips it and logs the type once.
pub fn is_unknown_message(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::Unsupported
}

impl XrClientMsg {
    /// Reads only the messages a standby link uses. Skip stream data without unpacking it.
    pub fn decode_standby(ty: u8, payload: &[u8]) -> io::Result<Option<Self>> {
        use tag::*;
        match ty {
            PING | STATE => Self::decode(ty, payload).map(Some),
            HELLO | POSE | STATS | KEYFRAME | WORLD | REPORT | CAPTURE_C | MIC_C | RECENTER | LOCAL_UI_EVENT | SPLIT_STATS => Ok(None),
            _ => Err(bad(ty, "client")),
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        use tag::*;
        match self {
            XrClientMsg::Hello { version, name, authorization, instance, eye, refresh_mhz, codecs } => {
                let mut o = Out::new(HELLO);
                o.u16(*version).str(name).str(authorization).u64(*instance).u32(eye[0]).u32(eye[1]).u32(*refresh_mhz).u32(*codecs);
                o.done()
            }
            XrClientMsg::Pose { seq, sample_ns, display_ns, frame } => {
                let mut o = Out::new(POSE);
                o.u64(*seq).u64(*sample_ns).u64(*display_ns).bytes(frame);
                o.done()
            }
            XrClientMsg::State { visible, focused } => {
                let mut o = Out::new(STATE);
                o.u8(*visible as u8).u8(*focused as u8);
                o.done()
            }
            XrClientMsg::Stats { seq, decode_us, m2p_us } => {
                let mut o = Out::new(STATS);
                o.u64(*seq).u32(*decode_us).u32(*m2p_us);
                o.done()
            }
            XrClientMsg::Ping { client_ns } => {
                let mut o = Out::new(PING);
                o.u64(*client_ns);
                o.done()
            }
            XrClientMsg::Keyframe => Out::new(KEYFRAME).done(),
            XrClientMsg::Report { values } => {
                let mut o = Out::new(REPORT);
                o.u32(values.len() as u32);
                for v in values {
                    o.f32(*v);
                }
                o.done()
            }
            XrClientMsg::World { voxel_size, chunk_edge, bricks } => {
                let mut o = Out::new(WORLD);
                o.f32(*voxel_size).i32(*chunk_edge).u32(bricks.len() as u32);
                for b in bricks {
                    o.i32(b.key[0]).i32(b.key[1]).i32(b.key[2]).u32(b.version).bytes(&b.payload);
                }
                o.done()
            }
            XrClientMsg::Capture { seq, part, parts, data } => {
                let mut o = Out::new(CAPTURE_C);
                o.u32(*seq).u32(*part).u32(*parts).bytes(data);
                o.done()
            }
            XrClientMsg::Mic { seq, state, text, pcm } => {
                let mut o = Out::new(MIC_C);
                o.u32(*seq).u8(*state).str(text).bytes(pcm);
                o.done()
            }
            XrClientMsg::Recenter => Out::new(RECENTER).done(),
            XrClientMsg::LocalUiEvent(e) => {
                let mut o = Out::new(LOCAL_UI_EVENT);
                o.u32(e.panel_id).u32(e.action_id).u8(e.kind).f32(e.value).u8(e.hand);
                o.done()
            }
            XrClientMsg::SplitStats(s) => {
                let mut o = Out::new(SPLIT_STATS);
                o.u32(s.local_gpu_us).u8(s.quad_count).u16(s.mesh_count).u16(s.shape_count).u32(s.flags);
                o.done()
            }
        }
    }

    pub fn decode(ty: u8, payload: &[u8]) -> io::Result<Self> {
        use tag::*;
        let mut r = In { b: payload };
        Ok(match ty {
            HELLO => XrClientMsg::Hello { version: r.u16()?, name: r.str()?, authorization: r.str()?, instance: r.u64()?, eye: [r.u32()?, r.u32()?], refresh_mhz: r.u32()?, codecs: r.u32()? },
            POSE => XrClientMsg::Pose { seq: r.u64()?, sample_ns: r.u64()?, display_ns: r.u64()?, frame: r.bytes()?.to_vec() },
            STATE => XrClientMsg::State { visible: r.bool()?, focused: r.bool()? },
            STATS => XrClientMsg::Stats { seq: r.u64()?, decode_us: r.u32()?, m2p_us: r.u32()? },
            PING => XrClientMsg::Ping { client_ns: r.u64()? },
            KEYFRAME => XrClientMsg::Keyframe,
            REPORT => {
                let n = r.u32()? as usize;
                let mut values = Vec::with_capacity(n.min(64));
                for _ in 0..n {
                    values.push(r.f32()?);
                }
                XrClientMsg::Report { values }
            }
            WORLD => {
                let (voxel_size, chunk_edge, n) = (r.f32()?, r.i32()?, r.u32()? as usize);
                let mut bricks = Vec::with_capacity(n.min(1 << 16));
                for _ in 0..n {
                    bricks.push(WorldBrick { key: [r.i32()?, r.i32()?, r.i32()?], version: r.u32()?, payload: r.bytes()?.to_vec() });
                }
                XrClientMsg::World { voxel_size, chunk_edge, bricks }
            }
            CAPTURE_C => XrClientMsg::Capture { seq: r.u32()?, part: r.u32()?, parts: r.u32()?, data: r.bytes()?.to_vec() },
            MIC_C => XrClientMsg::Mic { seq: r.u32()?, state: r.u8()?, text: r.str()?, pcm: r.bytes()?.to_vec() },
            RECENTER => XrClientMsg::Recenter,
            LOCAL_UI_EVENT => XrClientMsg::LocalUiEvent(LocalUiEvent {
                panel_id: r.u32()?, action_id: r.u32()?, kind: r.u8()?, value: r.f32()?, hand: r.u8()?,
            }),
            SPLIT_STATS => XrClientMsg::SplitStats(SplitStats {
                local_gpu_us: r.u32()?, quad_count: r.u8()?, mesh_count: r.u16()?, shape_count: r.u16()?, flags: r.u32()?,
            }),
            _ => return Err(bad(ty, "client")),
        })
    }
}

impl XrServerMsg {
    pub fn encode(&self) -> Vec<u8> {
        use tag::*;
        match self {
            XrServerMsg::Welcome { version, server, instance, session, size, codec, tiles, encoder, eye, fovea, caps, pin_ok, app, test } => {
                let mut o = Out::new(WELCOME);
                o.u16(*version).str(server).u64(*instance).u64(*session).u32(size[0]).u32(size[1]).u8(*codec).u8(*tiles).str(encoder).u32(eye[0]).u32(eye[1]);
                for v in fovea.center.iter().chain(fovea.ramp.iter()).chain(fovea.edge.iter()) {
                    o.f32(*v);
                }
                o.u32(*caps).bytes(pin_ok).str(app).str(test);
                o.done()
            }
            XrServerMsg::Refused { reason } => {
                let mut o = Out::new(REFUSED);
                o.str(reason);
                o.done()
            }
            XrServerMsg::Standby { server, instance, showing, pin_ok, app, test } => {
                let mut o = Out::new(STANDBY);
                o.str(server).u64(*instance).str(showing).bytes(pin_ok).str(app).str(test);
                o.done()
            }
            XrServerMsg::Video { seq, tile, key, display_ns, eyes, focus_m, stages, size, codec, data } => {
                encode_xr_video(&VideoHead { seq: *seq, tile: *tile, key: *key, display_ns: *display_ns, eyes: *eyes, focus_m: *focus_m, stages: *stages, size: *size, codec: *codec }, data)
            }
            XrServerMsg::Pong { client_ns, server_ns } => {
                let mut o = Out::new(PONG);
                o.u64(*client_ns).u64(*server_ns);
                o.done()
            }
            XrServerMsg::Bye { reason } => {
                let mut o = Out::new(BYE);
                o.str(reason);
                o.done()
            }
            XrServerMsg::Note { text } => {
                let mut o = Out::new(NOTE);
                o.str(text);
                o.done()
            }
            XrServerMsg::Uplink { port, key } => {
                let mut o = Out::new(UPLINK);
                o.u16(*port).bytes(key);
                o.done()
            }
            XrServerMsg::RoomField { wanted } => {
                let mut o = Out::new(ROOM_FIELD);
                o.u8(*wanted as u8);
                o.done()
            }
            XrServerMsg::Refresh { mhz } => {
                let mut o = Out::new(REFRESH);
                o.u32(*mhz);
                o.done()
            }
            XrServerMsg::Streaming { on } => {
                let mut o = Out::new(STREAMING);
                o.u8(*on as u8);
                o.done()
            }
            XrServerMsg::SeeThrough { on } => {
                let mut o = Out::new(SEE_THROUGH);
                o.u8(*on as u8);
                o.done()
            }
            XrServerMsg::Unpaired => Out::new(UNPAIRED).done(),
            XrServerMsg::Headset { foveation, eye_min_pct, eye_max_pct, multimodal, occlusion, ahead } => {
                let mut o = Out::new(HEADSET);
                o.u8(*foveation).u8(*eye_min_pct).u8(*eye_max_pct).u8(*multimodal as u8).u8(*occlusion as u8).u8(*ahead);
                o.done()
            }
            XrServerMsg::Haptic { hand, amplitude, duration_us } => {
                let mut o = Out::new(HAPTIC);
                o.u8(*hand).f32(*amplitude).u32(*duration_us);
                o.done()
            }
            XrServerMsg::Capture { on, step_deg, step_m, preview_hz } => {
                let mut o = Out::new(CAPTURE_S);
                o.u8(*on as u8).f32(*step_deg).f32(*step_m).u8(*preview_hz);
                o.done()
            }
            XrServerMsg::Mic { on } => {
                let mut o = Out::new(MIC_S);
                o.u8(*on as u8);
                o.done()
            }
            XrServerMsg::Overlay(frame) => {
                let mut o = Out::new(OVERLAY);
                frame.write(&mut o);
                o.done()
            }
            XrServerMsg::MeshChunk { mesh_id, part, parts, total_bytes, data } => {
                let mut o = Out::new(MESH_CHUNK);
                o.u64(*mesh_id).u32(*part).u32(*parts).u32(*total_bytes).bytes(data);
                o.done()
            }
            XrServerMsg::MeshDrop { mesh_ids } => {
                let mut o = Out::new(MESH_DROP);
                o.u32(mesh_ids.len() as u32);
                for id in mesh_ids {
                    o.u64(*id);
                }
                o.done()
            }
            XrServerMsg::LocalInstances { seq, instances } => {
                let mut o = Out::new(LOCAL_INSTANCES);
                o.u64(*seq).u32(instances.len() as u32);
                for instance in instances {
                    instance.write(&mut o);
                }
                o.done()
            }
            XrServerMsg::LightProbe(probe) => {
                let mut o = Out::new(LIGHT_PROBE);
                probe.write(&mut o);
                o.done()
            }
        }
    }

    pub fn decode(ty: u8, payload: &[u8]) -> io::Result<Self> {
        use tag::*;
        let mut r = In { b: payload };
        Ok(match ty {
            WELCOME => XrServerMsg::Welcome {
                version: r.u16()?,
                server: r.str()?,
                instance: r.u64()?,
                session: r.u64()?,
                size: [r.u32()?, r.u32()?],
                codec: r.u8()?,
                tiles: r.u8()?,
                encoder: r.str()?,
                eye: [r.u32()?, r.u32()?],
                fovea: Fovea { center: [r.f32()?, r.f32()?], ramp: [r.f32()?, r.f32()?], edge: [r.f32()?, r.f32()?] },
                caps: r.u32()?,
                pin_ok: r.bytes()?.to_vec(),
                app: r.str()?,
                test: r.str()?,
            },
            REFUSED => XrServerMsg::Refused { reason: r.str()? },
            STANDBY => XrServerMsg::Standby { server: r.str()?, instance: r.u64()?, showing: r.str()?, pin_ok: r.bytes()?.to_vec(), app: r.str()?, test: r.str()? },
            VIDEO => {
                let (seq, tile, key, display_ns) = (r.u64()?, r.u8()?, r.bool()?, r.u64()?);
                let mut eyes = [XrRenderEye::default(); 2];
                for e in &mut eyes {
                    for v in e.orientation.iter_mut().chain(e.position.iter_mut()).chain(e.fov.iter_mut()) {
                        *v = r.f32()?;
                    }
                }
                let focus_m = r.f32()?;
                let stages = [r.u32()?, r.u32()?, r.u32()?, r.u32()?];
                XrServerMsg::Video { seq, tile, key, display_ns, eyes, focus_m, stages, size: [r.u32()?, r.u32()?], codec: r.u8()?, data: r.bytes()?.to_vec() }
            }
            PONG => XrServerMsg::Pong { client_ns: r.u64()?, server_ns: r.u64()? },
            BYE => XrServerMsg::Bye { reason: r.str()? },
            NOTE => XrServerMsg::Note { text: r.str()? },
            UPLINK => XrServerMsg::Uplink { port: r.u16()?, key: r.bytes()?.to_vec() },
            ROOM_FIELD => XrServerMsg::RoomField { wanted: r.u8()? != 0 },
            REFRESH => XrServerMsg::Refresh { mhz: r.u32()? },
            STREAMING => XrServerMsg::Streaming { on: r.u8()? != 0 },
            SEE_THROUGH => XrServerMsg::SeeThrough { on: r.u8()? != 0 },
            UNPAIRED => XrServerMsg::Unpaired,
            HEADSET => XrServerMsg::Headset { foveation: r.u8()?, eye_min_pct: r.u8()?, eye_max_pct: r.u8()?, multimodal: r.u8()? != 0, occlusion: r.u8()? != 0, ahead: r.u8()? },
            HAPTIC => XrServerMsg::Haptic { hand: r.u8()?, amplitude: r.f32()?, duration_us: r.u32()? },
            CAPTURE_S => XrServerMsg::Capture { on: r.bool()?, step_deg: r.f32()?, step_m: r.f32()?, preview_hz: r.u8()? },
            MIC_S => XrServerMsg::Mic { on: r.bool()? },
            OVERLAY => XrServerMsg::Overlay(LocalOverlayFrame::read(&mut r)?),
            MESH_CHUNK => XrServerMsg::MeshChunk {
                mesh_id: r.u64()?, part: r.u32()?, parts: r.u32()?, total_bytes: r.u32()?, data: r.bytes()?.to_vec(),
            },
            MESH_DROP => XrServerMsg::MeshDrop { mesh_ids: r.sequence(In::u64)? },
            LOCAL_INSTANCES => XrServerMsg::LocalInstances { seq: r.u64()?, instances: r.sequence(LocalMeshInstance::read)? },
            LIGHT_PROBE => XrServerMsg::LightProbe(LocalLightProbe::read(&mut r)?),
            _ => return Err(bad(ty, "server")),
        })
    }
}

/// A `Video` message's fields but its access unit.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct VideoHead {
    pub seq: u64,
    pub tile: u8,
    pub key: bool,
    pub display_ns: u64,
    pub eyes: [XrRenderEye; 2],
    pub focus_m: f32,
    pub stages: [u32; 4],
    pub size: [u32; 2],
    pub codec: u8,
}

/// A `Video` message without copying the access unit into an `XrServerMsg` first.
pub fn encode_xr_video(h: &VideoHead, data: &[u8]) -> Vec<u8> {
    let mut o = Out(Vec::with_capacity(data.len() + 160));
    o.0.extend_from_slice(&[tag::VIDEO, 0, 0, 0, 0]);
    o.u64(h.seq).u8(h.tile).u8(h.key as u8).u64(h.display_ns);
    for e in &h.eyes {
        for v in e.orientation.iter().chain(e.position.iter()).chain(e.fov.iter()) {
            o.f32(*v);
        }
    }
    o.f32(h.focus_m);
    for v in h.stages {
        o.u32(v);
    }
    o.u32(h.size[0]).u32(h.size[1]).u8(h.codec).bytes(data);
    o.done()
}

/// The game audio as datagrams: `MXA1`, seq u32, frames u16, channels u8, flags u8
/// ([`audio_datagram::TEST`]: the test signal), due_ns u64 (when its first frame is due on the
/// desktop's clock: when the app's mixer made it), then frames x channels i16 LE interleaved,
/// then the first 16 bytes of HMAC-SHA256(key, all before), the pose datagrams' key.
#[cfg(feature = "server")]
pub mod audio_datagram {
    const MAGIC: &[u8; 4] = b"MXA1";
    const TAG: usize = 16;
    const HEAD: usize = 4 + 4 + 2 + 1 + 1 + 8;
    /// The wire's rate and channels.
    pub const RATE: u32 = 48_000;
    pub const CHANNELS: usize = 2;
    /// Frames per datagram (5 ms: 960 bytes, one datagram, never a fragment).
    pub const FRAMES: usize = 240;
    pub const TEST: u8 = 1;

    pub struct Audio<'a> {
        pub seq: u32,
        pub frames: usize,
        pub channels: usize,
        pub flags: u8,
        pub due_ns: u64,
        /// i16 LE, interleaved.
        pub pcm: &'a [u8],
    }

    pub fn seal(key: &[u8], seq: u32, channels: usize, flags: u8, due_ns: u64, samples: &[i16], out: &mut Vec<u8>) {
        out.clear();
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&seq.to_le_bytes());
        out.extend_from_slice(&((samples.len() / channels.max(1)) as u16).to_le_bytes());
        out.push(channels as u8);
        out.push(flags);
        out.extend_from_slice(&due_ns.to_le_bytes());
        for s in samples {
            out.extend_from_slice(&s.to_le_bytes());
        }
        let tag = makepad_network::tunnel::hmac_sha256(key, out);
        out.extend_from_slice(&tag[..TAG]);
    }

    pub fn open<'a>(key: &[u8], d: &'a [u8]) -> Option<Audio<'a>> {
        if d.len() < HEAD + TAG || &d[..4] != MAGIC {
            return None;
        }
        let (body, tag) = d.split_at(d.len() - TAG);
        let want = makepad_network::tunnel::hmac_sha256(key, body);
        if want[..TAG].iter().zip(tag).fold(0u8, |a, (x, y)| a | (x ^ y)) != 0 {
            return None;
        }
        let frames = u16::from_le_bytes([body[8], body[9]]) as usize;
        let channels = body[10] as usize;
        let pcm = &body[HEAD..];
        if channels == 0 || pcm.len() != frames * channels * 2 {
            return None;
        }
        Some(Audio { seq: u32::from_le_bytes(body[4..8].try_into().unwrap()), frames, channels, flags: body[11], due_ns: u64::from_le_bytes(body[12..20].try_into().unwrap()), pcm })
    }
}

/// The poses as datagrams (`XrServerMsg::Uplink`): `MXP1`, seq, sample_ns, display_ns (u64 LE),
/// the `XrFrame`, then the first 16 bytes of HMAC-SHA256(key, all before).
#[cfg(feature = "server")]
pub mod pose_datagram {
    const MAGIC: &[u8; 4] = b"MXP1";
    const TAG: usize = 16;

    pub fn seal(key: &[u8], seq: u64, sample_ns: u64, display_ns: u64, frame: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(4 + 24 + frame.len() + TAG);
        out.extend_from_slice(MAGIC);
        for v in [seq, sample_ns, display_ns] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(frame);
        let tag = makepad_network::tunnel::hmac_sha256(key, &out);
        out.extend_from_slice(&tag[..TAG]);
        out
    }

    /// (seq, sample_ns, display_ns, frame) of a datagram sealed with `key`; `None` otherwise.
    pub fn open<'a>(key: &[u8], d: &'a [u8]) -> Option<(u64, u64, u64, &'a [u8])> {
        if d.len() < 4 + 24 + TAG || &d[..4] != MAGIC {
            return None;
        }
        let (body, tag) = d.split_at(d.len() - TAG);
        let want = makepad_network::tunnel::hmac_sha256(key, body);
        // (constant time: no early out on the first differing byte)
        if want[..TAG].iter().zip(tag).fold(0u8, |a, (x, y)| a | (x ^ y)) != 0 {
            return None;
        }
        let u = |at: usize| u64::from_le_bytes(body[at..at + 8].try_into().unwrap());
        Some((u(4), u(12), u(20), &body[28..]))
    }
}

/// The bytes of low-priority messages queued and not written yet; a sender waits on it for
/// the link to take them (the link's thread tells each write, and its end).
#[cfg(any(feature = "server", test))]
#[derive(Default)]
pub(crate) struct BulkGauge {
    /// (bytes, the link ended)
    state: std::sync::Mutex<(usize, bool)>,
    changed: std::sync::Condvar,
}

#[cfg(any(feature = "server", test))]
impl BulkGauge {
    fn lock(&self) -> std::sync::MutexGuard<'_, (usize, bool)> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub(crate) fn add(&self, n: usize) {
        self.lock().0 += n;
    }
    pub(crate) fn written(&self, n: usize) {
        let mut s = self.lock();
        s.0 = s.0.saturating_sub(n);
        self.changed.notify_all();
    }
    pub(crate) fn end(&self) {
        *self.lock() = (0, true);
        self.changed.notify_all();
    }
    pub(crate) fn pending(&self) -> usize {
        self.lock().0
    }
    pub(crate) fn wait_below(&self, max: usize) {
        let mut s = self.lock();
        while s.0 > max && !s.1 {
            s = self.changed.wait(s).unwrap_or_else(|e| e.into_inner());
        }
    }
}

#[cfg(feature = "server")]
pub mod link {
    //! The headset's end: a TLS connection to an XR server on its own thread (TLS contexts are not
    //! shared between threads); the caller sends and receives through channels and never waits.
    use super::*;
    use crate::xr_pair::{ViewerHello, ViewerPairing};
    use crate::{write_all, Inbox};
    use std::io::Read;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc::{channel, Receiver, Sender, TryRecvError};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    pub struct XrLink {
        tx: Sender<Vec<u8>>,
        /// Low-priority messages (the room field, the capture): written only when nothing else
        /// waits, and their bytes not written yet.
        bulk: Sender<Vec<u8>>,
        bulk_bytes: Arc<BulkGauge>,
        /// Behind a lock so a link can be shared (one reader in practice).
        rx: std::sync::Mutex<Receiver<XrServerMsg>>,
        closed: Arc<AtomicBool>,
        reason: Arc<std::sync::Mutex<String>>,
        /// Messages the link's thread passed on and the reader has not taken: a link that ended
        /// is not [`XrLink::closed`] before the reader has them (a `Refresh` and the `Bye`
        /// behind it come in one read).
        queued: Arc<AtomicUsize>,
    }

    /// What the headset says of itself in its `Hello`.
    #[derive(Clone, Debug)]
    pub struct HeadsetInfo {
        pub name: String,
        /// The device's instance ID from its pairing file.
        pub instance: u64,
        pub eye: [u32; 2],
        pub refresh_mhz: u32,
        pub codecs: u32,
    }

    impl XrLink {
        /// Connects with the viewer's own key. Returns once the TLS handshake and the hello are
        /// done; the `Welcome` (or `Refused`) arrives on [`XrLink::try_recv`], and the caller
        /// checks it before using the link.
        pub fn connect_viewer(host: &str, port: u16, mut info: HeadsetInfo, viewer: &ViewerPairing, wake: Arc<dyn Fn() + Send + Sync>) -> Result<(XrLink, ViewerHello), String> {
            use makepad_network::{fleet::id, tls, SocketStream};
            let bare = host.trim_start_matches('[').trim_end_matches(']');
            let (stream, der) = SocketStream::connect_capture(bare, &port.to_string()).map_err(|e| format!("connect {host}:{port}: {e}"))?;
            let (point, _) = tls::x509::leaf_point_and_fleet_identity(&der).ok_or("the XR server has no P-256 certificate point")?;
            let (authorization, hello) = viewer.hello(point, &tls::fingerprint(&der), id::now_secs()).map_err(|e| format!("sign viewer hello: {e}"))?;
            info.instance = viewer.device.instance;
            Ok((Self::send_hello(stream, info, authorization, wake)?, hello))
        }

        fn send_hello(mut stream: makepad_network::SocketStream, info: HeadsetInfo, authorization: String, wake: Arc<dyn Fn() + Send + Sync>) -> Result<XrLink, String> {
            let hello = XrClientMsg::Hello { version: XR_VERSION, name: info.name, authorization, instance: info.instance, eye: info.eye, refresh_mhz: info.refresh_mhz, codecs: info.codecs };
            write_all(&mut stream, &hello.encode()).map_err(|e| format!("hello: {e}"))?;
            stream.set_read_timeout(Some(Duration::from_millis(1))).map_err(|e| e.to_string())?;
            stream.set_write_timeout(Some(Duration::from_millis(5))).map_err(|e| e.to_string())?;
            let (tx, out_rx) = channel::<Vec<u8>>();
            let (bulk, bulk_rx) = channel::<Vec<u8>>();
            let (in_tx, rx) = channel();
            let closed = Arc::new(AtomicBool::new(false));
            let reason = Arc::new(std::sync::Mutex::new(String::new()));
            let (closed2, reason2) = (closed.clone(), reason.clone());
            let queued = Arc::new(AtomicUsize::new(0));
            let queued2 = queued.clone();
            let bulk_bytes = Arc::new(BulkGauge::default());
            let bulk_bytes2 = bulk_bytes.clone();
            std::thread::Builder::new()
                .name("xr-link".into())
                .spawn(move || {
                    let why = run(&mut stream, out_rx, bulk_rx, &bulk_bytes2, in_tx, &queued2, &wake);
                    *reason2.lock().unwrap() = why;
                    closed2.store(true, Ordering::Release);
                    bulk_bytes2.end();
                    wake();
                })
                .map_err(|e| e.to_string())?;
            Ok(XrLink { tx, bulk, bulk_bytes, rx: std::sync::Mutex::new(rx), closed, reason, queued })
        }

        /// Queues a message (never waits; a closed link drops it).
        pub fn send(&self, msg: &XrClientMsg) {
            let _ = self.tx.send(msg.encode());
        }

        /// Queues a low-priority message: it goes out only in the gaps, one per turn of the
        /// link's loop and only when no other message waits (a pose is never behind it). Keep
        /// each one small (tens of KB) so a pose waits at most one such write.
        pub fn send_bulk(&self, msg: &XrClientMsg) {
            let bytes = msg.encode();
            self.bulk_bytes.add(bytes.len());
            if self.bulk.send(bytes).is_err() {
                // (a closed link: nothing will write it)
                self.bulk_bytes.end();
            }
        }

        /// The bytes of low-priority messages queued and not written yet (a sender of big
        /// payloads keeps it bounded: the link's gaps are only so wide).
        pub fn bulk_pending(&self) -> usize {
            self.bulk_bytes.pending()
        }

        /// Waits (a sender's thread; never the UI's) until at most `max` bytes of low-priority
        /// messages are queued, or the link ended.
        pub fn wait_bulk_below(&self, max: usize) {
            self.bulk_bytes.wait_below(max);
        }

        pub fn try_recv(&self) -> Option<XrServerMsg> {
            let msg = self.rx.lock().unwrap().try_recv().ok();
            self.taken(msg)
        }

        /// The next message, waiting up to `timeout` (a worker thread's loop; never the UI's).
        pub fn recv_timeout(&self, timeout: Duration) -> Option<XrServerMsg> {
            let msg = self.rx.lock().unwrap().recv_timeout(timeout).ok();
            self.taken(msg)
        }

        fn taken(&self, msg: Option<XrServerMsg>) -> Option<XrServerMsg> {
            if msg.is_some() {
                self.queued.fetch_sub(1, Ordering::AcqRel);
            }
            msg
        }

        /// Why the link ended, once it did and the reader has every message it passed on (the
        /// server's last words, a `Refresh` before its `Bye`, are not lost to the end).
        pub fn closed(&self) -> Option<String> {
            (self.closed.load(Ordering::Acquire) && self.queued.load(Ordering::Acquire) == 0).then(|| self.reason.lock().unwrap().clone())
        }

        /// A link over channels the test fills itself (no connection).
        #[cfg(test)]
        pub(crate) fn over_channels(rx: Receiver<XrServerMsg>, queued: Arc<AtomicUsize>, why: &str) -> XrLink {
            let (tx, _) = channel();
            let (bulk, _) = channel();
            XrLink { tx, bulk, bulk_bytes: Arc::new(BulkGauge::default()), rx: std::sync::Mutex::new(rx), closed: Arc::new(AtomicBool::new(true)), reason: Arc::new(std::sync::Mutex::new(why.to_string())), queued }
        }
    }

    fn run(stream: &mut makepad_network::SocketStream, out: Receiver<Vec<u8>>, bulk: Receiver<Vec<u8>>, bulk_bytes: &BulkGauge, inbox_tx: Sender<XrServerMsg>, queued: &AtomicUsize, wake: &Arc<dyn Fn() + Send + Sync>) -> String {
        let mut inbox = Inbox::default();
        let mut buf = vec![0u8; 1 << 20];
        let mut last_heard = Instant::now();
        let mut unknown_logged = [false; 256];
        loop {
            loop {
                match out.try_recv() {
                    Ok(bytes) => {
                        if let Err(e) = write_all(stream, &bytes) {
                            return format!("write: {e}");
                        }
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return "closed by the headset".into(),
                }
            }
            // one low-priority message in the gap (the next turn writes the poses first)
            if let Ok(bytes) = bulk.try_recv() {
                let written = write_all(stream, &bytes);
                bulk_bytes.written(bytes.len());
                if let Err(e) = written {
                    return format!("write: {e}");
                }
            }
            let mut got = false;
            match stream.read(&mut buf) {
                Ok(0) => return "the server closed the connection".into(),
                Ok(n) => {
                    inbox.feed(&buf[..n]);
                    got = true;
                }
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted) => {}
                Err(e) => return format!("read: {e}"),
            }
            if got {
                last_heard = Instant::now();
                loop {
                    match inbox.next() {
                        Ok(Some((ty, payload))) => match XrServerMsg::decode(ty, &payload) {
                            Ok(msg) => {
                                let end = matches!(msg, XrServerMsg::Bye { .. } | XrServerMsg::Refused { .. });
                                let why = match &msg {
                                    XrServerMsg::Bye { reason } | XrServerMsg::Refused { reason } => reason.clone(),
                                    _ => String::new(),
                                };
                                queued.fetch_add(1, Ordering::AcqRel);
                                if inbox_tx.send(msg).is_err() {
                                    queued.fetch_sub(1, Ordering::AcqRel);
                                }
                                wake();
                                if end {
                                    return why;
                                }
                            }
                            Err(e) if is_unknown_message(&e) => {
                                if !unknown_logged[ty as usize] {
                                    unknown_logged[ty as usize] = true;
                                    eprintln!("xr link: skipping unknown server message {ty} (a newer server)");
                                }
                            }
                            Err(e) => return e.to_string(),
                        },
                        Ok(None) => break,
                        Err(e) => return e.to_string(),
                    }
                }
            }
            if last_heard.elapsed() > Duration::from_secs(6) {
                return "the server was silent for 6 s".into();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "server")]
    #[test]
    fn a_link_that_ended_still_hands_over_the_servers_last_words_first() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        // the server's Refresh and Bye came in one read, the link's thread ended behind them
        let (tx, rx) = std::sync::mpsc::channel();
        let queued = std::sync::Arc::new(AtomicUsize::new(0));
        for m in [XrServerMsg::Refresh { mhz: 72_000 }, XrServerMsg::Bye { reason: "the display rate goes from 90 to 72 Hz".into() }] {
            queued.fetch_add(1, Ordering::AcqRel);
            tx.send(m).unwrap();
        }
        let link = link::XrLink::over_channels(rx, queued, "the display rate goes from 90 to 72 Hz");
        assert_eq!(link.closed(), None, "the reader has two messages to take first");
        assert!(matches!(link.try_recv(), Some(XrServerMsg::Refresh { mhz: 72_000 })));
        assert_eq!(link.closed(), None);
        assert!(matches!(link.try_recv(), Some(XrServerMsg::Bye { .. })));
        assert_eq!(link.closed().as_deref(), Some("the display rate goes from 90 to 72 Hz"));
    }

    #[test]
    fn bulk_gauge_wakes_a_waiting_sender() {
        // a sender waits until the link took enough, or the link ended; never polls
        let g = std::sync::Arc::new(BulkGauge::default());
        g.add(100);
        let waiter = { let g = g.clone(); std::thread::spawn(move || { g.wait_below(50); g.pending() }) };
        g.written(30);
        g.written(30);
        assert_eq!(waiter.join().unwrap(), 40);
        g.add(100);
        let waiter = { let g = g.clone(); std::thread::spawn(move || g.wait_below(0)) };
        g.end();
        waiter.join().unwrap();
        assert_eq!(g.pending(), 0);
        g.wait_below(0);
    }
    use crate::Inbox;

    #[test]
    fn report_frame_codes_round_trip() {
        let codes: Vec<u8> = (0..91).map(|i| [1, 1, 2, 3, 4, 5, 1][i % 7]).collect();
        let mut v = vec![7.0; report::COUNT];
        report::pack_frames(&mut v, &codes);
        assert_eq!(v[report::DISPLAY], 7.0);
        assert_eq!(report::frames(&v), codes);
        assert!(report::frames(&v[..report::COUNT]).is_empty());
    }

    #[test]
    fn the_foveation_round_trips_and_keeps_the_centre_whole() {
        let f = Fovea::DEFAULT;
        // a Quest 3 eye: 36% of its pixels
        assert_eq!(f.encoded([2016, 2112]), [1280, 1216]);
        assert_eq!(Fovea::OFF.encoded([2016, 2112]), [2016, 2112]);
        for fov in [[-0.785f32, 0.785, 0.785, -0.785], [-0.94, 0.72, 0.84, -0.96], [-0.72, 0.94, 0.84, -0.96]] {
            for axis in f.axes(fov) {
                assert!(axis.a >= 0.0 && axis.b <= 1.0 && (axis.b - axis.a - 0.4).abs() < 0.051);
                assert!((axis.to_encoded(0.0)).abs() < 1e-5 && (axis.to_encoded(1.0) - 1.0).abs() < 1e-5);
                let mut last = -1.0;
                for i in 0..=1000 {
                    let u = i as f32 / 1000.0;
                    let v = axis.to_encoded(u);
                    assert!(v > last, "monotonic");
                    last = v;
                    assert!((axis.to_eye(v) - u).abs() < 2e-4, "round trip at {u}: {}", axis.to_eye(v));
                }
                // the centre: one encoded pixel per eye pixel (scaled to fill the column)
                let mid = (axis.a + axis.b) * 0.5;
                let slope = (axis.to_encoded(mid + 0.01) - axis.to_encoded(mid - 0.01)) / 0.02;
                assert!((slope * axis.total - 1.0).abs() < 1e-3);
            }
        }
        for axis in Fovea::OFF.axes([-0.9, 0.8, 0.85, -0.9]) {
            assert!((axis.to_encoded(0.3) - 0.3).abs() < 1e-6 && (axis.to_eye(0.7) - 0.7).abs() < 1e-6);
        }
    }

    #[test]
    fn unknown_message_types_are_skipped_not_fatal() {
        assert!(is_unknown_message(&XrClientMsg::decode(250, &[]).unwrap_err()));
        assert!(is_unknown_message(&XrServerMsg::decode(250, &[1, 2]).unwrap_err()));
        assert!(!is_unknown_message(&XrClientMsg::decode(tag::HELLO, &[1]).unwrap_err()));
        assert!(!is_unknown_message(&XrServerMsg::decode(tag::WELCOME, &[1]).unwrap_err()));
    }

    #[test]
    fn xr_messages_round_trip() {
        let client = [
            XrClientMsg::Hello { version: XR_VERSION, name: "quest".into(), authorization: format!("MKXV 04{}.1000.{}.{}", "ab".repeat(64), "cd".repeat(64), "ef".repeat(16)), instance: 42, eye: [1680, 1760], refresh_mhz: 72_000, codecs: codecs::HEVC },
            XrClientMsg::Pose { seq: 9, sample_ns: 1, display_ns: 2, frame: vec![1, 2, 3] },
            XrClientMsg::State { visible: true, focused: false },
            XrClientMsg::Stats { seq: 9, decode_us: 4000, m2p_us: 50_000 },
            XrClientMsg::Ping { client_ns: 5 },
            XrClientMsg::Keyframe,
            XrClientMsg::World { voxel_size: 0.02, chunk_edge: 4, bricks: vec![WorldBrick { key: [1, -2, 3], version: 7, payload: vec![1, 2, 3] }, WorldBrick { key: [0, 0, 0], version: 1, payload: Vec::new() }] },
            XrClientMsg::Capture { seq: 3, part: 1, parts: 2, data: vec![9, 8, 7] },
            XrClientMsg::Mic { seq: 4, state: mic_state::FAILED, text: "no microphone".into(), pcm: vec![1, 0, 255, 127] },
            XrClientMsg::Recenter,
        ];
        for m in client {
            let mut inbox = Inbox::default();
            inbox.feed(&m.encode());
            let (ty, p) = inbox.next().unwrap().unwrap();
            assert_eq!(XrClientMsg::decode(ty, &p).unwrap(), m);
        }
        let server = [
            XrServerMsg::Welcome { version: XR_VERSION, server: "89".into(), instance: 7, session: 9, size: [2560, 1824], codec: CODEC_HEVC, tiles: 2, encoder: "nvidia".into(), eye: [2016, 2112], fovea: Fovea::DEFAULT, caps: server_caps::MONO | server_caps::HANDHELD, pin_ok: vec![0x5a; 16], app: "demo".into(), test: "lane 7".into() },
            XrServerMsg::Refused { reason: "busy".into() },
            XrServerMsg::Standby { server: "89".into(), instance: 7, showing: "headset".into(), pin_ok: vec![0xa5; 16], app: "demo".into(), test: String::new() },
            XrServerMsg::Video {
                seq: 9,
                tile: 1,
                key: true,
                display_ns: 77,
                eyes: [XrRenderEye { orientation: [0.0, 0.1, 0.0, 0.99], position: [-0.03, 1.6, 0.0], fov: [-0.9, 0.8, 0.85, -0.9] }, XrRenderEye { orientation: [0.0, 0.1, 0.0, 0.99], position: [0.03, 1.6, 0.0], fov: [-0.8, 0.9, 0.85, -0.9] }],
                focus_m: 1.25,
                stages: [1, 2, 3, 4],
                size: [3360, 2640],
                codec: CODEC_HEVC,
                data: vec![0, 0, 1],
            },
            XrServerMsg::Pong { client_ns: 1, server_ns: 2 },
            XrServerMsg::Bye { reason: "done".into() },
            XrServerMsg::Note { text: "hi".into() },
            XrServerMsg::RoomField { wanted: true },
            XrServerMsg::Refresh { mhz: 72_000 },
            XrServerMsg::Streaming { on: false },
            XrServerMsg::SeeThrough { on: true },
            XrServerMsg::Unpaired,
            XrServerMsg::Headset { foveation: 2, eye_min_pct: 70, eye_max_pct: 100, multimodal: true, occlusion: true, ahead: 4 },
            XrServerMsg::Haptic { hand: 1, amplitude: 0.85, duration_us: 35_000 },
            XrServerMsg::Capture { on: true, step_deg: 12.0, step_m: 0.04, preview_hz: 5 },
            XrServerMsg::Mic { on: true },
        ];
        for m in server {
            let mut inbox = Inbox::default();
            inbox.feed(&m.encode());
            let (ty, p) = inbox.next().unwrap().unwrap();
            assert_eq!(XrServerMsg::decode(ty, &p).unwrap(), m);
        }
    }
}
