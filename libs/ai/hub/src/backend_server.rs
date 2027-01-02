use super::{ArtifactData, CancelToken, ContentBackend, GenerateParams, ProgressSink};
#[cfg(test)]
use super::MAX_LORAS;
use crate::download::Downloader;
use crate::error::AssetAiError;
use crate::protocol::{ChatFormat, RealtimeRequestJson};
use crate::registry::ModelSpec;
use std::path::{Path, PathBuf};
use std::time::Duration;

// ---------------------------------------------------------------------------
// Live/realtime session (see crate::realtime, crate::realtime_wire, and the
// `POST /realtime` + `GET /realtime/<id>` (websocket) endpoints in server.rs)
// ---------------------------------------------------------------------------

/// Per-frame seed policy for a live session (see [`LiveConfig::seed_mode`]).
/// `Increment`/`Random` are resolved once per frame by the session loop
/// (`crate::realtime::run_live`) — a backend's `live_step` always sees the
/// already-resolved `LiveConfig::seed` for that frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum SeedMode {
    #[default]
    Fixed,
    Increment,
    Random,
}

impl SeedMode {
    pub fn parse(text: &str) -> Result<Self, AssetAiError> {
        match text {
            "" | "fixed" => Ok(SeedMode::Fixed),
            "increment" => Ok(SeedMode::Increment),
            "random" => Ok(SeedMode::Random),
            other => Err(AssetAiError::Params(format!(
                "unknown seed_mode {other:?} (expected \"fixed\", \"increment\" or \"random\")"
            ))),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            SeedMode::Fixed => "fixed",
            SeedMode::Increment => "increment",
            SeedMode::Random => "random",
        }
    }
}

/// How a live session's model computes. `Stored` (the default): as its
/// weights are stored, what its jobs run. `Fast`: the faster arithmetic the
/// backend has for live loops, speed over the last bits (flux2-klein: its
/// DiT's MLPs in FP8 and its VAE's convs on f16 tensor cores, our own CUDA
/// both); a backend without one runs as stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Arithmetic {
    #[default]
    Stored,
    Fast,
}

impl Arithmetic {
    pub fn parse(text: &str) -> Result<Self, AssetAiError> {
        match text {
            "" | "stored" => Ok(Arithmetic::Stored),
            "fast" => Ok(Arithmetic::Fast),
            other => Err(AssetAiError::Params(format!(
                "unknown arithmetic {other:?} (expected \"stored\" or \"fast\")"
            ))),
        }
    }
}

/// How a live session sources its per-frame init image (see
/// `crate::realtime::run_live`). `Feed`: wait for the client's latest pushed
/// input frame. `Feedback`: the session's own previous output, warped by
/// `camera` (`crate::realtime::warp_feedback`), becomes the next init.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum LoopMode {
    #[default]
    Feed,
    Feedback,
}

impl LoopMode {
    pub fn parse(text: &str) -> Result<Self, AssetAiError> {
        match text {
            "" | "feed" => Ok(LoopMode::Feed),
            "feedback" => Ok(LoopMode::Feedback),
            other => Err(AssetAiError::Params(format!(
                "unknown loop_mode {other:?} (expected \"feed\" or \"feedback\")"
            ))),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            LoopMode::Feed => "feed",
            LoopMode::Feedback => "feedback",
        }
    }
}

/// Whether the sampler's starting noise field is re-drawn per frame. In the
/// Klein pipeline the seed does exactly one thing — it fills the noise
/// field — so `Hold` means "every frame starts from the session's base
/// seed's noise" (the StreamDiffusion noise-cache trick: consecutive frames
/// differ only through their init, which is what keeps a feedback loop from
/// shimmering) and `Reroll` means "`seed_mode` decides the per-frame seed".
/// `Auto` (the default) resolves to `Hold` in `loop_mode = "feedback"` and
/// `Reroll` in `"feed"`, so a plain feed session's per-frame seed sequence
/// is exactly what it was before this knob existed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum NoiseMode {
    #[default]
    Auto,
    Hold,
    Reroll,
}

impl NoiseMode {
    pub fn parse(text: &str) -> Result<Self, AssetAiError> {
        match text {
            "" | "auto" => Ok(NoiseMode::Auto),
            "hold" => Ok(NoiseMode::Hold),
            "reroll" => Ok(NoiseMode::Reroll),
            other => Err(AssetAiError::Params(format!(
                "unknown noise_mode {other:?} (expected \"hold\", \"reroll\" or \"auto\")"
            ))),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            NoiseMode::Auto => "auto",
            NoiseMode::Hold => "hold",
            NoiseMode::Reroll => "reroll",
        }
    }

    /// The effective policy for a given loop mode (see the enum doc).
    pub fn resolve(&self, loop_mode: LoopMode) -> NoiseMode {
        match self {
            NoiseMode::Auto => match loop_mode {
                LoopMode::Feedback => NoiseMode::Hold,
                LoopMode::Feed => NoiseMode::Reroll,
            },
            explicit => *explicit,
        }
    }
}

/// The medium a live session streams (see `ContentBackend::live_media_kind`):
/// video frames through `live_step`, or audio frames through
/// `live_audio_step` (`crate::realtime_audio`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum LiveMediaKind {
    #[default]
    Video,
    Audio,
}

impl LiveMediaKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            LiveMediaKind::Video => "video",
            LiveMediaKind::Audio => "audio",
        }
    }
}

/// Wire format for input AND output frames on a realtime session (see
/// `realtime_wire::FrameKind`, which mirrors this 1:1 on the binary frame
/// header — `Raw` = 0, `Png` = 1, `H264` = 2 (Annex-B), `Gray8` = 3). One
/// enum serves both directions: `LiveParams::input_encoding` is the
/// session's advisory "what a client should send" default (the wire is
/// self-describing per frame via the header's `kind` byte, so nothing
/// actually enforces it — see `realtime::RealtimeSession::handle_binary`,
/// which decodes whatever kind actually arrives); `output_encoding` is
/// enforced (it picks what the session itself encodes and pushes).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum OutputEncoding {
    /// Do not send output frames. JSON stats/aux/error/stopped messages still
    /// flow, making this suitable for structured per-frame backends.
    None,
    /// Raw RGB8, no compression — cheapest on a LAN, always available.
    #[default]
    Raw,
    Png,
    /// H.264 Annex-B via the platform hardware codec (`makepad-video`'s
    /// `VideoStreamEncoder`/`VideoStreamDecoder`) — the default for both
    /// directions when this build has the `video` feature (see
    /// `LiveParams::from_request`); refused at admission time otherwise.
    H264,
    /// Uncompressed single-channel frames, one grayscale or alpha byte per pixel.
    Gray8,
    /// Audio sessions: interleaved little-endian i16 (`AudioFrameKind::Pcm16`).
    Pcm16,
    /// Audio sessions: interleaved little-endian f32 (`AudioFrameKind::F32`).
    F32,
}

impl OutputEncoding {
    pub fn parse(text: &str) -> Result<Self, AssetAiError> {
        match text {
            "" | "raw" => Ok(OutputEncoding::Raw),
            "png" => Ok(OutputEncoding::Png),
            "h264" => Ok(OutputEncoding::H264),
            "gray8" => Ok(OutputEncoding::Gray8),
            "pcm16" => Ok(OutputEncoding::Pcm16),
            "f32" => Ok(OutputEncoding::F32),
            "none" => Ok(OutputEncoding::None),
            other => Err(AssetAiError::Params(format!(
                "unknown output_encoding {other:?} (expected \"none\", \"raw\", \"png\", \"h264\" or \"gray8\"; \"pcm16\" or \"f32\" for audio)"
            ))),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            OutputEncoding::None => "none",
            OutputEncoding::Raw => "raw",
            OutputEncoding::Png => "png",
            OutputEncoding::H264 => "h264",
            OutputEncoding::Gray8 => "gray8",
            OutputEncoding::Pcm16 => "pcm16",
            OutputEncoding::F32 => "f32",
        }
    }

    /// True when this build can actually encode/decode this wire format —
    /// `H264` requires the `video` cargo feature (`makepad-video`'s
    /// hardware codec seam); `Raw`, `Gray8` and `Png` are always available.
    pub fn is_supported_in_this_build(&self) -> bool {
        match self {
            OutputEncoding::None | OutputEncoding::Raw | OutputEncoding::Png | OutputEncoding::Gray8 => true,
            OutputEncoding::Pcm16 | OutputEncoding::F32 => true,
            OutputEncoding::H264 => cfg!(feature = "video"),
        }
    }

    /// True when a session of `kind` can carry this encoding: the picture
    /// formats on video, PCM16/F32 on audio, "none" on either.
    pub fn is_compatible_with(self, kind: LiveMediaKind) -> bool {
        match self {
            OutputEncoding::None => true,
            OutputEncoding::Raw | OutputEncoding::Png | OutputEncoding::H264 | OutputEncoding::Gray8 => {
                kind == LiveMediaKind::Video
            }
            OutputEncoding::Pcm16 | OutputEncoding::F32 => kind == LiveMediaKind::Audio,
        }
    }

    /// The default input and output encoding of a session of `kind`.
    pub fn default_for_media(kind: LiveMediaKind) -> Self {
        match kind {
            LiveMediaKind::Video => Self::default_for_this_build(),
            LiveMediaKind::Audio => OutputEncoding::Pcm16,
        }
    }

    /// The default output/input encoding when a request doesn't specify
    /// one: H.264 when this build has the codec (bandwidth-cheap over a
    /// real network), raw otherwise (no codec to fall back to).
    pub fn default_for_this_build() -> Self {
        if cfg!(feature = "video") {
            OutputEncoding::H264
        } else {
            OutputEncoding::Raw
        }
    }
}

/// Feedback-loop camera vector: per-iteration dolly/pan/roll consumed by
/// `crate::realtime::warp_feedback` (the ONE place camera motion is applied —
/// backends never warp `LiveFrameIn::init` themselves, they only read
/// `LiveConfig::camera` if their pipeline can use it directly, e.g. as a
/// conditioning signal).
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct CameraMotion {
    /// Zoom-toward-center per iteration; effective scale is `1 + dolly*0.05`.
    pub dolly: f32,
    /// Horizontal pan per iteration, as a fraction of image width.
    pub pan_x: f32,
    /// Vertical pan per iteration, as a fraction of image height.
    pub pan_y: f32,
    /// Rotation per iteration, in radians.
    pub roll: f32,
}

/// What the feedback warp samples where the camera motion pulls a pixel
/// from outside the previous frame (a dolly OUT or a pan reveals such a
/// band along the edges every iteration).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum BorderMode {
    /// Mirror the frame across its edge — nothing new enters, the band is
    /// the picture folded back on itself.
    #[default]
    Reflect,
    /// Smear the edge pixel outward (the pre-feedback warp's behaviour).
    Clamp,
    /// Fill from the session's source image at the same position — the
    /// source leaks in at the border, which is how a dolly-out "tunnel"
    /// keeps pulling fresh picture from the anchor.
    Source,
}

impl BorderMode {
    pub fn parse(text: &str) -> Result<Self, AssetAiError> {
        match text {
            "" | "reflect" => Ok(BorderMode::Reflect),
            "clamp" => Ok(BorderMode::Clamp),
            "source" => Ok(BorderMode::Source),
            other => Err(AssetAiError::Params(format!(
                "unknown drift.border {other:?} (expected \"reflect\", \"clamp\" or \"source\")"
            ))),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            BorderMode::Reflect => "reflect",
            BorderMode::Clamp => "clamp",
            BorderMode::Source => "source",
        }
    }
}

/// Per-iteration colour treatment of the fed-back frame
/// (`crate::realtime::colour_drift`), applied after the camera warp and
/// before the blend with the source. Every term is the classic analogue
/// video-feedback move, and the defaults are the "trippy but coherent"
/// point: enough hue/gain motion to keep the picture wandering, enough
/// anchor to stop it burning in to one saturated colour after a minute.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DriftParams {
    /// Hue rotation per frame, degrees (around the grey axis; greys are
    /// untouched).
    pub hue_deg: f32,
    /// Contrast gain about mid-grey per frame: `< 1` bleeds the picture
    /// toward grey each iteration (so the model has to re-invent detail),
    /// `> 1` pushes it toward saturation/clipping.
    pub gain: f32,
    /// The anti-burn-in term: per-channel mean/std of the frame are pulled
    /// this fraction of the way toward the SOURCE image's statistics every
    /// iteration. 0 = no anchor (the loop is free to run away), 1 = full
    /// colour match to the source every frame.
    pub anchor: f32,
    /// Amplitude of the per-frame uniform grain added before sharpening,
    /// as a fraction of full scale (0.02 = ±5/255). Gives the sampler
    /// something to latch onto instead of a perfectly smooth init.
    pub grain: f32,
    /// 3x3 unsharp-mask amount (0 = off): counters the softening every
    /// bilinear warp + VAE round trip applies.
    pub sharpen: f32,
    pub border: BorderMode,
}

impl Default for DriftParams {
    fn default() -> Self {
        Self {
            hue_deg: 0.0,
            gain: 0.98,
            anchor: 0.05,
            grain: 0.02,
            sharpen: 0.1,
            border: BorderMode::Reflect,
        }
    }
}

/// Tightly packed RGB8 image (no alpha, no stride padding): `data.len() ==
/// width * height * 3`. The live-session pixel currency end to end — decoded
/// wire input frames, backend init/output frames, reference images.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RgbImage {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

impl RgbImage {
    /// A solid black placeholder — used to pad `LiveConfig::references` up to
    /// a requested slot before the client has sent that slot's image.
    pub fn blank(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            data: vec![0u8; width as usize * height as usize * 3],
        }
    }
}

/// Live-session tunables, live-updatable via the `{"type":"control", ...}`
/// websocket message (see `realtime_wire::ControlUpdateJson` +
/// `realtime::apply_control_to_config`, which merges only the fields a
/// control message actually sets). Passed to `ContentBackend::live_step`
/// inside [`LiveFrameIn`] once per frame; `seed` is already the resolved
/// per-frame value (see [`SeedMode`]).
#[derive(Clone, Debug)]
pub struct LiveConfig {
    pub width: u32,
    pub height: u32,
    pub prompt: String,
    pub negative_prompt: String,
    /// 0.0 = pass the init image straight through, 1.0 = ignore it (pure
    /// model output). Backend-specific in between.
    pub strength: f32,
    pub steps: u32,
    pub guidance: Option<f32>,
    pub seed: u64,
    pub seed_mode: SeedMode,
    /// Decoded reference images (`{"type":"reference", "slot":N, ...}`).
    pub references: Vec<RgbImage>,
    pub camera: CameraMotion,
    /// `loop_mode = "feedback"` only: how much of the next init is the
    /// (warped, colour-drifted) previous output versus the source image —
    /// `init = lerp(source, drifted_previous, feedback)`. 0 = every frame
    /// is a fresh edit of the source, 1 = pure self-feedback (the source
    /// only conditions as the reference/anchor, never re-enters the init).
    pub feedback: f32,
    /// `loop_mode = "feedback"` only: how far the anchor (the edit's
    /// conditioning image) follows the trip — `anchor = lerp(source,
    /// previous_output, anchor_follow)`. 0 pins it to the source, which
    /// pins the whole feed: the loop converges to a still whatever the
    /// prompt or the carry.
    pub anchor_follow: f32,
    pub noise_mode: NoiseMode,
    pub drift: DriftParams,
    /// Fixed when the session opens (a control message never changes it).
    pub arithmetic: Arithmetic,
    /// The rows of the prompt's text window the model reads (see
    /// `RealtimeRequestJson::text_rows`); `None`, the whole window. Fixed
    /// when the session opens.
    pub text_rows: Option<usize>,
    /// Audio sessions: the accompaniment controls (`control.audio`).
    pub audio: LiveAudioConfig,
}

impl Default for LiveConfig {
    fn default() -> Self {
        Self {
            width: 512,
            height: 512,
            prompt: String::new(),
            negative_prompt: String::new(),
            strength: 0.6,
            steps: 4,
            guidance: None,
            seed: 0,
            seed_mode: SeedMode::default(),
            references: Vec::new(),
            camera: CameraMotion::feedback_default(),
            feedback: 0.7,
            anchor_follow: 0.0,
            noise_mode: NoiseMode::default(),
            drift: DriftParams::default(),
            arithmetic: Arithmetic::default(),
            text_rows: None,
            audio: LiveAudioConfig::default(),
        }
    }
}

impl CameraMotion {
    /// The session default: a 1% dolly-in and a 0.01 rad roll per feedback
    /// iteration — the slow tunnel + spiral that keeps a feedback loop
    /// travelling instead of settling (measured: without it the loop's
    /// frame-to-frame difference decays toward ~0.9/255 within a minute;
    /// with it it wanders between 1.1 and 2.3). Only the feedback warp
    /// reads the camera, so feed sessions are unaffected. Send
    /// `camera: {dolly: 0, roll: 0}` for a static loop.
    pub fn feedback_default() -> Self {
        Self { dolly: 0.0, pan_x: 0.0, pan_y: 0.0, roll: 0.0 }
    }
}

/// Clamps a `feedback` / `drift.*` style unit fraction from the wire.
fn clamp_unit(value: f64) -> Option<f32> {
    value.is_finite().then(|| (value as f32).clamp(0.0, 1.0))
}

/// Merges the optional feedback-loop fields of a `POST /realtime` body or a
/// control message into `config`: only present, finite values change
/// anything. Shared by [`LiveParams::from_request`] and
/// `realtime::apply_control_to_config` so the two entry points can never
/// disagree on clamps.
pub fn merge_feedback_fields(
    config: &mut LiveConfig,
    feedback: Option<f64>,
    anchor_follow: Option<f64>,
    noise_mode: Option<&str>,
    camera: Option<&crate::realtime_wire::CameraUpdateJson>,
    drift: Option<&crate::realtime_wire::DriftUpdateJson>,
) {
    if let Some(value) = feedback.and_then(clamp_unit) {
        config.feedback = value;
    }
    if let Some(value) = anchor_follow.and_then(clamp_unit) {
        config.anchor_follow = value;
    }
    if let Some(mode) = noise_mode.and_then(|text| NoiseMode::parse(text).ok()) {
        config.noise_mode = mode;
    }
    if let Some(camera) = camera {
        if let Some(dolly) = camera.dolly.filter(|v| v.is_finite()) {
            config.camera.dolly = dolly as f32;
        }
        if let Some(pan_x) = camera.pan_x.filter(|v| v.is_finite()) {
            config.camera.pan_x = pan_x as f32;
        }
        if let Some(pan_y) = camera.pan_y.filter(|v| v.is_finite()) {
            config.camera.pan_y = pan_y as f32;
        }
        if let Some(roll) = camera.roll.filter(|v| v.is_finite()) {
            config.camera.roll = roll as f32;
        }
    }
    if let Some(drift) = drift {
        if let Some(hue) = drift.hue.filter(|v| v.is_finite()) {
            config.drift.hue_deg = (hue as f32).clamp(-180.0, 180.0);
        }
        if let Some(gain) = drift.gain.filter(|v| v.is_finite()) {
            config.drift.gain = (gain as f32).clamp(0.0, 2.0);
        }
        if let Some(anchor) = drift.anchor.and_then(clamp_unit) {
            config.drift.anchor = anchor;
        }
        if let Some(grain) = drift.grain.and_then(clamp_unit) {
            config.drift.grain = grain;
        }
        if let Some(sharpen) = drift.sharpen.filter(|v| v.is_finite()) {
            config.drift.sharpen = (sharpen as f32).clamp(0.0, 4.0);
        }
        if let Some(border) = drift.border.as_deref().and_then(|text| BorderMode::parse(text).ok()) {
            config.drift.border = border;
        }
    }
}

/// Audio sessions: the accompaniment controls, kept as plain values (the
/// model crate's types stay in its backend). Live-updatable through
/// `control.audio` ([`merge_audio_fields`]); `max_queue_ms` also drives the
/// session's input queue (`crate::realtime_audio`).
#[derive(Clone, Debug, PartialEq)]
pub struct LiveAudioConfig {
    /// Canonical role name ([`canonical_audio_role`]).
    pub role: String,
    pub style_prompt: Option<String>,
    pub style_tokens: Option<[i32; AUDIO_STYLE_TOKENS]>,
    pub style_embedding: Option<Vec<f32>>,
    pub cfg_musiccoca: f32,
    pub cfg_audio: f32,
    pub cfg_role: f32,
    pub mirror_enabled: bool,
    pub mirror_coarse_style: f32,
    pub mirror_fine_style: f32,
    pub mirror_cutoff: f32,
    pub temperature: f32,
    pub top_k: u32,
    pub dad_alpha: f32,
    pub offset_ms: f32,
    pub forced_silence: bool,
    /// Input catch-up watermark; 0 = lossless.
    pub max_queue_ms: u32,
}

/// Style codes per frame (12 MuLan RVQ levels).
pub const AUDIO_STYLE_TOKENS: usize = 12;
/// Width of a style embedding (MusicCoCa).
pub const AUDIO_STYLE_EMBEDDING_DIM: usize = 768;
/// Style codes are -1 (dropout) or below this.
pub const AUDIO_STYLE_CODEBOOK: i32 = 1024;
/// Default input catch-up watermark: 8 codec frames, the model's causal offset.
pub const DEFAULT_AUDIO_MAX_QUEUE_MS: u32 = 320;

impl Default for LiveAudioConfig {
    fn default() -> Self {
        Self {
            role: "bass+drums+other".to_string(),
            style_prompt: None,
            style_tokens: None,
            style_embedding: None,
            cfg_musiccoca: 1.0,
            cfg_audio: 1.0,
            cfg_role: 1.0,
            mirror_enabled: false,
            mirror_coarse_style: 0.0,
            mirror_fine_style: 0.0,
            mirror_cutoff: 3.0,
            temperature: 1.0,
            top_k: 30,
            dad_alpha: 0.9,
            offset_ms: 0.0,
            forced_silence: false,
            max_queue_ms: DEFAULT_AUDIO_MAX_QUEUE_MS,
        }
    }
}

/// The canonical name of an accompaniment role ("bass", "bass+drums",
/// "bass+drums+other", "masked", ...), or `None` when `text` names none.
/// Stems ("bass", "drums", "other") join with `+` in any order, each once;
/// "all"/"full" mean all three, "masked"/"none" no role.
pub fn canonical_audio_role(text: &str) -> Option<&'static str> {
    let text = text.trim().to_ascii_lowercase();
    match text.as_str() {
        "all" | "full" => return Some("bass+drums+other"),
        "masked" | "none" => return Some("masked"),
        _ => {}
    }
    let mut stems = [false; 3];
    for part in text.split('+') {
        let index = match part.trim() {
            "bass" => 0,
            "drums" => 1,
            "other" => 2,
            _ => return None,
        };
        if std::mem::replace(&mut stems[index], true) {
            return None;
        }
    }
    Some(match stems {
        [true, false, false] => "bass",
        [false, true, false] => "drums",
        [false, false, true] => "other",
        [true, true, false] => "bass+drums",
        [true, false, true] => "bass+other",
        [false, true, true] => "drums+other",
        [true, true, true] => "bass+drums+other",
        [false, false, false] => return None,
    })
}

fn audio_style_tokens(tokens: &[i32]) -> Option<[i32; AUDIO_STYLE_TOKENS]> {
    let tokens: [i32; AUDIO_STYLE_TOKENS] = tokens.try_into().ok()?;
    tokens.iter().all(|t| (-1..AUDIO_STYLE_CODEBOOK).contains(t)).then_some(tokens)
}

fn audio_style_embedding(values: &[f64]) -> Option<Vec<f32>> {
    if values.len() != AUDIO_STYLE_EMBEDDING_DIM {
        return None;
    }
    // Checked after narrowing: a finite f64 past f32's range becomes an f32 infinity.
    let narrowed: Vec<f32> = values.iter().map(|v| *v as f32).collect();
    narrowed.iter().all(|v| v.is_finite()).then_some(narrowed)
}

type AudioRange = (
    &'static str,
    f32,
    f32,
    fn(&crate::realtime_wire::AudioControlUpdateJson) -> Option<f64>,
    fn(&mut LiveAudioConfig) -> &mut f32,
);

/// The numeric audio controls with their ranges.
fn audio_ranges() -> [AudioRange; 9] {
    [
        ("cfg_musiccoca", -1.0, 4.0, |u| u.cfg_musiccoca, |c| &mut c.cfg_musiccoca),
        ("cfg_audio", 0.0, 2.0, |u| u.cfg_audio, |c| &mut c.cfg_audio),
        ("cfg_role", -1.0, 4.0, |u| u.cfg_role, |c| &mut c.cfg_role),
        ("mirror_coarse_style", -1.5, 1.5, |u| u.mirror_coarse_style, |c| &mut c.mirror_coarse_style),
        ("mirror_fine_style", -1.5, 1.5, |u| u.mirror_fine_style, |c| &mut c.mirror_fine_style),
        ("mirror_cutoff", 0.0, 12.0, |u| u.mirror_cutoff, |c| &mut c.mirror_cutoff),
        ("temperature", 0.0, 4.0, |u| u.temperature, |c| &mut c.temperature),
        ("dad_alpha", 0.0, 1.0, |u| u.dad_alpha, |c| &mut c.dad_alpha),
        ("offset_ms", 0.0, 320.0, |u| u.offset_ms, |c| &mut c.offset_ms),
    ]
}

/// Refuses a malformed `audio` block of `POST /realtime` (or the
/// `accompaniment` of `POST /generate`): an unknown role, style tokens that
/// are not 12 codes in -1..1024, an embedding that is not 768 finite
/// values, more than one style source, or a numeric control that is not
/// finite or out of its range.
pub fn validate_audio_open_fields(audio: &crate::realtime_wire::AudioControlUpdateJson) -> Result<(), AssetAiError> {
    let bad = |message: String| Err(AssetAiError::Params(format!("audio: {message}")));
    if let Some(role) = audio.role.as_deref() {
        if canonical_audio_role(role).is_none() {
            return bad(format!("unknown role {role:?} (stems bass, drums, other joined with '+', or \"all\" / \"masked\")"));
        }
    }
    if let Some(tokens) = audio.style_tokens.as_deref() {
        if audio_style_tokens(tokens).is_none() {
            return bad(format!(
                "style_tokens must be {AUDIO_STYLE_TOKENS} codes in -1..{AUDIO_STYLE_CODEBOOK}, got {} values",
                tokens.len()
            ));
        }
    }
    if let Some(values) = audio.style_embedding.as_deref() {
        if audio_style_embedding(values).is_none() {
            return bad(format!(
                "style_embedding must be {AUDIO_STYLE_EMBEDDING_DIM} finite values, got {}",
                values.len()
            ));
        }
    }
    let sources = [audio.style_prompt.is_some(), audio.style_tokens.is_some(), audio.style_embedding.is_some()];
    if sources.iter().filter(|given| **given).count() > 1 {
        return bad("give one of style_prompt, style_tokens and style_embedding".to_string());
    }
    for (name, lo, hi, get, _) in audio_ranges() {
        if let Some(value) = get(audio) {
            if !value.is_finite() || value < f64::from(lo) || value > f64::from(hi) {
                return bad(format!("{name} {value} is outside [{lo}, {hi}]"));
            }
        }
    }
    Ok(())
}

/// Merges a partial audio control update: only present, well-formed values
/// change anything; numbers clamp to their ranges. A malformed value from a
/// live control message is ignored with a log line, never an error. The
/// style source given last wins (a prompt, tokens or an embedding replaces
/// the other two).
pub fn merge_audio_fields(dst: &mut LiveAudioConfig, update: &crate::realtime_wire::AudioControlUpdateJson) {
    if let Some(role) = update.role.as_deref() {
        match canonical_audio_role(role) {
            Some(role) => dst.role = role.to_string(),
            None => eprintln!("realtime audio: ignoring unknown role {role:?}"),
        }
    }
    if let Some(prompt) = update.style_prompt.as_ref() {
        dst.style_prompt = Some(prompt.clone());
        dst.style_tokens = None;
        dst.style_embedding = None;
    }
    if let Some(tokens) = update.style_tokens.as_deref() {
        match audio_style_tokens(tokens) {
            Some(tokens) => {
                dst.style_tokens = Some(tokens);
                dst.style_prompt = None;
                dst.style_embedding = None;
            }
            None => eprintln!("realtime audio: ignoring malformed style_tokens ({} values)", tokens.len()),
        }
    }
    if let Some(values) = update.style_embedding.as_deref() {
        match audio_style_embedding(values) {
            Some(embedding) => {
                dst.style_embedding = Some(embedding);
                dst.style_prompt = None;
                dst.style_tokens = None;
            }
            None => eprintln!("realtime audio: ignoring malformed style_embedding ({} values)", values.len()),
        }
    }
    for (name, lo, hi, get, field) in audio_ranges() {
        if let Some(value) = get(update) {
            if value.is_finite() {
                *field(dst) = (value as f32).clamp(lo, hi);
            } else {
                eprintln!("realtime audio: ignoring non-finite {name}");
            }
        }
    }
    if let Some(enabled) = update.mirror_enabled {
        dst.mirror_enabled = enabled;
    }
    if let Some(top_k) = update.top_k {
        dst.top_k = top_k;
    }
    if let Some(silence) = update.forced_silence {
        dst.forced_silence = silence;
    }
    if let Some(ms) = update.max_queue_ms {
        dst.max_queue_ms = ms;
    }
}

/// The slowest paced live rate: one step per 1000 s. A positive `max_fps` under it is raised to
/// it, so `1 / max_fps` is always a valid `Duration`.
pub const MIN_PACED_FPS: f64 = 1e-3;
/// The fastest paced live rate.
pub const MAX_PACED_FPS: f64 = 240.0;

/// A requested `max_fps` as a session keeps it: `None` for a non-finite value (ignored), 0 (as
/// fast as it runs) for zero or less, else clamped to `MIN_PACED_FPS..=MAX_PACED_FPS`.
pub fn live_max_fps(fps: f64) -> Option<f64> {
    if !fps.is_finite() {
        return None;
    }
    Some(if fps > 0.0 { fps.clamp(MIN_PACED_FPS, MAX_PACED_FPS) } else { 0.0 })
}

/// The time between paced live steps at `max_fps`; `None` = unpaced (0, or a value no clamp
/// above produced: it never panics).
pub fn pacing_interval(max_fps: f64) -> Option<Duration> {
    if max_fps > 0.0 {
        Duration::try_from_secs_f64(1.0 / max_fps.max(MIN_PACED_FPS)).ok()
    } else {
        None
    }
}

/// Everything `POST /realtime` needs to start a live session: the target
/// model plus the initial [`LiveConfig`] and the session-level (not
/// per-frame-tunable via control messages the same way, though control CAN
/// still touch `loop_mode`/`output_encoding`/`max_fps`/`idle_timeout_s` —
/// see `realtime::RealtimeSession::apply_control`) knobs.
#[derive(Clone)]
pub struct LiveParams {
    pub model: String,
    pub config: LiveConfig,
    pub loop_mode: LoopMode,
    /// Advisory: what a well-behaved client should send. See
    /// [`OutputEncoding`]'s doc — the wire is self-describing per frame, so
    /// nothing rejects a different kind actually being sent.
    pub input_encoding: OutputEncoding,
    /// Enforced: what the session itself encodes and pushes.
    pub output_encoding: OutputEncoding,
    /// 0 = as fast as possible.
    pub max_fps: f64,
    /// Session ends (job -> done) after this many seconds with zero
    /// connected websockets. 0 = never.
    pub idle_timeout_s: u64,
    /// What the session streams (the backend's `live_media_kind`).
    pub media_kind: LiveMediaKind,
}

/// Clamps a live-session frame dimension to `16..=4096` AND rounds it down
/// to even — H.264/NV12 4:2:0 requires even width/height, and applying that
/// universally (not only when H.264 is actually selected) means a control
/// message can freely flip `output_encoding` to `"h264"` mid-session
/// without ever hitting an odd-dimension encoder rejection.
fn clamp_even_dimension(value: u32) -> u32 {
    let clamped = value.clamp(16, 4096);
    clamped - (clamped % 2)
}

impl LiveParams {
    /// Builds initial live-session params from the `POST /realtime` body.
    /// Ranges are clamped the same way [`GenerateParams::from_request`]
    /// clamps `/generate` — see that function for the convention.
    pub fn from_request(request: &RealtimeRequestJson) -> Result<Self, AssetAiError> {
        Self::from_request_for(request, LiveMediaKind::Video)
    }

    /// [`Self::from_request`] for a session of `media_kind`: encodings
    /// default per medium ([`OutputEncoding::default_for_media`]) and an
    /// encoding of the other medium is refused; an audio session validates
    /// and merges the request's `audio` block (a video session ignores it).
    pub fn from_request_for(request: &RealtimeRequestJson, media_kind: LiveMediaKind) -> Result<Self, AssetAiError> {
        if request.model.trim().is_empty() {
            return Err(AssetAiError::Params("realtime: model is required".to_string()));
        }
        let seed = request.seed.unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0)
        });
        let width = clamp_even_dimension(request.width.unwrap_or(512));
        let height = clamp_even_dimension(request.height.unwrap_or(512));
        let strength = request
            .strength
            .filter(|v| v.is_finite())
            .map(|v| (v as f32).clamp(0.0, 1.0))
            .unwrap_or(0.6);
        let steps = request.steps.unwrap_or(4).clamp(1, 200);
        let guidance = request
            .guidance
            .filter(|v| v.is_finite())
            .map(|v| v as f32);
        let seed_mode = SeedMode::parse(request.seed_mode.as_deref().unwrap_or(""))?;
        let arithmetic = Arithmetic::parse(request.arithmetic.as_deref().unwrap_or(""))?;
        let loop_mode = LoopMode::parse(request.loop_mode.as_deref().unwrap_or(""))?;
        let encoding = |field: &str, text: Option<&str>| -> Result<OutputEncoding, AssetAiError> {
            let encoding = match text {
                None | Some("") => OutputEncoding::default_for_media(media_kind),
                Some(text) => OutputEncoding::parse(text)?,
            };
            if !encoding.is_compatible_with(media_kind) {
                return Err(AssetAiError::Params(format!(
                    "{field} {:?} is not an encoding of a {} session",
                    encoding.as_str(),
                    media_kind.as_str()
                )));
            }
            Ok(encoding)
        };
        let input_encoding = encoding("input_encoding", request.input_encoding.as_deref())?;
        let output_encoding = encoding("output_encoding", request.output_encoding.as_deref())?;
        if !output_encoding.is_supported_in_this_build() {
            return Err(AssetAiError::Params(format!(
                "output_encoding {:?} needs a build with the 'video' cargo feature",
                output_encoding.as_str()
            )));
        }
        if !input_encoding.is_supported_in_this_build() {
            return Err(AssetAiError::Params(format!(
                "input_encoding {:?} needs a build with the 'video' cargo feature",
                input_encoding.as_str()
            )));
        }
        if loop_mode == LoopMode::Feedback && output_encoding == OutputEncoding::None {
            return Err(AssetAiError::Params(
                "realtime: loop_mode \"feedback\" requires output frames; output_encoding \"none\" is not allowed"
                    .to_string(),
            ));
        }
        let max_fps = request.max_fps.and_then(live_max_fps).unwrap_or(0.0);
        let idle_timeout_s = request.idle_timeout_s.unwrap_or(30).min(3600);
        let mut config = LiveConfig {
            width,
            height,
            prompt: request.prompt.clone().unwrap_or_default(),
            negative_prompt: request.negative_prompt.clone().unwrap_or_default(),
            strength,
            steps,
            guidance,
            seed,
            seed_mode,
            references: Vec::new(),
            camera: CameraMotion::feedback_default(),
            feedback: 0.7,
            anchor_follow: 0.0,
            noise_mode: NoiseMode::Auto,
            drift: DriftParams::default(),
            arithmetic,
            text_rows: request.text_rows.map(|rows| rows as usize),
            audio: LiveAudioConfig::default(),
        };
        if let (LiveMediaKind::Audio, Some(audio)) = (media_kind, request.audio.as_ref()) {
            validate_audio_open_fields(audio)?;
            merge_audio_fields(&mut config.audio, audio);
        }
        if let Some(text) = request.noise_mode.as_deref().filter(|t| !t.is_empty()) {
            // Unlike a control message, a malformed open request is refused.
            NoiseMode::parse(text)?;
        }
        if let Some(text) = request.drift.as_ref().and_then(|d| d.border.as_deref()).filter(|t| !t.is_empty()) {
            BorderMode::parse(text)?;
        }
        merge_feedback_fields(
            &mut config,
            request.feedback,
            request.anchor_follow,
            request.noise_mode.as_deref(),
            request.camera.as_ref(),
            request.drift.as_ref(),
        );
        Ok(Self {
            model: request.model.clone(),
            config,
            loop_mode,
            input_encoding,
            output_encoding,
            max_fps,
            idle_timeout_s,
            media_kind,
        })
    }
}

/// One `ContentBackend::live_step` call's inputs: the (optional) init image
/// for this frame, the (optional) anchor image, the monotonic frame counter,
/// and the current (already control-merged, seed-resolved) config.
///
/// `init` is what the sampler STARTS from (img2img at `config.strength`).
/// `anchor` is what the edit is CONDITIONED on — the image a reference-
/// conditioned model such as Klein sees as its first reference. A feed
/// session passes `anchor: None` and the backend conditions on `init`
/// itself, exactly as before the feedback loop existed. A feedback session
/// (`crate::realtime::run_live`) keeps the two apart on purpose: the init
/// is the warped/drifted previous output blended with the source, the
/// anchor is the untouched source — feeding the drifted frame in as both
/// is the double-feed that collapses a loop into a saturated smear within
/// a few iterations. `init: None` with `anchor: Some` is the cold start:
/// one full edit of the anchor from noise.
pub struct LiveFrameIn<'a> {
    pub init: Option<&'a RgbImage>,
    pub anchor: Option<&'a RgbImage>,
    pub frame_index: u64,
    pub config: &'a LiveConfig,
}

/// One `ContentBackend::live_step` call's output: the produced frame, an
/// optional structured JSON packet sent before that frame, plus the backend's
/// own wall-clock cost (surfaced in the `stats` message's `stage_ms.model`)
/// and, inside that, the share the text encoder took (`stage_ms.text_encode`;
/// 0 for backends without one, and near 0 on frames where `flux2_backend`
/// served the prompt embeds from its cache), and for a diffusion backend the
/// shares of encoding the input, denoising and decoding the output
/// (`stage_ms.encode`, `.denoise`, `.decode`; 0 for backends that do not
/// split their time so).
pub struct LiveFrameOut {
    pub image: RgbImage,
    pub aux_json: Option<String>,
    pub model_ms: f64,
    pub text_encode_ms: f64,
    pub encode_ms: f64,
    pub denoise_ms: f64,
    pub decode_ms: f64,
}

/// One `ContentBackend::live_audio_step` call's inputs (audio sessions,
/// `crate::realtime_audio::run_live_audio`): the next queued input frame as
/// 1920 interleaved 48 kHz stereo pairs, or `None` when an autonomous
/// (`loop_mode = "feedback"`) session has none queued; the session's frame
/// counter (0 starts a new stream); `reset` (a `{"reset":true}` control
/// arrived: restart the model stream); the queue facts for the backend's
/// telemetry; and the current (control-merged) config.
pub struct LiveAudioIn<'a> {
    pub pcm_stereo: Option<&'a [f32]>,
    pub sample_rate_hz: u32,
    pub frame_index: u64,
    pub reset: bool,
    pub buffered_in_ms: f64,
    pub dropped_frames: u64,
    pub overruns: u64,
    pub config: &'a LiveConfig,
}

/// One `ContentBackend::live_audio_step` call's output: interleaved stereo
/// samples at `sample_rate_hz`, an optional structured JSON packet sent
/// before them (`aux`), and the backend's time split (`stats.stage_ms`:
/// `model`, `encode`, `denoise` = the transformer, `decode`).
pub struct LiveAudioOut {
    pub pcm_stereo: std::sync::Arc<[f32]>,
    pub sample_rate_hz: u32,
    pub aux_json: Option<String>,
    pub model_ms: f64,
    pub encode_ms: f64,
    pub transformer_ms: f64,
    pub decode_ms: f64,
}

/// The operator's LoRA drop-box under the service cache dir. Created at
/// startup so there is always somewhere to copy adapters into.
pub fn lora_dir(cache_dir: &Path) -> PathBuf {
    cache_dir.join("loras")
}

/// `(file stem, byte length)` of every `*.safetensors` in `dir`, sorted by
/// name. A missing directory lists as empty (no adapter dropped in yet),
/// never an error.
pub fn list_loras(dir: &Path) -> Vec<(String, u64)> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("safetensors") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        let bytes = entry.metadata().map(|meta| meta.len()).unwrap_or(0);
        out.push((stem.to_string(), bytes));
    }
    out.sort();
    out
}

/// Resolves requested adapter names against `<dir>/<name>.safetensors`
/// (a `.safetensors` suffix in the name is accepted too). A miss fails the
/// job with the sorted list of what IS there, so a typo is fixable in one
/// round trip instead of by guessing.
pub fn resolve_loras(
    dir: &Path,
    requested: &[(String, f32)],
) -> Result<Vec<(String, PathBuf, f32)>, AssetAiError> {
    if requested.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::with_capacity(requested.len());
    for (name, strength) in requested {
        let file = if name.ends_with(".safetensors") {
            name.clone()
        } else {
            format!("{name}.safetensors")
        };
        let path = dir.join(&file);
        if !path.is_file() {
            let available = list_loras(dir)
                .into_iter()
                .map(|(name, _)| name)
                .collect::<Vec<_>>();
            return Err(AssetAiError::Params(format!(
                "lora {name:?} is not in {} — available: [{}]",
                dir.display(),
                available.join(", ")
            )));
        }
        out.push((name.clone(), path, *strength));
    }
    Ok(out)
}

/// Fails a request that asked for LoRAs on a backend that cannot apply
/// them. Silently ignoring the field would render an un-adapted image and
/// look like a broken adapter.
pub fn validate_loras_for_backend(
    backend: &str,
    loras: &[(String, f32)],
) -> Result<(), AssetAiError> {
    if loras.is_empty() || backend == "flux" {
        return Ok(());
    }
    Err(AssetAiError::Params(format!(
        "loras: the {backend:?} backend does not support LoRA adapters (only \"flux\" does); \
         requested: [{}]",
        loras
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    )))
}

/// Fetch `spec`'s on-demand file of `role` in the background, once, when it isn't in the cache
/// yet: the first job that needs it starts it, and the jobs after the fetch have it. The job that
/// starts it runs without it (its backend names the missing role).
pub(crate) fn fetch_on_demand(spec: &ModelSpec, role: &str, downloader: &Downloader, weights_dir: &Path) {
    static FETCHING: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    let Some(file) = spec.file_by_role(role).filter(|file| spec.fetched_on_demand(file)) else { return };
    if crate::download::source_file_is_verified(file, weights_dir) {
        return;
    }
    {
        let mut fetching = FETCHING.lock().unwrap_or_else(|e| e.into_inner());
        if fetching.contains(&file.cache_as) {
            return;
        }
        fetching.push(file.cache_as.clone());
    }
    eprintln!("[local] {}: a job needs its {role}: fetching {} in the background", spec.id, file.cache_as);
    let (id, file, downloader, dir) = (spec.id.clone(), file.clone(), downloader.clone(), weights_dir.to_path_buf());
    let key = file.cache_as.clone();
    let spawned = std::thread::Builder::new().name(format!("ai-local-fetch-{id}")).spawn(move || {
        match downloader.ensure_file(&file, &dir, &mut |_| {}, &CancelToken::new()) {
            Ok(_) => eprintln!("[local] {id}: {} fetched; the next job that needs it has it", file.cache_as),
            Err(error) => eprintln!("[local] {id}: fetching {} failed (the next job that needs it tries again): {error}", file.cache_as),
        }
        FETCHING.lock().unwrap_or_else(|e| e.into_inner()).retain(|k| *k != file.cache_as);
    });
    if let Err(error) = spawned {
        eprintln!("[local] {}: no thread to fetch {key}: {error}", spec.id);
        FETCHING.lock().unwrap_or_else(|e| e.into_inner()).retain(|k| *k != key);
    }
}

/// A chat serving fact, as it becomes known.
///
/// Separate variants rather than one struct because they arrive at different
/// moments — warmth at prefill, the think split as the reply grows — and a
/// whole-struct update would blank whichever half it did not know.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServingUpdate {
    Measure(crate::protocol::ChatMeasure),
    /// The turn ingested `tokens` at prefill; `resumed` when that was only the
    /// delta because the lane kept this conversation's cache.
    Prefill { tokens: usize, resumed: bool },
    /// Tokens generated so far inside the think block, and after it. `visible`
    /// is `None` while the block is still open.
    Think { think: usize, visible: Option<usize> },
    /// Tokens generated so far this turn, think block included. Reported as a
    /// COUNT rather than left to be scraped off the `decode k/n` progress
    /// label, which only exists while that label is the current one.
    Decode { generated: usize },
}

impl ServingUpdate {
    pub(crate) fn apply(self, serving: &mut crate::protocol::ServingStatusJson) {
        match self {
            Self::Measure(measure) => serving.measure = Some(measure),
            Self::Prefill { tokens, resumed } => {
                serving.prefix_ingested = Some(tokens as u64);
                serving.prefix_resumed = Some(resumed);
            }
            Self::Think { think, visible } => {
                serving.think_tokens = Some(think as u64);
                serving.visible_tokens = visible.map(|v| v as u64);
            }
            Self::Decode { generated } => {
                serving.gen_tokens = Some(generated as u64);
            }
        }
    }
}

/// Sink for [`ServingUpdate`]s. `&mut dyn FnMut` like every other sink here.
pub type ServingSink<'a> = &'a mut dyn FnMut(ServingUpdate);

/// Generation that does not need the backend registry.
///
/// Handed out by [`ContentBackend::concurrent`] under the registry lock and
/// used after it is released, so several generations of the same resident
/// model can run at once while residency itself stays serialised.
///
/// `&self`, deliberately: anything reachable through this handle must already
/// be safe to drive from several turns at once. For the LLM that is true
/// because the session lives on its own thread and every turn talks to it over
/// a channel — the handle is a sender, not the session.
pub trait ConcurrentBackend: Send {
    fn generate_streamed(
        &self,
        params: &GenerateParams,
        progress: ProgressSink,
        on_text: &mut dyn FnMut(&str),
        serving: ServingSink,
        cancel: &CancelToken,
    ) -> Result<Vec<ArtifactData>, AssetAiError>;
}

/// True when constructing this model's backend reports live-session support.
/// Construction is cheap (see [`create_backend`]'s doc contract), so this is
/// safe to call on the `POST /realtime` request path before admission.
pub fn backend_live_supported(spec: &ModelSpec) -> bool {
    match create_backend(spec) {
        Ok(backend) => backend.live_supported(),
        Err(_) => false,
    }
}

/// The medium a live session of this model streams. Construction is cheap
/// (see [`backend_live_supported`]); a model without a backend streams video.
pub fn backend_live_media_kind(spec: &ModelSpec) -> LiveMediaKind {
    match create_backend(spec) {
        Ok(backend) => backend.live_media_kind(),
        Err(_) => LiveMediaKind::Video,
    }
}

/// True when this build contains an implementation for the given registry
/// `backend` string. `/models` reports models with missing backends as
/// unavailable instead of failing at generate time.
pub fn backend_compiled(name: &str) -> bool {
    match name {
        "testpattern" => true,
        // Always compiled; served only when the hub enabled it (see
        // `backend_provisioned` and `crate::claude_cli`).
        crate::claude_cli::BACKEND | crate::codex_hub::MODEL_ID => true,
        "flux" | "flux2" | "control" | "flux-fill" => cfg!(feature = "flux"),
        "llm" => cfg!(feature = "llm"),
        // The vision domain rides the same llama session + the mmproj tower,
        // so it is compiled in exactly when the LLM is.
        "vision" => cfg!(feature = "llm"),
        "ocr" => cfg!(feature = "llm"),
        "notes" => cfg!(feature = "notes-native"),
        "kokoro" => cfg!(feature = "tts"),
        "whisper" | "moonshine" => cfg!(feature = "stt"),
        "indextts" => cfg!(feature = "indextts"),
        // The `fast` (FastH3) lane rides the H3 pipeline: same feature.
        "h3" | "fast" => cfg!(feature = "video"),
        "sa3" => cfg!(feature = "audio"),
        "moss" => cfg!(feature = "audio"),
        "woosh" => cfg!(feature = "audio"),
        "ace" => cfg!(feature = "audio"),
        "ace-flash" => crate::ace_flash_backend::compiled(),
        "yue2" => cfg!(feature = "audio"),
        // MRT3 live accompaniment; "mrt3-test" is its crate-internal
        // synthetic tier (tests only, never in the registry).
        "mrt3" | "mrt3-test" => cfg!(feature = "audio"),
        "beats" => cfg!(feature = "beats-native"),
        "stems" => cfg!(feature = "stems-native"),
        "trellis" => cfg!(feature = "mesh"),
        "paint" | "paint-test" => cfg!(feature = "paint"),
        "matte-native" => cfg!(feature = "matte-native"),
        "depth-native" => cfg!(feature = "depth-native"),
        "multiview-native" => cfg!(feature = "multiview-native"),
        "segment-native" => cfg!(feature = "segment-native"),
        "body-native" => cfg!(feature = "body-native"),
        "face-native" => cfg!(feature = "face-native"),
        "upscale-native" => cfg!(feature = "upscale-native"),
        "video-enhance" => {
            cfg!(feature = "upscale-native")
                && cfg!(feature = "interpolate")
                && cfg!(feature = "video")
        }
        "triposplat" => cfg!(feature = "splat-native"),
        "rig-native" => cfg!(feature = "rig-native"),
        "motion-native" => cfg!(feature = "motion-native"),
        // Native Music3 lives on the same CUDA stack as SA3 (`audio`).
        "music3" => cfg!(feature = "audio") || cfg!(feature = "python-backends"),
        // Box-provisioned Python/Torch reference-tier backends are an
        // explicit opt-in. Native-only fleet builds must never advertise
        // them merely because their std-only wrappers compile everywhere.
        "flashworld" | "depth" | "rig-oracle" | "motion-oracle" => {
            cfg!(feature = "python-backends")
        }
        _ => false,
    }
}

/// A device the tensor models run on: Metal on macOS, CUDA on Linux and Windows.
pub(crate) fn graph_device_available() -> bool {
    #[cfg(feature = "ai-common")]
    { makepad_ai_common::backend::gpu_device_available() }
    #[cfg(not(feature = "ai-common"))]
    { false }
}

/// Whether a vision model whose every tensor lives on the device, with no CPU path, can run
/// here: a box without a device must neither advertise nor prefetch it.
fn device_model_provisioned(name: &str, device: bool) -> bool {
    device && backend_compiled(name)
}

/// A CUDA device. The Mac answers no: `gpu_device_available` reports the Metal tensor shim
/// there, which lacks ops the CUDA-only audio models need.
#[cfg(feature = "audio")]
pub(crate) fn cuda_device_available() -> bool {
    !cfg!(target_os = "macos") && makepad_ai_common::backend::gpu_device_available()
}

/// True when this MACHINE can actually serve the backend. Compiled-in is not
/// enough for subprocess reference-tier backends — their python stacks are
/// provisioned per box, and `/models` must not advertise capabilities the
/// scheduler would route jobs to only to fail at generate time.
pub fn backend_provisioned(name: &str) -> bool {
    match name {
        // The canonical flux models are CUDA-FP8-only combined checkpoints:
        // a build with the `flux` feature on a machine without a CUDA device
        // (mac dev/CI, Metal) must not advertise them — there is no
        // CPU/Metal/BF16 fallback behind the ready state.
        #[cfg(feature = "flux")]
        "flux" => crate::flux_backend::flux_fp8_provisioned(),
        #[cfg(feature = "flux")]
        "flux2" => crate::flux2_backend::flux2_cuda_provisioned(),
        // The control checkpoints (Depth/Canny) are plain BF16 dense
        // FLUX.1-dev-architecture transformers, not FP8 — any CUDA device
        // is enough (no combined-FP8-checkpoint contract to satisfy), but
        // there is still no CPU/Metal fallback: fail closed the same way.
        #[cfg(feature = "flux")]
        "control" => crate::control_backend::control_provisioned(),
        #[cfg(feature = "flux")]
        "flux-fill" => crate::inpaint_backend::inpaint_fp8_provisioned(),
        // CUDA Hunyuan Paint is default-on for Windows/Linux `paint-cuda`
        // builds. Weights may still be absent until first pull.
        #[cfg(feature = "paint")]
        "paint" => crate::paint_backend::hunyuan_native_provisioned(),
        #[cfg(not(feature = "paint"))]
        "paint" => false,
        #[cfg(feature = "python-backends")]
        "flashworld" => crate::world_backend::flashworld_provisioned(),
        "music3" => crate::music3_backend::music3_provisioned(),
        // Both run on the CPU; sa3 also on the Metal shim.
        "sa3" | "woosh" => cfg!(feature = "audio"),
        // CUDA or CPU. Its Metal path is unverified, and on a Mac it would take it.
        "moss" => cfg!(feature = "audio") && !cfg!(target_os = "macos"),
        // CUDA only, no CPU or Metal path: a box without a device must not advertise them, or
        // the fleet router sends it a song.
        #[cfg(feature = "audio")]
        "ace" | "yue2" => cuda_device_available(),
        #[cfg(not(feature = "audio"))]
        "ace" | "yue2" => false,
        "ace-flash" => crate::ace_flash_backend::provisioned(),
        // MRT3 runs on the CPU when no GPU kernel takes a matmul, so any box
        // with the `audio` feature can serve it.
        "mrt3" | "mrt3-test" => cfg!(feature = "audio"),
        // Both video backends load their weights onto the CUDA store.
        #[cfg(feature = "video")]
        "h3" | "fast" => makepad_ai_common::backend::gpu_device_available(),
        #[cfg(not(feature = "video"))]
        "h3" | "fast" => false,
        // The vision tower and its language session have no CPU path: Metal
        // on macOS, CUDA on Windows/Linux, probed once and memoised.
        "vision" => crate::vision_backend::vision_provisioned(),
        "ocr" => crate::vision_backend::vision_provisioned(),
        "depth-native" | "multiview-native" | "segment-native" | "body-native" => {
            device_model_provisioned(name, graph_device_available())
        }
        "upscale-native" => cfg!(feature = "upscale-native"),
        // Runs on the CPU.
        "face-native" => cfg!(feature = "face-native"),
        "video-enhance" => {
            cfg!(feature = "upscale-native")
                && cfg!(feature = "interpolate")
                && cfg!(feature = "video")
        }
        // TripoSplat is CUDA-only like flux2/trellis: ~1.9B parameters of
        // resident f32 with no CPU/Metal production path, so a box without a
        // device must not advertise it.
        #[cfg(feature = "splat-native")]
        "triposplat" => crate::splat_backend::splat_cuda_provisioned(),
        #[cfg(not(feature = "splat-native"))]
        "triposplat" => false,
        #[cfg(feature = "python-backends")]
        "depth" => crate::depth_backend::depth_provisioned(),
        #[cfg(feature = "python-backends")]
        "rig-oracle" => crate::rig_backend::rig_provisioned(),
        #[cfg(feature = "python-backends")]
        "motion-oracle" => crate::motion_backend::motion_provisioned(),
        #[cfg(not(feature = "python-backends"))]
        "flashworld" | "depth" | "rig-oracle" | "motion-oracle" => false,
        crate::claude_cli::BACKEND => crate::claude_cli::enabled(),
        crate::codex_hub::MODEL_ID => crate::codex_hub::enabled(),
        _ => true,
    }
}

/// Applies the registry's hard GPU requirements (memory is advisory on a
/// unified device). Unlike the scheduling
/// estimate, declared minimums fail closed when the corresponding hardware
/// fact is unavailable: an architecture-specific checkpoint must never be
/// advertised, pulled, or loaded on a box we cannot prove is compatible.
pub fn check_gpu_requirements(
    model_id: &str,
    min_vram_gb: Option<f64>,
    min_compute_cap: Option<f64>,
    gpu: &crate::gpu::GpuInfo,
) -> Result<(), String> {
    let describe = || {
        format!(
            "GPU {:?} vram {:?}MB cc {:?}",
            gpu.name, gpu.vram_total_mb, gpu.compute_cap
        )
    };
    if let Some(min_vram_gb) = min_vram_gb.filter(|_| !gpu.unified) {
        let Some(total_mb) = gpu.vram_total_mb else {
            return Err(format!(
                "model {model_id} requires >= {min_vram_gb} GB VRAM but the GPU is unknown ({}) — refusing (fail closed)",
                describe()
            ));
        };
        if (total_mb as f64) < min_vram_gb * 1024.0 {
            return Err(format!(
                "model {model_id} requires >= {min_vram_gb} GB VRAM; this box has {total_mb} MB ({})",
                describe()
            ));
        }
    }
    if let Some(min_cap) = min_compute_cap {
        let Some(cap) = gpu.compute_cap else {
            return Err(format!(
                "model {model_id} requires CUDA compute capability >= {min_cap} but the GPU is unknown ({}) — refusing (fail closed)",
                describe()
            ));
        };
        if cap + 1e-6 < min_cap {
            return Err(format!(
                "model {model_id} requires CUDA compute capability >= {min_cap}; this GPU reports {cap} ({})",
                describe()
            ));
        }
    }
    Ok(())
}

/// Whether language sessions run on Metal here.
fn llm_runs_on_metal() -> bool {
    #[cfg(feature = "llm")]
    { crate::vision_backend::llm_device() == Some(makepad_ai_llm::ExecBackendKind::Metal) }
    #[cfg(not(feature = "llm"))]
    { false }
}

/// Why a chat model cannot run on this machine, whatever its size. `metal` is
/// asked only for a model that needs it.
fn platform_refusal(model_id: &str, metal: impl Fn() -> bool) -> Option<&'static str> {
    (ChatFormat::for_model(model_id) == ChatFormat::Gemma4 && !metal())
        .then_some("Gemma 4 currently requires Metal (CUDA/Vulkan RoPE factors not implemented yet)")
}

/// One authoritative answer to whether this service can execute `spec` on
/// this machine. Declared hard GPU requirements are fail-closed. In their
/// absence, a missing total-VRAM reading does not invent a limit (preserving
/// CPU/Metal development), while a known card that cannot hold the registry
/// estimate plus reserve is permanently unavailable.
pub fn model_availability(
    spec: &ModelSpec,
    gpu: &crate::gpu::GpuInfo,
    vram_reserve_mb: u64,
) -> Result<(), String> {
    if !spec.available {
        return Err(match &spec.note {
            Some(note) => format!("disabled in registry: {note}"),
            None => "disabled in registry".to_string(),
        });
    }
    if let Some(reason) = platform_refusal(&spec.id, llm_runs_on_metal) {
        return Err(reason.to_string());
    }
    if !backend_compiled(&spec.backend) {
        return Err(format!(
            "backend {:?} is not compiled into this build (cargo feature)",
            spec.backend
        ));
    }
    if !backend_provisioned(&spec.backend) {
        return Err(format!(
            "backend {:?} is not provisioned on this machine",
            spec.backend
        ));
    }

    check_gpu_requirements(
        &spec.id,
        spec.min_vram_gb,
        spec.min_compute_cap,
        gpu,
    )?;

    let estimate_mb = crate::residency::estimated_peak_mb(spec);
    if estimate_mb > 0 && !gpu.unified {
        if let Some(total_mb) = gpu.vram_total_mb {
            let required_mb = estimate_mb.saturating_add(vram_reserve_mb);
            if required_mb > total_mb {
                return Err(format!(
                    "requires {required_mb} MB total VRAM (estimate {estimate_mb} MB + reserve {vram_reserve_mb} MB), but this machine reports {total_mb} MB"
                ));
            }
        }
    }
    Ok(())
}

pub fn create_backend(spec: &ModelSpec) -> Result<Box<dyn ContentBackend>, AssetAiError> {
    match spec.backend.as_str() {
        "sample-kit" => Err(AssetAiError::Unavailable(
            "sample-kit is a sample bank, not a model".to_string(),
        )),
        #[cfg(feature = "notes-native")]
        "notes" => Ok(Box::new(crate::notes_backend::NotesBackend::new(&spec.id))),
        #[cfg(not(feature = "notes-native"))]
        "notes" => Err(AssetAiError::Unavailable(format!(
            "model {} needs a build with the 'notes-native' cargo feature",
            spec.id
        ))),
        #[cfg(feature = "paint")]
        "paint" | "paint-test" => Ok(Box::new(crate::paint_backend::PaintBackend::new(spec))),
        crate::claude_cli::BACKEND => crate::claude_cli::create_backend(&spec.id),
        crate::codex_hub::MODEL_ID => crate::codex_hub::create_backend(&spec.id),
        "testpattern" => Ok(Box::new(crate::testpattern::TestPatternBackend::new(
            &spec.id,
        ))),
        #[cfg(feature = "body-native")]
        "body-native" => Ok(Box::new(
            crate::body_native_backend::BodyNativeBackend::new_native(&spec.id),
        )),
        #[cfg(not(feature = "body-native"))]
        "body-native" => Err(AssetAiError::Unavailable(format!(
            "model {} needs a build with the 'body-native' cargo feature",
            spec.id
        ))),
        #[cfg(feature = "flux")]
        "flux" => Ok(Box::new(crate::flux_backend::FluxBackend::new(&spec.id))),
        #[cfg(not(feature = "flux"))]
        "flux" => Err(AssetAiError::Unavailable(format!(
            "model {} needs a build with the 'flux' cargo feature",
            spec.id
        ))),
        #[cfg(feature = "flux")]
        "flux2" => Ok(Box::new(crate::flux2_backend::Flux2Backend::new(&spec.id))),
        #[cfg(not(feature = "flux"))]
        "flux2" => Err(AssetAiError::Unavailable(format!(
            "model {} needs a CUDA build with the 'flux' cargo feature",
            spec.id
        ))),
        #[cfg(feature = "flux")]
        "control" => Ok(Box::new(crate::control_backend::ControlBackend::new(&spec.id))),
        #[cfg(not(feature = "flux"))]
        "control" => Err(AssetAiError::Unavailable(format!(
            "model {} needs a CUDA build with the 'flux' cargo feature",
            spec.id
        ))),
        #[cfg(feature = "flux")]
        "flux-fill" => Ok(Box::new(crate::inpaint_backend::InpaintBackend::new(&spec.id))),
        #[cfg(not(feature = "flux"))]
        "flux-fill" => Err(AssetAiError::Unavailable(format!(
            "model {} needs a CUDA build with the 'flux' cargo feature",
            spec.id
        ))),
        #[cfg(feature = "llm")]
        "llm" => Ok(Box::new(crate::llm_backend::LlmBackend::new_llama(&spec.id))),
        #[cfg(not(feature = "llm"))]
        "llm" => Err(AssetAiError::Unavailable(format!(
            "model {} needs a build with the 'llm' cargo feature",
            spec.id
        ))),
        #[cfg(feature = "llm")]
        "vision" => Ok(Box::new(crate::vision_backend::VisionBackend::new(&spec.id))),
        #[cfg(not(feature = "llm"))]
        "vision" => Err(AssetAiError::Unavailable(format!(
            "model {} needs a build with the 'llm' cargo feature",
            spec.id
        ))),
        #[cfg(feature = "llm")]
        "ocr" => Ok(Box::new(crate::ocr_backend::OcrBackend::new(&spec.id))),
        #[cfg(not(feature = "llm"))]
        "ocr" => Err(AssetAiError::Unavailable(format!(
            "model {} needs a build with the 'llm' cargo feature",
            spec.id
        ))),
        #[cfg(feature = "stt")]
        "whisper" => Ok(Box::new(crate::whisper_backend::WhisperBackend::new_whisper(
            &spec.id,
        ))),
        #[cfg(feature = "stt")]
        "moonshine" => Ok(Box::new(crate::whisper_backend::WhisperBackend::new_moonshine(&spec.id))),
        #[cfg(not(feature = "stt"))]
        "whisper" | "moonshine" => Err(AssetAiError::Unavailable(format!(
            "model {} needs a build with the 'stt' cargo feature",
            spec.id
        ))),
        #[cfg(feature = "tts")]
        "kokoro" => Ok(Box::new(crate::kokoro_backend::KokoroBackend::new_kokoro(
            &spec.id,
        ))),
        #[cfg(not(feature = "tts"))]
        "kokoro" => Err(AssetAiError::Unavailable(format!(
            "model {} needs a build with the 'tts' cargo feature",
            spec.id
        ))),
        #[cfg(feature = "indextts")]
        "indextts" => Ok(Box::new(
            crate::indextts_backend::IndexTtsBackend::new_indextts(&spec.id),
        )),
        #[cfg(not(feature = "indextts"))]
        "indextts" => Err(AssetAiError::Unavailable(format!(
            "model {} needs a build with the 'indextts' cargo feature",
            spec.id
        ))),
        #[cfg(feature = "video")]
        "h3" => Ok(Box::new(crate::h3_backend::H3Backend::new_h3(&spec.id))),
        #[cfg(not(feature = "video"))]
        "h3" => Err(AssetAiError::Unavailable(format!(
            "model {} needs a build with the 'video' cargo feature",
            spec.id
        ))),
        #[cfg(feature = "video")]
        "fast" => Ok(Box::new(crate::fast_backend::FastBackend::new_fast(&spec.id))),
        #[cfg(not(feature = "video"))]
        "fast" => Err(AssetAiError::Unavailable(format!(
            "model {} needs a build with the 'video' cargo feature",
            spec.id
        ))),
        #[cfg(feature = "audio")]
        "sa3" => Ok(Box::new(crate::sa3_backend::Sa3Backend::new_sa3(&spec.id))),
        #[cfg(feature = "audio")]
        "moss" => Ok(Box::new(crate::moss_backend::MossBackend::new_moss(&spec.id))),
        #[cfg(feature = "audio")]
        "woosh" => Ok(Box::new(crate::woosh_backend::WooshBackend::new_woosh(
            &spec.id,
        ))),
        #[cfg(feature = "audio")]
        "ace" => Ok(Box::new(crate::ace_backend::AceBackend::new_ace(&spec.id))),
        "ace-flash" => crate::ace_flash_backend::create_backend(&spec.id),
        #[cfg(feature = "audio")]
        "yue2" => Ok(Box::new(crate::yue2_backend::Yue2Backend::new_native(&spec.id))),
        #[cfg(feature = "audio")]
        "mrt3" => Ok(Box::new(crate::mrt3_backend::Mrt3Backend::new_native(&spec.id))),
        #[cfg(feature = "audio")]
        "mrt3-test" => Ok(Box::new(crate::mrt3_backend::Mrt3Backend::new_synthetic_test(&spec.id))),
        #[cfg(not(feature = "audio"))]
        "mrt3" | "mrt3-test" => Err(AssetAiError::Unavailable(format!(
            "model {} needs a build with the 'audio' cargo feature",
            spec.id
        ))),
        #[cfg(feature = "beats-native")]
        "beats" => Ok(Box::new(crate::beats_backend::BeatsBackend::new(&spec.id))),
        #[cfg(not(feature = "beats-native"))]
        "beats" => Err(AssetAiError::Unavailable(format!(
            "model {} needs a build with the 'beats-native' cargo feature",
            spec.id
        ))),
        #[cfg(feature = "stems-native")]
        "stems" => Ok(Box::new(crate::stems_backend::StemsBackend::new(&spec.id))),
        #[cfg(not(feature = "stems-native"))]
        "stems" => Err(AssetAiError::Unavailable(format!(
            "model {} needs a build with the 'stems-native' cargo feature",
            spec.id
        ))),
        #[cfg(not(feature = "audio"))]
        "moss" => Err(AssetAiError::Unavailable(format!(
            "model {} needs a build with the 'audio' cargo feature",
            spec.id
        ))),
        #[cfg(not(feature = "audio"))]
        "sa3" => Err(AssetAiError::Unavailable(format!(
            "model {} needs a build with the 'audio' cargo feature",
            spec.id
        ))),
        #[cfg(not(feature = "audio"))]
        "woosh" => Err(AssetAiError::Unavailable(format!(
            "model {} needs a build with the 'audio' cargo feature",
            spec.id
        ))),
        #[cfg(not(feature = "audio"))]
        "ace" => Err(AssetAiError::Unavailable(format!(
            "model {} needs a build with the 'audio' cargo feature",
            spec.id
        ))),
        #[cfg(not(feature = "audio"))]
        "yue2" => Err(AssetAiError::Unavailable(format!(
            "model {} needs a build with the 'audio' cargo feature",
            spec.id
        ))),
        #[cfg(feature = "mesh")]
        "trellis" => Ok(Box::new(crate::trellis_backend::TrellisBackend::new_trellis(
            &spec.id,
        ))),
        #[cfg(not(feature = "mesh"))]
        "trellis" => Err(AssetAiError::Unavailable(format!(
            "model {} needs a build with the 'mesh' cargo feature",
            spec.id
        ))),
        #[cfg(feature = "python-backends")]
        "flashworld" => Ok(Box::new(
            crate::world_backend::WorldBackend::new_flashworld(&spec.id),
        )),
        #[cfg(feature = "splat-native")]
        "triposplat" => Ok(Box::new(crate::splat_backend::SplatBackend::new_native(
            &spec.id,
        )?)),
        #[cfg(not(feature = "splat-native"))]
        "triposplat" => Err(AssetAiError::Unavailable(format!(
            "model {} needs a CUDA build with the 'splat-native' cargo feature",
            spec.id
        ))),
        #[cfg(any(feature = "audio", feature = "python-backends"))]
        "music3" => Ok(Box::new(
            crate::music3_backend::Music3Backend::new_music3(&spec.id),
        )),
        #[cfg(feature = "matte-native")]
        "matte-native" => Ok(Box::new(crate::matte_backend::MatteBackend::new_native(
            &spec.id,
        ))),
        #[cfg(not(feature = "matte-native"))]
        "matte-native" => Err(AssetAiError::Unavailable(format!(
            "model {} needs a build with the 'matte-native' cargo feature",
            spec.id
        ))),
        #[cfg(feature = "depth-native")]
        "depth-native" => Ok(Box::new(
            crate::depth_backend::DepthBackend::new_native(&spec.id),
        )),
        #[cfg(not(feature = "depth-native"))]
        "depth-native" => Err(AssetAiError::Unavailable(format!(
            "model {} needs a build with the 'depth-native' cargo feature",
            spec.id
        ))),
        #[cfg(feature = "face-native")]
        "face-native" => Ok(Box::new(crate::face_backend::FaceBackend::new_native(&spec.id))),
        #[cfg(not(feature = "face-native"))]
        "face-native" => Err(AssetAiError::Unavailable(format!(
            "model {} needs a build with the 'face-native' cargo feature",
            spec.id
        ))),
        #[cfg(feature = "multiview-native")]
        "multiview-native" => Ok(Box::new(
            crate::multiview_backend::MultiviewBackend::new_native(&spec.id),
        )),
        #[cfg(not(feature = "multiview-native"))]
        "multiview-native" => Err(AssetAiError::Unavailable(format!(
            "model {} needs a build with the 'multiview-native' cargo feature",
            spec.id
        ))),
        #[cfg(feature = "segment-native")]
        "segment-native" => Ok(Box::new(
            crate::segment_backend::SegmentBackend::new_native(&spec.id),
        )),
        #[cfg(not(feature = "segment-native"))]
        "segment-native" => Err(AssetAiError::Unavailable(format!(
            "model {} needs a build with the 'segment-native' cargo feature",
            spec.id
        ))),
        #[cfg(feature = "upscale-native")]
        "upscale-native" => Ok(Box::new(
            crate::upscale_backend::UpscaleBackend::new_native(&spec.id),
        )),
        #[cfg(not(feature = "upscale-native"))]
        "upscale-native" => Err(AssetAiError::Unavailable(format!(
            "model {} needs a build with the 'upscale-native' cargo feature",
            spec.id
        ))),
        #[cfg(all(feature = "upscale-native", feature = "interpolate", feature = "video"))]
        "video-enhance" => Ok(Box::new(
            crate::enhance_backend::VideoEnhanceBackend::new_native(&spec.id),
        )),
        #[cfg(not(all(feature = "upscale-native", feature = "interpolate", feature = "video")))]
        "video-enhance" => Err(AssetAiError::Unavailable(format!(
            "model {} needs a build with the 'upscale-native', 'interpolate' and 'video' cargo features",
            spec.id
        ))),
        #[cfg(feature = "python-backends")]
        "depth" => Ok(Box::new(
            crate::depth_backend::DepthBackend::new_subprocess(&spec.id),
        )),
        #[cfg(feature = "rig-native")]
        "rig-native" => Ok(Box::new(
            crate::rig_native_backend::RigNativeBackend::new(&spec.id),
        )),
        #[cfg(not(feature = "rig-native"))]
        "rig-native" => Err(AssetAiError::Unavailable(format!(
            "model {} needs a build with the 'rig-native' cargo feature",
            spec.id
        ))),
        #[cfg(feature = "python-backends")]
        "rig-oracle" => Ok(Box::new(
            crate::rig_backend::RigBackend::new_subprocess(&spec.id),
        )),
        #[cfg(feature = "motion-native")]
        "motion-native" => Ok(Box::new(
            crate::motion_native_backend::MotionNativeBackend::new(&spec.id),
        )),
        #[cfg(not(feature = "motion-native"))]
        "motion-native" => Err(AssetAiError::Unavailable(format!(
            "model {} needs a build with the 'motion-native' cargo feature",
            spec.id
        ))),
        #[cfg(feature = "python-backends")]
        "motion-oracle" => Ok(Box::new(
            crate::motion_backend::MotionBackend::new_subprocess(&spec.id),
        )),
        #[cfg(not(any(feature = "audio", feature = "python-backends")))]
        "music3" => Err(AssetAiError::Unavailable(format!(
            "model {} needs a build with the 'audio' cargo feature",
            spec.id
        ))),
        #[cfg(not(feature = "python-backends"))]
        "flashworld" | "depth" | "rig-oracle" | "motion-oracle" => {
            Err(AssetAiError::Unavailable(format!(
                "model {} needs a build with the 'python-backends' cargo feature",
                spec.id
            )))
        }
        other => Err(AssetAiError::Unavailable(format!(
            "no backend {other:?} in this build"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::{backend_compiled, backend_provisioned, create_backend, model_availability};
    use crate::error::AssetAiError;
    use crate::gpu::GpuInfo;
    use crate::registry::{Domain, ModelSpec};

    fn gpu(vram_total_mb: Option<u64>, compute_cap: Option<f64>) -> GpuInfo {
        GpuInfo {
            name: Some("fixture".to_string()),
            vram_free_mb: vram_total_mb,
            vram_total_mb,
            compute_cap,
            unified: false,
        }
    }

    fn spec(backend: &str, available: bool, vram_gb: Option<f64>) -> ModelSpec {
        ModelSpec { on_demand: Vec::new(), host_load: None,
            id: "fixture".into(),
            domain: Domain::Image,
            backend: backend.into(),
            available,
            gated: false,
            vram_gb,
            min_vram_gb: None,
            min_compute_cap: None,
            note: None,
            license: None,
            files: Vec::new(),
        }
    }

    #[test]
    fn h3_and_fast_provisioning_matches_cuda_availability() {
        #[cfg(feature = "video")]
        let expected = makepad_ai_common::backend::gpu_device_available();
        #[cfg(not(feature = "video"))]
        let expected = false;
        for backend in ["h3", "fast"] {
            assert_eq!(backend_provisioned(backend), expected, "{backend}");
        }
        if !expected {
            let h3 = crate::registry::embedded_registry().find("minimax-h3").unwrap();
            assert_eq!(h3.min_compute_cap, None);
            let error = model_availability(h3, &GpuInfo::default(), 2048).unwrap_err();
            assert!(error.contains("not compiled") || error.contains("not provisioned"), "{error}");
        }
    }

    #[test]
    fn cuda_only_audio_is_never_offered_without_a_cuda_device() {
        #[cfg(feature = "audio")]
        let cuda = !cfg!(target_os = "macos") && makepad_ai_common::backend::gpu_device_available();
        #[cfg(not(feature = "audio"))]
        let cuda = false;
        for backend in ["music3", "yue2", "ace"] {
            assert_eq!(backend_provisioned(backend), cuda, "{backend}");
        }
    }

    #[test]
    fn vision_models_are_offered_exactly_where_a_graph_device_runs_them() {
        #[cfg(feature = "ai-common")]
        let device = makepad_ai_common::backend::gpu_device_available();
        #[cfg(not(feature = "ai-common"))]
        let device = false;
        for backend in ["depth-native", "multiview-native", "segment-native", "body-native"] {
            assert_eq!(backend_provisioned(backend), backend_compiled(backend) && device, "{backend}");
            assert_eq!(super::device_model_provisioned(backend, true), backend_compiled(backend), "{backend} with a device");
            assert!(!super::device_model_provisioned(backend, false), "{backend} without a device");
        }
    }

    /// `ace-flash` brings its own engine and none of the other audio models; `audio` brings all.
    #[test]
    fn ace_flash_is_built_without_the_other_audio_models() {
        assert_eq!(backend_compiled("ace-flash"), cfg!(feature = "ace-flash"));
        for backend in ["mrt3", "yue2", "ace", "sa3", "moss", "woosh"] {
            assert_eq!(backend_compiled(backend), cfg!(feature = "audio"), "{backend}");
        }
        assert_eq!(backend_compiled("music3"), cfg!(any(feature = "audio", feature = "python-backends")));
        #[cfg(feature = "ace-flash")]
        let gpu = makepad_ai_common::backend::DeviceRuntime::new().is_ok();
        #[cfg(not(feature = "ace-flash"))]
        let gpu = false;
        assert_eq!(backend_provisioned("ace-flash"), gpu);
    }

    #[test]
    fn sound_effect_backends_with_a_cpu_path_need_no_cuda_device() {
        let audio = cfg!(feature = "audio");
        for (backend, offered) in [("sa3", audio), ("woosh", audio), ("moss", audio && !cfg!(target_os = "macos"))] {
            assert_eq!(backend_provisioned(backend), offered, "{backend}");
        }
    }

    /// Unified memory waives the VRAM checks, so on a Mac only the CUDA gate refuses these.
    #[test]
    fn cuda_only_music_models_are_unavailable_on_a_mac() {
        let mut mac = gpu(Some(128 * 1024), None);
        mac.unified = true;
        #[cfg(feature = "audio")]
        let cuda = super::cuda_device_available();
        #[cfg(not(feature = "audio"))]
        let cuda = false;
        assert!(!(cuda && cfg!(target_os = "macos")), "the Metal shim is no CUDA device");
        for id in ["minimax-music3", "minimax-music3-q4"] {
            let model = crate::registry::embedded_registry().find(id).unwrap();
            assert_eq!(model_availability(model, &mac, 2048).is_ok(), cuda, "{id}");
        }
        let yue2 = crate::registry::embedded_registry().find("yue2-3b").unwrap();
        assert!(model_availability(yue2, &mac, 2048).is_err());
    }

    /// A hub offers (and prefetches) ACE Music V1 Flash only when its engine is in the build.
    #[test]
    fn ace_flash_is_offered_only_with_its_engine() {
        let flash = crate::registry::embedded_registry().find("ace-music-v1-flash").unwrap();
        let mut mac = gpu(Some(1), None);
        mac.unified = true;
        assert_eq!(create_backend(flash).is_ok(), backend_compiled("ace-flash"));
        assert_eq!(
            model_availability(flash, &mac, 2048).is_ok(),
            backend_compiled("ace-flash") && backend_provisioned("ace-flash"),
        );
    }

    /// The registry offers the rows everywhere; only a session's device refuses them.
    #[test]
    fn gemma4_is_refused_without_metal() {
        #[cfg(feature = "llm")]
        {
            // What a session would really get, not what the system usually has.
            let device = makepad_ai_llm::ExecRuntime::new().ok().map(|device| device.backend_kind());
            assert_eq!(super::llm_runs_on_metal(), device == Some(makepad_ai_llm::ExecBackendKind::Metal));
        }
        let mut gpu = gpu(Some(96 * 1024), Some(12.0));
        gpu.unified = true;
        for id in ["gemma-4-e4b", "gemma-4-26b-a4b", "gemma-4-e4b-vision", "gemma-4-26b-a4b-vision"] {
            let model = crate::registry::embedded_registry().find(id).unwrap();
            assert!(super::platform_refusal(id, || false).unwrap().contains("requires Metal"));
            assert_eq!(super::platform_refusal(id, || true), None);
            let refused = model_availability(model, &gpu, 2048).err();
            if super::llm_runs_on_metal() {
                let runs = backend_compiled(&model.backend) && backend_provisioned(&model.backend);
                assert_eq!(refused.is_none(), runs, "{refused:?}");
            } else {
                assert_eq!(refused.as_deref(), super::platform_refusal(id, || false));
            }
        }
        assert_eq!(super::platform_refusal("qwen3.8-27b", || panic!("no other model asks for the device")), None);
    }

    #[test]
    fn unified_memory_is_advisory_but_compute_requirements_still_apply() {
        let mut unified = gpu(Some(1), None);
        unified.unified = true;
        let mut model = spec("testpattern", true, Some(90.0));
        model.min_vram_gb = Some(90.0);
        assert!(model_availability(&model, &unified, 2048).is_ok());
        assert!(super::check_gpu_requirements(&model.id, Some(90.0), None, &unified).is_ok());
        let error = super::check_gpu_requirements(&model.id, Some(90.0), Some(8.9), &unified)
            .expect_err("unified memory must not bypass a CUDA requirement");
        assert!(error.contains("compute capability"), "{error}");
        unified.compute_cap = Some(8.0);
        assert!(super::check_gpu_requirements(&model.id, None, Some(8.9), &unified).is_err());
    }

    #[test]
    fn sample_kit_is_downloadable_but_not_runnable() {
        match create_backend(&spec("sample-kit", true, Some(0.0))) {
            Err(AssetAiError::Unavailable(message)) => {
                assert_eq!(message, "sample-kit is a sample bank, not a model")
            }
            Err(error) => panic!("wrong sample-kit error: {error}"),
            Ok(_) => panic!("sample-kit unexpectedly created a runnable backend"),
        }
    }

    #[cfg(feature = "indextts")]
    #[test]
    fn indextts_is_advertised_when_its_backend_is_compiled() {
        assert!(backend_compiled("indextts"));
    }

    #[cfg(not(feature = "indextts"))]
    #[test]
    fn indextts_is_not_advertised_without_its_backend_feature() {
        assert!(!backend_compiled("indextts"));
    }

    #[test]
    fn availability_applies_total_vram_and_reserve_at_the_exact_boundary() {
        let model = spec("testpattern", true, Some(10.0));
        assert!(model_availability(&model, &gpu(Some(12 * 1024), None), 2 * 1024).is_ok());

        let reason = model_availability(&model, &gpu(Some(12 * 1024 - 1), None), 2 * 1024)
            .expect_err("one MB below the required budget must be unavailable");
        assert!(reason.contains("12288 MB"), "got: {reason}");
        assert!(reason.contains("12287 MB"), "got: {reason}");

        // Development machines without a VRAM probe retain the previous
        // behavior: absence of evidence is not a fabricated hard limit.
        assert!(model_availability(&model, &GpuInfo::default(), 2 * 1024).is_ok());
    }

    #[test]
    fn declared_gpu_requirements_fail_closed_at_exact_boundaries() {
        let mut model = spec("testpattern", true, Some(20.0));
        model.min_vram_gb = Some(22.0);
        model.min_compute_cap = Some(8.9);

        assert!(model_availability(
            &model,
            &gpu(Some(22 * 1024), Some(8.9)),
            2 * 1024
        )
        .is_ok());

        let unknown = model_availability(&model, &GpuInfo::default(), 2 * 1024)
            .expect_err("declared requirements must reject unknown hardware");
        assert!(unknown.contains("GPU is unknown"), "got: {unknown}");

        let low_vram = model_availability(
            &model,
            &gpu(Some(22 * 1024 - 1), Some(8.9)),
            2 * 1024,
        )
        .expect_err("one MB below the hard VRAM minimum must reject");
        assert!(low_vram.contains("requires >= 22 GB VRAM"), "got: {low_vram}");

        let low_cap = model_availability(
            &model,
            &gpu(Some(22 * 1024), Some(8.899)),
            2 * 1024,
        )
        .expect_err("compute capability below the minimum must reject");
        assert!(low_cap.contains("capability >= 8.9"), "got: {low_cap}");

        let missing_cap = model_availability(
            &model,
            &gpu(Some(22 * 1024), None),
            2 * 1024,
        )
        .expect_err("an unknown required compute capability must reject");
        assert!(missing_cap.contains("GPU is unknown"), "got: {missing_cap}");
    }

    #[test]
    fn qwen4_and_minimax_m3_vram_tiers_admit_metal_makepados_and_reject_undersized_discrete_gpus() {
        let registry = crate::registry::Registry::embedded().unwrap();
        let unified_high_mem = GpuInfo {
            name: Some("Unified GPU".into()),
            vram_free_mb: Some(200 * 1024),
            vram_total_mb: Some(256 * 1024),
            unified: true,
            compute_cap: None,
        };
        let gpu_96g = gpu(Some(96 * 1024), Some(12.0));
        let gpu_32g = gpu(Some(32 * 1024), Some(12.0));
        let gpu_24g = gpu(Some(24 * 1024), Some(8.9));
        let gpu_16g = gpu(Some(16 * 1024), Some(8.9));

        for id in [
            "qwen4-35b-a3b-q8",
            "qwen4-35b-a3b-fp8",
            "qwen4-35b-a3b-q4",
            "qwen4-35b-a3b-iq4xs",
            "qwen4-35b-a3b-vision",
            "minimax-m3-iq4xs",
            "minimax-m3-iq3s",
        ] {
            let spec = registry.find(id).unwrap();
            assert!(
                super::check_gpu_requirements(&spec.id, spec.min_vram_gb, spec.min_compute_cap, &unified_high_mem).is_ok(),
                "{id} must be admitted on a high-VRAM unified Metal host"
            );
        }

        // 96 GB discrete/MakepadOS GPU runs all Qwen4 tiers but not 200+ GB single-card MiniMax-M3.
        for id in ["qwen4-35b-a3b-q8", "qwen4-35b-a3b-fp8", "qwen4-35b-a3b-q4", "qwen4-35b-a3b-iq4xs", "qwen4-35b-a3b-vision"] {
            let spec = registry.find(id).unwrap();
            assert!(super::check_gpu_requirements(&spec.id, spec.min_vram_gb, spec.min_compute_cap, &gpu_96g).is_ok(), "{id}");
        }
        for id in ["minimax-m3-iq4xs", "minimax-m3-iq3s"] {
            let spec = registry.find(id).unwrap();
            assert!(super::check_gpu_requirements(&spec.id, spec.min_vram_gb, spec.min_compute_cap, &gpu_96g).is_err(), "{id}");
        }

        // 32 GB GPU runs Q4 / IQ4_XS / vision, rejects Q8 / FP8.
        assert!(super::check_gpu_requirements("qwen4-35b-a3b-q8", registry.find("qwen4-35b-a3b-q8").unwrap().min_vram_gb, None, &gpu_32g).is_err());
        assert!(super::check_gpu_requirements("qwen4-35b-a3b-q4", registry.find("qwen4-35b-a3b-q4").unwrap().min_vram_gb, None, &gpu_32g).is_ok());

        // 24 GB GPU runs IQ4_XS / vision, rejects Q4 / Q8.
        assert!(super::check_gpu_requirements("qwen4-35b-a3b-q4", registry.find("qwen4-35b-a3b-q4").unwrap().min_vram_gb, None, &gpu_24g).is_err());
        assert!(super::check_gpu_requirements("qwen4-35b-a3b-iq4xs", registry.find("qwen4-35b-a3b-iq4xs").unwrap().min_vram_gb, None, &gpu_24g).is_ok());

        // 16 GB discrete GPU rejects IQ4_XS.
        assert!(super::check_gpu_requirements("qwen4-35b-a3b-iq4xs", registry.find("qwen4-35b-a3b-iq4xs").unwrap().min_vram_gb, None, &gpu_16g).is_err());
    }

    #[test]
    fn availability_reason_precedence_is_stable() {
        let disabled = spec("not-a-backend", false, Some(100.0));
        let reason = model_availability(&disabled, &gpu(Some(1), None), 2 * 1024).unwrap_err();
        assert_eq!(reason, "disabled in registry");

        let missing = spec("not-a-backend", true, Some(100.0));
        let reason = model_availability(&missing, &gpu(Some(1), None), 2 * 1024).unwrap_err();
        assert!(reason.contains("not compiled"), "got: {reason}");
    }

    #[cfg(not(feature = "python-backends"))]
    #[test]
    fn python_backends_are_neither_advertised_provisioned_nor_constructible() {
        for name in ["flashworld", "depth", "rig-oracle", "motion-oracle"] {
            assert!(!backend_compiled(name), "{name}");
            assert!(!backend_provisioned(name), "{name}");
            let error = match create_backend(&spec(name, true, None)) {
                Ok(_) => panic!("{name} unexpectedly constructed"),
                Err(error) => error,
            };
            assert!(
                matches!(error, AssetAiError::Unavailable(ref message) if message.contains("python-backends")),
                "{name}: {error}"
            );
        }
    }

    #[cfg(feature = "python-backends")]
    #[test]
    fn python_backends_are_compiled_and_constructible_when_opted_in() {
        for name in [
            "flashworld",
            "music3",
            "depth",
            "rig-oracle",
            "motion-oracle",
        ] {
            assert!(backend_compiled(name), "{name}");
            assert!(create_backend(&spec(name, true, None)).is_ok(), "{name}");
        }
    }

    // -- LoRA plumbing ----------------------------------------------------

    use super::{list_loras, lora_dir, resolve_loras, validate_loras_for_backend, GenerateParams};
    use crate::protocol::{GenerateRequestJson, LoraRefJson};
    use makepad_micro_serde::{DeJson, SerJson};

    fn scratch_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "makepad-asset-ai-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn request_with_loras(loras: Option<Vec<LoraRefJson>>) -> GenerateRequestJson {
        let mut request =
            GenerateRequestJson::deserialize_json(r#"{"model":"flux1-dev"}"#).unwrap();
        request.loras = loras;
        request
    }

    #[test]
    fn lists_and_resolves_the_lora_drop_box() {
        let cache = scratch_dir("loras");
        let dir = lora_dir(&cache);
        // Nothing dropped in yet: lists empty, never errors.
        assert!(list_loras(&dir).is_empty());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("zebra.safetensors"), b"xx").unwrap();
        std::fs::write(dir.join("apple.safetensors"), b"xxxx").unwrap();
        std::fs::write(dir.join("notes.txt"), b"ignored").unwrap();
        assert_eq!(
            list_loras(&dir),
            vec![("apple".to_string(), 4u64), ("zebra".to_string(), 2)]
        );

        // Both spellings resolve; strengths ride through in request order.
        let resolved = resolve_loras(
            &dir,
            &[
                ("apple".to_string(), 0.5),
                ("zebra.safetensors".to_string(), 1.0),
            ],
        )
        .unwrap();
        assert_eq!(resolved.len(), 2);
        assert_eq!(resolved[0].1, dir.join("apple.safetensors"));
        assert_eq!(resolved[0].2, 0.5);
        assert_eq!(resolved[1].1, dir.join("zebra.safetensors"));

        // A typo names what IS available so it is fixable in one round trip.
        let error = resolve_loras(&dir, &[("aple".to_string(), 1.0)]).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("apple"), "{message}");
        assert!(message.contains("zebra"), "{message}");

        // Empty request never touches the filesystem.
        assert!(resolve_loras(&cache.join("nope"), &[]).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&cache);
    }

    #[test]
    fn generate_request_round_trips_loras_and_validates_them() {
        let json = r#"{"model":"flux1-dev","prompt":"a fox",
            "loras":[{"name":"frosting","strength":0.8},{"name":"detail.safetensors"}]}"#;
        let request = GenerateRequestJson::deserialize_json(json).unwrap();
        let params = GenerateParams::from_request(&request).unwrap();
        assert_eq!(
            params.loras,
            vec![
                ("frosting".to_string(), 0.8f32),
                ("detail.safetensors".to_string(), 1.0),
            ]
        );

        // Round-trips through our own serializer unchanged.
        let reparsed =
            GenerateRequestJson::deserialize_json(&request.serialize_json()).unwrap();
        assert_eq!(
            GenerateParams::from_request(&reparsed).unwrap().loras,
            params.loras
        );

        // Absent field = no adapters (and every older client stays valid).
        let plain = GenerateRequestJson::deserialize_json(r#"{"model":"flux1-dev"}"#).unwrap();
        assert!(GenerateParams::from_request(&plain).unwrap().loras.is_empty());
    }

    #[test]
    fn lora_requests_are_screened_before_they_reach_a_backend() {
        let bad_names = ["", "../secrets", "sub/dir", "a\\b", ".hidden"];
        for name in bad_names {
            let request = request_with_loras(Some(vec![LoraRefJson {
                name: name.to_string(),
                strength: None,
            }]));
            assert!(
                GenerateParams::from_request(&request).is_err(),
                "name {name:?} must be refused"
            );
        }

        // Duplicates, over-long lists and non-finite strengths refuse.
        let duplicate = request_with_loras(Some(vec![
            LoraRefJson { name: "a".into(), strength: None },
            LoraRefJson { name: "a".into(), strength: Some(0.5) },
        ]));
        assert!(GenerateParams::from_request(&duplicate).is_err());

        let too_many = request_with_loras(Some(
            (0..super::MAX_LORAS + 1)
                .map(|i| LoraRefJson {
                    name: format!("a{i}"),
                    strength: None,
                })
                .collect(),
        ));
        assert!(GenerateParams::from_request(&too_many).is_err());

        let nan = request_with_loras(Some(vec![LoraRefJson {
            name: "a".into(),
            strength: Some(f64::NAN),
        }]));
        assert!(GenerateParams::from_request(&nan).is_err());

        // Strength is clamped, not rejected, inside a sane band.
        let hot = request_with_loras(Some(vec![LoraRefJson {
            name: "a".into(),
            strength: Some(99.0),
        }]));
        assert_eq!(
            GenerateParams::from_request(&hot).unwrap().loras,
            vec![("a".to_string(), 4.0f32)]
        );
    }

    #[test]
    fn only_the_flux_backend_accepts_loras() {
        let loras = vec![("frosting".to_string(), 1.0f32)];
        assert!(validate_loras_for_backend("flux", &loras).is_ok());
        // No adapters requested: every backend is fine.
        for backend in ["flux", "flux2", "trellis", "h3", "fast", "testpattern"] {
            assert!(validate_loras_for_backend(backend, &[]).is_ok(), "{backend}");
        }
        // Adapters requested on a backend that cannot apply them: refused,
        // and the message names both the backend and the adapters.
        for backend in ["flux2", "trellis", "h3", "fast", "testpattern", "llm"] {
            let error = validate_loras_for_backend(backend, &loras)
                .expect_err("{backend} must refuse loras");
            let message = error.to_string();
            assert!(message.contains(backend), "{message}");
            assert!(message.contains("frosting"), "{message}");
        }
    }
}
