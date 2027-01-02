//! `DuckLinkV2` in place: what `apps/duck/src/link.rs` speaks, over the caller's own buffers.
//!
//! A frame is `D K`, the version, the message's kind, the payload's length (u32) and the payload,
//! everything little endian. Joints come in [`crate::Servo::ALL`]'s order, in rad. The kinds and
//! payloads are that file's. What only the stock system's bridge speaks is left out: a frame of such a
//! kind is unknown here.

use crate::SERVOS;

pub const VERSION: u8 = 2;
pub const HEADER: usize = 8;
/// The most that a payload may be, by the protocol.
pub const MAX_PAYLOAD: usize = 1 << 20;
pub const TOF_ZONES: usize = 64;
/// The flag of an H.264 picture that needs none before it: it brings its SPS and PPS along.
pub const H264_KEY: u8 = 1;
/// What comes before the bytes of an H.264 picture.
pub const H264_HEAD: usize = 9;
/// The largest frame that the controller itself sends.
pub const STATE_FRAME: usize = HEADER + 2 + (4 + 3 + 3 + 5 * SERVOS + 3) * 4 + 4 + TELEMETRY;
/// The byte of a state frame with its flags.
pub const STATE_FLAGS_OFFSET: usize = HEADER + 1;
/// In it: the duck answers [`Message::Listen`]. Only [`stamp_state_flags`] sets it, and [`RobotState`] leaves it out.
pub const FLAG_OFFERS_MIC: u8 = 1 << 4;
/// [`RobotState::has_speaker`] in it.
pub const FLAG_HAS_SPEAKER: u8 = 1 << 5;
const TELEMETRY: usize = 25 + 33 + POLICY_SLOTS * (29 + 1) + 6 * 4 + 41 + 2 + 4 * 4 + 17 + 4 + 2 + 4 + SERVOS;
pub const POLICY_SLOTS: usize = 7;

pub mod kind {
    pub const STATE: u8 = 0x01;
    pub const TOF: u8 = 0x02;
    pub const CAMERA: u8 = 0x04;
    pub const MIC: u8 = 0x05;
    pub const REFUSED: u8 = 0x06;
    // 0x07, 0x08 and 0x4d are the bridge's.
    pub const H264: u8 = 0x09;
    pub const FACE_REFLEX: u8 = 0x0a;
    pub const INIT: u8 = 0x40;
    pub const ENABLE: u8 = 0x41;
    pub const RELAX: u8 = 0x42;
    pub const ESTOP: u8 = 0x43;
    pub const DRIVE: u8 = 0x44;
    pub const HEAD: u8 = 0x45;
    pub const BODY_POSE: u8 = 0x46;
    pub const BEAK: u8 = 0x47;
    pub const SKILL: u8 = 0x48;
    pub const FLASHLIGHT: u8 = 0x49;
    pub const QUACK: u8 = 0x4a;
    pub const SPEAKER: u8 = 0x4b;
    pub const REQUEST_CAMERA: u8 = 0x4c;
    pub const LISTEN: u8 = 0x4e;
    pub const HUSH_SPEAKER: u8 = 0x4f;
    pub const REQUEST_H264: u8 = 0x50;
    pub const WAKE_SCAN: u8 = 0x51;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum SkillRequest {
    StandUp,
    SitToggle,
    GroundPick,
    KickLeft,
    KickRight,
    Roulade,
}

impl SkillRequest {
    pub const ALL: [Self; 6] = [Self::StandUp, Self::SitToggle, Self::GroundPick, Self::KickLeft, Self::KickRight, Self::Roulade];
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum WireMode {
    /// Holding a pose, without balancing.
    #[default]
    Idle,
    Stand,
    Walk,
    Limp,
    EmergencyStop,
}

impl WireMode {
    pub const ALL: [Self; 5] = [Self::Idle, Self::Stand, Self::Walk, Self::Limp, Self::EmergencyStop];
}

/// Up to `N` printable ASCII characters in place. What is longer is cut, and any other character
/// becomes a `?`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ShortStr<const N: usize> {
    len: u8,
    /// Zero after `len`.
    bytes: [u8; N],
}

impl<const N: usize> ShortStr<N> {
    pub fn of(text: &str) -> Self {
        let mut out = Self::default();
        out.push(text);
        out
    }

    pub fn push(&mut self, text: &str) {
        const { assert!(N <= u8::MAX as usize) };
        for (byte, c) in self.bytes[usize::from(self.len)..].iter_mut().zip(text.chars()) {
            *byte = if matches!(c, ' '..='~') { c as u8 } else { b'?' };
            self.len += 1;
        }
    }

    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.bytes[..usize::from(self.len)]).unwrap_or_default()
    }
}

impl<const N: usize> Default for ShortStr<N> {
    fn default() -> Self {
        Self { len: 0, bytes: [0; N] }
    }
}

impl<const N: usize> core::fmt::Debug for ShortStr<N> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.as_str().fmt(f)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PolicySlotInfo {
    /// The file whose policy is loaded there; empty for none.
    pub model: ShortStr<28>,
    /// It drives the joints now.
    pub active: bool,
}

/// What the duck runs and how it fares. A number that nobody measured is zero.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Telemetry {
    /// The policy that drives, or why none does: `held`, `limp`.
    pub policy_mode: ShortStr<24>,
    pub policy_model: ShortStr<32>,
    /// Walk, stand, sit and stand, ground pick, kick left, kick right, roulade.
    pub policy_slots: [PolicySlotInfo; POLICY_SLOTS],
    /// Forward, left (m/s), turning left (rad/s): as asked for, and as the policy got it.
    pub move_requested: [f32; 3],
    pub move_applied: [f32; 3],
    /// The fault that stopped the duck, or what holds it back, or `none`.
    pub limited_by: ShortStr<40>,
    pub safety_gain: u16,
    pub battery_pct: f32,
    pub motor_max_c: f32,
    pub motor_mean_c: f32,
    pub hottest_motor: ShortStr<16>,
    pub cpu_khz: u32,
    pub bus_consec_err: u16,
    pub imu_stale: u32,
    pub camera_fps: f32,
    pub impact_guard: [u8; SERVOS],
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RobotState {
    pub mode: WireMode,
    pub fallen: bool,
    pub limp: bool,
    pub picked_up: bool,
    /// It plays [`Message::Speaker24k`]. The controller leaves that to [`stamp_state_flags`].
    pub has_speaker: bool,
    pub quat_wxyz: [f32; 4],
    pub gyro_rad_s: [f32; 3],
    pub position_m: [f32; 3],
    pub joints_rad: [f32; SERVOS],
    pub goals_rad: [f32; SERVOS],
    pub velocities_rad_s: [f32; SERVOS],
    pub currents_ma: [f32; SERVOS],
    pub temps_c: [f32; SERVOS],
    pub battery_v: f32,
    pub cpu_temp_c: f32,
    pub loop_hz: f32,
    pub missed_ticks: u32,
    pub telemetry: Telemetry,
}
const _: () = assert!(size_of::<RobotState>() <= 768 && !core::mem::needs_drop::<RobotState>());

/// The head's 8x8 depth sensor, row by row from the top left.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TofFrame {
    pub dist_mm: [u16; TOF_ZONES],
    /// The sensor's own code: 5 is a valid range, 255 no target.
    pub status: [u8; TOF_ZONES],
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum ReflexPhase {
    /// Nobody is there, or the head is the driver's.
    #[default]
    Idle,
    /// The head follows a face.
    Tracking,
    /// It was called, and is about to tell by whom.
    WakeVerify,
    /// It looks for whoever called.
    Scanning,
}

impl ReflexPhase {
    pub const ALL: [Self; 4] = [Self::Idle, Self::Tracking, Self::WakeVerify, Self::Scanning];
}

/// A face in the duck's picture. Places and sizes are shares of the picture, 65535 for all of it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WireFace {
    /// Its middle, from the top left.
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

/// What the duck's own eyes see, and what its head makes of that.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FaceReflexState {
    pub phase: ReflexPhase,
    /// Whoever the head follows spoke when the duck was called, or speaks now.
    pub lip_talking: bool,
    /// Somebody speaks, seen or not. Never while the microphone is closed.
    pub hears_speech: bool,
    /// How many faces the last picture showed.
    pub faces: u8,
    /// How well the followed face's lips go with the sound, 255 for entirely.
    pub lip_score: u8,
    /// The followed face, if the last picture showed it.
    pub face: Option<WireFace>,
    /// Where the duck turns its own head, in thousandths of a rad from the standing pose: to the left, and down.
    pub yaw_mrad: i16,
    pub pitch_mrad: i16,
}
/// The bytes of its payload.
pub const FACE_REFLEX: usize = 16;

/// One message. Pictures and sound are borrowed as they are on the wire.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Message<'a> {
    // From the duck.
    State(RobotState),
    Tof(TofFrame),
    /// Three bytes a pixel, rows packed.
    Camera { width: u16, height: u16, rgb: &'a [u8] },
    /// Little-endian `i16` samples, as is `Speaker24k`. Only for a driver that [listens](Self::Listen).
    Mic16k(&'a [[u8; 2]]),
    /// This duck cannot do the command of that kind.
    Refused(u8),
    /// One access unit in Annex B form. `flags`: [`H264_KEY`]. `pts_ms`: on the duck's own clock.
    H264 { width: u16, height: u16, flags: u8, pts_ms: u32, annex_b: &'a [u8] },
    /// Only for a driver that has sent [`Self::WakeScan`]: others may not know it.
    FaceReflex(FaceReflexState),
    // To the duck.
    /// Clears a stop and takes the standing pose.
    Init,
    /// Hands the duck to its policy.
    Enable,
    Relax,
    EStop,
    /// Forward, left (m/s) and turning left (rad/s). Whoever drives repeats it.
    Drive([f32; 3]),
    /// Neck, pitch, yaw, roll.
    Head([f32; 4]),
    /// Height offset (m), roll, pitch.
    BodyPose([f32; 3]),
    /// 0 closed to 1 open.
    Beak(f32),
    Skill(SkillRequest),
    Flashlight([u8; 3]),
    Quack,
    Speaker24k(&'a [[u8; 2]]),
    RequestCamera,
    /// Opens the duck's microphone, or closes it.
    Listen(bool),
    /// Ends what the speaker still has to play.
    HushSpeaker,
    /// Asks for H.264 pictures as they are made, for the next 2 s. Whoever looks on repeats it.
    RequestH264,
    /// Somebody called the duck by its name: it looks for whoever that was.
    WakeScan,
}

/// Why bytes are no message, or a message no frame. After a failed [`Message::decode`] the stream
/// has no way back into step, so the connection must close.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireError {
    NotDuckLink,
    Version(u8),
    TooLong(usize),
    UnknownKind(u8),
    /// A payload of the wrong length, or with a value out of range.
    Malformed(u8),
    /// The caller's buffer is too small.
    BufferTooSmall,
}

/// Sets `flags` in a [`Message::State`] that is already encoded: what whoever sends it knows, and the controller
/// does not. Leaves any other frame alone.
pub fn stamp_state_flags(frame: &mut [u8], flags: u8) {
    if frame.get(3) != Some(&kind::STATE) {
        return;
    }
    if let Some(byte) = frame.get_mut(STATE_FLAGS_OFFSET) {
        *byte |= flags;
    }
}

fn picture_bytes(width: u16, height: u16) -> Option<usize> {
    usize::from(width).checked_mul(usize::from(height))?.checked_mul(3)
}

/// An H.264 picture's payload up to its bytes.
pub fn h264_head(width: u16, height: u16, flags: u8, pts_ms: u32) -> [u8; H264_HEAD] {
    let ([w, w_high], [h, h_high], [a, b, c, d]) = (width.to_le_bytes(), height.to_le_bytes(), pts_ms.to_le_bytes());
    [w, w_high, h, h_high, flags, a, b, c, d]
}

impl<'a> Message<'a> {
    pub fn kind(&self) -> u8 {
        match self {
            Self::State(_) => kind::STATE,
            Self::Tof(_) => kind::TOF,
            Self::Camera { .. } => kind::CAMERA,
            Self::Mic16k(_) => kind::MIC,
            Self::Refused(_) => kind::REFUSED,
            Self::H264 { .. } => kind::H264,
            Self::FaceReflex(_) => kind::FACE_REFLEX,
            Self::Init => kind::INIT,
            Self::Enable => kind::ENABLE,
            Self::Relax => kind::RELAX,
            Self::EStop => kind::ESTOP,
            Self::Drive(_) => kind::DRIVE,
            Self::Head(_) => kind::HEAD,
            Self::BodyPose(_) => kind::BODY_POSE,
            Self::Beak(_) => kind::BEAK,
            Self::Skill(_) => kind::SKILL,
            Self::Flashlight(_) => kind::FLASHLIGHT,
            Self::Quack => kind::QUACK,
            Self::Speaker24k(_) => kind::SPEAKER,
            Self::RequestCamera => kind::REQUEST_CAMERA,
            Self::Listen(_) => kind::LISTEN,
            Self::HushSpeaker => kind::HUSH_SPEAKER,
            Self::RequestH264 => kind::REQUEST_H264,
            Self::WakeScan => kind::WAKE_SCAN,
        }
    }

    /// Writes the message's frame at the front of `out` and returns its length. A message that the
    /// other side would have to refuse is refused here: it would cost the connection.
    pub fn encode_into(&self, out: &mut [u8]) -> Result<usize, WireError> {
        let bad = Err(WireError::Malformed(self.kind()));
        let mut frame = Writer { out, len: 0, short: false, not_finite: false };
        frame.put(&[b'D', b'K', VERSION, self.kind(), 0, 0, 0, 0]);
        match self {
            Self::State(state) => frame.state(state),
            Self::Tof(tof) => {
                tof.dist_mm.iter().for_each(|mm| frame.put(&mm.to_le_bytes()));
                frame.put(&tof.status);
            }
            Self::Camera { width, height, rgb } => {
                if rgb.is_empty() || picture_bytes(*width, *height) != Some(rgb.len()) {
                    return bad;
                }
                frame.put(&width.to_le_bytes());
                frame.put(&height.to_le_bytes());
                frame.put(rgb);
            }
            Self::Mic16k(pcm) | Self::Speaker24k(pcm) => frame.put(pcm.as_flattened()),
            Self::Refused(kind) => frame.put(&[*kind]),
            Self::H264 { width, height, flags, pts_ms, annex_b } => {
                if *width == 0 || *height == 0 || annex_b.is_empty() {
                    return bad;
                }
                frame.put(&h264_head(*width, *height, *flags, *pts_ms));
                frame.put(annex_b);
            }
            Self::FaceReflex(reflex) => frame.face_reflex(reflex),
            Self::Drive(v) | Self::BodyPose(v) => frame.floats(v),
            Self::Head(v) => frame.floats(v),
            Self::Beak(open) if (0.0..=1.0).contains(open) => frame.floats(&[*open]),
            Self::Beak(_) => return bad,
            Self::Skill(skill) => frame.put(&[*skill as u8]),
            Self::Flashlight(rgb) => frame.put(rgb),
            Self::Listen(on) => frame.put(&[u8::from(*on)]),
            Self::Init | Self::Enable | Self::Relax | Self::EStop | Self::Quack | Self::RequestCamera | Self::HushSpeaker | Self::RequestH264 | Self::WakeScan => {}
        }
        let payload = frame.len - HEADER;
        if frame.not_finite {
            return bad;
        }
        if payload > MAX_PAYLOAD {
            return Err(WireError::TooLong(payload));
        }
        if frame.short {
            return Err(WireError::BufferTooSmall);
        }
        let len = frame.len;
        out[4..HEADER].copy_from_slice(&(payload as u32).to_le_bytes());
        Ok(len)
    }

    /// The message at the front of `bytes` and the length of its frame, or `None` until more bytes
    /// have come.
    pub fn decode(bytes: &'a [u8]) -> Result<Option<(Self, usize)>, WireError> {
        // A stranger is told by its first bytes; it may never send a whole header.
        if bytes.iter().zip(b"DK").any(|(got, wanted)| got != wanted) {
            return Err(WireError::NotDuckLink);
        }
        let Some((&[_, _, version, kind, a, b, c, d], rest)) = bytes.split_first_chunk::<HEADER>() else { return Ok(None) };
        if version != VERSION {
            return Err(WireError::Version(version));
        }
        let len = u32::from_le_bytes([a, b, c, d]) as usize;
        if len > MAX_PAYLOAD {
            return Err(WireError::TooLong(len));
        }
        let Some(payload) = rest.get(..len) else { return Ok(None) };
        let mut input = Reader(payload);
        match input.message(kind)? {
            Some(message) if input.0.is_empty() => Ok(Some((message, HEADER + len))),
            _ => Err(WireError::Malformed(kind)),
        }
    }
}

/// Counts what does not fit instead of writing it.
struct Writer<'a> {
    out: &'a mut [u8],
    len: usize,
    short: bool,
    not_finite: bool,
}

impl Writer<'_> {
    fn put(&mut self, bytes: &[u8]) {
        let end = self.len.saturating_add(bytes.len());
        match self.out.get_mut(self.len..end) {
            Some(place) => place.copy_from_slice(bytes),
            None => self.short = true,
        }
        self.len = end;
    }

    fn floats(&mut self, values: &[f32]) {
        for value in values {
            self.not_finite |= !value.is_finite();
            self.put(&value.to_le_bytes());
        }
    }

    fn text<const N: usize>(&mut self, text: &ShortStr<N>) {
        self.put(&[text.len]);
        self.put(&text.bytes);
    }

    fn face_reflex(&mut self, s: &FaceReflexState) {
        let flags = u8::from(s.face.is_some()) | u8::from(s.lip_talking) << 1 | u8::from(s.hears_speech) << 2;
        self.put(&[s.phase as u8, flags, s.faces, s.lip_score]);
        let WireFace { x, y, width, height } = s.face.unwrap_or_default();
        for value in [x, y, width, height] {
            self.put(&value.to_le_bytes());
        }
        self.put(&s.yaw_mrad.to_le_bytes());
        self.put(&s.pitch_mrad.to_le_bytes());
    }

    fn state(&mut self, s: &RobotState) {
        self.put(&[s.mode as u8, u8::from(s.fallen) | u8::from(s.limp) << 1 | u8::from(s.picked_up) << 2 | if s.has_speaker { FLAG_HAS_SPEAKER } else { 0 }]);
        self.floats(&s.quat_wxyz);
        self.floats(&s.gyro_rad_s);
        self.floats(&s.position_m);
        for values in [&s.joints_rad, &s.goals_rad, &s.velocities_rad_s, &s.currents_ma, &s.temps_c] {
            self.floats(values);
        }
        self.floats(&[s.battery_v, s.cpu_temp_c, s.loop_hz]);
        self.put(&s.missed_ticks.to_le_bytes());
        let t = &s.telemetry;
        self.text(&t.policy_mode);
        self.text(&t.policy_model);
        for slot in &t.policy_slots {
            self.text(&slot.model);
            self.put(&[u8::from(slot.active)]);
        }
        self.floats(&t.move_requested);
        self.floats(&t.move_applied);
        self.text(&t.limited_by);
        self.put(&t.safety_gain.to_le_bytes());
        self.floats(&[t.battery_pct, t.motor_max_c, t.motor_mean_c, t.camera_fps]);
        self.text(&t.hottest_motor);
        self.put(&t.cpu_khz.to_le_bytes());
        self.put(&t.bus_consec_err.to_le_bytes());
        self.put(&t.imu_stale.to_le_bytes());
        self.put(&t.impact_guard);
    }
}

/// What is left of a payload. Each read takes its part, or is `None` where that is not there.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn bytes<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (head, rest) = self.0.split_first_chunk()?;
        self.0 = rest;
        Some(*head)
    }

    fn byte(&mut self) -> Option<u8> {
        self.bytes().map(|[byte]| byte)
    }

    fn u16(&mut self) -> Option<u16> {
        self.bytes().map(u16::from_le_bytes)
    }

    fn u32(&mut self) -> Option<u32> {
        self.bytes().map(u32::from_le_bytes)
    }

    /// Finite numbers only: nothing that moves a robot may be NaN.
    fn floats<const N: usize>(&mut self) -> Option<[f32; N]> {
        let mut out = [0.0; N];
        for value in &mut out {
            *value = f32::from_le_bytes(self.bytes()?);
        }
        out.iter().all(|v| v.is_finite()).then_some(out)
    }

    fn text<const N: usize>(&mut self) -> Option<ShortStr<N>> {
        let text = ShortStr { len: self.byte()?, bytes: self.bytes::<N>()? };
        let (used, rest) = text.bytes.split_at_checked(usize::from(text.len))?;
        (used.iter().all(|byte| matches!(byte, b' '..=b'~')) && rest.iter().all(|byte| *byte == 0)).then_some(text)
    }

    fn pcm(&mut self) -> Option<&'a [[u8; 2]]> {
        let (samples, []) = core::mem::take(&mut self.0).as_chunks::<2>() else { return None };
        Some(samples)
    }

    fn message(&mut self, kind: u8) -> Result<Option<Message<'a>>, WireError> {
        Ok(match kind {
            kind::STATE => self.state().map(Message::State),
            kind::TOF => self.tof().map(Message::Tof),
            kind::CAMERA => self.camera(),
            kind::MIC => self.pcm().map(Message::Mic16k),
            kind::SPEAKER => self.pcm().map(Message::Speaker24k),
            kind::REFUSED => self.byte().map(Message::Refused),
            kind::H264 => self.h264(),
            kind::FACE_REFLEX => self.face_reflex().map(Message::FaceReflex),
            kind::INIT => Some(Message::Init),
            kind::ENABLE => Some(Message::Enable),
            kind::RELAX => Some(Message::Relax),
            kind::ESTOP => Some(Message::EStop),
            kind::DRIVE => self.floats().map(Message::Drive),
            kind::HEAD => self.floats().map(Message::Head),
            kind::BODY_POSE => self.floats().map(Message::BodyPose),
            kind::BEAK => self.floats().filter(|[open]| (0.0..=1.0).contains(open)).map(|[open]| Message::Beak(open)),
            kind::SKILL => self.byte().and_then(|i| SkillRequest::ALL.get(usize::from(i)).copied()).map(Message::Skill),
            kind::FLASHLIGHT => self.bytes().map(Message::Flashlight),
            kind::QUACK => Some(Message::Quack),
            kind::REQUEST_CAMERA => Some(Message::RequestCamera),
            kind::LISTEN => self.byte().filter(|on| *on <= 1).map(|on| Message::Listen(on == 1)),
            kind::HUSH_SPEAKER => Some(Message::HushSpeaker),
            kind::REQUEST_H264 => Some(Message::RequestH264),
            kind::WAKE_SCAN => Some(Message::WakeScan),
            other => return Err(WireError::UnknownKind(other)),
        })
    }

    fn camera(&mut self) -> Option<Message<'a>> {
        let (width, height) = (self.u16()?, self.u16()?);
        let rgb = core::mem::take(&mut self.0);
        (!rgb.is_empty() && picture_bytes(width, height) == Some(rgb.len())).then_some(Message::Camera { width, height, rgb })
    }

    fn h264(&mut self) -> Option<Message<'a>> {
        let (width, height, flags, pts_ms) = (self.u16()?, self.u16()?, self.byte()?, self.u32()?);
        let annex_b = core::mem::take(&mut self.0);
        (width > 0 && height > 0 && !annex_b.is_empty()).then_some(Message::H264 { width, height, flags, pts_ms, annex_b })
    }

    /// Flags that are not known are left out, so that there can be more.
    fn face_reflex(&mut self) -> Option<FaceReflexState> {
        let phase = *ReflexPhase::ALL.get(usize::from(self.byte()?))?;
        let [flags, faces, lip_score] = self.bytes()?;
        let face = WireFace { x: self.u16()?, y: self.u16()?, width: self.u16()?, height: self.u16()? };
        let (yaw_mrad, pitch_mrad) = (i16::from_le_bytes(self.bytes()?), i16::from_le_bytes(self.bytes()?));
        Some(FaceReflexState {
            phase, lip_talking: flags & 2 != 0, hears_speech: flags & 4 != 0, faces, lip_score, face: (flags & 1 != 0).then_some(face), yaw_mrad, pitch_mrad,
        })
    }

    fn tof(&mut self) -> Option<TofFrame> {
        let mut dist_mm = [0; TOF_ZONES];
        for mm in &mut dist_mm {
            *mm = self.u16()?;
        }
        Some(TofFrame { dist_mm, status: self.bytes()? })
    }

    /// Fields in the order of the wire, as a struct literal evaluates them.
    fn state(&mut self) -> Option<RobotState> {
        let mode = *WireMode::ALL.get(usize::from(self.byte()?))?;
        let flags = self.byte()?;
        Some(RobotState {
            mode,
            fallen: flags & 1 != 0,
            limp: flags & 2 != 0,
            picked_up: flags & 4 != 0,
            has_speaker: flags & FLAG_HAS_SPEAKER != 0,
            quat_wxyz: self.floats()?,
            gyro_rad_s: self.floats()?,
            position_m: self.floats()?,
            joints_rad: self.floats()?,
            goals_rad: self.floats()?,
            velocities_rad_s: self.floats()?,
            currents_ma: self.floats()?,
            temps_c: self.floats()?,
            battery_v: self.float()?,
            cpu_temp_c: self.float()?,
            loop_hz: self.float()?,
            missed_ticks: self.u32()?,
            telemetry: self.telemetry()?,
        })
    }

    fn float(&mut self) -> Option<f32> {
        self.floats().map(|[value]| value)
    }

    fn telemetry(&mut self) -> Option<Telemetry> {
        Some(Telemetry {
            policy_mode: self.text()?,
            policy_model: self.text()?,
            policy_slots: {
                let mut slots = [PolicySlotInfo::default(); POLICY_SLOTS];
                for slot in &mut slots {
                    *slot = PolicySlotInfo { model: self.text()?, active: self.byte()? != 0 };
                }
                slots
            },
            move_requested: self.floats()?,
            move_applied: self.floats()?,
            limited_by: self.text()?,
            safety_gain: self.u16()?,
            battery_pct: self.float()?,
            motor_max_c: self.float()?,
            motor_mean_c: self.float()?,
            camera_fps: self.float()?,
            hottest_motor: self.text()?,
            cpu_khz: self.u32()?,
            bus_consec_err: self.u16()?,
            imu_stale: self.u32()?,
            impact_guard: self.bytes()?,
        })
    }
}
