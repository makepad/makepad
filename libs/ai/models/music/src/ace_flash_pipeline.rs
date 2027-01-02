//! ACE Music V1 Flash, caption and lyrics to a finished song: the language
//! model writes a plan, a score and music codes, the DiT renders those into
//! latents, the decoder turns them into 48 kHz stereo.
//!
//! One model is on the device at a time. Each stage loads its weights, runs
//! and drops them before the next stage loads, so a song needs the memory of
//! its largest stage and nothing is held between songs. A loaded pipeline
//! keeps the tokenizers and the checked file headers, which makes it `Send`;
//! compiled graphs are not.

use crate::ace_flash::*;
use crate::ace_flash_decoder::{AceFlashDecoder, FLASH_SAMPLES_PER_LATENT, FLASH_SAMPLE_RATE};
use crate::ace_flash_dit::{FlashDit, FlashDitConfig, FlashRenderOptions, RenderHooks};
use crate::ace_flash_lm::*;
use crate::ace_flash_qwen35::Qwen35Config;
use crate::ace_flash_tokenizer::FlashTokenizer;
use crate::{DiffusionError, Result};
use std::path::PathBuf;
use std::time::Instant;

const LM: &str = "lm";
const LM_TOKENIZER: &str = "lm/tokenizer.json";
const DIT: &str = "dit";
const DIT_TOKENIZER: &str = "dit/tokenizer/tokenizer.json";
const DECODER_WEIGHTS: &str = "decoder/weights.safetensors";
/// The files a score reads, under the model's directory.
const LM_FILES: [&str; 3] = ["lm/model.safetensors", "lm/loop/weights.safetensors", LM_TOKENIZER];
/// The files a song reads after that.
const AUDIO_FILES: [&str; 3] = ["dit/weights.safetensors", DIT_TOKENIZER, DECODER_WEIGHTS];

#[derive(Clone, Debug, PartialEq)]
pub struct AceFlashRequest {
    pub song: FlashRequest,
    /// Stop after the score: no music codes, no DiT, no decoder. Only the
    /// files under `lm/` are needed.
    pub score_only: bool,
    pub sampling: FlashLmOptions,
    pub render: FlashRenderOptions,
}

impl AceFlashRequest {
    pub fn new(song: FlashRequest) -> Self {
        Self { song, score_only: false, sampling: FlashLmOptions::default(), render: FlashRenderOptions::default() }
    }

    /// What can be refused before minutes of work.
    pub fn validate(&self) -> Result<()> {
        self.song.validate()?;
        if self.score_only && !self.song.use_abc && self.song.score.is_none() {
            return Err(DiffusionError::workflow("flash request: only the score is wanted, but the song has none"));
        }
        if self.render.steps == 0 || !(self.render.shift > 0.0 && self.render.shift.is_finite()) {
            return Err(DiffusionError::workflow(format!("flash request: {} flow steps with shift {}", self.render.steps, self.render.shift)));
        }
        Ok(())
    }

    /// The language model's heads this request puts on the device.
    fn heads(&self) -> &'static [LmHead] { if self.score_only { &[LmHead::Text] } else { &LmHead::ALL } }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AceFlashPhase { Lm, Encoders, Dit, Decoder }

impl AceFlashPhase {
    pub fn name(self) -> &'static str {
        match self { Self::Lm => "lm", Self::Encoders => "encoders", Self::Dit => "dit", Self::Decoder => "decoder" }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AceFlashProgress {
    pub phase: AceFlashPhase,
    /// How far this phase is, 0 to 1. It never goes back, and 0 and 1 are
    /// both reported.
    pub fraction: f32,
}

pub struct AceFlashHooks<'a> {
    /// Asked between models, tokens, flow evaluations and decoder passes, and
    /// all through mastering. A model that is loading finishes that first.
    pub cancel: &'a dyn Fn() -> bool,
    pub progress: &'a mut dyn FnMut(AceFlashProgress),
}

/// Seconds a song spent in each phase, loading its weights included.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AceFlashTiming { pub lm_s: f64, pub enc_s: f64, pub dit_s: f64, pub dec_s: f64, pub total_s: f64 }

#[derive(Clone, Debug)]
pub struct AceFlashOutput {
    pub plan: Plan,
    /// The ABC score, without tags.
    pub score: Option<String>,
    /// Music codes, 25 a second. Empty when only the score was wanted.
    pub codes: Vec<u32>,
    /// Interleaved stereo within +-1. Empty when only the score was wanted.
    pub samples: Vec<f32>,
    pub sample_rate: u32,
    pub channels: u16,
    pub timing: AceFlashTiming,
}

/// The sizes of the models in the directory.
struct Model { lm: Qwen35Config, topology: FlashLoop, context: usize, q8: bool, dit: FlashDitConfig }

/// What the DiT and the decoder keep between songs, in host memory.
struct Audio { tokenizer: FlashTokenizer, dit: FlashDit<FlashWeights>, decoder: AceFlashDecoder }

/// The language model's tokenizer and the audio side load on their own: a
/// score needs no audio files.
pub struct AceFlashPipeline { dir: PathBuf, model: Model, lm_tokenizer: Option<FlashTokenizer>, audio: Option<Audio> }

impl AceFlashPipeline {
    /// `dir` holds `lm/`, `dit/` and `decoder/`. Nothing is read yet.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self::with_model(dir, Model {
            lm: Qwen35Config::LARGE, topology: FlashLoop::RELEASED, context: LM_CONTEXT, q8: !bf16_requested(), dit: FlashDitConfig::RELEASED,
        })
    }

    fn with_model(dir: impl Into<PathBuf>, model: Model) -> Self { Self { dir: dir.into(), model, lm_tokenizer: None, audio: None } }

    /// Read the tokenizers and check the files. The weights stay on disk: each
    /// stage of a song puts its own on the device.
    pub fn load(&mut self) -> Result<()> { self.open(true) }

    /// Load what a score needs, and with `audio` what a whole song needs.
    fn open(&mut self, audio: bool) -> Result<()> {
        let (lm, audio) = (self.lm_tokenizer.is_none(), audio && self.audio.is_none());
        if !lm && !audio { return Ok(()); }
        if !self.dir.is_dir() { return Err(DiffusionError::io(&self.dir, "there is no ACE Music V1 Flash model directory here")); }
        let needed = [(lm, LM_FILES), (audio, AUDIO_FILES)].into_iter().filter(|part| part.0).flat_map(|part| part.1);
        let missing: Vec<&str> = needed.filter(|file| !self.dir.join(file).is_file()).collect();
        if !missing.is_empty() {
            return Err(DiffusionError::io(&self.dir, format!("the ACE Music V1 Flash model lacks {}", missing.join(", "))));
        }
        if lm { self.lm_tokenizer = Some(FlashTokenizer::load(self.dir.join(LM_TOKENIZER))?); }
        if audio {
            self.audio = Some(Audio {
                tokenizer: FlashTokenizer::load(self.dir.join(DIT_TOKENIZER))?,
                dit: FlashDit::with_config(FlashWeights::open(self.dir.join(DIT).join("weights.safetensors"))?, self.model.dit.clone()),
                decoder: AceFlashDecoder::load(self.dir.join(DECODER_WEIGHTS))?,
            });
        }
        Ok(())
    }

    /// Whether a whole song can start without reading these files again.
    /// Making only a score does not load the audio side.
    pub fn is_loaded(&self) -> bool { self.lm_tokenizer.is_some() && self.audio.is_some() }

    /// Forget the files, and give back what the device runtime keeps for reuse.
    pub fn unload(&mut self) -> Result<()> {
        (self.lm_tokenizer, self.audio) = (None, None);
        crate::backend::gpu_runtime_trim().map_err(|e| DiffusionError::model(format!("flash unload: {e}")))
    }

    /// Make a song, loading first what this request needs. The pipeline can go on with
    /// another song after an error or a cancel.
    pub fn generate(&mut self, request: &AceFlashRequest, hooks: &mut AceFlashHooks) -> Result<AceFlashOutput> {
        let started = Instant::now();
        request.validate()?;
        let mut run = Run::new(hooks);
        run.check()?;
        self.open(!request.score_only)?;
        let mut timing = AceFlashTiming::default();

        let song = timed(&mut timing.lm_s, || self.write(request, &mut run))?;
        let mut samples = Vec::new();
        if !request.score_only {
            let audio = self.audio.as_ref().ok_or_else(not_loaded)?;
            let latents = render(audio, request, &song, &mut run, &mut timing)?;
            samples = timed(&mut timing.dec_s, || decode(&audio.decoder, &latents, &mut run))?;
        }
        timing.total_s = started.elapsed().as_secs_f64();
        let FlashSong { plan, score, codes, .. } = song;
        Ok(AceFlashOutput { plan, score, codes, samples, sample_rate: FLASH_SAMPLE_RATE, channels: 2, timing })
    }

    /// The language model's part. Its device memory is gone when this returns.
    fn write(&self, request: &AceFlashRequest, run: &mut Run) -> Result<FlashSong> {
        run.enter(AceFlashPhase::Lm)?;
        let tokenizer = self.lm_tokenizer.as_ref().ok_or_else(not_loaded)?;
        let (m, song) = (&self.model, &request.song);
        let weights = LmWeights::open(self.dir.join(LM))?;
        let mut lm = FlashLm::with_config(weights, m.lm.clone(), m.topology.clone(), m.context, m.q8, request.heads())?;
        run.check()?;
        let (cancel, scored) = (run.hooks.cancel, song.use_abc || song.score.is_some());
        let mut hooks = LmHooks { cancel, progress: &mut |stage, done, most| run.reach(lm_fraction(stage, done, most, scored, request.score_only)) };
        let write = if request.score_only { score_song } else { generate_song };
        let song = write(&mut lm, tokenizer, song, &request.sampling, &mut hooks)?;
        run.finish()?;
        Ok(song)
    }
}

fn not_loaded() -> DiffusionError { DiffusionError::model("flash pipeline is not loaded") }

/// The DiT's part: `[frames, 128]` latents. The encoders are gone before the
/// backbone loads, and the backbone when this returns.
fn render(audio: &Audio, request: &AceFlashRequest, song: &FlashSong, run: &mut Run, timing: &mut AceFlashTiming) -> Result<Vec<f32>> {
    let (text, frames) = (&request.song, song.codes.len());
    let conditions = timed(&mut timing.enc_s, || {
        run.enter(AceFlashPhase::Encoders)?;
        let seconds = frames as f64 / FRAME_RATE as f64;
        let conditions = audio.dit.conditions(&audio.tokenizer, &song.plan, &text.caption, &text.lyrics, seconds, run.hooks.cancel)?;
        run.finish()?;
        Ok(conditions)
    })?;
    timed(&mut timing.dit_s, || {
        run.enter(AceFlashPhase::Dit)?;
        let mut renderer = audio.dit.renderer(&conditions, frames)?;
        let mut hooks = RenderHooks { cancel: run.hooks.cancel, progress: &mut |done, total| run.reach(done as f32 / total as f32) };
        let latents = renderer.render(&song.codes, text.seed, &request.render, &mut hooks)?;
        run.finish()?;
        Ok(latents)
    })
}

/// The decoder phase's share before mastering, a guess.
const DECODED: f32 = 0.95;

/// The decoder's part. One compiled network serves every chunk of the song.
fn decode(decoder: &AceFlashDecoder, latents: &[f32], run: &mut Run) -> Result<Vec<f32>> {
    run.enter(AceFlashPhase::Decoder)?;
    let expected = latents.len() / LATENT_DIM * FLASH_SAMPLES_PER_LATENT * 2;
    let mut samples = Vec::with_capacity(expected);
    let cancel = run.hooks.cancel;
    decoder.decode_stream(latents, &mut || cancel(), &mut |part| {
        samples.extend_from_slice(part.samples);
        run.reach(DECODED * (part.chunk + 1) as f32 / part.chunks as f32);
        Ok(())
    })?;
    if samples.len() != expected {
        return Err(DiffusionError::model(format!("flash decoder made {} samples, expected {expected}", samples.len())));
    }
    master(&mut samples, cancel)?;
    run.finish()?;
    Ok(samples)
}

/// [`generate_song`] up to the score: the same plan and score, and no codes.
fn score_song(model: &mut dyn TokenModel, tokenizer: &FlashTokenizer, request: &FlashRequest, options: &FlashLmOptions, hooks: &mut LmHooks) -> Result<FlashSong> {
    request.validate()?;
    let given = request.given();
    let chat = chat_prompt(&request.caption, &request.lyrics, true);
    let (plan_text, _) = write_plan(model, tokenizer, &chat, &given, request.seed, &options.plan, hooks)?;
    let score = match &request.score {
        Some(score) => closed_score(score),
        None => write_score(model, tokenizer, &format!("{chat}{plan_text}\n<abc>\n"), request.seed, &options.score, hooks)?
            .ok_or_else(|| DiffusionError::model("flash language model wrote no usable score"))?,
    };
    let plan_text = plan_following_score(&plan_text, &score, &given)?;
    Ok(FlashSong { plan: Plan::parse(&plan_text)?, plan_text, score: Some(score_body(&score).into()), codes: Vec::new() })
}

/// Where the language model is, over its stages. A stage's share is a guess:
/// how long a score gets is not known ahead.
fn lm_fraction(stage: LmStage, done: usize, most: usize, scored: bool, score_only: bool) -> f32 {
    const PLANNED: f32 = 0.05;
    let sung_from = if score_only { 1.0 } else if scored { 0.35 } else { PLANNED };
    let (from, to) = match stage { LmStage::Plan => (0.0, PLANNED), LmStage::Score => (PLANNED, sung_from), LmStage::Music => (sung_from, 1.0) };
    from + (to - from) * done as f32 / most.max(1) as f32
}

fn timed<T>(seconds: &mut f64, stage: impl FnOnce() -> Result<T>) -> Result<T> {
    let started = Instant::now();
    let result = stage();
    *seconds = started.elapsed().as_secs_f64();
    result
}

/// One song's progress and its cancel question.
struct Run<'r, 'h> { hooks: &'r mut AceFlashHooks<'h>, phase: AceFlashPhase, reached: f32 }

impl<'r, 'h> Run<'r, 'h> {
    fn new(hooks: &'r mut AceFlashHooks<'h>) -> Self { Self { hooks, phase: AceFlashPhase::Lm, reached: 0.0 } }

    fn check(&self) -> Result<()> { if (self.hooks.cancel)() { Err(DiffusionError::Cancelled) } else { Ok(()) } }

    fn report(&mut self, fraction: f32) {
        self.reached = fraction;
        (self.hooks.progress)(AceFlashProgress { phase: self.phase, fraction });
    }

    fn enter(&mut self, phase: AceFlashPhase) -> Result<()> {
        self.phase = phase;
        self.report(0.0);
        self.check()
    }

    /// A plan written again, or music taken back, keeps what was reported.
    fn reach(&mut self, fraction: f32) { if fraction > self.reached { self.report(fraction.min(1.0)); } }

    fn finish(&mut self) -> Result<()> {
        self.reach(1.0);
        self.check()
    }
}

// --- the finished sound ----------------------------------------------------

/// Loudness the release exports songs at.
const TARGET_LUFS: f64 = -16.0;
/// Peaks are bent from -2 dBFS on, and stay below -0.01 dBFS.
const KNEE: f32 = 0.794_328_2;
const CEILING: f32 = 0.998_849_4;
/// 100 ms of stereo: the step of the loudness blocks, and how often each pass
/// over a song asks for a cancel.
const HOP: usize = FLASH_SAMPLE_RATE as usize / 10 * 2;

/// Bring a song to the release's loudness, with peaks bent below full scale.
/// The release bends them at four times the sample rate; here it is done on
/// the samples themselves, so a peak between two samples can pass the ceiling.
fn master(samples: &mut [f32], cancel: &dyn Fn() -> bool) -> Result<()> {
    let check = || if cancel() { Err(DiffusionError::Cancelled) } else { Ok(()) };
    for hop in samples.chunks(HOP) {
        check()?;
        if hop.iter().any(|v| !v.is_finite()) { return Err(DiffusionError::model("flash decoder made nonfinite audio")); }
    }
    let gain = loudness(samples, &check)?.map_or(1.0, |lufs| 10f64.powf((TARGET_LUFS - lufs) / 20.0)) as f32;
    for hop in samples.chunks_mut(HOP) {
        check()?;
        for v in hop { *v = bend(*v * gain); }
    }
    Ok(())
}

/// Unchanged up to the knee, then an exponential approach to the ceiling.
fn bend(v: f32) -> f32 {
    let (size, room) = (v.abs(), CEILING - KNEE);
    if size <= KNEE { return v; }
    (KNEE + room * (1.0 - (-(size - KNEE) / room).exp())).copysign(v)
}

/// Integrated loudness of 48 kHz stereo after ITU-R BS.1770: K-weighted 400 ms
/// blocks every 100 ms, gated at -70 LUFS and 10 LU below what passes. `None`
/// for silence. A song shorter than a block is one block. `check` can stop it
/// at every hop.
fn loudness(samples: &[f32], check: &dyn Fn() -> Result<()>) -> Result<Option<f64>> {
    /// Numerator, then the denominator past its leading one.
    const SHELF: [f64; 5] = [1.53512485958697, -2.69169618940638, 1.19839281085285, -1.69065929318241, 0.73248077421585];
    const HIGH_PASS: [f64; 5] = [1.0, -2.0, 1.0, -1.99004745483398, 0.99007225036621];
    const OFFSET: f64 = -0.691;
    let mut state = [[[0.0f64; 2]; 2]; 2];
    let mut weigh = |channel: usize, v: f32| {
        let mut x = f64::from(v);
        for ([b0, b1, b2, a1, a2], z) in [SHELF, HIGH_PASS].iter().zip(&mut state[channel]) {
            let y = b0 * x + z[0];
            *z = [b1 * x - a1 * y + z[1], b2 * x - a2 * y];
            x = y;
        }
        x * x
    };
    let hops = samples.chunks(HOP).map(|hop| {
        check()?;
        Ok(hop.chunks_exact(2).map(|frame| weigh(0, frame[0]) + weigh(1, frame[1])).sum())
    }).collect::<Result<Vec<f64>>>()?;
    // A last hop that is not whole belongs to no block.
    let whole = &hops[..samples.len() / HOP];
    let blocks: Vec<f64> = if whole.len() < 4 { vec![hops.iter().sum::<f64>() / (samples.len() / 2).max(1) as f64] }
        else { whole.windows(4).map(|w| w.iter().sum::<f64>() / (2 * HOP) as f64).collect() };
    let mean_above = |gate: f64| {
        let (sum, count) = blocks.iter().filter(|&&p| p > gate).fold((0.0, 0), |(sum, count), p| (sum + p, count + 1));
        (count > 0).then(|| sum / count as f64)
    };
    let absolute = 10f64.powf((-70.0 - OFFSET) / 10.0);
    let power = mean_above(absolute).and_then(|mean| mean_above(absolute.max(mean * 0.1)));
    Ok(power.map(|power| OFFSET + 10.0 * power.log10()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ace_flash_decoder::{tests::write_checkpoint, SpecDecoderShape};
    use crate::ace_flash_dit::tests as dit;
    use crate::ace_flash_lm::tests as lm;
    use crate::ace_flash_qwen35::tests::{device, FakeWeights};
    use crate::ace_flash_qwen35::WeightSource;
    use crate::ace_flash_tokenizer::{ENDOFTEXT, IM_END, IM_START, LM_VOCAB, MUSIC_CODES, MUSIC_FIRST, THINK, THINK_END};
    use std::cell::{Cell, RefCell};
    use std::io::{Seek, SeekFrom, Write};
    use std::path::Path;

    const HIDDEN: usize = 64;
    const FRAMES: usize = 10;
    const PLAN: &str = "\nbpm: 90\nduration: 0.4\nkeyscale: C major\n";
    const SCORE: &str = "M:3/4\nK:D\nD E F|";
    /// Words of the tokenizer past its 256 bytes. The model writes the first
    /// two whole; the others end what it reads.
    const FIRST_WORD: u32 = 256;

    fn words() -> [String; 5] { [PLAN.into(), format!("{SCORE}</abc>"), ">\n".into(), ">\n\n".into(), "\n\n".into()] }

    /// Each token and the place it has in the hidden rows, with the place the
    /// model goes on to. After the last token of a prompt it writes the plan,
    /// the score, or eight music codes round and round.
    fn script() -> Vec<(u32, usize, Option<usize>)> {
        let [plan, score, scored, sung, unscored] = [0, 1, 2, 3, 4].map(|i| FIRST_WORD + i);
        let mut steps = vec![(b'\n' as u32, 0, Some(1)), (THINK, 1, Some(2)), (plan, 2, Some(3)), (THINK_END, 3, None),
            (scored, 4, Some(5)), (score, 5, None), (sung, 6, Some(8)), (unscored, 6, Some(8))];
        steps.extend((0..8).map(|i| (MUSIC_FIRST + 100 + i, 8 + i as usize, Some(8 + (i as usize + 1) % 8))));
        steps
    }

    fn codes() -> Vec<u32> { (0..FRAMES as u32).map(|i| 100 + i % 8).collect() }

    /// A safetensors file of BF16 rows; those not given are holes, read as zero.
    fn write_rows(path: &Path, tensors: &[(String, Vec<u64>, Vec<(usize, Vec<f32>)>)]) {
        let (mut header, mut end) = (Vec::new(), 0);
        for (name, shape, _) in tensors {
            let start = end;
            end += 2 * shape.iter().product::<u64>();
            header.push(format!("\"{name}\":{{\"dtype\":\"BF16\",\"shape\":{shape:?},\"data_offsets\":[{start},{end}]}}"));
        }
        let header = format!("{{{}}}", header.join(","));
        let mut file = std::fs::File::create(path).unwrap();
        file.write_all(&(header.len() as u64).to_le_bytes()).unwrap();
        file.write_all(header.as_bytes()).unwrap();
        let mut at = 8 + header.len() as u64;
        file.set_len(at + end).unwrap();
        for (_, shape, rows) in tensors {
            let width = shape.iter().skip(1).product::<u64>();
            for (first, values) in rows {
                let bytes: Vec<u8> = values.iter().flat_map(|v| ((v.to_bits() >> 16) as u16).to_le_bytes()).collect();
                file.seek(SeekFrom::Start(at + 2 * width * *first as u64)).unwrap();
                file.write_all(&bytes).unwrap();
            }
            at += 2 * shape.iter().product::<u64>();
        }
    }

    /// The made-up weights as file rows. Long tables keep their first rows,
    /// which hold every byte and code the script uses.
    fn rows_of(w: &FakeWeights) -> Vec<(String, Vec<u64>, Vec<(usize, Vec<f32>)>)> {
        w.tensors.iter().map(|(name, (shape, ..))| {
            let rows = shape.first().map_or(1, |&n| n.min(4096)) as usize;
            (name.clone(), shape.clone(), vec![(0, w.rows_f32(name, 0, rows).unwrap())])
        }).collect()
    }

    fn write_tokenizer(path: &Path, music: bool) {
        let map = makepad_ai_h3::h3_tokenizer::gpt2_byte_to_unicode();
        let quote = |s: &str| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""));
        let spell = |bytes: &[u8]| quote(&bytes.iter().map(|&b| map[b as usize]).collect::<String>());
        let vocab: Vec<String> = (0..=255u8).map(|b| vec![b]).chain(words().map(String::into_bytes)).enumerate()
            .map(|(id, piece)| format!("{}:{id}", spell(&piece))).collect();
        let mut added: Vec<(String, u32)> = [("<|endoftext|>", ENDOFTEXT), ("<|im_start|>", IM_START), ("<|im_end|>", IM_END), ("<think>", THINK),
            ("</think>", THINK_END)].map(|(piece, id)| (piece.to_string(), id)).to_vec();
        if music { added.extend((0..MUSIC_CODES).map(|c| (format!("<|{c:05}|>"), MUSIC_FIRST + c))); }
        let added: Vec<String> = added.iter().map(|(piece, id)| format!("{{\"content\":{},\"id\":{id}}}", quote(piece))).collect();
        let pattern = quote("(?i:'s|'t|'re|'ve|'m|'ll|'d)|[^\\r\\n\\p{L}\\p{N}]?[\\p{L}\\p{M}]+|\\p{N}| ?[^\\s\\p{L}\\p{M}\\p{N}]+[\\r\\n]*|\\s*[\\r\\n]+|\\s+(?!\\S)|\\s+");
        std::fs::write(path, format!("{{\"pre_tokenizer\":{{\"pattern\":{{\"Regex\":{pattern}}}}},\"model\":{{\"vocab\":{{{}}},\"merges\":[]}},\"added_tokens\":[{}]}}",
            vocab.join(","), added.join(","))).unwrap();
    }

    /// BF16, as CUDA's Q8 kernels take no rows this short.
    fn model() -> Model {
        Model {
            lm: Qwen35Config { hidden: HIDDEN, ff: 128, layers: 4, heads: 4, kv_heads: 2, gdn_heads: 2, ..Qwen35Config::LARGE },
            topology: FlashLoop { prelude: 1, core: 2, coda: 1, ..FlashLoop::RELEASED },
            context: 1024, q8: false, dit: dit::small(),
        }
    }

    struct TempDir(PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("ace_flash_pipeline_{tag}_{}", std::process::id()));
            std::fs::create_dir_all(dir.join("lm/loop")).unwrap();
            Self(dir)
        }

        /// A small model in the released layout.
        fn checkpoint(tag: &str) -> Self {
            let this = Self::language_model(tag);
            let path = |file: &str| this.0.join(file);
            for sub in ["dit/tokenizer", "decoder"] { std::fs::create_dir_all(path(sub)).unwrap(); }
            write_rows(&path(AUDIO_FILES[0]), &rows_of(&dit::weights(&model().dit)));
            write_tokenizer(&path(DIT_TOKENIZER), false);
            let decoder = write_checkpoint(&format!("pipeline_{tag}"), &SpecDecoderShape { width: 4, latent_channels: LATENT_DIM }.weights());
            std::fs::copy(&decoder.0, path(DECODER_WEIGHTS)).unwrap();
            this
        }

        /// Its language model alone, three files. The blocks are random; the
        /// embeddings are loud enough that the script decides what it writes.
        fn language_model(tag: &str) -> Self {
            let (this, model) = (Self::new(tag), model());
            let path = |file: &str| this.0.join(file);
            let row = |place: usize| (0..HIDDEN).map(|i| if i == place { 64.0 } else { 0.0 }).collect::<Vec<f32>>();
            let mut projection = vec![0.0; HIDDEN * HIDDEN];
            for (_, from, to) in script() { if let Some(to) = to { projection[to * HIDDEN + from] = 1.0; } }
            let mut tensors = rows_of(&lm::weights(&model.lm));
            for (name, shape, rows) in &mut tensors {
                match name.as_str() {
                    "model.language_model.embed_tokens.weight" => {
                        assert_eq!(shape[..], [LM_VOCAB as u64, HIDDEN as u64]);
                        *rows = script().into_iter().map(|(token, place, _)| (token as usize, row(place))).collect();
                    }
                    "loop.projection.weight" => *rows = vec![(0, projection.clone())],
                    _ => {}
                }
            }
            let (mut inject, lm): (Vec<_>, Vec<_>) = tensors.into_iter().partition(|t| t.0.starts_with("loop."));
            for t in &mut inject { t.0 = t.0["loop.".len()..].into(); }
            write_rows(&path(LM_FILES[0]), &lm);
            write_rows(&path(LM_FILES[1]), &inject);
            write_tokenizer(&path(LM_TOKENIZER), true);
            this
        }

        fn pipeline(&self) -> AceFlashPipeline { AceFlashPipeline::with_model(&self.0, model()) }
    }

    fn request() -> AceFlashRequest {
        let mut request = AceFlashRequest::new(FlashRequest::new("pop", "la la", 3));
        request.render.steps = 2;
        request
    }

    /// Run `work`, and also return its progress reports. `stop` sees each
    /// report and cancels the work from then on; asking again after the cancel
    /// was seen is a failure.
    fn watch<T>(stop: impl Fn(AceFlashProgress) -> bool, work: impl FnOnce(&mut AceFlashHooks) -> Result<T>) -> (Result<T>, Vec<AceFlashProgress>) {
        let (seen, stopped, told) = (RefCell::new(Vec::new()), Cell::new(false), Cell::new(false));
        let result = work(&mut AceFlashHooks { cancel: &|| {
            assert!(!told.replace(stopped.get()), "went on after a cancel");
            stopped.get()
        }, progress: &mut |p| {
            seen.borrow_mut().push(p);
            if stop(p) { stopped.set(true); }
        } });
        (result, seen.into_inner())
    }

    fn sing(pipeline: &mut AceFlashPipeline, request: &AceFlashRequest) -> (Result<AceFlashOutput>, Vec<AceFlashProgress>) {
        watch(|_| false, |hooks| pipeline.generate(request, hooks))
    }

    const PHASES: [AceFlashPhase; 4] = [AceFlashPhase::Lm, AceFlashPhase::Encoders, AceFlashPhase::Dit, AceFlashPhase::Decoder];

    /// Whole phases, in order, each from 0 up to 1.
    fn check_progress(seen: &[AceFlashProgress], phases: &[AceFlashPhase]) {
        let runs: Vec<&[AceFlashProgress]> = seen.chunk_by(|a, b| a.phase == b.phase).collect();
        assert_eq!(runs.iter().map(|r| r[0].phase).collect::<Vec<_>>(), phases);
        for run in runs {
            assert_eq!((run[0].fraction, run[run.len() - 1].fraction), (0.0, 1.0), "{run:?}");
            assert!(run.windows(2).all(|w| w[0].fraction < w[1].fraction), "{run:?}");
        }
    }

    #[test]
    fn a_checkpoint_becomes_a_song() {
        if !device() { return; }
        let dir = TempDir::checkpoint("song");
        let mut pipeline = dir.pipeline();
        assert!(!pipeline.is_loaded());

        let (song, seen) = sing(&mut pipeline, &request());
        let song = song.unwrap();
        check_progress(&seen, &PHASES);
        assert!(pipeline.is_loaded());
        assert_eq!((song.score.as_deref(), &song.codes), (Some(SCORE), &codes()));
        // The plan follows the score's key and meter.
        assert_eq!(["bpm", "duration", "keyscale", "timesignature"].map(|f| song.plan.get(f)), [Some("90"), Some("0.4"), Some("D major"), Some("3")]);
        assert_eq!((song.samples.len(), song.sample_rate, song.channels), (FRAMES * 1920 * 2, 48_000, 2));
        assert!(song.samples.iter().all(|v| v.abs() <= 1.0) && song.samples.iter().any(|v| v.abs() > 0.01));
        let t = song.timing;
        eprintln!("{t:?}");
        assert!([t.lm_s, t.enc_s, t.dit_s, t.dec_s].iter().all(|&s| s > 0.0) && t.total_s >= t.lm_s + t.enc_s + t.dit_s + t.dec_s);

        // Only the score: the same plan and score, and no other model.
        let (score, seen) = sing(&mut pipeline, &AceFlashRequest { score_only: true, ..request() });
        let score = score.unwrap();
        check_progress(&seen, &PHASES[..1]);
        assert_eq!((score.plan, score.score), (song.plan, song.score));
        assert!(score.codes.is_empty() && score.samples.is_empty());

        // Without a score, after an unload.
        pipeline.unload().unwrap();
        assert!(!pipeline.is_loaded());
        let mut plain = request();
        (plain.song.use_abc, plain.song.seconds) = (false, Some(0.4));
        let song = sing(&mut pipeline, &plain).0.unwrap();
        assert_eq!((song.score, song.codes, song.samples.len()), (None, codes(), FRAMES * 1920 * 2));
    }

    #[test]
    fn a_score_needs_only_the_language_model() {
        if !device() { return; }
        let dir = TempDir::language_model("score");
        let mut pipeline = dir.pipeline();
        let request = AceFlashRequest { score_only: true, ..request() };
        assert_eq!(request.heads(), [LmHead::Text]);
        let (score, seen) = sing(&mut pipeline, &request);
        assert_eq!(score.unwrap().score.as_deref(), Some(SCORE));
        check_progress(&seen, &PHASES[..1]);
        assert!(!pipeline.is_loaded());
        // A song on the same pipeline is refused before the model runs.
        let (song, seen) = sing(&mut pipeline, &AceFlashRequest { score_only: false, ..request });
        let e = song.unwrap_err().to_string();
        assert!(e.ends_with(&format!("lacks {}", AUDIO_FILES.join(", "))) && seen.is_empty(), "{e}");
    }

    #[test]
    fn a_song_stops_at_every_boundary() {
        if !device() { return; }
        let dir = TempDir::checkpoint("stop");
        let (mut pipeline, request) = (dir.pipeline(), request());
        /// The last report is the one that cancelled, so nothing ran after it.
        fn stops<T>(phase: AceFlashPhase, at: f32, work: impl FnOnce(&mut AceFlashHooks) -> Result<T>) {
            let (result, seen) = watch(|p| p.phase == phase && p.fraction >= at, work);
            assert!(matches!(result, Err(DiffusionError::Cancelled)), "{phase:?} {at}");
            assert_eq!(seen.iter().filter(|p| p.phase == phase && p.fraction >= at).count(), 1, "{phase:?} {at}");
            assert_eq!(seen.last().map(|p| p.phase), Some(phase));
        }
        // Whole songs, up to the first model, past it, and past the last.
        let stopped = pipeline.generate(&request, &mut AceFlashHooks { cancel: &|| true, progress: &mut |_| panic!("reported") });
        assert!(matches!(stopped, Err(DiffusionError::Cancelled)) && !pipeline.is_loaded());
        for (phase, at) in [(AceFlashPhase::Lm, 0.0), (AceFlashPhase::Lm, 1.0), (AceFlashPhase::Decoder, 1.0)] {
            stops(phase, at, |hooks| pipeline.generate(&request, hooks));
        }
        // The stages between go on from one written song.
        let audio = pipeline.audio.as_ref().unwrap();
        let song = watch(|_| false, |hooks| pipeline.write(&request, &mut Run::new(hooks))).0.unwrap();
        for (phase, at) in [(AceFlashPhase::Encoders, 0.0), (AceFlashPhase::Encoders, 1.0), (AceFlashPhase::Dit, 0.0), (AceFlashPhase::Dit, 0.1), (AceFlashPhase::Dit, 1.0)] {
            stops(phase, at, |hooks| render(audio, &request, &song, &mut Run::new(hooks), &mut AceFlashTiming::default()));
        }
        let latents = vec![0.0; FRAMES * LATENT_DIM];
        // `DECODED` is reported with the last chunk, before mastering.
        for at in [0.0, DECODED] { stops(AceFlashPhase::Decoder, at, |hooks| decode(&audio.decoder, &latents, &mut Run::new(hooks))); }
    }

    #[test]
    fn missing_files_and_bad_requests_are_named() {
        fn sendable<T: Send>() {}
        sendable::<AceFlashPipeline>();
        let refused = |dir: &Path, request: &AceFlashRequest| sing(&mut AceFlashPipeline::new(dir), request).0.unwrap_err().to_string();
        let dir = TempDir::new("missing");
        let e = refused(&dir.0.join("nowhere"), &request());
        assert!(e.contains("nowhere") && e.contains("no ACE Music V1 Flash model directory"), "{e}");
        std::fs::create_dir_all(dir.0.join("dit/tokenizer")).unwrap();
        for file in [LM_FILES[0], LM_FILES[1], AUDIO_FILES[0], AUDIO_FILES[1]] { std::fs::write(dir.0.join(file), "").unwrap(); }
        let e = refused(&dir.0, &request());
        assert!(e.ends_with("lacks lm/tokenizer.json, decoder/weights.safetensors"), "{e}");
        let e = refused(&dir.0, &AceFlashRequest { score_only: true, ..request() });
        assert!(e.ends_with("lacks lm/tokenizer.json"), "{e}");
        // Refused before the files are looked at.
        let bad = |change: fn(&mut AceFlashRequest)| { let mut r = request(); change(&mut r); refused(&dir.0, &r) };
        assert!(bad(|r| r.song.caption.clear()).contains("caption is empty"));
        assert!(bad(|r| r.render.steps = 0).contains("0 flow steps"));
        assert!(bad(|r| r.render.shift = f64::INFINITY).contains("shift inf"));
        assert!(bad(|r| (r.score_only, r.song.use_abc) = (true, false)).contains("the song has none"));
        for score_only in [true, false] {
            let mut r = AceFlashRequest { score_only, ..request() };
            r.song.score = Some("<abc>  </abc>".into());
            assert!(refused(&dir.0, &r).contains("score is empty"));
        }
    }

    #[test]
    fn songs_leave_at_one_loudness_below_full_scale() {
        let tone = |amplitude: f32, seconds: f32| (0..(seconds * 48_000.0) as usize).flat_map(|i| {
            let v = amplitude * (std::f32::consts::TAU * 997.0 / 48_000.0 * i as f32).sin();
            [v, v]
        }).collect::<Vec<f32>>();
        let loudness = |samples: &[f32]| loudness(samples, &|| Ok(())).unwrap();
        let master = |samples: &mut [f32]| master(samples, &|| false);
        // BS.1770's own check: a 997 Hz tone at full scale on one channel
        // reads -3.01 LUFS, and 3.01 more on both.
        assert!(loudness(&tone(1.0, 2.0)).unwrap().abs() < 0.05);
        assert!((loudness(&tone(0.1, 0.2)).unwrap() + 20.0).abs() < 0.2, "shorter than a block");
        // Silence after the tone is gated out.
        let padded = [tone(0.1, 3.0), vec![0.0; 48_000 * 6]].concat();
        assert!((loudness(&padded).unwrap() + 20.0).abs() < 0.3);
        assert_eq!((loudness(&[]), loudness(&vec![0.0; 96_000])), (None, None));

        for amplitude in [0.01, 0.1, 3.0] {
            let mut song = tone(amplitude, 2.0);
            master(&mut song).unwrap();
            assert!((loudness(&song).unwrap() - TARGET_LUFS).abs() < 0.05);
        }
        // Quiet but for a few peaks: those bend, and keep their order.
        let mut song = tone(0.05, 2.0);
        (song[1000], song[2000], song[3000]) = (4.0, -0.2, 0.3);
        master(&mut song).unwrap();
        assert!(song.iter().all(|v| v.abs() < 1.0) && song[1000] > song[3000] && song[2000] < 0.0);
        assert_eq!((bend(0.5), bend(-0.79)), (0.5, -0.79));
        assert!((bend(-1.0e30) + 0.998_849).abs() < 1.0e-5);
        let mut silence = vec![0.0; 64];
        master(&mut silence).unwrap();
        assert!(silence.iter().all(|&v| v == 0.0));
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let mut song = tone(0.1, 0.5);
            *song.last_mut().unwrap() = bad;
            assert!(master(&mut song).unwrap_err().to_string().contains("nonfinite"), "{bad}");
        }
        // The largest samples there are: all through a song, once inside it,
        // and in a last hop too short to be measured, where the gain is up.
        let mut spike = tone(0.01, 1.0);
        spike[5000] = f32::MIN;
        let tail = [tone(0.001, 1.0), vec![f32::MAX, f32::MIN]].concat();
        for mut song in [tone(f32::MAX, 1.0), [f32::MAX, f32::MIN].repeat(48_000), spike, tail] {
            master(&mut song).unwrap();
            assert!(song.iter().all(|v| v.abs() <= CEILING) && song.iter().any(|v| v.abs() > 0.1));
        }
    }

    #[test]
    fn mastering_stops_at_any_hop() {
        const HOPS: usize = 5;
        let song = [0.1f32, -0.2].repeat(HOPS * HOP / 2);
        // Three passes: the check for nonfinite samples, the loudness, the gain.
        for stop in 1..=3 * HOPS + 1 {
            let (asked, mut samples) = (Cell::new(0), song.clone());
            let result = master(&mut samples, &|| { asked.set(asked.get() + 1); asked.get() == stop });
            assert_eq!((asked.get(), result.is_ok()), (stop.min(3 * HOPS), stop > 3 * HOPS));
            assert!(result.is_ok() || matches!(result, Err(DiffusionError::Cancelled)));
            let changed = samples.chunks(HOP).zip(song.chunks(HOP)).filter(|(a, b)| a != b).count();
            assert_eq!(changed, (stop - 1).saturating_sub(2 * HOPS), "stopped at {stop}");
        }
    }
}
