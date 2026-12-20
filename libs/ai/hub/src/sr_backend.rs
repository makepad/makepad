//! Kandinsky ImageSR 2.0. The transformer sees RGB only. We keep the original
//! alpha at 1x and bicubic-resize and clamp it separately at 2x and 4x.

use crate::backend::{ArtifactData, BackendCtx, CancelToken, ContentBackend, GenerateParams, ProgressSink};
use crate::error::AssetAiError;
use crate::subproc_img::png_header;

pub(crate) const BACKEND: &str = "kandinsky-sr";

pub(crate) fn provisioned() -> bool {
    // The transformer loader needs a working MappedRegion::map as well as a GPU.
    #[cfg(all(feature = "sr-native", unix))]
    { makepad_ai_common::gpu::gpu_device_available() }
    #[cfg(not(all(feature = "sr-native", unix)))]
    { false }
}

/// The stub receives the PNG, scale, creativity and progress sink.
pub type SrFn = Box<dyn FnMut(&[u8], u32, u32, ProgressSink) -> Result<Vec<u8>, AssetAiError> + Send>;

enum Generator {
    Stub(SrFn),
    #[cfg(feature = "sr-native")]
    Native(Option<native::Worker>),
}

pub struct SrBackend {
    model_id: String,
    generator: Generator,
}

impl SrBackend {
    pub fn with_stub(model_id: &str, run: SrFn) -> Self {
        Self { model_id: model_id.into(), generator: Generator::Stub(run) }
    }

    #[cfg(feature = "sr-native")]
    pub fn new_native(model_id: &str) -> Self {
        Self { model_id: model_id.into(), generator: Generator::Native(None) }
    }
}

pub fn check_sr_output(bytes: &[u8], w: usize, h: usize, scale: u32) -> Result<(), AssetAiError> {
    let output = png_header(bytes).filter(|header| header.bit_depth == 8 && matches!(header.color_type, 2 | 6))
        .ok_or_else(|| AssetAiError::Backend("ImageSR expected an 8-bit RGB or RGBA PNG".into()))?;
    let side = |n: usize| u32::try_from(n).ok().and_then(|v| v.checked_mul(scale))
        .filter(|&v| v > 0 && matches!(scale, 1 | 2 | 4))
        .ok_or_else(|| AssetAiError::Backend("invalid ImageSR dimensions or scale".into()));
    let (width, height) = (side(w)?, side(h)?);
    if (output.width, output.height) != (width, height) {
        return Err(AssetAiError::Backend(format!(
            "ImageSR output is {}x{}, expected {width}x{height}", output.width, output.height
        )));
    }
    Ok(())
}

impl ContentBackend for SrBackend {
    fn model_id(&self) -> &str {
        &self.model_id
    }

    fn ensure_loaded(&mut self, ctx: &mut BackendCtx) -> Result<(), AssetAiError> {
        ctx.cancel.check()?;
        match &mut self.generator {
            Generator::Stub(_) => Ok(()),
            #[cfg(feature = "sr-native")]
            Generator::Native(worker) => {
                if !provisioned() {
                    return Err(AssetAiError::Unavailable("ImageSR needs a GPU and mapped model files".into()));
                }
                (ctx.progress)("download", 0.0);
                ctx.ensure_files()?;
                let paths = (ctx.path_by_role("sr-transformer")?, ctx.path_by_role("sr-vae")?);
                if worker.as_ref().is_some_and(|w| w.paths == paths) {
                    return Ok(());
                }
                if let Some(old) = worker.take() {
                    old.close()?;
                }
                *worker = Some(native::Worker::load(paths, ctx.cancel, ctx.progress)?);
                Ok(())
            }
        }
    }

    fn is_resident(&self) -> bool {
        match &self.generator {
            Generator::Stub(_) => false,
            #[cfg(feature = "sr-native")]
            Generator::Native(worker) => worker.is_some(),
        }
    }

    fn unload(&mut self) -> Result<(), AssetAiError> {
        #[cfg(feature = "sr-native")]
        if let Generator::Native(worker) = &mut self.generator {
            if let Some(worker) = worker.take() {
                worker.close()?;
            }
        }
        Ok(())
    }

    fn generate(&mut self, params: &GenerateParams, progress: ProgressSink, cancel: &CancelToken)
        -> Result<Vec<ArtifactData>, AssetAiError>
    {
        cancel.check()?;
        let input = &params.input_bytes;
        let header = png_header(input).filter(|h| h.width != 0 && h.height != 0)
            .ok_or_else(|| AssetAiError::Params(format!("{} needs an input_b64 PNG", self.model_id)))?;
        let options = params.image_upscale();
        let scale = options.upscale_factor.unwrap_or(4);
        let creativity = options.creativity.unwrap_or(4);
        if !matches!(scale, 1 | 2 | 4) || creativity > 8 {
            return Err(AssetAiError::Params("ImageSR needs scale 1, 2 or 4 and creativity 0 to 8".into()));
        }
        progress("decode image", 0.0);
        let bytes = match &mut self.generator {
            Generator::Stub(run) => run(input, scale, creativity, progress)?,
            #[cfg(feature = "sr-native")]
            Generator::Native(worker) => {
                let worker = worker.as_ref().ok_or_else(||
                    AssetAiError::Backend("ImageSR used before ensure_loaded".into()))?;
                let alpha = matches!(header.color_type, 4 | 6);
                let pixels = if alpha {
                    crate::trellis_backend::decode_png_rgba8(input)?.0
                } else {
                    crate::testpattern::decode_png_rgb8(input)?.0
                };
                let (w, h) = (header.width as usize, header.height as usize);
                let output = worker.upscale(pixels, w, h, scale, creativity, cancel, progress)?;
                cancel.check()?;
                progress("encode PNG", 0.99);
                let (w, h) = (w * scale as usize, h * scale as usize);
                if alpha {
                    crate::testpattern::encode_png_rgba(&output, w, h)?
                } else {
                    crate::testpattern::encode_png_rgb8(&output, w, h)?
                }
            }
        };
        cancel.check()?;
        check_sr_output(&bytes, header.width as usize, header.height as usize, scale)?;
        progress("done", 1.0);
        Ok(vec![ArtifactData { content_type: "image/png", ext: "png", bytes }])
    }
}

// Metal graph sessions and device tensors are thread-affine. Only paths,
// owned pixel buffers, progress and cancellation cross this boundary.
#[cfg(feature = "sr-native")]
mod native {
    use super::*;
    use makepad_ai_common::DiffusionError;
    use makepad_ai_vision::kandinsky_sr::{KandinskySr, KsrScale};
    use makepad_ai_vision::kandinsky_sr_model::KsrWeights;
    use std::path::PathBuf;
    use std::sync::mpsc::{self, Receiver, SyncSender};

    enum Event<T> {
        Progress(String, f64),
        Done(makepad_ai_common::Result<T>),
    }

    struct Job {
        pixels: Vec<u8>,
        width: usize,
        height: usize,
        scale: KsrScale,
        creativity: u32,
        cancel: CancelToken,
        reply: SyncSender<Event<Vec<u8>>>,
    }

    pub(super) struct Worker {
        pub paths: (PathBuf, PathBuf),
        jobs: SyncSender<Job>,
        thread: std::thread::JoinHandle<()>,
    }

    fn stopped() -> AssetAiError {
        AssetAiError::Backend("ImageSR worker stopped unexpectedly".into())
    }

    fn receive<T>(events: Receiver<Event<T>>, progress: ProgressSink) -> Result<T, AssetAiError> {
        loop {
            match events.recv().map_err(|_| stopped())? {
                Event::Progress(stage, fraction) => progress(&stage, fraction),
                Event::Done(result) => return result.map_err(|err| match err {
                    DiffusionError::Cancelled => AssetAiError::Cancelled,
                    other => AssetAiError::Backend(format!("ImageSR: {other}")),
                }),
            }
        }
    }

    fn report<T>(tx: &SyncSender<Event<T>>, stage: &str, fraction: f64) -> makepad_ai_common::Result<()> {
        tx.send(Event::Progress(stage.into(), fraction)).map_err(|_| DiffusionError::Cancelled)
    }

    impl Worker {
        pub fn load(paths: (PathBuf, PathBuf), cancel: &CancelToken, progress: ProgressSink)
            -> Result<Self, AssetAiError>
        {
            cancel.check()?;
            let (weights, vae) = paths.clone();
            let cancel = cancel.clone();
            let (jobs, requests) = mpsc::sync_channel::<Job>(0);
            let (boot, events) = mpsc::sync_channel(1);
            let thread = std::thread::Builder::new().name("kandinsky-sr".into()).spawn(move || {
                let prepare = || {
                    report(&boot, "map weights", 0.0)?;
                    let weights = KsrWeights::load(weights)?;
                    KandinskySr::prepare_controlled(
                        weights, &vae, Some(&|| cancel.is_cancelled()),
                        Some(&mut |stage, fraction| report(&boot, stage, fraction)),
                    )
                };
                match prepare() {
                    Err(err) => { let _ = boot.send(Event::Done(Err(err))); }
                    Ok(model) => {
                        let _ = boot.send(Event::Done(Ok(())));
                        while let Ok(job) = requests.recv() {
                            let output = model.upscale_controlled(
                                &job.pixels, job.width, job.height, job.scale, job.creativity,
                                Some(&|| job.cancel.yield_if_preempted().is_err()),
                                Some(&mut |stage, fraction| report(&job.reply, stage, 0.98 * fraction)),
                            );
                            let _ = job.reply.send(Event::Done(output));
                        }
                    }
                }
                // Dropping KandinskySr evicts its owner before the pool is drained.
                makepad_ai_common::gpu::gpu_pool_clear();
            }).map_err(|e| AssetAiError::Backend(format!("start ImageSR: {e}")))?;
            let worker = Self { paths, jobs, thread };
            if let Err(err) = receive(events, progress) {
                worker.close()?;
                return Err(err);
            }
            Ok(worker)
        }

        pub fn upscale(&self, pixels: Vec<u8>, width: usize, height: usize, scale: u32,
            creativity: u32, cancel: &CancelToken, progress: ProgressSink) -> Result<Vec<u8>, AssetAiError>
        {
            let (reply, events) = mpsc::sync_channel(1);
            let scale = KsrScale::from_factor(scale).map_err(|e| AssetAiError::Params(e.to_string()))?;
            self.jobs.send(Job { pixels, width, height, scale, creativity, cancel: cancel.clone(), reply })
                .map_err(|_| stopped())?;
            receive(events, progress)
        }

        pub fn close(self) -> Result<(), AssetAiError> {
            drop(self.jobs);
            self.thread.join().map_err(|_| stopped())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::GenerateRequestJson;
    use crate::testpattern::{encode_png_rgb8, encode_png_rgba};
    use makepad_micro_serde::{DeJson, SerJson};

    const ID: &str = "kandinsky-imagesr-2";

    fn request(upscale: Option<u32>, creativity: Option<u32>) -> GenerateRequestJson {
        let input = encode_png_rgb8(&[64; 8 * 4 * 3], 8, 4).unwrap();
        let body = GenerateRequestJson {
            model: ID.into(), upscale, creativity,
            input_b64: Some(String::from_utf8(makepad_base64::base64_encode(
                &input, &makepad_base64::BASE64_STANDARD,
            )).unwrap()),
            ..Default::default()
        };
        GenerateRequestJson::deserialize_json(&body.serialize_json()).unwrap()
    }

    #[test]
    fn sr_backend_artifacts_and_wire_options() {
        for (factor, level) in [(Some(1), Some(0)), (Some(2), Some(8)), (Some(4), Some(4)), (None, None)] {
            let params = GenerateParams::from_request(&request(factor, level)).unwrap();
            assert_eq!(params.image_upscale().upscale_factor, factor);
            assert_eq!(params.image_upscale().creativity, level);
            let mut backend = SrBackend::with_stub(ID, Box::new(move |png, scale, creativity, progress| {
                assert_eq!(png_header(png).unwrap().width, 8);
                assert_eq!(scale, factor.unwrap_or(4));
                assert_eq!(creativity, level.unwrap_or(4));
                progress("tile 1/1", 0.5);
                let (w, h) = (8 * scale as usize, 4 * scale as usize);
                encode_png_rgb8(&vec![128; w * h * 3], w, h)
            }));
            let mut stages = Vec::new();
            let artifacts = backend.generate(
                &params, &mut |stage, _| stages.push(stage.to_owned()), &CancelToken::new()
            ).unwrap();
            assert_eq!(stages, ["decode image", "tile 1/1", "done"]);
            assert_eq!(artifacts.len(), 1);
            let output = &artifacts[0];
            assert_eq!((output.content_type, output.ext), ("image/png", "png"));
            let (_, w, h) = crate::testpattern::decode_png_rgb8(&output.bytes).unwrap();
            assert_eq!((w, h), (8 * factor.unwrap_or(4), 4 * factor.unwrap_or(4)));
        }
        let rgba = encode_png_rgba(&[255; 4 * 2 * 4], 4, 2).unwrap();
        check_sr_output(&rgba, 2, 1, 2).unwrap();
    }

    #[test]
    fn sr_backend_refuses_creativity_9_and_bad_scale() {
        for body in [request(None, Some(9)), request(Some(3), None)] {
            assert!(matches!(GenerateParams::from_request(&body), Err(AssetAiError::Params(_))));
        }
    }

    #[test]
    fn sr_backend_factor_alias_and_video_off() {
        let mut body = request(None, None);
        body.upscale_factor = Some(1);
        for level in 0..=8 {
            body.creativity = Some(level);
            let params = GenerateParams::from_request(&body).unwrap();
            assert_eq!(params.image_upscale().upscale_factor, Some(1));
            assert_eq!(params.image_upscale().creativity, Some(level));
        }
        body.upscale = Some(4);
        assert!(matches!(GenerateParams::from_request(&body), Err(AssetAiError::Params(_))));
        let mut video = request(Some(1), None);
        video.model = "video-enhance".into();
        assert_eq!(GenerateParams::from_request(&video).unwrap().upscale, None);
    }

    #[test]
    fn sr_backend_missing_input_and_cancel_before_start() {
        let mut backend = SrBackend::with_stub(ID, Box::new(|_, _, _, _| unreachable!()));
        let mut params = GenerateParams::from_request(&request(None, None)).unwrap();
        let cancel = CancelToken::new();
        cancel.cancel();
        assert_eq!(backend.generate(&params, &mut |_, _| {}, &cancel).unwrap_err(), AssetAiError::Cancelled);
        params.input_bytes.clear();
        assert!(matches!(backend.generate(&params, &mut |_, _| {}, &CancelToken::new()), Err(AssetAiError::Params(_))));
    }

    #[test]
    fn sr_backend_wrong_output_size() {
        let params = GenerateParams::from_request(&request(Some(2), None)).unwrap();
        let mut backend = SrBackend::with_stub(ID, Box::new(|png, _, _, _| Ok(png.to_vec())));
        let err = backend.generate(&params, &mut |_, _| {}, &CancelToken::new()).unwrap_err();
        assert!(matches!(err, AssetAiError::Backend(message) if message.contains("expected 16x8")));
    }

    #[test]
    fn sr_backend_dispatch() {
        let spec = crate::registry::embedded_registry().find(ID).unwrap();
        assert_eq!(crate::backend::backend_compiled(BACKEND), cfg!(feature = "sr-native"));
        assert_eq!(crate::backend::create_backend(spec).is_ok(), cfg!(feature = "sr-native"));
        assert_eq!(crate::backend::backend_provisioned(BACKEND), provisioned());
        if !cfg!(all(feature = "sr-native", unix)) {
            assert!(!provisioned());
        }
    }
}
