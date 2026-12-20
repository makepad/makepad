//! Magenta RealTime 3 (`mrt3`): live full-duplex accompaniment (`POST /realtime`, an audio
//! session: 1920-pair 48 kHz stereo frames in and out, see `crate::realtime_audio`) and offline
//! audio-to-audio accompaniment (`POST /generate`: a WAV / MP3 / FLAC / Ogg Vorbis clip on
//! `input_b64`, or none for autonomous music, to a 48 kHz stereo WAV), on the pure-Rust engine
//! `makepad_ai_music::mrt3`.
//!
//! `mrt3-test` is the crate-internal synthetic tier (`Mrt3Config::tiny_test()` weights made in
//! memory from [`MRT3_TEST_WEIGHT_SEED`], no files, deterministic CPU): the service's own tests
//! drive the whole wire with it. It is never in the registry.

use crate::backend::{
    merge_audio_fields, validate_audio_open_fields, ArtifactData, BackendCtx, CancelToken, ContentBackend,
    GenerateParams, LiveAudioConfig, LiveAudioIn, LiveAudioOut, LiveMediaKind, ProgressSink,
};
use crate::error::AssetAiError;
use crate::resample::{quantize_i16, resampled_len, ChannelResampler};
use makepad_ai_music::mrt3::pipeline::{
    reserve_offline, Mrt3Pipeline, Mrt3StreamSession, MusicCoCaAttachStatus,
};
use makepad_ai_music::mrt3::style::style_input_from_prompt;
use makepad_ai_music::mrt3::{
    Mrt3Config, Mrt3Control, Mrt3ExecMode, Mrt3MirrorConfig, Mrt3Role, Mrt3StepOutput, Mrt3WeightPrecision, StyleInput,
    MRT3_CAUSAL_OFFSET_FRAMES, MRT3_FRAME_SAMPLES, MRT3_PIPELINE_DELAY_FRAMES, MRT3_SAMPLE_RATE,
};
use makepad_ai_music::DiffusionError;
use makepad_micro_serde::*;
use std::path::{Path, PathBuf};

/// The synthetic tier's weight seed. A test that needs the tier's own silence tokens builds the
/// same pipeline: `Mrt3Pipeline::from_synthetic_test(Mrt3Config::tiny_test(), F32, MRT3_TEST_WEIGHT_SEED)`.
pub const MRT3_TEST_WEIGHT_SEED: u64 = 0x4d52_5433;
/// Picks the native tier's weight precision when it loads: `f32`, `bf16` or `q8_0` (default,
/// ~2.6 GB resident). Parity audits set it; it is read at every load, never per session.
pub const PRECISION_ENV: &str = "MAKEPAD_MRT3_PRECISION";
/// Autonomous `/generate` length when the request names none.
const DEFAULT_SECONDS: f64 = 10.0;
const FRAME_MS: f64 = 40.0;
/// The STFT/iSTFT overlap tail (one 480-sample hop).
const ISTFT_OLA_MS: f64 = 10.0;
/// Stereo pairs a 16-bit stereo WAV holds: its RIFF size field (36 + 4 bytes a pair) is a u32
/// (about 6.2 hours at 48 kHz).
const MAX_WAV_PAIRS: u64 = (u32::MAX as u64 - 36) / 4;
/// Output samples resampled between cancellation checks.
const RESAMPLE_PIECE: u64 = 1 << 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Native,
    SyntheticTest,
}

pub struct Mrt3Backend {
    model_id: String,
    mode: Mode,
    /// Native: (checkpoint, SpectroStream encoder) the pipeline was loaded from.
    paths: Option<(PathBuf, PathBuf)>,
    precision: Option<Mrt3WeightPrecision>,
    pipeline: Option<Mrt3Pipeline>,
    /// The running live session's model stream. Dropped before `pipeline` on unload, so the
    /// last `Arc` of the weights goes with the pipeline and its owner retires cleanly.
    active_session: Option<Mrt3StreamSession>,
}

impl Mrt3Backend {
    /// The registry's `mrt3` backend. Cheap: no I/O until `ensure_loaded`.
    pub fn new_native(model_id: &str) -> Self {
        Self::new(model_id, Mode::Native)
    }

    /// The crate-internal `mrt3-test` tier. Cheap: the weights are made at `ensure_loaded`.
    pub fn new_synthetic_test(model_id: &str) -> Self {
        Self::new(model_id, Mode::SyntheticTest)
    }

    fn new(model_id: &str, mode: Mode) -> Self {
        Self { model_id: model_id.to_string(), mode, paths: None, precision: None, pipeline: None, active_session: None }
    }

    fn pipeline(&self) -> Result<&Mrt3Pipeline, AssetAiError> {
        self.pipeline
            .as_ref()
            .ok_or_else(|| AssetAiError::Backend(format!("{} used before ensure_loaded", self.model_id)))
    }
}

/// Local-only optional MusicCoCa asset directory derived from the verified base MRT3 files:
/// `<root>/resources/musiccoca` (sibling to `resources/spectrostream/` or `checkpoints/`).
fn optional_musiccoca_dir(checkpoint: &Path, encoder: &Path) -> Option<PathBuf> {
    if let Some(enc_dir) = encoder.parent() {
        if enc_dir.file_name() == Some(std::ffi::OsStr::new("spectrostream")) {
            if let Some(resources) = enc_dir.parent() {
                let candidate = resources.join("musiccoca");
                if candidate.exists() {
                    return Some(candidate);
                }
            }
        }
    }
    checkpoint
        .parent()
        .and_then(Path::parent)
        .map(|root| root.join("resources").join("musiccoca"))
}

/// Attaches optional on-disk MusicCoCa assets when present. Never downloads files and never fails
/// model startup: missing directories are silent, and incomplete/malformed bundles log a warning
/// and leave the default conditioner active.
fn attach_optional_musiccoca(
    pipeline: &mut Mrt3Pipeline,
    dir: &Path,
    progress: &mut dyn FnMut(&str, f64),
) -> MusicCoCaAttachStatus {
    let status = pipeline.try_attach_musiccoca_dir(dir);
    match &status {
        MusicCoCaAttachStatus::Attached { has_audio_encoder } => {
            let msg = if *has_audio_encoder {
                "mrt3 musiccoca text+audio style encoder ready"
            } else {
                "mrt3 musiccoca text style encoder ready"
            };
            progress(msg, 0.99);
        }
        MusicCoCaAttachStatus::NotPresent => {}
        MusicCoCaAttachStatus::FallbackWarning(msg) => {
            eprintln!("MRT3: {msg}");
            progress(msg, 0.99);
        }
    }
    status
}

/// `f32` | `bf16` | `q8_0` (also `q8`); empty means the default.
fn parse_precision(text: &str) -> Option<Mrt3WeightPrecision> {
    match text.trim().to_ascii_lowercase().as_str() {
        "" | "q8_0" | "q8" => Some(Mrt3WeightPrecision::Q8_0),
        "bf16" => Some(Mrt3WeightPrecision::Bf16),
        "f32" => Some(Mrt3WeightPrecision::F32),
        _ => None,
    }
}

/// The native tier's load precision from [`PRECISION_ENV`] (unset: Q8_0). A value it does not
/// know fails the load rather than quietly loading something else.
fn native_precision() -> Result<Mrt3WeightPrecision, AssetAiError> {
    match std::env::var(PRECISION_ENV) {
        Err(std::env::VarError::NotPresent) => Ok(Mrt3WeightPrecision::Q8_0),
        Ok(text) => parse_precision(&text).ok_or_else(|| {
            AssetAiError::Backend(format!("{PRECISION_ENV}={text:?}: expected f32, bf16 or q8_0"))
        }),
        Err(err) => Err(AssetAiError::Backend(format!("{PRECISION_ENV}: {err}"))),
    }
}

/// `DiffusionError` -> `AssetAiError`. Cancellation stays cancellation; a weight read stopped at
/// the host-memory floor keeps its `host-memory:` words as an unavailability (the server turns it
/// into the refusal that moves a routed job to a box with the memory); the rest is the backend's.
fn map_err(context: &str, err: DiffusionError) -> AssetAiError {
    if matches!(err, DiffusionError::Cancelled) {
        return AssetAiError::Cancelled;
    }
    let text = err.to_string();
    match text.find("host-memory:") {
        Some(at) => AssetAiError::Unavailable(text[at..].to_string()),
        None => AssetAiError::Backend(format!("{context}: {text}")),
    }
}

/// The engine's controls from the hub's plain ones (already validated and clamped by
/// `validate_audio_open_fields` / `merge_audio_fields`). Style: tokens, then an embedding, then
/// a prompt (`"tokens:..."`, a preset name or `"masked"`); none is masked.
fn control_of(cfg: &LiveAudioConfig) -> Mrt3Control {
    let style = if let Some(tokens) = cfg.style_tokens {
        StyleInput::Tokens(tokens)
    } else if let Some(embedding) = cfg.style_embedding.as_ref() {
        StyleInput::Embedding768(embedding.clone())
    } else if let Some(prompt) = cfg.style_prompt.as_deref() {
        style_input_from_prompt(prompt)
    } else {
        StyleInput::Masked
    };
    Mrt3Control {
        role: Mrt3Role::parse(&cfg.role).unwrap_or_default(),
        style,
        cfg_musiccoca: cfg.cfg_musiccoca,
        cfg_audio: cfg.cfg_audio,
        cfg_role: cfg.cfg_role,
        mirror: Mrt3MirrorConfig {
            enabled: cfg.mirror_enabled,
            coarse_style: cfg.mirror_coarse_style,
            fine_style: cfg.mirror_fine_style,
            cutoff: cfg.mirror_cutoff,
        },
        temperature: cfg.temperature,
        top_k: cfg.top_k as usize,
        dad_alpha: cfg.dad_alpha,
        offset_ms: cfg.offset_ms,
        forced_silence: cfg.forced_silence,
    }
}

/// The per-frame `aux` packet of a live session: the engine's stage times, the queue and
/// latency facts, and the frame's output tokens.
#[derive(SerJson)]
struct Mrt3AuxJson {
    encode_ms: f64,
    depthformer_ms: f64,
    decode_ms: f64,
    total_ms: f64,
    buffered_in_ms: f64,
    offset_ms: f64,
    encoder_primed: bool,
    decoder_primed: bool,
    model_causal_offset_ms: f64,
    algorithmic_delay_ms: f64,
    istft_ola_ms: f64,
    dropped: u64,
    overruns: u64,
    forced_silence: bool,
    role: String,
    output_tokens: Vec<u16>,
    style_warning: Option<String>,
}

fn aux_json(out: &Mrt3StepOutput, frame: &LiveAudioIn<'_>) -> String {
    let cfg = &frame.config.audio;
    let primed = out.encoder_primed && out.decoder_primed;
    Mrt3AuxJson {
        encode_ms: out.timings.encode_ms,
        depthformer_ms: out.timings.depthformer_ms,
        decode_ms: out.timings.decode_ms,
        total_ms: out.timings.total_ms,
        buffered_in_ms: frame.buffered_in_ms,
        offset_ms: f64::from(cfg.offset_ms),
        encoder_primed: out.encoder_primed,
        decoder_primed: out.decoder_primed,
        model_causal_offset_ms: MRT3_CAUSAL_OFFSET_FRAMES as f64 * FRAME_MS,
        algorithmic_delay_ms: if primed { MRT3_PIPELINE_DELAY_FRAMES as f64 * FRAME_MS } else { 0.0 },
        istft_ola_ms: ISTFT_OLA_MS,
        dropped: frame.dropped_frames,
        overruns: frame.overruns,
        forced_silence: cfg.forced_silence,
        role: cfg.role.clone(),
        output_tokens: out.output_tokens.to_vec(),
        style_warning: out.style_warning.clone(),
    }
    .serialize_json()
}

/// An audio file as interleaved 48 kHz stereo, through `makepad_audio_decode` (WAV of every
/// format it knows, `WAVE_FORMAT_EXTENSIBLE` float and integer included; MP3, FLAC, Ogg Vorbis;
/// its own library-sized decode bound). Mono duplicates, a third channel and up are left out.
/// The 48 kHz length is checked (one WAV must hold the result) and reserved against the
/// host-memory floor before it is allocated; another rate resamples in pieces straight from the
/// decoded frames, with cancellation checked between them.
fn decode_input(bytes: &[u8], cancel: &CancelToken) -> Result<Vec<f32>, AssetAiError> {
    cancel.check()?;
    let format = makepad_audio_decode::sniff(bytes).ok_or_else(|| {
        AssetAiError::Params("mrt3 input is not audio this service decodes; send WAV, MP3, FLAC or Ogg Vorbis on input_b64".to_string())
    })?;
    let audio = makepad_audio_decode::decode_audio_limited(bytes, format, makepad_audio_decode::Limits::default())
        .map_err(|e| AssetAiError::Params(format!("mrt3 input: {e}")))?;
    cancel.check()?;
    let (channels, frames, rate) = (usize::from(audio.channels), audio.frames(), audio.rate);
    let pairs = if channels == 0 || rate == 0 { 0 } else { resampled_len(frames, rate, MRT3_SAMPLE_RATE).unwrap_or(u64::MAX) };
    if pairs == 0 {
        return Err(AssetAiError::Params("mrt3 input holds no audio".to_string()));
    }
    if pairs > MAX_WAV_PAIRS {
        return Err(AssetAiError::Params(format!(
            "mrt3 input: {:.0} s at 48 kHz is longer than one WAV holds ({:.0} s)",
            pairs as f64 / f64::from(MRT3_SAMPLE_RATE),
            MAX_WAV_PAIRS as f64 / f64::from(MRT3_SAMPLE_RATE)
        )));
    }
    let pairs = usize::try_from(pairs).map_err(|_| AssetAiError::Params("mrt3 input is too long for this host".to_string()))?;
    let samples = pairs.checked_mul(2).ok_or_else(|| AssetAiError::Params("mrt3 input is too long for this host".to_string()))?;
    let mut pcm = Vec::new();
    reserve_offline(&mut pcm, samples, "mrt3 input at 48 kHz").map_err(|e| map_err("mrt3 input", e))?;
    let src = &audio.pcm_interleaved_f32;
    let right = usize::from(channels > 1);
    if rate == MRT3_SAMPLE_RATE {
        pcm.extend(src.chunks_exact(channels).flat_map(|frame| [frame[0], frame[right]]));
    } else {
        pcm.resize(samples, 0.0);
        let resampler = ChannelResampler::new(frames, rate, MRT3_SAMPLE_RATE);
        let mut piece = Vec::with_capacity(RESAMPLE_PIECE as usize);
        for (side, offset) in [(0, 0), (1, right)].into_iter().take(1 + right) {
            for start in (0..pairs as u64).step_by(RESAMPLE_PIECE as usize) {
                cancel.check()?;
                piece.clear();
                resampler.process(src, channels, offset, start..start + RESAMPLE_PIECE, &mut piece);
                for (pair, v) in pcm[start as usize * 2..].chunks_exact_mut(2).zip(&piece) {
                    pair[side] = *v;
                }
            }
        }
        if right == 0 {
            pcm.chunks_exact_mut(2).for_each(|pair| pair[1] = pair[0]);
        }
    }
    if pcm.iter().any(|v| !v.is_finite()) {
        return Err(AssetAiError::Params("mrt3 input holds non-finite samples".to_string()));
    }
    Ok(pcm)
}

/// The autonomous `/generate` length in stereo pairs: `seconds` as requested (unclamped:
/// `GenerateParams::requested_seconds`), 10 s without one, at least one 40 ms frame, and no more
/// than one WAV holds.
fn autonomous_pairs(seconds: Option<f64>) -> Result<usize, AssetAiError> {
    let seconds = seconds.unwrap_or(DEFAULT_SECONDS);
    if !seconds.is_finite() || seconds <= 0.0 {
        return Err(AssetAiError::Params(format!("mrt3: seconds {seconds} is not a length; send more than 0")));
    }
    let pairs = (seconds * f64::from(MRT3_SAMPLE_RATE)).round();
    if pairs > MAX_WAV_PAIRS as f64 {
        return Err(AssetAiError::Params(format!(
            "mrt3: {seconds} s is longer than one WAV holds ({:.0} s at 48 kHz stereo)",
            MAX_WAV_PAIRS as f64 / f64::from(MRT3_SAMPLE_RATE)
        )));
    }
    Ok((pairs as usize).max(MRT3_FRAME_SAMPLES))
}

/// The 44-byte header of a 48 kHz stereo PCM16 WAV of `pairs` pairs (as `crate::wav` writes
/// it), refused when the RIFF size would not fit its u32.
fn wav_header(pairs: usize) -> Result<[u8; 44], AssetAiError> {
    let data_len = u32::try_from(pairs as u64 * 4)
        .ok()
        .filter(|len| len.checked_add(36).is_some())
        .ok_or_else(|| AssetAiError::Params(format!("mrt3: {pairs} stereo pairs are more than one WAV holds")))?;
    let (channels, bits): (u16, u16) = (2, 16);
    let block_align = channels * bits / 8;
    let mut header = [0u8; 44];
    let fields: [&[u8]; 13] = [
        b"RIFF",
        &(36 + data_len).to_le_bytes(),
        b"WAVEfmt ",
        &16u32.to_le_bytes(),
        &1u16.to_le_bytes(),
        &channels.to_le_bytes(),
        &MRT3_SAMPLE_RATE.to_le_bytes(),
        &(MRT3_SAMPLE_RATE * u32::from(block_align)).to_le_bytes(),
        &block_align.to_le_bytes(),
        &bits.to_le_bytes(),
        b"data",
        &data_len.to_le_bytes(),
        &[],
    ];
    let mut at = 0;
    for field in fields {
        header[at..at + field.len()].copy_from_slice(field);
        at += field.len();
    }
    Ok(header)
}

impl ContentBackend for Mrt3Backend {
    fn model_id(&self) -> &str {
        &self.model_id
    }

    fn ensure_loaded(&mut self, ctx: &mut BackendCtx) -> Result<(), AssetAiError> {
        match self.mode {
            Mode::SyntheticTest => {
                if self.pipeline.is_none() {
                    (ctx.progress)("mrt3-test synthetic weights", 0.5);
                    let mut pipeline = Mrt3Pipeline::from_synthetic_test(
                        Mrt3Config::tiny_test(),
                        Mrt3WeightPrecision::F32,
                        MRT3_TEST_WEIGHT_SEED,
                    )
                    .map_err(|e| map_err("mrt3-test weights", e))?;
                    // The synthetic tier proves the plumbing: deterministic, no GPU.
                    pipeline.exec = Mrt3ExecMode::CpuOnly;
                    self.pipeline = Some(pipeline);
                }
                Ok(())
            }
            Mode::Native => {
                ctx.ensure_files()?;
                let paths = (ctx.path_by_role("mrt3-checkpoint")?, ctx.path_by_role("spectrostream-encoder")?);
                let precision = native_precision()?;
                if self.paths.as_ref() != Some(&paths) || self.precision != Some(precision) {
                    self.unload()?;
                }
                if self.pipeline.is_none() {
                    ctx.cancel.check()?;
                    let mut pipeline = Mrt3Pipeline::load(&paths.0, &paths.1, precision, &mut |stage: &str, fraction: f64| {
                        (ctx.progress)(stage, fraction)
                    })
                    .map_err(|e| map_err("mrt3 load", e))?;
                    if let Some(dir) = optional_musiccoca_dir(&paths.0, &paths.1) {
                        attach_optional_musiccoca(&mut pipeline, &dir, ctx.progress);
                    }
                    (ctx.progress)("mrt3 compile GPU graphs", 1.0);
                    pipeline.prepare_device().map_err(|e| map_err("mrt3 compile GPU graphs", e))?;
                    self.pipeline = Some(pipeline);
                    self.paths = Some(paths);
                    self.precision = Some(precision);
                }
                Ok(())
            }
        }
    }

    fn is_resident(&self) -> bool {
        self.pipeline.is_some()
    }

    fn unload(&mut self) -> Result<(), AssetAiError> {
        // The session first: it holds an `Arc` of the weights, so the pipeline's is the last.
        self.active_session = None;
        self.pipeline = None;
        self.precision = None;
        Ok(())
    }

    /// Offline accompaniment of the clip on `input_b64` (output as long as the input, sample for
    /// sample), or autonomous music of `seconds` without one (as requested, not the wire's
    /// 0.5..300 s clamp: default 10, at least one 40 ms frame, at most one WAV's ~6.2 h);
    /// `accompaniment` carries the controls. One 48 kHz stereo PCM16 WAV.
    fn generate(
        &mut self,
        params: &GenerateParams,
        progress: ProgressSink,
        cancel: &CancelToken,
    ) -> Result<Vec<ArtifactData>, AssetAiError> {
        let pipeline = self.pipeline()?;
        let mut cfg = LiveAudioConfig::default();
        if let Some(update) = params.accompaniment.as_ref() {
            validate_audio_open_fields(update)?;
            merge_audio_fields(&mut cfg, update);
        }
        let control = control_of(&cfg);
        progress("decode input", 0.02);
        let input = if params.input_bytes.is_empty() { None } else { Some(decode_input(&params.input_bytes, cancel)?) };
        let pairs = match input.as_ref() {
            Some(pcm) => pcm.len() / 2,
            None => autonomous_pairs(params.requested_seconds)?,
        };
        let num_frames = pairs.div_ceil(MRT3_FRAME_SAMPLES);
        // The WAV is the run's one output buffer, sized and reserved up front, filled frame by
        // frame as the model makes them.
        let header = wav_header(pairs)?;
        let mut wav = Vec::new();
        let wav_len = pairs
            .checked_mul(4)
            .and_then(|data| data.checked_add(header.len()))
            .ok_or_else(|| AssetAiError::Params(format!("mrt3: a {pairs}-pair WAV is too large for this host")))?;
        reserve_offline(&mut wav, wav_len, "mrt3 output wav").map_err(|e| map_err("mrt3 output", e))?;
        wav.extend_from_slice(&header);
        cancel.yield_if_preempted()?;
        let mut hook = |done: usize, total: usize| -> makepad_ai_music::Result<()> {
            if cancel.yield_if_preempted().is_err() {
                return Err(DiffusionError::Cancelled);
            }
            progress(&format!("accompany {done}/{total}"), 0.05 + 0.9 * done as f64 / total as f64);
            Ok(())
        };
        let mut unwritten = pairs;
        let mut write = |frame: &[f32]| -> makepad_ai_music::Result<()> {
            let take = (frame.len() / 2).min(unwritten);
            for sample in &frame[..take * 2] {
                wav.extend_from_slice(&quantize_i16(*sample).to_le_bytes());
            }
            unwritten -= take;
            Ok(())
        };
        pipeline
            .generate_offline_into(input.as_deref(), num_frames, &control, params.seed, &mut hook, &mut write)
            .map_err(|e| map_err("mrt3 generate", e))?;
        cancel.check()?;
        progress("encode wav", 0.97);
        Ok(vec![ArtifactData { content_type: "audio/wav", ext: "wav", bytes: wav }])
    }

    fn live_supported(&self) -> bool {
        true
    }

    fn live_requires_image(&self) -> bool {
        false
    }

    fn live_media_kind(&self) -> LiveMediaKind {
        LiveMediaKind::Audio
    }

    /// One 40 ms step. Frame 0 of a session starts a new model stream (seeded from the session's
    /// seed); `reset` restarts it. The output is 1920 stereo pairs at 48 kHz, -6 dB, through the
    /// session's `offset_ms` delay line.
    fn live_audio_step(&mut self, frame: LiveAudioIn<'_>, cancel: &CancelToken) -> Result<LiveAudioOut, AssetAiError> {
        cancel.yield_if_preempted()?;
        if frame.sample_rate_hz != MRT3_SAMPLE_RATE {
            return Err(AssetAiError::Params(format!(
                "mrt3: live input is {} Hz, the model runs at {MRT3_SAMPLE_RATE} Hz",
                frame.sample_rate_hz
            )));
        }
        let seed = frame.config.seed;
        let pipeline = self
            .pipeline
            .as_ref()
            .ok_or_else(|| AssetAiError::Backend(format!("{} used before ensure_loaded", self.model_id)))?;
        match self.active_session.as_mut() {
            Some(session) if frame.frame_index > 0 => {
                if frame.reset {
                    session.reset(seed);
                }
            }
            _ => self.active_session = Some(pipeline.new_session(seed).map_err(|e| map_err("mrt3 session", e))?),
        }
        let session = self.active_session.as_mut().unwrap();
        let out = session
            .step_frame(frame.pcm_stereo, &control_of(&frame.config.audio))
            .map_err(|e| map_err("mrt3 step", e))?;
        let aux = aux_json(&out, &frame);
        Ok(LiveAudioOut {
            pcm_stereo: out.pcm_stereo,
            sample_rate_hz: MRT3_SAMPLE_RATE,
            aux_json: Some(aux),
            model_ms: out.timings.total_ms,
            encode_ms: out.timings.encode_ms,
            transformer_ms: out.timings.depthformer_ms,
            decode_ms: out.timings.decode_ms,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mrt3_backend_precision_errors_and_control_mapping() {
        assert_eq!(parse_precision(""), Some(Mrt3WeightPrecision::Q8_0), "default q8_0");
        assert_eq!(parse_precision(" BF16 "), Some(Mrt3WeightPrecision::Bf16));
        assert_eq!(parse_precision("f32"), Some(Mrt3WeightPrecision::F32));
        assert_eq!(parse_precision("f16"), None);

        let floor = DiffusionError::model("host-memory: reading 9 GB would leave 1 GB free; drops what it had read");
        let mapped = map_err("mrt3 load", floor);
        assert!(matches!(&mapped, AssetAiError::Unavailable(m) if m.starts_with("host-memory:")), "{mapped:?}");
        assert!(mapped.to_string().starts_with("model unavailable: host-memory:"), "routing reads this prefix");
        assert!(matches!(map_err("x", DiffusionError::Cancelled), AssetAiError::Cancelled));
        assert!(matches!(map_err("x", DiffusionError::model("boom")), AssetAiError::Backend(m) if m.contains("boom")));

        let mut cfg = LiveAudioConfig::default();
        let default = control_of(&cfg);
        assert_eq!(default, Mrt3Control::default(), "hub defaults are the engine defaults");
        cfg.role = "bass+drums".to_string();
        cfg.style_prompt = Some("tokens:1,2,3,4,5,6,7,8,9,10,11,-1".to_string());
        cfg.mirror_enabled = true;
        cfg.mirror_cutoff = 2.5;
        cfg.top_k = 0;
        let control = control_of(&cfg);
        assert_eq!(control.role, Mrt3Role::BassDrums);
        assert_eq!(control.style, StyleInput::Tokens([1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, -1]));
        assert_eq!((control.mirror.enabled, control.mirror.cutoff, control.top_k), (true, 2.5, 0));
        cfg.style_tokens = Some([5; 12]);
        assert_eq!(control_of(&cfg).style, StyleInput::Tokens([5; 12]), "tokens outrank a prompt");

        let backend = Mrt3Backend::new_native("mrt3-base");
        assert!(backend.live_supported() && !backend.live_requires_image() && !backend.is_resident());
        assert_eq!(backend.live_media_kind(), LiveMediaKind::Audio);
    }

    /// A 32-bit float WAV, plain (format 3) or `WAVE_FORMAT_EXTENSIBLE` with the IEEE-float
    /// subtype GUID, written byte by byte here (not by a decoder under test).
    fn float_wav(rate: u32, channels: u16, samples: &[f32], extensible: bool) -> Vec<u8> {
        let data: Vec<u8> = samples.iter().flat_map(|v| v.to_le_bytes()).collect();
        let fmt_len: u32 = if extensible { 40 } else { 16 };
        let block = u32::from(channels) * 4;
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(4 + 8 + fmt_len + 8 + data.len() as u32).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&fmt_len.to_le_bytes());
        out.extend_from_slice(&(if extensible { 0xFFFEu16 } else { 3 }).to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&rate.to_le_bytes());
        out.extend_from_slice(&(rate * block).to_le_bytes());
        out.extend_from_slice(&(block as u16).to_le_bytes());
        out.extend_from_slice(&32u16.to_le_bytes());
        if extensible {
            out.extend_from_slice(&22u16.to_le_bytes()); // cbSize
            out.extend_from_slice(&32u16.to_le_bytes()); // valid bits
            out.extend_from_slice(&3u32.to_le_bytes()); // front left | front right
            // KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: 00000003-0000-0010-8000-00aa00389b71
            out.extend_from_slice(&[3, 0, 0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xAA, 0, 0x38, 0x9B, 0x71]);
        }
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&data);
        out
    }

    #[test]
    fn mrt3_input_decodes_float_wavs_exactly_and_resamples_in_pieces() {
        let cancel = CancelToken::new();
        // Extensible IEEE float: the samples come through exactly, sign and all.
        let samples = [0.5, -0.25, 0.75, -1.0, 0.125, -0.0625];
        assert_eq!(decode_input(&float_wav(48_000, 2, &samples, true), &cancel).unwrap(), samples);
        assert_eq!(decode_input(&float_wav(48_000, 2, &samples, false), &cancel).unwrap(), samples, "plain float");
        // Mono at 24 kHz: resampled in pieces (longer than one), equal to the whole-channel
        // resampler, duplicated to both sides.
        let mono: Vec<f32> = (0..40_000).map(|n| 0.4 * (n as f32 * 0.031).sin()).collect();
        let pcm = decode_input(&float_wav(24_000, 1, &mono, true), &cancel).unwrap();
        let whole = crate::resample::resample_channel(&mono, 24_000, 48_000);
        assert_eq!(pcm.len(), 2 * whole.len());
        assert!(whole.len() as u64 > RESAMPLE_PIECE, "more than one piece");
        assert!(pcm.chunks_exact(2).zip(&whole).all(|(pair, v)| pair[0] == *v && pair[1] == *v), "pieces equal the whole");
        // Stereo at 24 kHz keeps its sides apart.
        let stereo: Vec<f32> = mono[..2000].iter().flat_map(|v| [*v, -*v]).collect();
        let pcm = decode_input(&float_wav(24_000, 2, &stereo, true), &cancel).unwrap();
        assert!(pcm.chunks_exact(2).all(|pair| pair[1] == -pair[0]));
        // A cancelled job stops before resampling.
        let cancelled = CancelToken::new();
        cancelled.cancel();
        assert!(matches!(decode_input(&float_wav(24_000, 1, &mono, true), &cancelled), Err(AssetAiError::Cancelled)));
        assert!(matches!(decode_input(b"not audio", &cancel), Err(AssetAiError::Params(_))));
    }

    #[test]
    fn mrt3_offline_length_is_as_requested_within_one_wav() {
        assert_eq!(autonomous_pairs(Some(0.04)).unwrap(), 1920, "40 ms is one frame, not the wire's 0.5 s");
        assert_eq!(autonomous_pairs(Some(0.001)).unwrap(), 1920, "at least one frame");
        assert_eq!(autonomous_pairs(None).unwrap(), 480_000, "10 s default");
        assert_eq!(autonomous_pairs(Some(400.0)).unwrap(), 19_200_000, "no 300 s cap");
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY, 1e9] {
            assert!(matches!(autonomous_pairs(Some(bad)), Err(AssetAiError::Params(_))), "{bad}");
        }
        // The request's own value reaches the backend: a non-finite length is refused, never
        // taken as "no length" (the 10 s default).
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 0.0, -1.0] {
            let request = crate::protocol::GenerateRequestJson { seconds: Some(bad), seed: Some(1), ..Default::default() };
            let params = GenerateParams::from_request(&request).unwrap();
            assert!(matches!(autonomous_pairs(params.requested_seconds), Err(AssetAiError::Params(_))), "request seconds {bad}");
        }
        let header = wav_header(MAX_WAV_PAIRS as usize).unwrap();
        assert_eq!(u32::from_le_bytes(header[4..8].try_into().unwrap()), u32::MAX - 3, "the largest RIFF size");
        assert!(matches!(wav_header(MAX_WAV_PAIRS as usize + 1), Err(AssetAiError::Params(_))));
        let three = crate::wav::encode_wav_pcm16_stereo(&[0.0; 3], &[0.0; 3], MRT3_SAMPLE_RATE);
        assert_eq!(wav_header(3).unwrap()[..], three[..44], "the header crate::wav writes");
    }

    #[test]
    fn mrt3_optional_musiccoca_discovery_and_graceful_fallback() {
        let base = std::env::temp_dir().join(format!(
            "makepad_mrt3_mc_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let ckpt = base.join("checkpoints").join("mrt3_base.safetensors");
        let enc = base.join("resources").join("spectrostream").join("encoder.safetensors");
        let expected_mc = base.join("resources").join("musiccoca");
        assert_eq!(optional_musiccoca_dir(&ckpt, &enc), Some(expected_mc.clone()));

        let mut pipeline = Mrt3Pipeline::from_synthetic_test(
            Mrt3Config::tiny_test(),
            Mrt3WeightPrecision::F32,
            MRT3_TEST_WEIGHT_SEED,
        )
        .unwrap();
        pipeline.exec = Mrt3ExecMode::CpuOnly;

        // 1. Absent directory -> NotPresent, zero error, default conditioner stays active.
        let mut stages = Vec::new();
        let status = attach_optional_musiccoca(&mut pipeline, &expected_mc, &mut |s, _| stages.push(s.to_string()));
        assert_eq!(status, MusicCoCaAttachStatus::NotPresent);
        assert!(stages.is_empty());

        // 2. Corrupt optional assets -> FallbackWarning, pipeline & live session stay healthy!
        std::fs::create_dir_all(&expected_mc).unwrap();
        std::fs::write(expected_mc.join("text_encoder.tflite"), b"not-a-tflite").unwrap();
        std::fs::write(expected_mc.join("spm.model"), b"bad-proto").unwrap();
        let status = attach_optional_musiccoca(&mut pipeline, &expected_mc, &mut |s, _| stages.push(s.to_string()));
        assert!(matches!(status, MusicCoCaAttachStatus::FallbackWarning(_)), "{status:?}");
        assert!(stages.iter().any(|s| s.contains("keeping existing style conditioner")), "{stages:?}");
        // Once resources/musiccoca exists next to resources/spectrostream/encoder.safetensors,
        // encoder-derived sibling lookup wins even when checkpoint lives elsewhere, while an
        // encoder outside a `spectrostream/` parent falls back to checkpoint's root.
        let other_ckpt = base.join("alt_root").join("checkpoints").join("mrt3_base.safetensors");
        assert_eq!(optional_musiccoca_dir(&other_ckpt, &enc), Some(expected_mc.clone()));
        let flat_enc = base.join("resources").join("encoder.safetensors");
        assert_eq!(
            optional_musiccoca_dir(&other_ckpt, &flat_enc),
            Some(base.join("alt_root").join("resources").join("musiccoca"))
        );
        let res = pipeline.style.resolve(&StyleInput::Preset("warm pad".into())).unwrap();
        assert_eq!(res.tokens, [-1; 12], "fallback keeps masked style");
        assert!(res.warning.is_some());

        let _ = std::fs::remove_dir_all(&base);
    }
}
