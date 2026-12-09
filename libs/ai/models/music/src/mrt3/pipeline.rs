//! MRT3 pipeline: loaded weights + style conditioner, live 40 ms streaming sessions and offline
//! accompaniment of a whole clip.
//!
//! Live step: `SpectroStreamEncoder` (frame 0 primes and feeds masked `[-1; 8]`) ->
//! `depthformer_step` -> `SpectroStreamDecoder` (frame 0 primes `Lookahead(4)` and outputs
//! silence) -> uniform `MRT3_OUTPUT_GAIN` -> `CausalDelayLine` (`offset_ms`).
//! Offline: the clip is pre-encoded (plus the zero-lookahead flush of its last frame), stepped
//! with the trained 8-frame causal offset, and one tail step flushes the decoder's lookahead,
//! so `num_frames` input frames give exactly `num_frames` output frames.

use super::delay::CausalDelayLine;
use super::depthformer::{depthformer_step, DepthformerState};
use super::gpu_accel::{Mrt3GpuEngine, Mrt3GpuSlotGuard};
use super::musiccoca::{MusicCoCaConditioner, MusicCoCaConfig};
use super::spectrostream::{SpectroStreamDecoder, SpectroStreamEncoder};
use super::style::{DefaultStyleConditioner, MulanRvqQuantizer, StyleConditioner, StyleResolution};
use super::weights::Mrt3Weights;
use super::{
    Mrt3Config, Mrt3Control, Mrt3ExecMode, Mrt3FrameTimings, Mrt3StepOutput, Mrt3WeightPrecision, StyleInput, MRT3_CAUSAL_OFFSET_FRAMES,
    MRT3_FRAME_SAMPLES, MRT3_INPUT_CODEC_CHANNELS, MRT3_OUTPUT_CODEC_CHANNELS, MRT3_OUTPUT_GAIN, SILENT_SPECTROSTREAM_TOKENS,
};
use crate::{DiffusionError, Result};
use makepad_ai_loader::host_floor;
use std::path::Path;
use std::sync::{Arc, Mutex, Once};
use std::time::Instant;

const FRAME_FLOATS: usize = MRT3_FRAME_SAMPLES * 2;
/// The delay line covers the 320 ms trained causal offset (8 frames).
const MAX_OFFSET_MS: f32 = (MRT3_CAUSAL_OFFSET_FRAMES * 40) as f32;

/// Outcome of attempting to attach optional on-disk MusicCoCa style assets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MusicCoCaAttachStatus {
    /// MusicCoCa assets were loaded and attached as the pipeline's style conditioner.
    Attached { has_audio_encoder: bool },
    /// The optional directory is absent or empty; existing conditioner remains active.
    NotPresent,
    /// Optional assets were present but incomplete or invalid; existing conditioner stays active.
    FallbackWarning(String),
}

enum GpuEngineCache {
    Cold,
    Ready(Option<Arc<Mrt3GpuEngine>>),
}

pub struct Mrt3Pipeline {
    gpu: Mutex<GpuEngineCache>,
    pub weights: Arc<Mrt3Weights>,
    pub mulan_rvq: Arc<MulanRvqQuantizer>,
    pub style: Arc<dyn StyleConditioner>,
    pub silent_tokens_12: [u16; MRT3_OUTPUT_CODEC_CHANNELS],
    pub exec: Mrt3ExecMode,
}

impl Mrt3Pipeline {
    pub fn load(
        checkpoint: &std::path::Path,
        encoder: &std::path::Path,
        precision: Mrt3WeightPrecision,
        progress: &mut dyn FnMut(&str, f64),
    ) -> Result<Self> {
        Self::from_weights(Mrt3Weights::load_safetensors(checkpoint, encoder, precision, progress)?)
    }

    pub fn from_synthetic_test(cfg: Mrt3Config, precision: Mrt3WeightPrecision, seed: u64) -> Result<Self> {
        Self::from_weights(Mrt3Weights::synthetic_for_test(&cfg, precision, seed)?)
    }

    /// `SILENT_SPECTROSTREAM_TOKENS` for the `base()` checkpoint; other configs encode silence.
    pub fn from_weights(weights: Mrt3Weights) -> Result<Self> {
        let cfg = &weights.config;
        let silent_tokens_12 = if cfg.is_base_checkpoint() {
            SILENT_SPECTROSTREAM_TOKENS
        } else {
            SpectroStreamEncoder::new(cfg, &weights.spectro_enc)?.compute_silent_tokens_12(&weights.rvq)?
        };
        let mulan_rvq = Arc::new(MulanRvqQuantizer::from_embedding_table(
            &weights.mulan_embedding,
            cfg.mulan_codebook,
            cfg.mulan_embed_dim,
        )?);
        let style: Arc<dyn StyleConditioner> =
            Arc::new(DefaultStyleConditioner::from_arc(Some(Arc::clone(&mulan_rvq))));
        Ok(Self {
            gpu: Mutex::new(GpuEngineCache::Cold),
            weights: Arc::new(weights),
            mulan_rvq,
            style,
            silent_tokens_12,
            exec: Mrt3ExecMode::Auto,
        })
    }

    pub fn with_style_conditioner(mut self, style: Arc<dyn StyleConditioner>) -> Self {
        self.style = style;
        self
    }

    pub fn set_style_conditioner(&mut self, style: Arc<dyn StyleConditioner>) {
        self.style = style;
    }

    /// Attempts to load optional on-disk MusicCoCa assets from `dir` (sharing this pipeline's
    /// checkpoint [`MulanRvqQuantizer`]). Never fails pipeline startup: absent assets return
    /// [`MusicCoCaAttachStatus::NotPresent`], and malformed/incomplete optional bundles leave the
    /// current conditioner untouched and return [`MusicCoCaAttachStatus::FallbackWarning`].
    pub fn try_attach_musiccoca_dir(&mut self, dir: &Path) -> MusicCoCaAttachStatus {
        match MusicCoCaConditioner::load_from_dir(
            dir,
            Some(Arc::clone(&self.mulan_rvq)),
            MusicCoCaConfig::default(),
        ) {
            Ok(Some(cond)) => {
                let has_audio_encoder = cond.has_audio_encoder();
                self.style = Arc::new(cond);
                MusicCoCaAttachStatus::Attached { has_audio_encoder }
            }
            Ok(None) => MusicCoCaAttachStatus::NotPresent,
            Err(err) => MusicCoCaAttachStatus::FallbackWarning(format!(
                "optional MusicCoCa assets in {} skipped ({err}); keeping existing style conditioner",
                dir.display()
            )),
        }
    }

    fn device_engine(&self) -> Result<Option<Arc<Mrt3GpuEngine>>> {
        if self.exec != Mrt3ExecMode::Auto {
            return Ok(None);
        }
        let mut cache = self.gpu.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(&*cache, GpuEngineCache::Ready(Some(engine)) if !engine.is_alive()) {
            *cache = GpuEngineCache::Cold;
        }
        if let GpuEngineCache::Ready(engine) = &*cache {
            return Ok(engine.clone());
        }
        let engine = Mrt3GpuEngine::try_new(&self.weights)?;
        *cache = GpuEngineCache::Ready(engine.clone());
        Ok(engine)
    }

    /// Compile and upload during model loading without reserving a stream's KV slot.
    pub fn prepare_device(&self) -> Result<bool> {
        Ok(self.device_engine()?.is_some())
    }

    /// True if the compiled GPU engine also runs SpectroStream on device.
    pub fn has_gpu_codec(&self) -> bool {
        self.device_engine().ok().flatten().is_some_and(|e| e.has_codec())
    }

    fn checkout(&self, seed: u64) -> Result<(Option<Mrt3GpuSlotGuard>, DepthformerState, Mrt3ExecMode)> {
        let c = &self.weights.config;
        if let Some(engine) = self.device_engine()? {
            if let Some(mut slot) = engine.checkout_slot() {
                slot.reset_codec(true, true)?;
                return Ok((Some(slot), DepthformerState::new_device_resident(seed), self.exec));
            }
            static BUSY: Once = Once::new();
            BUSY.call_once(|| eprintln!("MRT3: both GPU KV slots in use, running this session CPU-only"));
            return Ok((None, DepthformerState::new(c, seed), Mrt3ExecMode::CpuOnly));
        }
        Ok((None, DepthformerState::new(c, seed), self.exec))
    }

    pub fn new_session(&self, seed: u64) -> Result<Mrt3StreamSession> {
        let w = &self.weights;
        let (gpu_slot, df_state, exec) = self.checkout(seed)?;
        Ok(Mrt3StreamSession {
            gpu_slot,
            weights: w.clone(),
            style: self.style.clone(),
            silent_tokens_12: self.silent_tokens_12,
            exec,
            encoder: SpectroStreamEncoder::new(&w.config, &w.spectro_enc)?,
            decoder: SpectroStreamDecoder::new(&w.config, &w.spectro_dec)?,
            df_state,
            delay: CausalDelayLine::new(MAX_OFFSET_MS),
            encoder_primed: false,
            frame_index: 0,
            style_cache: None,
            raw: vec![0.0; FRAME_FLOATS],
            latent: vec![0.0; w.config.rvq_dim],
            needs_reset: false,
        })
    }

    /// Accompanies `input_stereo_48k` (interleaved; zero-padded or cut to `num_frames` frames)
    /// or, without input, generates `num_frames` frames autonomously. Returns
    /// `num_frames * 1920` interleaved stereo samples scaled by `MRT3_OUTPUT_GAIN`, in one
    /// buffer reserved up front against the host-memory floor ([`check_offline_memory`]).
    /// `progress` as in [`Self::generate_offline_into`].
    pub fn generate_offline(
        &self,
        input_stereo_48k: Option<&[f32]>,
        num_frames: usize,
        control: &Mrt3Control,
        seed: u64,
        progress: &mut dyn FnMut(usize, usize) -> Result<()>,
    ) -> Result<Vec<f32>> {
        let floats = num_frames
            .checked_mul(FRAME_FLOATS)
            .ok_or_else(|| DiffusionError::model(format!("mrt3: {num_frames} offline frames do not fit in memory")))?;
        let mut out = Vec::new();
        reserve_offline(&mut out, floats, "mrt3 offline output")?;
        self.generate_offline_into(input_stereo_48k, num_frames, control, seed, progress, &mut |frame| {
            out.extend_from_slice(frame);
            Ok(())
        })?;
        Ok(out)
    }

    /// [`Self::generate_offline`], handing each output frame (1920 interleaved stereo pairs,
    /// scaled by `MRT3_OUTPUT_GAIN`) to `sink` as it is made instead of collecting them, so a
    /// caller writes its own format with no second copy of the clip. `progress(done, total)`
    /// runs after every encoded input frame and every model step (`total` counts both); an
    /// error from it, or from `sink`, stops the run there.
    pub fn generate_offline_into(
        &self,
        input_stereo_48k: Option<&[f32]>,
        num_frames: usize,
        control: &Mrt3Control,
        seed: u64,
        progress: &mut dyn FnMut(usize, usize) -> Result<()>,
        sink: &mut dyn FnMut(&[f32]) -> Result<()>,
    ) -> Result<()> {
        let w = &self.weights;
        let steps = num_frames
            .checked_add(1)
            .ok_or_else(|| DiffusionError::model(format!("mrt3: {num_frames} offline frames are too many")))?;
        let encode_frames = if input_stereo_48k.is_some() { num_frames } else { 0 };
        let total = encode_frames.saturating_add(steps);
        let style = self.style.resolve(&control.style)?;
        let (mut slot, mut df, exec) = self.checkout(seed)?;
        let mut encoded: Vec<[i32; MRT3_INPUT_CODEC_CHANNELS]> = Vec::new();
        if let Some(pcm) = input_stereo_48k {
            check_pcm(pcm, pcm.len() - pcm.len() % 2)?;
            // One token row per input frame (+ the flush): 32 bytes a frame.
            encoded.try_reserve_exact(steps).map_err(|_| {
                DiffusionError::model(format!("host-memory: mrt3 cannot reserve the token rows of {num_frames} frames"))
            })?;
            let mut encoder = SpectroStreamEncoder::new(&w.config, &w.spectro_enc)?;
            let mut frame = vec![0.0f32; FRAME_FLOATS];
            for m in 0..num_frames {
                frame.fill(0.0);
                let start = m.saturating_mul(FRAME_FLOATS).min(pcm.len());
                let end = (m + 1).saturating_mul(FRAME_FLOATS).min(pcm.len());
                frame[..end - start].copy_from_slice(&pcm[start..end]);
                let tok = match &mut slot {
                    Some(gpu) if gpu.has_codec() => match encoder.push_stft(&frame)? {
                        Some(spec) => {
                            let latent = gpu.encode_latent(spec)?;
                            Some(SpectroStreamEncoder::quantize_8(&latent, &w.rvq))
                        }
                        None => None,
                    },
                    _ => encoder.encode_frame(&frame, &w.rvq)?,
                };
                if let Some(t) = tok {
                    encoded.push(t.map(i32::from));
                }
                progress(m + 1, total)?;
            }
            let flush_tok = match &mut slot {
                Some(gpu) if gpu.has_codec() => match encoder.flush_stft() {
                    Some(spec) => {
                        let latent = gpu.encode_latent(spec)?;
                        Some(SpectroStreamEncoder::quantize_8(&latent, &w.rvq))
                    }
                    None => None,
                },
                _ => encoder.flush_frame(&w.rvq)?,
            };
            if let Some(t) = flush_tok {
                encoded.push(t.map(i32::from));
            }
        }
        let mut decoder = SpectroStreamDecoder::new(&w.config, &w.spectro_dec)?;
        let mut pcm = vec![0.0f32; FRAME_FLOATS];
        let mut latent = vec![0.0f32; w.config.rvq_dim];
        for step in 0..steps {
            let input_tokens = step
                .checked_sub(MRT3_CAUSAL_OFFSET_FRAMES)
                .and_then(|i| encoded.get(i).copied())
                .unwrap_or([-1; MRT3_INPUT_CODEC_CHANNELS]);
            let tokens = match &mut slot {
                Some(gpu) => gpu.step(w, &mut df, &input_tokens, &style.tokens, control, &self.silent_tokens_12, None)?,
                None => depthformer_step(w, &mut df, &input_tokens, &style.tokens, control, &self.silent_tokens_12, exec)?,
            };
            let primed = match &mut slot {
                Some(gpu) if gpu.has_codec() => {
                    w.rvq.decode(&tokens, &mut latent);
                    let spec = gpu.decode_spec(&latent)?;
                    decoder.finish_istft(&spec, &mut pcm)?
                }
                _ => decoder.decode_frame(&tokens, &w.rvq, &mut pcm)?,
            };
            if primed {
                pcm.iter_mut().for_each(|v| *v *= MRT3_OUTPUT_GAIN);
                sink(&pcm)?;
            }
            progress(encode_frames + step + 1, total)?;
        }
        Ok(())
    }
}

/// The host-memory floor before an offline run's large buffers (the floor the weight read keeps,
/// `makepad_ai_loader::host_floor`): `bytes` is what the run is about to hold at once. Refused
/// with a `host-memory:` error, which the hub turns into a routable unavailability.
pub fn check_offline_memory(bytes: u64, what: &str) -> Result<()> {
    host_floor::check(bytes, what).map_err(DiffusionError::model)
}

/// Reserves exactly `len` more elements of `out` after [`check_offline_memory`], fallibly.
pub fn reserve_offline<T>(out: &mut Vec<T>, len: usize, what: &str) -> Result<()> {
    let bytes = (len as u128 * std::mem::size_of::<T>() as u128).min(u64::MAX as u128) as u64;
    check_offline_memory(bytes, what)?;
    out.try_reserve_exact(len)
        .map_err(|_| DiffusionError::model(format!("host-memory: {what} cannot reserve {} MB", bytes.div_ceil(1 << 20))))
}

fn check_pcm(pcm: &[f32], expect: usize) -> Result<()> {
    if pcm.len() != expect {
        return Err(DiffusionError::model(format!("mrt3: {} interleaved stereo floats, expected {expect}", pcm.len())));
    }
    if pcm.iter().any(|v| !v.is_finite()) {
        return Err(DiffusionError::model("mrt3: input audio holds non-finite samples"));
    }
    Ok(())
}

pub struct Mrt3StreamSession {
    gpu_slot: Option<Mrt3GpuSlotGuard>,
    weights: Arc<Mrt3Weights>,
    style: Arc<dyn StyleConditioner>,
    silent_tokens_12: [u16; MRT3_OUTPUT_CODEC_CHANNELS],
    exec: Mrt3ExecMode,
    encoder: SpectroStreamEncoder,
    decoder: SpectroStreamDecoder,
    df_state: DepthformerState,
    delay: CausalDelayLine,
    encoder_primed: bool,
    frame_index: u64,
    style_cache: Option<(StyleInput, StyleResolution)>,
    raw: Vec<f32>,
    latent: Vec<f32>,
    needs_reset: bool,
}

impl Mrt3StreamSession {
    pub fn uses_gpu_codec(&self) -> bool {
        self.gpu_slot.as_ref().is_some_and(|g| g.has_codec())
    }

    pub fn reset(&mut self, seed: u64) {
        self.encoder.reset();
        self.decoder.reset();
        self.df_state.reset(seed);
        self.delay.reset();
        self.encoder_primed = false;
        self.frame_index = 0;
        self.needs_reset = match &mut self.gpu_slot {
            Some(gpu) => gpu.reset_codec(true, true).is_err(),
            None => false,
        };
    }

    pub fn frame_index(&self) -> u64 {
        self.frame_index
    }

    pub fn silent_tokens(&self) -> [u16; MRT3_OUTPUT_CODEC_CHANNELS] {
        self.silent_tokens_12
    }

    fn resolve_style(&mut self, input: &StyleInput) -> Result<StyleResolution> {
        if let Some((cached, res)) = &self.style_cache {
            if cached.same_cache_key(input) {
                return Ok(res.clone());
            }
        }
        let res = self.style.resolve(input)?;
        self.style_cache = Some((input.clone(), res.clone()));
        Ok(res)
    }

    /// One 40 ms step. `input_stereo_1920` is 1920 interleaved stereo pairs at 48 kHz, or `None`
    /// to step with masked input (the encoder is not advanced).
    pub fn step_frame(&mut self, input_stereo_1920: Option<&[f32]>, control: &Mrt3Control) -> Result<Mrt3StepOutput> {
        if self.needs_reset {
            return Err(DiffusionError::model(
                "mrt3: session state desynced after prior device error; call reset() before stepping",
            ));
        }
        // Validate all fallible host inputs before mutating STFT, Depthformer, or GPU history.
        if let Some(pcm) = input_stereo_1920 {
            check_pcm(pcm, FRAME_FLOATS)?;
        }
        let t0 = Instant::now();
        let style = self.resolve_style(&control.style)?;
        let mut input_tokens = [-1; MRT3_INPUT_CODEC_CHANNELS];
        if let Some(pcm) = input_stereo_1920 {
            let tok_res = match &mut self.gpu_slot {
                Some(gpu) if gpu.has_codec() => match self.encoder.push_stft(pcm) {
                    Ok(Some(spec)) => gpu
                        .encode_latent(spec)
                        .map(|latent| Some(SpectroStreamEncoder::quantize_8(&latent, &self.weights.rvq))),
                    Ok(None) => Ok(None),
                    Err(e) => Err(e),
                },
                _ => self.encoder.encode_frame(pcm, &self.weights.rvq),
            };
            let tok = match tok_res {
                Ok(tok) => tok,
                Err(e) => {
                    self.needs_reset = true;
                    return Err(e);
                }
            };
            if let Some(t) = tok {
                input_tokens = t.map(i32::from);
                self.encoder_primed = true;
            }
        }
        let t1 = Instant::now();
        let output_tokens = match match &mut self.gpu_slot {
            Some(gpu) => gpu.step(&self.weights, &mut self.df_state, &input_tokens, &style.tokens, control, &self.silent_tokens_12, None),
            None => depthformer_step(&self.weights, &mut self.df_state, &input_tokens, &style.tokens, control, &self.silent_tokens_12, self.exec),
        } {
            Ok(tok) => tok,
            Err(e) => {
                self.needs_reset = true;
                return Err(e);
            }
        };
        let t2 = Instant::now();
        let decoder_primed = match match &mut self.gpu_slot {
            Some(gpu) if gpu.has_codec() => {
                self.weights.rvq.decode(&output_tokens, &mut self.latent);
                match gpu.decode_spec(&self.latent) {
                    Ok(spec) => self.decoder.finish_istft(&spec, &mut self.raw),
                    Err(e) => Err(e),
                }
            }
            _ => self.decoder.decode_frame(&output_tokens, &self.weights.rvq, &mut self.raw),
        } {
            Ok(primed) => primed,
            Err(e) => {
                self.needs_reset = true;
                return Err(e);
            }
        };
        self.raw.iter_mut().for_each(|v| *v *= MRT3_OUTPUT_GAIN);
        let mut out = vec![0.0f32; FRAME_FLOATS];
        self.delay.process_frame(&self.raw, control.offset_ms, &mut out);
        let t3 = Instant::now();
        let ms = |a: Instant, b: Instant| (b - a).as_secs_f64() * 1000.0;
        let frame_index = self.frame_index;
        self.frame_index += 1;
        Ok(Mrt3StepOutput {
            pcm_stereo: out.into(),
            output_tokens,
            input_tokens,
            style_tokens: style.tokens,
            style_warning: style.warning,
            encoder_primed: self.encoder_primed,
            decoder_primed,
            timings: Mrt3FrameTimings { encode_ms: ms(t0, t1), depthformer_ms: ms(t1, t2), decode_ms: ms(t2, t3), total_ms: ms(t0, t3) },
            frame_index,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pipeline_streaming_priming_gain_and_offline_frame_count() {
        let mut p = Mrt3Pipeline::from_synthetic_test(Mrt3Config::tiny_test(), Mrt3WeightPrecision::F32, 5).unwrap();
        p.exec = Mrt3ExecMode::CpuOnly;
        let tone: Vec<f32> = (0..3 * FRAME_FLOATS).map(|i| 0.3 * ((i / 2) as f32 * 0.05).sin()).collect();
        let control = Mrt3Control { temperature: 0.0, style: StyleInput::Preset("unknown".into()), ..Mrt3Control::default() };
        let mut s = p.new_session(1).unwrap();
        let run = |s: &mut Mrt3StreamSession| (0..3).map(|m| s.step_frame(Some(&tone[m * FRAME_FLOATS..(m + 1) * FRAME_FLOATS]), &control).unwrap()).collect::<Vec<_>>();
        let first = run(&mut s);
        assert_eq!((first[0].encoder_primed, first[0].decoder_primed, first[0].input_tokens), (false, false, [-1; 8]), "frame 0 primes");
        assert!(first[0].pcm_stereo.iter().all(|&v| v == 0.0), "frame 0 is silence");
        assert!(first[1].encoder_primed && first[1].decoder_primed && first[1].input_tokens.iter().all(|&t| t >= 0), "frame 1 primed");
        assert!(first[0].style_warning.is_some() && first[0].style_tokens == [-1; 12], "unknown preset warns and masks");
        assert_eq!(first.iter().map(|o| o.frame_index).collect::<Vec<_>>(), vec![0, 1, 2]);
        // Uniform gain, zero offset: output == MRT3_OUTPUT_GAIN * raw decoder output.
        let mut dec = SpectroStreamDecoder::new(&p.weights.config, &p.weights.spectro_dec).unwrap();
        let mut raw = vec![0.0f32; FRAME_FLOATS];
        for o in &first {
            assert_eq!(o.pcm_stereo.len(), FRAME_FLOATS);
            dec.decode_frame(&o.output_tokens, &p.weights.rvq, &mut raw).unwrap();
            assert!(raw.iter().zip(o.pcm_stereo.iter()).all(|(r, v)| (r * MRT3_OUTPUT_GAIN - v).abs() < 1e-7 && v.is_finite()), "gain 0.5");
        }
        s.reset(1);
        let replay = run(&mut s);
        assert!(first.iter().zip(&replay).all(|(a, b)| a.output_tokens == b.output_tokens && a.pcm_stereo == b.pcm_stereo), "reset replays");
        let silent = s.step_frame(None, &Mrt3Control { forced_silence: true, ..control.clone() }).unwrap();
        assert_eq!(silent.output_tokens, p.silent_tokens_12, "forced silence emits the computed silence tokens");

        // Offline: 2.5 frames of input -> 3 frames out; autonomous 2 frames; cancel stops.
        let mut steps = Vec::new();
        let out = p.generate_offline(Some(&tone[..5 * MRT3_FRAME_SAMPLES / 2 * 2]), 3, &control, 4, &mut |s, t| {
            steps.push((s, t));
            Ok(())
        });
        let out = out.unwrap();
        assert_eq!((out.len(), steps.last().copied()), (3 * FRAME_FLOATS, Some((7, 7))), "exact frame count; 3 encodes + 4 steps");
        assert_eq!(steps[..3], [(1, 7), (2, 7), (3, 7)], "progress runs during the encoder prefill");
        assert!(out.iter().all(|v| v.is_finite()));
        assert_eq!(p.generate_offline(None, 2, &control, 4, &mut |_, _| Ok(())).unwrap().len(), 2 * FRAME_FLOATS, "autonomous");
        let cancel = p.generate_offline(None, 4, &control, 4, &mut |s, _| if s >= 2 { Err(DiffusionError::Cancelled) } else { Ok(()) });
        assert!(matches!(cancel, Err(DiffusionError::Cancelled)), "progress error cancels");
        // A cancel during the prefill stops it there, before any model step.
        let mut calls = 0;
        let cancel = p.generate_offline(Some(&tone[..5 * MRT3_FRAME_SAMPLES / 2 * 2]), 3, &control, 4, &mut |_, _| {
            calls += 1;
            Err(DiffusionError::Cancelled)
        });
        assert!(matches!(cancel, Err(DiffusionError::Cancelled)) && calls == 1, "cancelled after the first encoded frame");
        // An output no host could hold is refused before anything is reserved.
        let huge = p.generate_offline(None, usize::MAX / 2, &control, 4, &mut |_, _| Ok(()));
        assert!(matches!(&huge, Err(e) if e.to_string().contains("mrt3")), "{huge:?}");
    }
}
