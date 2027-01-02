//! The `ace-flash` backend: music domain, ACE Music V1 Flash. Caption + lyrics -> a song plan
//! and an ABC score -> stereo 48 kHz song.
//!
//! Request: `{model: "ace-music-v1-flash", prompt: <caption>, lyrics, seconds, seed, steps?,
//! score_mode?: "full"|"off", score?: <ABC>, score_only?: bool}`. Lyrics go to the model as
//! written: `[Section - Arrangement]` tags direct the band, `(ad-libs)` are sung as backing
//! vocals, none makes an instrumental. Artifacts are yue2's: `audio/wav` (unless `score_only`),
//! the score (`text/vnd.abc`) and its timeline (`application/json`,
//! [`SongTimingJson`](crate::protocol::SongTimingJson)), which a client times lyrics with.
//!
//! The model itself is an [`AceFlashEngine`]; [`native_engine`] is the one place that names it.

use crate::backend::{
    ArtifactData, BackendCtx, CancelToken, ContentBackend, GenerateParams, ProgressSink,
};
use crate::error::AssetAiError;
#[cfg(feature = "ace-flash")]
use makepad_micro_serde::SerJson;

pub const SAMPLE_RATE: u32 = 48_000;
pub const MIN_SECONDS: f64 = 10.0;
pub const MAX_SECONDS: f64 = 600.0;
pub const DEFAULT_SECONDS: f64 = 60.0;
/// [`MAX_SECONDS`] of interleaved stereo.
const MAX_SAMPLES: usize = MAX_SECONDS as usize * SAMPLE_RATE as usize * 2;

#[derive(Clone, Debug, PartialEq)]
pub struct AceFlashJob {
    pub caption: String,
    /// As written; empty = instrumental.
    pub lyrics: String,
    pub seconds: f64,
    pub seed: u64,
    /// Flow ODE intervals; `None` = the engine's default.
    pub steps: Option<u32>,
    /// Whether the model writes an ABC score before it sings.
    pub use_abc: bool,
    /// The score to render instead of a planned one.
    pub score: Option<String>,
    pub score_only: bool,
}

/// What one job produced.
pub struct AceFlashOutput {
    pub score: Option<String>,
    /// Interleaved stereo; empty for `score_only`.
    pub audio: Vec<f32>,
}

/// The model: weights in, songs out.
pub trait AceFlashEngine: Send {
    fn ensure_loaded(&mut self, ctx: &mut BackendCtx) -> Result<(), AssetAiError>;
    fn is_resident(&self) -> bool;
    fn unload(&mut self) -> Result<(), AssetAiError>;
    fn generate(
        &mut self,
        job: &AceFlashJob,
        progress: ProgressSink,
        cancel: &CancelToken,
    ) -> Result<AceFlashOutput, AssetAiError>;
}

/// This build's engine, unloaded; `None` in a build without one. A hub then neither offers the
/// model nor prefetches its weights.
fn native_engine() -> Option<Box<dyn AceFlashEngine>> {
    #[cfg(feature = "ace-flash")]
    return Some(Box::new(native::NativeAceFlashEngine::new()));
    #[cfg(not(feature = "ace-flash"))]
    None
}

pub fn compiled() -> bool {
    native_engine().is_some()
}

/// Whether this machine can run the engine: whether the graph runtime it renders with opens, on
/// CUDA or Metal. Asked once: `/models` and `/health` want it for every request.
pub fn provisioned() -> bool {
    #[cfg(feature = "ace-flash")]
    {
        static PROBE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *PROBE.get_or_init(|| makepad_ai_common::backend::DeviceRuntime::new().is_ok())
    }
    #[cfg(not(feature = "ace-flash"))]
    false
}

pub fn create_backend(model_id: &str) -> Result<Box<dyn ContentBackend>, AssetAiError> {
    match native_engine() {
        Some(engine) => Ok(Box::new(AceFlashBackend::new(model_id, engine))),
        None => Err(AssetAiError::Unavailable(format!(
            "model {model_id}: this build has no ACE Music V1 Flash engine"
        ))),
    }
}

pub fn job_from_params(params: &GenerateParams) -> Result<AceFlashJob, AssetAiError> {
    let refuse = |why: String| Err(AssetAiError::Params(why));
    let caption = params.prompt.trim();
    if caption.is_empty() {
        return refuse("ace-flash needs a music description in `prompt`".into());
    }
    let use_abc = match params.score_mode.trim() {
        "" | "full" => true,
        "off" => false,
        other => return refuse(format!("unknown score_mode {other:?} (expected \"full\" or \"off\")")),
    };
    let score = Some(params.score.clone()).filter(|s| !s.trim().is_empty());
    if !use_abc && (score.is_some() || params.score_only) {
        return refuse("`score` and `score_only` need score_mode \"full\"".into());
    }
    // `params.seconds` is capped below this model's longest song.
    let seconds = match params.requested_seconds {
        None => DEFAULT_SECONDS,
        Some(seconds) if seconds.is_finite() => seconds.clamp(MIN_SECONDS, MAX_SECONDS),
        Some(_) => return refuse("seconds must be a number".into()),
    };
    Ok(AceFlashJob {
        caption: caption.to_string(),
        lyrics: params.lyrics.trim().to_string(),
        seconds,
        seed: params.seed,
        steps: params.steps.map(|steps| steps.clamp(1, 64)),
        use_abc,
        score,
        score_only: params.score_only,
    })
}

/// Whether the engine's interleaved stereo can be encoded, and why not.
fn check_audio(samples: &[f32]) -> Result<(), AssetAiError> {
    let refuse = |why: String| Err(AssetAiError::Backend(format!("ace-flash {why}")));
    if samples.is_empty() {
        return refuse("produced no audio".into());
    }
    if samples.len() % 2 != 0 {
        return refuse(format!("produced {} samples, not whole stereo frames", samples.len()));
    }
    if samples.len() > MAX_SAMPLES {
        return refuse(format!("produced {} samples, more than {MAX_SECONDS} s of audio", samples.len()));
    }
    if let Some(at) = samples.iter().position(|s| !s.is_finite()) {
        return refuse(format!("produced a sample that is not a number (at {at})"));
    }
    Ok(())
}

pub struct AceFlashBackend {
    model_id: String,
    engine: Box<dyn AceFlashEngine>,
}

impl AceFlashBackend {
    pub fn new(model_id: &str, engine: Box<dyn AceFlashEngine>) -> Self {
        Self { model_id: model_id.to_string(), engine }
    }
}

impl ContentBackend for AceFlashBackend {
    fn model_id(&self) -> &str {
        &self.model_id
    }

    fn ensure_loaded(&mut self, ctx: &mut BackendCtx) -> Result<(), AssetAiError> {
        self.engine.ensure_loaded(ctx)
    }

    fn is_resident(&self) -> bool {
        self.engine.is_resident()
    }

    /// Each stage of a song puts its weights on the device and takes them off again.
    fn holds_gpu_between_jobs(&self) -> bool {
        false
    }

    fn unload(&mut self) -> Result<(), AssetAiError> {
        self.engine.unload()
    }

    fn generate(
        &mut self,
        params: &GenerateParams,
        progress: ProgressSink,
        cancel: &CancelToken,
    ) -> Result<Vec<ArtifactData>, AssetAiError> {
        let job = job_from_params(params)?;
        cancel.check()?;
        let out = self.engine.generate(&job, &mut *progress, cancel)?;
        cancel.check()?;
        let mut artifacts = Vec::new();
        if !job.score_only {
            check_audio(&out.audio)?;
            progress("wav-encode", 0.995);
            cancel.check()?;
            let left: Vec<f32> = out.audio.iter().step_by(2).copied().collect();
            let right: Vec<f32> = out.audio.iter().skip(1).step_by(2).copied().collect();
            artifacts.push(ArtifactData {
                content_type: "audio/wav",
                ext: "wav",
                bytes: crate::wav::encode_wav_pcm16_stereo(&left, &right, SAMPLE_RATE),
            });
            progress("wav-encode", 1.0);
        }
        if let Some(score) = out.score.filter(|s| !s.trim().is_empty()) {
            #[cfg(feature = "ace-flash")]
            let timing = crate::yue2_backend::score_timing(&score);
            artifacts.push(ArtifactData {
                content_type: "text/vnd.abc",
                ext: "abc",
                bytes: score.into_bytes(),
            });
            #[cfg(feature = "ace-flash")]
            if let Some(timing) = timing {
                artifacts.push(ArtifactData {
                    content_type: "application/json",
                    ext: "json",
                    bytes: timing.serialize_json().into_bytes(),
                });
            }
        }
        if artifacts.is_empty() {
            return Err(AssetAiError::Backend("ace-flash produced no score".into()));
        }
        cancel.check()?;
        Ok(artifacts)
    }
}

#[cfg(feature = "ace-flash")]
mod native {
    use super::{AceFlashEngine, AceFlashJob, AceFlashOutput, SAMPLE_RATE};
    use crate::backend::{BackendCtx, CancelToken, ProgressSink};
    use crate::error::AssetAiError;
    use makepad_ai_common::DiffusionError;
    use makepad_ai_music::ace_flash::FlashRequest;
    use makepad_ai_music::ace_flash_pipeline::{AceFlashHooks, AceFlashPhase, AceFlashPipeline, AceFlashRequest};
    use std::cell::Cell;
    use std::path::{Path, PathBuf};

    /// How much of the job's bar opening the model takes; a warm job starts there.
    pub(super) const LOADED: f64 = 0.02;

    fn gen_err(context: &str, err: DiffusionError) -> AssetAiError {
        match err {
            DiffusionError::Cancelled => AssetAiError::Cancelled,
            err => AssetAiError::Backend(format!("{context}: {err}")),
        }
    }

    /// The error of a song that failed in `phase`. The language model's one request error past
    /// validation is a prompt that "leaves no room in" its context, and only a score the caller
    /// supplied can be that long.
    pub(super) fn song_err(job: &AceFlashJob, phase: AceFlashPhase, err: DiffusionError) -> AssetAiError {
        match err {
            DiffusionError::Workflow(why) if phase == AceFlashPhase::Lm && job.score.is_some() && why.contains("leaves no room in") => {
                AssetAiError::Params(format!("the given `score` is too long: {why}"))
            }
            err => gen_err("ace-flash", err),
        }
    }

    /// The pipeline and the model directory it reads. It keeps tokenizers and file headers in
    /// host memory, and nothing on the device between songs.
    pub struct NativeAceFlashEngine {
        loaded: Option<(PathBuf, AceFlashPipeline)>,
    }

    impl NativeAceFlashEngine {
        pub fn new() -> Self {
            Self { loaded: None }
        }

        /// Open the model in `dir` with `load`. One that is open already reports no progress.
        pub(super) fn open(
            &mut self,
            dir: &Path,
            progress: ProgressSink,
            load: impl FnOnce(&mut AceFlashPipeline) -> Result<(), DiffusionError>,
        ) -> Result<(), AssetAiError> {
            if self.loaded.as_ref().is_some_and(|(loaded, _)| loaded == dir) {
                return Ok(());
            }
            progress("loading ace-flash", 0.0);
            self.unload()?;
            let mut pipeline = AceFlashPipeline::new(dir);
            load(&mut pipeline).map_err(|e| gen_err("ace-flash load", e))?;
            self.loaded = Some((dir.to_path_buf(), pipeline));
            progress("loading ace-flash", LOADED);
            Ok(())
        }
    }

    impl AceFlashEngine for NativeAceFlashEngine {
        fn ensure_loaded(&mut self, ctx: &mut BackendCtx) -> Result<(), AssetAiError> {
            if !super::provisioned() {
                return Err(AssetAiError::Unavailable("ace-flash needs a CUDA or Metal device".into()));
            }
            ctx.ensure_files()?;
            self.open(&ctx.cache_dir.join("music").join("ACE-Music-V1-Flash"), &mut *ctx.progress, AceFlashPipeline::load)
        }

        fn is_resident(&self) -> bool {
            false
        }

        fn unload(&mut self) -> Result<(), AssetAiError> {
            match self.loaded.take() {
                Some((_, mut pipeline)) => pipeline.unload().map_err(|e| gen_err("ace-flash unload", e)),
                None => Ok(()),
            }
        }

        fn generate(&mut self, job: &AceFlashJob, progress: ProgressSink, cancel: &CancelToken) -> Result<AceFlashOutput, AssetAiError> {
            let request = request(job);
            request.validate().map_err(|e| AssetAiError::Params(e.to_string()))?;
            let (_, pipeline) = self.loaded.as_mut().ok_or_else(|| AssetAiError::Backend("ace-flash: not loaded".into()))?;
            let phase = Cell::new(AceFlashPhase::Lm);
            let mut hooks = AceFlashHooks {
                cancel: &|| cancel.yield_if_preempted().is_err(),
                progress: &mut |p| {
                    phase.set(p.phase);
                    let (stage, at) = job_progress(p.phase, p.fraction, job.score_only);
                    progress(stage, at);
                },
            };
            let out = pipeline.generate(&request, &mut hooks).map_err(|e| song_err(job, phase.get(), e))?;
            let t = out.timing;
            eprintln!(
                "[ace-flash] {:.1}s of audio in {:.1}s (lm {:.1}s, encoders {:.1}s, dit {:.1}s, decoder {:.1}s; {} codes)",
                out.samples.len() as f64 / 2.0 / SAMPLE_RATE as f64, t.total_s, t.lm_s, t.enc_s, t.dit_s, t.dec_s, out.codes.len()
            );
            Ok(AceFlashOutput { score: out.score, audio: out.samples })
        }
    }

    pub(super) fn request(job: &AceFlashJob) -> AceFlashRequest {
        let mut request = AceFlashRequest::new(FlashRequest {
            seconds: Some(job.seconds),
            use_abc: job.use_abc,
            score: job.score.clone(),
            ..FlashRequest::new(&job.caption, &job.lyrics, job.seed)
        });
        request.score_only = job.score_only;
        if let Some(steps) = job.steps {
            request.render.steps = steps as usize;
        }
        request
    }

    /// The stage label and the whole job's fraction, from one phase's own 0..1. The bar goes on
    /// from [`LOADED`].
    pub(super) fn job_progress(phase: AceFlashPhase, fraction: f32, score_only: bool) -> (&'static str, f64) {
        let (stage, from, to) = match phase {
            AceFlashPhase::Lm if score_only => ("writing score", LOADED, 1.0),
            AceFlashPhase::Lm => ("writing score & codes", LOADED, 0.30),
            AceFlashPhase::Encoders => ("encoding prompt & lyrics", 0.30, 0.35),
            AceFlashPhase::Dit => ("rendering audio", 0.35, 0.85),
            AceFlashPhase::Decoder => ("decoding & mastering", 0.85, 0.99),
        };
        (stage, crate::yue2_backend::bands::at((from, to), f64::from(fraction)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::GenerateRequestJson;

    const SCORE: &str = "X:1\nL:1/4\nQ:1/4=120\nM:4/4\nK:C\n% verse\nC D E F |\n% chorus\nG A B c |\n";

    /// Sings one frame and returns [`SCORE`], or what it is given.
    #[derive(Default)]
    struct Stub {
        score: Option<&'static str>,
        audio: Option<Vec<f32>>,
        cancels: bool,
    }

    impl AceFlashEngine for Stub {
        fn ensure_loaded(&mut self, _ctx: &mut BackendCtx) -> Result<(), AssetAiError> {
            Ok(())
        }
        fn is_resident(&self) -> bool {
            false
        }
        fn unload(&mut self) -> Result<(), AssetAiError> {
            Ok(())
        }
        fn generate(&mut self, job: &AceFlashJob, _: ProgressSink, cancel: &CancelToken) -> Result<AceFlashOutput, AssetAiError> {
            if self.cancels {
                cancel.cancel();
            }
            Ok(AceFlashOutput {
                score: job.use_abc.then(|| self.score.unwrap_or(SCORE).to_string()),
                audio: if job.score_only { Vec::new() } else { self.audio.take().unwrap_or_else(|| vec![0.1, -0.1]) },
            })
        }
    }

    fn params(f: impl FnOnce(&mut GenerateRequestJson)) -> GenerateParams {
        let mut request = GenerateRequestJson {
            model: "ace-music-v1-flash".to_string(),
            prompt: Some("Bright synth-pop, female lead".to_string()),
            ..GenerateRequestJson::default()
        };
        f(&mut request);
        GenerateParams::from_request(&request).unwrap()
    }

    fn kinds(f: impl FnOnce(&mut GenerateRequestJson)) -> Vec<&'static str> {
        let mut backend = AceFlashBackend::new("ace-music-v1-flash", Box::new(Stub::default()));
        let artifacts = backend
            .generate(&params(f), &mut |_, _| {}, &CancelToken::new())
            .unwrap_or_else(|e| panic!("{e}"));
        artifacts.iter().map(|a| a.content_type).collect()
    }

    #[test]
    fn jobs_take_long_songs_and_keep_the_lyrics_as_written() {
        let lyrics = "[Chorus - Full Band, Stacked Harmonies]\nHold on (oh yeah)";
        let job = job_from_params(&params(|r| {
            r.lyrics = Some(lyrics.into());
            r.seconds = Some(420.0);
        }))
        .unwrap();
        assert_eq!((job.lyrics.as_str(), job.seconds, job.use_abc), (lyrics, 420.0, true));
        assert_eq!(job_from_params(&params(|_| {})).unwrap().seconds, DEFAULT_SECONDS);
        assert_eq!(job_from_params(&params(|r| r.seconds = Some(9000.0))).unwrap().seconds, MAX_SECONDS);
        assert!(!job_from_params(&params(|r| r.score_mode = Some("off".into()))).unwrap().use_abc);
    }

    #[test]
    fn requests_it_cannot_follow_are_refused() {
        let refused = |f: fn(&mut GenerateRequestJson)| matches!(job_from_params(&params(f)), Err(AssetAiError::Params(_)));
        assert!(refused(|r| r.prompt = Some(" ".into())));
        assert!(refused(|r| r.score_mode = Some("melody".into())), "it has no melody-only score");
        assert!(refused(|r| r.seconds = Some(f64::NAN)));
        assert!(refused(|r| {
            r.score_mode = Some("off".into());
            r.score = Some(SCORE.into());
        }));
        assert!(refused(|r| {
            r.score_mode = Some("off".into());
            r.score_only = Some(true);
        }));
    }

    #[test]
    fn a_song_comes_with_its_score_and_timeline() {
        let timeline: &[&str] = if cfg!(feature = "ace-flash") { &["application/json"] } else { &[] };
        assert_eq!(kinds(|_| {}), [&["audio/wav", "text/vnd.abc"], timeline].concat());
        assert_eq!(kinds(|r| r.score_only = Some(true)), [&["text/vnd.abc"], timeline].concat());
        assert_eq!(kinds(|r| r.score_mode = Some("off".into())), ["audio/wav"]);
    }

    /// The timeline a client times lyrics with: two bars of four notes, at the score's tempo.
    #[cfg(feature = "ace-flash")]
    #[test]
    fn the_timeline_follows_the_scores_tempo() {
        use crate::protocol::{SongNoteJson, SongSectionJson, SongTimingJson, SONG_TIMING_FORMAT, SONG_TIMING_VERSION};
        use makepad_micro_serde::DeJson;
        const SLOW: &str = "X:1\nL:1/4\nQ:60\nM:4/4\nK:C\n% verse\nC D E F |\n% chorus\nG A B c |\n";
        for (score, beat) in [(SCORE, 0.5), (SLOW, 1.0)] {
            let mut backend = AceFlashBackend::new("ace-music-v1-flash", Box::new(Stub { score: Some(score), ..Stub::default() }));
            let song = backend.generate(&params(|_| {}), &mut |_, _| {}, &CancelToken::new()).unwrap_or_else(|e| panic!("{e}"));
            let json = song.iter().find(|a| a.content_type == "application/json").expect("a timeline");
            let timing = SongTimingJson::deserialize_json(std::str::from_utf8(&json.bytes).unwrap()).unwrap();
            let section = |name: &str, bar: f64| SongSectionJson {
                name: name.into(),
                start: 4.0 * bar * beat,
                end: 4.0 * (bar + 1.0) * beat,
                notes: (0..4).map(|n| SongNoteJson { start: (4.0 * bar + f64::from(n)) * beat, length: beat }).collect(),
            };
            assert_eq!(timing, SongTimingJson {
                format: SONG_TIMING_FORMAT.into(),
                version: SONG_TIMING_VERSION,
                seconds: 8.0 * beat,
                sections: vec![section("verse", 0.0), section("chorus", 1.0)],
            });
        }
    }

    /// The error of a job on `stub`, cancelled when its progress reaches `cancel_at`.
    fn failure(stub: Stub, cancel_at: f64, f: impl FnOnce(&mut GenerateRequestJson)) -> AssetAiError {
        let cancel = CancelToken::new();
        let mut progress = |_: &str, at: f64| {
            if at >= cancel_at {
                cancel.cancel();
            }
        };
        let result = AceFlashBackend::new("ace-music-v1-flash", Box::new(stub)).generate(&params(f), &mut progress, &cancel);
        result.err().expect("the job fails")
    }

    #[test]
    fn malformed_audio_is_refused() {
        let sung = |audio: Vec<f32>| failure(Stub { audio: Some(audio), ..Stub::default() }, f64::MAX, |_| {}).to_string();
        assert!(sung(Vec::new()).contains("no audio"));
        assert!(sung(vec![0.1; 3]).contains("whole stereo frames"));
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert!(sung(vec![0.1, bad]).contains("not a number"));
        }
        assert_eq!(MAX_SAMPLES, 57_600_000);
        // Zeroed pages: the length alone refuses it, nothing is read.
        assert!(sung(vec![0.0; MAX_SAMPLES + 2]).contains("more than 600 s"));
    }

    #[test]
    fn a_blank_score_is_none() {
        let blank = || Stub { score: Some(" \n\t"), ..Stub::default() };
        assert!(failure(blank(), f64::MAX, |r| r.score_only = Some(true)).to_string().contains("no score"));
        let mut backend = AceFlashBackend::new("ace-music-v1-flash", Box::new(blank()));
        let song = backend.generate(&params(|_| {}), &mut |_, _| {}, &CancelToken::new()).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(song.iter().map(|a| a.content_type).collect::<Vec<_>>(), ["audio/wav"]);
    }

    /// Cancelled while the engine runs, before the WAV is encoded, and once it is.
    #[test]
    fn a_cancelled_job_has_no_artifacts() {
        for (cancels, cancel_at) in [(true, f64::MAX), (false, 0.99), (false, 1.0)] {
            let error = failure(Stub { cancels, ..Stub::default() }, cancel_at, |_| {});
            assert!(matches!(error, AssetAiError::Cancelled), "{cancel_at}: {error}");
        }
        let error = failure(Stub { cancels: true, ..Stub::default() }, f64::MAX, |r| r.score_only = Some(true));
        assert!(matches!(error, AssetAiError::Cancelled), "{error}");
    }

    #[cfg(feature = "ace-flash")]
    #[test]
    fn progress_is_one_bar_over_all_phases() {
        use makepad_ai_music::ace_flash_pipeline::AceFlashPhase::*;
        let bar = |phases: &[_], score_only| -> Vec<f64> {
            phases.iter().flat_map(|&phase| [0.0, 0.5, 1.0].map(|at| native::job_progress(phase, at, score_only).1)).collect()
        };
        let song = bar(&[Lm, Encoders, Dit, Decoder], false);
        assert!(song.windows(2).all(|w| w[0] <= w[1]), "{song:?}");
        // Each phase starts where the one before it ends.
        assert!((1..4).all(|phase| song[3 * phase] == song[3 * phase - 1]), "{song:?}");
        assert_eq!((song[0], song[2], song[5], song[8], song[11]), (native::LOADED, 0.30, 0.35, 0.85, 0.99));
        let score = bar(&[Lm], true);
        assert_eq!((score[0], score[2]), (native::LOADED, 1.0));
    }

    /// Opens like the native engine, from a directory without a model, and sings through its phases.
    #[cfg(feature = "ace-flash")]
    struct Weightless(native::NativeAceFlashEngine);

    #[cfg(feature = "ace-flash")]
    impl AceFlashEngine for Weightless {
        fn ensure_loaded(&mut self, ctx: &mut BackendCtx) -> Result<(), AssetAiError> {
            self.0.open(ctx.cache_dir, &mut *ctx.progress, |_| Ok(()))
        }
        fn is_resident(&self) -> bool {
            self.0.is_resident()
        }
        fn unload(&mut self) -> Result<(), AssetAiError> {
            Ok(())
        }
        fn generate(&mut self, job: &AceFlashJob, progress: ProgressSink, cancel: &CancelToken) -> Result<AceFlashOutput, AssetAiError> {
            use makepad_ai_music::ace_flash_pipeline::AceFlashPhase::*;
            let phases: &[_] = if job.score_only { &[Lm] } else { &[Lm, Encoders, Dit, Decoder] };
            for (&phase, at) in phases.iter().flat_map(|phase| [0.0, 0.5, 1.0].map(|at| (phase, at))) {
                let (stage, at) = native::job_progress(phase, at, job.score_only);
                progress(stage, at);
            }
            Stub::default().generate(job, progress, cancel)
        }
    }

    #[cfg(feature = "ace-flash")]
    #[test]
    fn loading_and_singing_are_one_bar() {
        let registry = crate::registry::embedded_registry();
        let downloader = crate::download::Downloader::new("http://127.0.0.1:1", None).unwrap();
        let cancel = CancelToken::new();
        for score_only in [false, true] {
            let mut backend = AceFlashBackend::new("ace-music-v1-flash", Box::new(Weightless(native::NativeAceFlashEngine::new())));
            for warm in [false, true] {
                let mut bar: Vec<(String, f64)> = Vec::new();
                let mut report = |stage: &str, at: f64| bar.push((stage.into(), at));
                backend
                    .ensure_loaded(&mut BackendCtx {
                        spec: registry.find("ace-music-v1-flash").unwrap(),
                        cache_dir: std::path::Path::new("ace-flash-weightless"),
                        downloader: &downloader,
                        download_progress: &mut |_| {},
                        cancel: &cancel,
                        progress: &mut report,
                    })
                    .unwrap_or_else(|e| panic!("{e}"));
                backend.generate(&params(|r| r.score_only = Some(score_only)), &mut report, &cancel).unwrap_or_else(|e| panic!("{e}"));
                let loading: Vec<f64> = bar.iter().filter(|(stage, _)| stage == "loading ace-flash").map(|&(_, at)| at).collect();
                assert_eq!(loading, if warm { vec![] } else { vec![0.0, native::LOADED] });
                assert!(bar.windows(2).all(|w| w[0].1 <= w[1].1), "{bar:?}");
                assert_eq!(bar.last().unwrap().1, 1.0);
                // Only the end of the job is the end of the bar.
                assert_eq!(bar.iter().filter(|(_, at)| *at >= 1.0).count(), 1, "{bar:?}");
            }
        }
    }

    /// The runtime every stage of the engine renders with, a pinned device included.
    #[cfg(feature = "ace-flash")]
    #[test]
    fn it_is_offered_where_its_graph_runtime_opens() {
        assert_eq!(provisioned(), makepad_ai_common::backend::DeviceRuntime::new().is_ok());
    }

    #[cfg(feature = "ace-flash")]
    #[test]
    fn a_score_that_fills_the_context_is_the_callers_mistake() {
        use makepad_ai_common::DiffusionError;
        use makepad_ai_music::ace_flash_pipeline::AceFlashPhase::*;
        let job = |score: Option<&str>| job_from_params(&params(|r| r.score = score.map(str::to_string))).unwrap();
        let full = || DiffusionError::workflow("flash prompt of 30000 tokens leaves no room in 24576");
        let error = native::song_err(&job(Some(SCORE)), Lm, full());
        assert!(matches!(&error, AssetAiError::Params(why) if why.contains("no room")), "{error}");
        // The loaded pipeline stays.
        assert!(AceFlashBackend::new("ace-music-v1-flash", Box::new(Stub::default())).resident_is_healthy_after_error(&error));
        let broken = |error| matches!(error, AssetAiError::Backend(_));
        assert!(broken(native::song_err(&job(None), Lm, full())), "the model filled it");
        assert!(broken(native::song_err(&job(Some(SCORE)), Decoder, DiffusionError::workflow("spectrum shape"))));
        assert!(broken(native::song_err(&job(Some(SCORE)), Lm, DiffusionError::model("no token to choose from"))));
        let bad_token = DiffusionError::workflow("flash language model: 1 tokens after 30 of 24576");
        assert!(broken(native::song_err(&job(Some(SCORE)), Lm, bad_token)), "not the score's length");
        assert!(matches!(native::song_err(&job(Some(SCORE)), Lm, DiffusionError::Cancelled), AssetAiError::Cancelled));
    }

    #[cfg(feature = "ace-flash")]
    #[test]
    fn a_job_reaches_the_engine_whole() {
        let request = |f: fn(&mut GenerateRequestJson)| native::request(&job_from_params(&params(f)).unwrap());
        let song = request(|r| {
            r.lyrics = Some("[Verse]\nla la (oh)".into());
            r.seconds = Some(30.0);
            r.seed = Some(7);
            r.steps = Some(9);
            r.score = Some(SCORE.into());
        });
        assert_eq!((song.song.caption.as_str(), song.song.lyrics.as_str()), ("Bright synth-pop, female lead", "[Verse]\nla la (oh)"));
        assert_eq!((song.song.seconds, song.song.seed, song.render.steps, song.score_only), (Some(30.0), 7, 9, false));
        assert_eq!((song.song.use_abc, song.song.score.as_deref()), (true, Some(SCORE)));
        let plain = request(|r| r.score_mode = Some("off".into()));
        assert!(!plain.song.use_abc && plain.song.score.is_none());
        assert_eq!(plain.render, makepad_ai_music::ace_flash_dit::FlashRenderOptions::default());
        assert!(request(|r| r.score_only = Some(true)).score_only);
    }

    #[cfg(feature = "ace-flash")]
    #[test]
    fn the_engine_opens_only_a_whole_model_and_is_never_resident() {
        let mut engine = native::NativeAceFlashEngine::new();
        let missing = std::env::temp_dir().join(format!("ace_flash_hub_none_{}", std::process::id()));
        let error = engine.open(&missing, &mut |_, _| {}, |pipeline| pipeline.load()).err().expect("there is no model").to_string();
        assert!(error.contains("model directory"), "{error}");
        assert!(!engine.is_resident());
        let mut run = |f: fn(&mut GenerateRequestJson)| {
            engine.generate(&job_from_params(&params(f)).unwrap(), &mut |_, _| {}, &CancelToken::new()).err().expect("it cannot sing")
        };
        assert!(run(|_| {}).to_string().contains("not loaded"));
        // The model's own limits are the caller's mistake, not a broken backend.
        assert!(matches!(run(|r| r.score = Some("<abc> </abc>".into())), AssetAiError::Params(_)));
        engine.unload().unwrap_or_else(|e| panic!("{e}"));
    }
}
