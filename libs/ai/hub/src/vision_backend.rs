//! The `vision` domain: one image + one prompt in, one text answer out.
//!
//! This is a chat-shaped service, not an image-generation one. The weights —
//! the same Qwen3.8-27B language GGUF the `text` domain serves, plus the
//! mmproj vision tower — stay resident on a dedicated thread between
//! requests, exactly like [`crate::llm_backend`]'s session; a request costs
//! one image encode plus a short greedy decode, not a model load. That is the
//! whole reason a "vision worker" belongs on the same node service as chat
//! rather than in a batch CLI: the answer is interactive once the box is warm.
//!
//! Wire contract (what a client codes against):
//!
//! ```text
//! POST /generate {"model":"qwen3.8-27b-vision","domain":"vision",
//!                 "prompt":"<full prompt>","input_b64":"<PNG or JPEG>",
//!                 "max_tokens":220}                       -> {"job_id":...}
//! GET  /job/<id>  -> running{stage,progress,partial_text}
//!                 -> done{text, artifacts:[text/plain]}
//!                 -> error{error}
//! ```
//!
//! The answer lands in `JobStatusJson::text` on completion and grows in
//! `partial_text` while the turn decodes (the same streaming field chat uses),
//! and it is also persisted as the job's `text/plain` artifact so the ordinary
//! `/artifact/<id>` handoff works for a caller that wants bytes.
//!
//! SHEET TIER. A vision turn's cost is dominated by how many image tokens the
//! tower produces: an input downscaled to 512 px on its longest edge becomes a
//! 32x32 patch grid = 1024 patches = 256 image tokens, and 256 px becomes 64
//! image tokens. Measured peak with the Q4_K_M language model resident:
//! ~24.6 GB at 512 px / max_context 4096, ~21.0 GB at 256 px / max_context
//! 2048. So the tier is chosen ONCE, at load, from the free VRAM the box
//! actually reports (see [`tier_for_free_vram`]) and logged — a request never
//! silently gets a different tier than the one the box was sized for.

use crate::backend::GenerateParams;
#[cfg(feature = "llm")]
use crate::backend::{ArtifactData, BackendCtx, CancelToken, ContentBackend, ProgressSink};
use crate::error::AssetAiError;

pub use crate::control_image::{
    check_image_dimensions, check_image_dimensions_within, image_kind, ImageKind, MAX_INPUT_BYTES,
    MAX_INPUT_PIXELS,
};

/// Hard cap on generated answer tokens, whatever the request asks for.
pub const MAX_NEW_TOKENS: u32 = 512;

/// ChatML prefix that opens the user turn and the image.
pub const VISION_PREFIX: &str = "<|im_start|>user\n<|vision_start|>";

/// Assembles the text that follows the image embeddings: the caller's whole
/// prompt, then the assistant turn with an empty think block (this model runs
/// an open think block by default, and a vision answer wants the visible
/// text — the same closed-think prefill the annotate CLI uses).
pub fn vision_suffix(prompt: &str) -> String {
    format!(
        "<|vision_end|>{prompt}<|im_end|>\n<|im_start|>assistant\n<think>\n\n</think>\n\n"
    )
}

/// How big an image the tower is fed, and how much context the session
/// reserves for it. One decision per load, never per request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SheetTier {
    /// Longest edge the input is downscaled to before preprocessing.
    pub sheet_px: u32,
    /// Session context window.
    pub max_context: u32,
}

/// The tier a 32 GB+ box runs: 256 image tokens, room for a long prompt.
pub const LARGE_SHEET: SheetTier = SheetTier {
    sheet_px: 512,
    max_context: 4096,
};

/// The tier a 24 GB box runs: 64 image tokens, halved context. Measured to
/// fit a GPU-A alongside the same Q4_K_M weights.
pub const SMALL_SHEET: SheetTier = SheetTier {
    sheet_px: 256,
    max_context: 2048,
};

/// Free VRAM the large sheet needs beside the model's own weights (its gguf
/// and tower files): the 27B's measured 24.6 GB peak, with headroom, made
/// 30 GB free for its 17.2 GB of files. Relative to the weights, so a small
/// model is not held to the 27B's bar: the 4B CI judge model ran its 512 px
/// sheet on one hub and its 256 px sheet on a 24 GB one, and the same grab
/// (a dark window with a thin toolbar) passed on the first and failed on the
/// second (11-17).
pub const LARGE_SHEET_WORK_MB: u64 = 13 * 1024;

/// Picks the sheet tier from the box's free VRAM at load time, for a model
/// whose files take `weights_mb`.
///
/// `None` — no NVML on this machine — is a Metal/unified-memory box, not a
/// small one: there is no CUDA VRAM ceiling to protect and the large sheet is
/// the shape this tower was measured on there (24.6 GB peak). Guessing small
/// would quietly halve the answer quality on the machine most likely to be
/// serving a single interactive user.
pub fn tier_for_free_vram(free_mb: Option<u64>, weights_mb: u64) -> SheetTier {
    match free_mb {
        Some(mb) if mb < weights_mb + LARGE_SHEET_WORK_MB => SMALL_SHEET,
        _ => LARGE_SHEET,
    }
}

/// Request-shape validation for the vision domain, applied at `POST
/// /generate` so a caller gets a 400 instead of a queued job that fails on
/// the worker minutes later.
///
/// It deliberately does NOT decode the image: base64 decoding already
/// happened (bad base64 is refused by `GenerateParams::from_request`), and
/// pixel-level checks belong with the decode itself
/// ([`decode_image_rgb8`]).
pub fn validate_vision_params(params: &GenerateParams) -> Result<(), AssetAiError> {
    if params.pull_only {
        // A pull job carries no image and never reaches generation.
        return Ok(());
    }
    if params.prompt.trim().is_empty() {
        return Err(AssetAiError::Params(
            "vision: prompt is required (the question to ask about the image)".to_string(),
        ));
    }
    if params.input_bytes.is_empty() {
        return Err(AssetAiError::Params(
            "vision: input_b64 is required (a PNG or JPEG image)".to_string(),
        ));
    }
    if params.input_bytes.len() > MAX_INPUT_BYTES {
        return Err(AssetAiError::Params(format!(
            "vision: input image is {} bytes, over the {MAX_INPUT_BYTES} byte limit",
            params.input_bytes.len()
        )));
    }
    // Eight bytes of magic, checked here rather than only at decode time: a
    // payload that is not an image at all would otherwise be admitted, wait
    // in the queue, and cost a cold box a full model load before failing.
    // What CANNOT be decided here is whether a real PNG decodes — that is the
    // decoder's answer, and it needs the weights' worker anyway.
    image_kind(&params.input_bytes).map(|_| ())
}

/// Decodes a PNG or JPEG request payload into tightly packed RGB8.
pub fn decode_image_rgb8(bytes: &[u8]) -> Result<(Vec<u8>, usize, usize), AssetAiError> {
    decode_image_rgb8_within(bytes, MAX_INPUT_PIXELS)
}

/// [`decode_image_rgb8`] with a caller-chosen pixel ceiling.
pub fn decode_image_rgb8_within(
    bytes: &[u8],
    max_pixels: usize,
) -> Result<(Vec<u8>, usize, usize), AssetAiError> {
    match image_kind(bytes)? {
        ImageKind::Png => decode_png(bytes, max_pixels),
        ImageKind::Jpeg => decode_jpeg(bytes, max_pixels),
        ImageKind::Clip => decode_clip_first_frame(bytes, max_pixels),
    }
}

/// First frame of an mp4/mov payload, decoded from RAM by the platform's
/// hardware decoder — no temp file anywhere (Media Foundation byte stream
/// on Windows, mp4 demux + VideoToolbox stream session on macOS).
#[cfg(feature = "video")]
fn decode_clip_first_frame(
    bytes: &[u8],
    max_pixels: usize,
) -> Result<(Vec<u8>, usize, usize), AssetAiError> {
    let frame = makepad_video::decode_first_frame_from_bytes(bytes)
        .map_err(|e| AssetAiError::Params(format!("vision: clip decode: {e}")))?;
    let (w, h) = (frame.width as usize, frame.height as usize);
    check_image_dimensions_within(w, h, max_pixels)?;
    Ok((frame.to_rgb8(), w, h))
}

#[cfg(not(feature = "video"))]
fn decode_clip_first_frame(
    _bytes: &[u8],
    _max_pixels: usize,
) -> Result<(Vec<u8>, usize, usize), AssetAiError> {
    Err(AssetAiError::Params(
        "vision: clip inputs need a build with the `video` feature".to_string(),
    ))
}

fn decode_png(bytes: &[u8], max_pixels: usize) -> Result<(Vec<u8>, usize, usize), AssetAiError> {
    use makepad_zune_core::options::DecoderOptions;
    use makepad_zune_png::PngDecoder;
    let options = DecoderOptions::default().png_set_strip_to_8bit(true);
    let mut decoder = PngDecoder::new_with_options(std::io::Cursor::new(bytes), options);
    decoder
        .decode_headers()
        .map_err(|e| AssetAiError::Params(format!("vision: png decode: {e:?}")))?;
    let info = decoder
        .info()
        .cloned()
        .ok_or_else(|| AssetAiError::Params("vision: png decode: no header info".into()))?;
    let (width, height) = (info.width, info.height);
    check_image_dimensions_within(width, height, max_pixels)?;
    let colorspace = decoder
        .colorspace()
        .ok_or_else(|| AssetAiError::Params("vision: png decode: no colorspace".into()))?;
    let components = colorspace.num_components();
    if components == 0 {
        return Err(AssetAiError::Params(
            "vision: png decode: zero color channels".into(),
        ));
    }
    let pixels = decoder
        .decode_raw()
        .map_err(|e| AssetAiError::Params(format!("vision: png decode: {e:?}")))?;
    Ok((to_rgb8(&pixels, width * height, components), width, height))
}

fn jpeg_header(bytes: &[u8]) -> Result<(
    makepad_zune_jpeg::JpegDecoder<makepad_zune_core::bytestream::ZCursor<&[u8]>>,
    (usize, usize),
), AssetAiError> {
    use makepad_zune_jpeg::makepad_zune_core::bytestream::ZCursor;
    use makepad_zune_jpeg::makepad_zune_core::colorspace::ColorSpace;
    use makepad_zune_jpeg::makepad_zune_core::options::DecoderOptions;
    use makepad_zune_jpeg::JpegDecoder;
    let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGB);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(bytes), options);
    decoder
        .decode_headers()
        .map_err(|e| AssetAiError::Params(format!("vision: jpeg decode: {e:?}")))?;
    let dimensions = decoder
        .dimensions()
        .ok_or_else(|| AssetAiError::Params("vision: jpeg decode: no dimensions".into()))?;
    Ok((decoder, dimensions))
}

/// Dimensions used by the chat tower, before allocating pixels.
#[cfg(feature = "llm")]
pub(crate) fn image_dimensions(bytes: &[u8]) -> Result<(usize, usize), AssetAiError> {
    let (width, height) = match image_kind(bytes)? {
        ImageKind::Png => {
            let header = crate::subproc_img::png_header(bytes)
                .ok_or_else(|| AssetAiError::Params("vision: png decode: missing IHDR".into()))?;
            (header.width as usize, header.height as usize)
        }
        ImageKind::Jpeg => jpeg_header(bytes)?.1,
        #[cfg(all(feature = "video", target_os = "windows"))]
        ImageKind::Clip => {
            let decoder = makepad_video::VideoFileDecoder::open_bytes(bytes)
                .map_err(|e| AssetAiError::Params(format!("vision: clip decode: {e}")))?;
            (decoder.info().width as usize, decoder.info().height as usize)
        }
        #[cfg(all(feature = "video", not(target_os = "windows")))]
        ImageKind::Clip => {
            let first = makepad_video::mp4_first_frame::first_access_unit(bytes)
                .map_err(|e| AssetAiError::Params(format!("vision: clip decode: {e}")))?;
            (first.width as usize, first.height as usize)
        }
        #[cfg(not(feature = "video"))]
        ImageKind::Clip => return Err(AssetAiError::Params(
            "vision: clip inputs need a build with the `video` feature".into(),
        )),
    };
    check_image_dimensions(width, height)?;
    Ok((width, height))
}

fn decode_jpeg(bytes: &[u8], max_pixels: usize) -> Result<(Vec<u8>, usize, usize), AssetAiError> {
    let (mut decoder, (width, height)) = jpeg_header(bytes)?;
    check_image_dimensions_within(width, height, max_pixels)?;
    let pixels = decoder
        .decode()
        .map_err(|e| AssetAiError::Params(format!("vision: jpeg decode: {e:?}")))?;
    let components = if width * height != 0 {
        (pixels.len() / (width * height)).max(1)
    } else {
        1
    };
    Ok((to_rgb8(&pixels, width * height, components), width, height))
}

/// Any component count -> tightly packed RGB8 (alpha dropped, luma
/// replicated). Short input is zero-filled rather than panicking: a truncated
/// decode is a bad request, not a crash.
fn to_rgb8(src: &[u8], pixel_count: usize, components: usize) -> Vec<u8> {
    let mut out = vec![0u8; pixel_count * 3];
    for i in 0..pixel_count {
        let p = i * components;
        if p + components > src.len() {
            break;
        }
        if components >= 3 {
            out[i * 3..i * 3 + 3].copy_from_slice(&src[p..p + 3]);
        } else {
            let luma = src[p];
            out[i * 3] = luma;
            out[i * 3 + 1] = luma;
            out[i * 3 + 2] = luma;
        }
    }
    out
}

pub(crate) use crate::control_image::fitted_size;

/// How a tower cuts pictures into tokens, read from its projector file.
#[cfg(feature = "llm")]
#[derive(Clone)]
pub(crate) enum PictureConfig {
    Qwen(makepad_ai_llm::VisionConfig),
    Gemma4(makepad_ai_llm::Gemma4VisionConfig),
}

#[cfg(feature = "llm")]
impl PictureConfig {
    pub(crate) fn from_gguf(gguf: &makepad_ai_llm::GgufFile) -> Result<Self, String> {
        let kind = gguf.get_value("clip.vision.projector_type").and_then(|value| value.as_string());
        let config = if kind.is_some_and(|kind| kind.to_string_lossy() == "gemma4v") {
            makepad_ai_llm::Gemma4VisionConfig::from_gguf(gguf).map(Self::Gemma4)
        } else {
            makepad_ai_llm::VisionConfig::from_gguf(gguf).map(Self::Qwen)
        };
        config.map_err(|e| format!("load vision tower: {e:?}"))
    }

    /// The size a picture is shrunk to for the tower. Gemma 4 scales every
    /// picture to its token budget itself, best from the original.
    pub(crate) fn fitted_size(&self, width: usize, height: usize, max_edge: usize) -> (usize, usize) {
        match self {
            Self::Qwen(_) => fitted_size(width, height, max_edge),
            Self::Gemma4(_) => (width, height),
        }
    }

    pub(crate) fn token_grid(&self, width: usize, height: usize) -> Result<(usize, usize), String> {
        match self {
            Self::Qwen(config) => Ok(config.token_grid(width, height)),
            Self::Gemma4(config) => config.token_grid(width, height).map_err(|e| e.to_string()),
        }
    }

    /// The picture to compile the tower's graph with. Gemma 4's graph depends
    /// on the aspect ratio, so it gets a camera's.
    pub(crate) fn warm_size(&self, px: usize) -> (usize, usize) {
        match self {
            Self::Qwen(_) => (px, px),
            Self::Gemma4(_) => (640, 480),
        }
    }
}

/// What a chat model needs of the projector whose pictures it reads.
#[cfg(feature = "llm")]
#[derive(Clone, Copy, Debug)]
pub(crate) struct PictureReader {
    pub(crate) gemma4: bool,
    /// The model's embedding length.
    pub(crate) width: usize,
}

#[cfg(feature = "llm")]
impl PictureReader {
    pub(crate) fn of(session: &makepad_ai_llm::LlamaSession) -> Result<Self, String> {
        let width = session.model().embedding_length().map_err(|e| e.to_string())? as usize;
        Ok(Self { gemma4: session.vocab().gemma4().is_some(), width })
    }

    /// Refuses a projector made for another model.
    pub(crate) fn check(self, config: &PictureConfig) -> Result<(), String> {
        let fits = match config {
            PictureConfig::Qwen(c) => !self.gemma4 && c.proj_dim == self.width,
            PictureConfig::Gemma4(c) => self.gemma4 && c.proj_dim == self.width,
        };
        if fits { Ok(()) } else { Err("the vision projector belongs to a different model".into()) }
    }
}

/// A vision tower of either family.
#[cfg(feature = "llm")]
pub(crate) enum PictureTower {
    Qwen(makepad_ai_llm::VisionTower),
    Gemma4(makepad_ai_llm::Gemma4VisionTower),
}

#[cfg(feature = "llm")]
impl PictureTower {
    /// `reader`, when it is known, must fit the projector before it loads.
    pub(crate) fn load(path: &std::path::Path, reader: Option<PictureReader>) -> Result<Self, String> {
        let name = path.to_string_lossy();
        let header = makepad_ai_llm::GgufFile::open(path).map_err(|e| format!("open mmproj: {e:?}"))?;
        let config = PictureConfig::from_gguf(&header)?;
        if let Some(reader) = reader {
            reader.check(&config)?;
        }
        let tower = match config {
            PictureConfig::Qwen(_) => makepad_ai_llm::VisionTower::load(&name).map(Self::Qwen),
            PictureConfig::Gemma4(_) => makepad_ai_llm::Gemma4VisionTower::load(&name).map(Self::Gemma4),
        };
        tower.map_err(|e| format!("load vision tower: {e:?}"))
    }

    /// Keep one compiled grid at a time: on CUDA each holds its own device copy
    /// of the tower's weights. Gemma 4's tower never keeps more.
    pub(crate) fn keep_one_graph(&mut self) {
        if let Self::Qwen(tower) = self {
            tower.set_graph_cache_cap(1);
        }
    }

    pub(crate) fn config(&self) -> PictureConfig {
        match self {
            Self::Qwen(tower) => PictureConfig::Qwen(tower.config.clone()),
            Self::Gemma4(tower) => PictureConfig::Gemma4(tower.config.clone()),
        }
    }

    pub(crate) fn device_description(&self) -> String {
        match self {
            Self::Qwen(tower) => tower.device_description(),
            Self::Gemma4(_) => "the default device".to_string(),
        }
    }

    /// The embeddings of a picture and its token grid `(width, height)`.
    pub(crate) fn encode(&mut self, rgb: &[u8], width: usize, height: usize) -> Result<(Vec<f32>, usize, usize), String> {
        match self {
            Self::Qwen(tower) => {
                let prepared = makepad_ai_llm::preprocess_rgb8(rgb, width, height, &tower.config)
                    .map_err(|e| format!("preprocess picture: {e:?}"))?;
                let embeddings = tower.encode(&prepared).map_err(|e| format!("encode picture: {e:?}"))?;
                Ok((embeddings, prepared.tokens_w(), prepared.tokens_h()))
            }
            Self::Gemma4(tower) => {
                let image = tower.encode_rgb8(rgb, width, height).map_err(|e| format!("encode picture: {e:?}"))?;
                Ok((image.embeddings, image.tokens_w, image.tokens_h))
            }
        }
    }
}

/// Box-average downscale so the longest edge is at most `max_edge`, aspect
/// preserved. Images already inside the budget pass through untouched —
/// upscaling would only spend image tokens on invented pixels.
pub fn downscale_to_fit(
    rgb: &[u8],
    width: usize,
    height: usize,
    max_edge: usize,
) -> (Vec<u8>, usize, usize) {
    let (dst_w, dst_h) = fitted_size(width, height, max_edge);
    if (dst_w, dst_h) == (width, height) {
        return (rgb.to_vec(), width, height);
    }
    let mut out = vec![0u8; dst_w * dst_h * 3];
    for y in 0..dst_h {
        let sy0 = y * height / dst_h;
        let sy1 = (((y + 1) * height) / dst_h).max(sy0 + 1).min(height);
        for x in 0..dst_w {
            let sx0 = x * width / dst_w;
            let sx1 = (((x + 1) * width) / dst_w).max(sx0 + 1).min(width);
            let mut acc = [0u32; 3];
            let mut n = 0u32;
            for sy in sy0..sy1 {
                let row = sy * width;
                for sx in sx0..sx1 {
                    let p = (row + sx) * 3;
                    if p + 3 > rgb.len() {
                        continue;
                    }
                    acc[0] += rgb[p] as u32;
                    acc[1] += rgb[p + 1] as u32;
                    acc[2] += rgb[p + 2] as u32;
                    n += 1;
                }
            }
            let d = (y * dst_w + x) * 3;
            if n > 0 {
                out[d] = (acc[0] / n) as u8;
                out[d + 1] = (acc[1] / n) as u8;
                out[d + 2] = (acc[2] / n) as u8;
            }
        }
    }
    (out, dst_w, dst_h)
}

/// The vision domain's registry contract: what [`VisionBackend::ensure_loaded`]
/// will look for. Checked by the crate tests so a hand-edited registry cannot
/// ship an entry this backend has no way to load.
pub fn spec_is_servable(spec: &crate::registry::ModelSpec) -> Result<(), String> {
    if spec.domain != crate::registry::Domain::Vision {
        return Err(format!("model {} is not in the vision domain", spec.id));
    }
    for role in ["llm-gguf", "mmproj"] {
        if spec.file_by_role(role).is_none() {
            return Err(format!("model {} has no {role:?} artifact", spec.id));
        }
    }
    Ok(())
}

/// The device a language session gets here: the native one, or the one that
/// `MAKEPAD_LLM_BACKEND` names. `None` when it does not start. Probed once.
#[cfg(feature = "llm")]
pub(crate) fn llm_device() -> Option<makepad_ai_llm::ExecBackendKind> {
    static PROBE: std::sync::OnceLock<Option<makepad_ai_llm::ExecBackendKind>> = std::sync::OnceLock::new();
    *PROBE.get_or_init(|| makepad_ai_llm::ExecRuntime::new().ok().map(|device| device.backend_kind()))
}

/// True when this machine has a device the vision tower and the language
/// session can actually run on (Metal on macOS, CUDA on Windows/Linux).
///
/// Probed ONCE and memoised: `/models` and `/health` ask per model per
/// request, and binding a device is not free.
///
/// File presence is deliberately NOT part of this: `backend_provisioned` sees
/// only a backend name, and a missing GGUF is already the honest
/// `absent`/`downloading` model state that `ensure_loaded` resolves by
/// pulling it.
pub fn vision_provisioned() -> bool {
    #[cfg(feature = "llm")]
    {
        llm_device().is_some()
    }
    #[cfg(not(feature = "llm"))]
    {
        false
    }
}

#[cfg(feature = "llm")]
pub use resident::VisionBackend;

#[cfg(feature = "llm")]
mod resident {
    use super::*;
    use std::path::PathBuf;

    /// The resident vision model: a tower + a session on ONE thread, kept
    /// warm across requests. A second `VisionBackend` for the same model id
    /// is never created (the service holds one backend object per model), and
    /// `unload` is the only thing that drops the weights.
    pub struct VisionBackend {
        model_id: String,
        worker: Option<worker::VisionWorker>,
        /// The (language gguf, mmproj) pair the live worker was spawned from;
        /// a registry change to either respawns instead of answering from
        /// weights nobody asked for.
        loaded: Option<(PathBuf, PathBuf)>,
    }

    impl VisionBackend {
        pub fn new(model_id: &str) -> Self {
            Self {
                model_id: model_id.to_string(),
                worker: None,
                loaded: None,
            }
        }

        /// Brings the tower + session up from an explicit file pair at an
        /// explicit tier. `ensure_loaded` is this plus the registry/cache
        /// resolution in front of it; it is public because loading a local
        /// pair is a real thing to do (the smoke test, a box serving weights
        /// that never came from Hugging Face) and because the alternative
        /// would be a private copy of the same three lines.
        ///
        /// Idempotent for an unchanged pair; a changed one drops the old
        /// session BEFORE loading the new (two 15 GiB residents of the same
        /// model would be an OOM, not a handover).
        pub fn load_from_paths(
            &mut self,
            gguf: PathBuf,
            mmproj: PathBuf,
            tier: SheetTier,
            progress: &mut dyn FnMut(&str, f64),
        ) -> Result<(), AssetAiError> {
            let want = (gguf.clone(), mmproj.clone());
            if self.worker.is_some() && self.loaded.as_ref() == Some(&want) {
                return Ok(());
            }
            for (what, path) in [("language model", &gguf), ("vision projector", &mmproj)] {
                if !path.is_file() {
                    return Err(AssetAiError::Backend(format!(
                        "vision load: {} has no {what} at {}", self.model_id, path.display()
                    )));
                }
            }
            self.worker = None;
            self.loaded = None;
            let worker = worker::VisionWorker::spawn(
                gguf,
                mmproj,
                tier,
                self.model_id.clone(),
                progress,
            )
            .map_err(|e| AssetAiError::Backend(format!("vision load: {e}")))?;
            self.worker = Some(worker);
            self.loaded = Some(want);
            Ok(())
        }
    }

    impl ContentBackend for VisionBackend {
        fn model_id(&self) -> &str {
            &self.model_id
        }

        fn ensure_loaded(&mut self, ctx: &mut BackendCtx) -> Result<(), AssetAiError> {
            ctx.ensure_files()?;
            let gguf = ctx.path_by_role("llm-gguf")?;
            let mmproj = ctx.path_by_role("mmproj")?;
            if self.worker.is_some()
                && self.loaded.as_ref() == Some(&(gguf.clone(), mmproj.clone()))
            {
                return Ok(());
            }
            // The tier is a load-time decision, taken against the VRAM the
            // box has free RIGHT NOW rather than against its card's spec: a
            // box already holding the text model has less to give.
            let bytes = |p: &PathBuf| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
            let tier = tier_for_free_vram(
                crate::residency::fresh_free_mb(),
                (bytes(&gguf) + bytes(&mmproj)) >> 20,
            );
            let gb = bytes(&gguf) as f64 / 1e9;
            (ctx.progress)(
                &format!(
                    "load vision gguf ({gb:.1}GB) + tower, {}px sheet",
                    tier.sheet_px
                ),
                0.1,
            );
            self.load_from_paths(gguf, mmproj, tier, ctx.progress)?;
            (ctx.progress)("vision session ready", 0.9);
            Ok(())
        }

        fn is_resident(&self) -> bool {
            self.worker.is_some()
        }

        fn unload(&mut self) -> Result<(), AssetAiError> {
            // Dropping the worker closes its thread; the tower's context and
            // the session's weights are released there.
            self.worker = None;
            self.loaded = None;
            Ok(())
        }

        fn generate(
            &mut self,
            params: &GenerateParams,
            progress: ProgressSink,
            cancel: &CancelToken,
        ) -> Result<Vec<ArtifactData>, AssetAiError> {
            self.generate_streamed(params, progress, &mut |_| {}, cancel)
        }

        fn generate_streamed(
            &mut self,
            params: &GenerateParams,
            progress: ProgressSink,
            on_text: &mut dyn FnMut(&str),
            cancel: &CancelToken,
        ) -> Result<Vec<ArtifactData>, AssetAiError> {
            if params.pull_only {
                return Ok(Vec::new());
            }
            validate_vision_params(params)?;
            let worker = self.worker.as_ref().ok_or_else(|| {
                AssetAiError::Backend("vision backend used before ensure_loaded".to_string())
            })?;
            let tier = worker.tier();

            progress("decode image", 0.02);
            let (rgb, width, height) = decode_image_rgb8(&params.input_bytes)?;
            cancel.check()?;
            let (fit_w, fit_h) = worker.config().fitted_size(width, height, tier.sheet_px as usize);
            let (rgb, width, height) = downscale_to_fit(&rgb, width, height, fit_w.max(fit_h));

            let answer = worker
                .ask(
                    worker::VisionAsk {
                        prompt: params.prompt.clone(),
                        rgb,
                        width,
                        height,
                        max_new_tokens: params.max_tokens.min(MAX_NEW_TOKENS).max(1),
                    },
                    cancel,
                    progress,
                    on_text,
                )
                .map_err(|e| {
                    if e == "cancelled" {
                        AssetAiError::Cancelled
                    } else {
                        AssetAiError::Backend(format!("vision: {e}"))
                    }
                })?;

            progress("done", 1.0);
            Ok(vec![ArtifactData {
                content_type: "text/plain; charset=utf-8",
                ext: "txt",
                bytes: answer.into_bytes(),
            }])
        }
    }

    mod worker {
        use super::*;
        use crate::llm_backend::gemma4_chat::EmptySession;
        use makepad_ai_llm::{
            Gemma4Chat, Gemma4Image, Gemma4Message, Gemma4Part, Gemma4Reply, Gemma4Span, LlamaSession,
            LlamaSessionConfig,
        };
        use std::sync::mpsc;

        /// One question about one image.
        pub struct VisionAsk {
            pub prompt: String,
            /// Already at the size [`PictureConfig::fitted_size`] gives.
            pub rgb: Vec<u8>,
            pub width: usize,
            pub height: usize,
            pub max_new_tokens: u32,
        }

        pub enum WorkerEvent {
            Stage(String, f64),
            /// Full answer text so far — prefix-stable snapshots, never
            /// deltas, the same convention the chat lane publishes as
            /// `partial_text`.
            Text(String),
            Done(Result<String, String>),
        }

        enum WorkerMsg {
            Ask(VisionAsk, CancelToken, mpsc::Sender<WorkerEvent>),
        }

        /// Handle to the thread that owns the resident tower + session.
        /// `VisionTower` and `LlamaSession` are `!Send`, so they are built and
        /// used only there; this handle is Send and lives exactly as long as
        /// the backend object the service keeps across jobs.
        pub struct VisionWorker {
            tx: mpsc::Sender<WorkerMsg>,
            tier: SheetTier,
            config: PictureConfig,
        }

        impl VisionWorker {
            pub(crate) fn config(&self) -> &PictureConfig {
                &self.config
            }

            pub fn tier(&self) -> SheetTier {
                self.tier
            }

            pub fn spawn(
                gguf: PathBuf,
                mmproj: PathBuf,
                tier: SheetTier,
                model_id: String,
                progress: &mut dyn FnMut(&str, f64),
            ) -> Result<Self, String> {
                enum BootEvt {
                    Progress(String, f64),
                    Ready(Result<PictureConfig, String>),
                }
                let (tx, rx) = mpsc::channel::<WorkerMsg>();
                let (boot_tx, boot_rx) = mpsc::channel::<BootEvt>();
                std::thread::Builder::new()
                    .name("vision-worker".to_string())
                    .spawn(move || {
                        let loaded = (|| -> Result<
                            (PictureTower, LlamaSession, EmptySession, PictureConfig),
                            String,
                        > {
                            let _ = boot_tx
                                .send(BootEvt::Progress("load vision tower".into(), 0.15));
                            let mut tower = PictureTower::load(&mmproj, None)?;
                            let config = tower.config();
                            let defaults = LlamaSessionConfig::default();
                            let mut session = LlamaSession::load_with_progress(
                                &gguf,
                                LlamaSessionConfig {
                                    max_context: Some(tier.max_context),
                                    // The mixture model takes a whole picture
                                    // in one batch, and memory is planned
                                    // from the batch size.
                                    prefill_batch_size: match &config {
                                        PictureConfig::Qwen(_) => defaults.prefill_batch_size,
                                        PictureConfig::Gemma4(c) => c.max_tokens.max(512),
                                    },
                                    ..defaults
                                },
                                &mut |stage, frac| {
                                    let _ = boot_tx.send(BootEvt::Progress(
                                        stage.to_string(),
                                        0.2 + frac * 0.7,
                                    ));
                                },
                            )
                            .map_err(|e| format!("load llm session: {e:?}"))?;
                            PictureReader::of(&session)?.check(&config)?;
                            let empty = EmptySession::of(&session)?;
                            if let PictureConfig::Gemma4(_) = config {
                                // Compiles the graphs a camera frame needs.
                                let _ = boot_tx.send(BootEvt::Progress("warm the first picture".into(), 0.95));
                                let (width, height) = config.warm_size(tier.sheet_px as usize);
                                let ask = VisionAsk {
                                    prompt: "What is this?".into(),
                                    rgb: vec![128; width * height * 3],
                                    width,
                                    height,
                                    max_new_tokens: 2,
                                };
                                let (events, _) = mpsc::channel();
                                run_ask(&mut tower, &mut session, &empty, tier, &ask, &CancelToken::new(), &events)
                                    .map_err(|e| format!("first picture: {e}"))?;
                            }
                            Ok((tower, session, empty, config))
                        })();
                        let (mut tower, mut session, empty) = match loaded {
                            Ok((tower, session, empty, config)) => {
                                // ONE line, and it names every fact the next
                                // question needs: which model, which device,
                                // which tier, and how many image tokens that
                                // tier costs per request.
                                let device = tower.device_description();
                                match &config {
                                    PictureConfig::Qwen(c) => {
                                        let grid = (tier.sheet_px as usize) / c.patch_size.max(1);
                                        eprintln!(
                                            "[vision] {model_id} resident on {device}: {}px sheet, \
                                             {} image tokens, max_context {}",
                                            tier.sheet_px,
                                            (grid * grid) / 4,
                                            tier.max_context,
                                        );
                                    }
                                    PictureConfig::Gemma4(c) => eprintln!(
                                        "[vision] {model_id} resident on {device}: up to {} image \
                                         tokens, max_context {}",
                                        c.max_tokens, tier.max_context,
                                    ),
                                }
                                let _ = boot_tx.send(BootEvt::Ready(Ok(config)));
                                (tower, session, empty)
                            }
                            Err(err) => {
                                let _ = boot_tx.send(BootEvt::Ready(Err(err)));
                                return;
                            }
                        };
                        while let Ok(WorkerMsg::Ask(ask, cancel, events)) = rx.recv() {
                            let result = run_ask(
                                &mut tower,
                                &mut session,
                                &empty,
                                tier,
                                &ask,
                                &cancel,
                                &events,
                            );
                            let _ = events.send(WorkerEvent::Done(result));
                        }
                        // Sender dropped -> backend dropped: weights unmap here.
                    })
                    .map_err(|e| format!("spawn vision worker: {e}"))?;
                let config = loop {
                    match boot_rx.recv() {
                        Ok(BootEvt::Progress(stage, frac)) => progress(&stage, frac),
                        Ok(BootEvt::Ready(Ok(config))) => break config,
                        Ok(BootEvt::Ready(Err(err))) => return Err(err),
                        Err(_) => return Err("vision worker died during load".to_string()),
                    }
                };
                Ok(Self { tx, tier, config })
            }

            /// Blocks until the answer is complete, forwarding stage and text
            /// snapshots. Cancellation is checked on the worker thread between
            /// generated tokens and reports `Err("cancelled")`.
            pub fn ask(
                &self,
                ask: VisionAsk,
                cancel: &CancelToken,
                on_stage: &mut dyn FnMut(&str, f64),
                on_text: &mut dyn FnMut(&str),
            ) -> Result<String, String> {
                let (event_tx, event_rx) = mpsc::channel();
                self.tx
                    .send(WorkerMsg::Ask(ask, cancel.clone(), event_tx))
                    .map_err(|_| "vision worker thread is gone".to_string())?;
                loop {
                    match event_rx.recv() {
                        Ok(WorkerEvent::Stage(stage, frac)) => on_stage(&stage, frac),
                        Ok(WorkerEvent::Text(text)) => on_text(&text),
                        Ok(WorkerEvent::Done(result)) => return result,
                        Err(_) => return Err("vision worker dropped the reply".to_string()),
                    }
                }
            }
        }

        /// How often a growing answer is published as `partial_text`. Every
        /// token would be a lock per token for no readable gain.
        const TEXT_SNAPSHOT_EVERY: usize = 8;

        /// The turn around one picture, tokenized.
        enum VisionTurn {
            ChatMl { prefix: Vec<i32>, suffix: Vec<i32> },
            Gemma4(Vec<Gemma4Span>),
        }

        impl VisionTurn {
            fn new(vocab: &makepad_ai_llm::LlamaVocab, prompt: &str) -> Result<Self, String> {
                if let Some(tokenizer) = vocab.gemma4() {
                    let parts = vec![Gemma4Part::Image(0), Gemma4Part::Text(prompt.to_string())];
                    let chat = Gemma4Chat { messages: vec![Gemma4Message::User(parts)], ..Default::default() };
                    return chat.render(tokenizer).map(Self::Gemma4).map_err(|e| format!("tokenize prompt: {e:?}"));
                }
                let prefix = vocab
                    .tokenize(VISION_PREFIX, false, true)
                    .map_err(|e| format!("tokenize prefix: {e:?}"))?;
                let suffix = vocab
                    .tokenize(&vision_suffix(prompt), false, true)
                    .map_err(|e| format!("tokenize prompt: {e:?}"))?;
                Ok(Self::ChatMl { prefix, suffix })
            }

            fn text_tokens(&self) -> usize {
                match self {
                    Self::ChatMl { prefix, suffix } => prefix.len() + suffix.len(),
                    Self::Gemma4(spans) => spans
                        .iter()
                        .map(|span| if let Gemma4Span::Tokens(ids) = span { ids.len() } else { 0 })
                        .sum(),
                }
            }

            fn prefill(
                &self,
                session: &mut LlamaSession,
                (embeddings, tokens_w, tokens_h): (Vec<f32>, usize, usize),
            ) -> Result<(), String> {
                match self {
                    Self::ChatMl { prefix, suffix } => {
                        session
                            .append_tokens(prefix)
                            .map_err(|e| format!("prefill prefix: {e:?}"))?;
                        session
                            .append_image_embeddings(&embeddings, tokens_w, tokens_h)
                            .map_err(|e| format!("prefill image: {e:?}"))?;
                        session
                            .append_tokens(suffix)
                            .map_err(|e| format!("prefill prompt: {e:?}"))
                    }
                    Self::Gemma4(spans) => session
                        .append_gemma4_prompt(spans, &[Gemma4Image { embeddings, tokens_w, tokens_h }])
                        .map_err(|e| format!("prefill: {e:?}")),
                }
            }
        }

        #[test]
        fn a_projector_of_another_model_is_refused() {
            let gemma4 = PictureConfig::Gemma4(makepad_ai_llm::Gemma4VisionConfig {
                patch_size: 16, n_embd: 16, n_ffn: 16, n_layers: 1, n_heads: 1, proj_dim: 2560, eps: 1e-6,
                positions: 1024, standardize: false, max_tokens: 280,
            });
            let qwen = PictureConfig::Qwen(makepad_ai_llm::VisionConfig {
                image_size: 768, patch_size: 16, n_merge: 2, min_pixels: 1024, max_pixels: 768 * 768,
                image_mean: [0.0; 3], image_std: [1.0; 3], n_embd: 16, n_ffn: 16, n_layers: 1, n_heads: 1,
                proj_dim: 2560, eps: 1e-6,
            });
            let fits = |gemma4, width, config| PictureReader { gemma4, width }.check(config).is_ok();
            assert!(fits(true, 2560, &gemma4) && fits(false, 2560, &qwen));
            assert!(!fits(true, 2816, &gemma4), "the other Gemma 4 model's projector");
            assert!(!fits(false, 4096, &qwen), "another Qwen's projector");
            assert!(!fits(false, 2560, &gemma4) && !fits(true, 2560, &qwen));
        }

        #[test]
        fn a_gemma4_model_is_asked_in_its_own_turns() {
            let vocab = crate::llm_backend::gemma4_chat::tests::vocab(false);
            let turn = VisionTurn::new(&vocab, "What <turn|> is it?").unwrap();
            let VisionTurn::Gemma4(spans) = &turn else { panic!("asked as ChatML") };
            let [Gemma4Span::Tokens(before), Gemma4Span::Image(0), Gemma4Span::Tokens(after)] = &spans[..] else {
                panic!("{spans:?}")
            };
            assert_eq!(turn.text_tokens(), before.len() + after.len());
            let bos = vocab.token_id("<bos>").unwrap();
            assert_eq!(before.iter().filter(|&&id| id == bos).count(), 1);
            assert_eq!(before, &vocab.tokenize("<|turn>user\n<|image>", true, true).unwrap());
            let text = vocab.prompt_text(after).unwrap();
            assert!(text.starts_with("<image|>") && text.ends_with("<turn|>\n<|turn>model\n"), "{text}");
            assert_eq!(text.matches("<turn|>").count(), 1, "the question closed its own turn");
        }

        /// What a Gemma 4 reply says, without its reasoning.
        fn answer(tokenizer: &makepad_ai_llm::Gemma4Tokenizer, ids: &[i32]) -> Result<String, String> {
            Gemma4Reply::parse(tokenizer, &[], ids).map(|reply| reply.text).map_err(|e| format!("read the answer: {e}"))
        }

        fn run_ask(
            tower: &mut PictureTower,
            session: &mut LlamaSession,
            empty: &EmptySession,
            tier: SheetTier,
            ask: &VisionAsk,
            cancel: &CancelToken,
            events: &mpsc::Sender<WorkerEvent>,
        ) -> Result<String, String> {
            let cancelled = || "cancelled".to_string();
            let stage = |name: &str, frac: f64| {
                let _ = events.send(WorkerEvent::Stage(name.to_string(), frac));
            };
            if cancel.yield_if_preempted().is_err() {
                return Err(cancelled());
            }
            stage("encode image", 0.1);
            let picture = tower.encode(&ask.rgb, ask.width, ask.height)?;
            if cancel.yield_if_preempted().is_err() {
                return Err(cancelled());
            }

            // One request must never see another's image or question: clear
            // KV + recurrent state first. State clear only, not a reload.
            empty.restore(session).map_err(|e| format!("reset: {e:?}"))?;
            let turn = VisionTurn::new(session.vocab(), &ask.prompt)?;
            let image_tokens = picture.1 * picture.2;
            let needed = turn.text_tokens() + image_tokens + ask.max_new_tokens as usize;
            if needed > tier.max_context as usize {
                // An honest refusal beats a truncated answer: the caller can
                // shorten the prompt or ask for fewer tokens.
                return Err(format!(
                    "prompt needs {needed} tokens ({} prompt + {image_tokens} image + {} \
                     answer) but this box serves the {}px tier with max_context {}",
                    turn.text_tokens(),
                    ask.max_new_tokens,
                    tier.sheet_px,
                    tier.max_context
                ));
            }
            stage("prefill", 0.15);
            turn.prefill(session, picture)?;
            if cancel.yield_if_preempted().is_err() {
                return Err(cancelled());
            }

            let max_new = ask.max_new_tokens as usize;
            let mut text = String::new();
            let mut decoder = session.vocab().text_decoder();
            let mut generated = 0usize;
            let mut ids = Vec::new();
            stage(&format!("decode 0/{max_new}"), 0.2);
            while generated < max_new {
                if cancel.yield_if_preempted().is_err() {
                    return Err(cancelled());
                }
                let Some(token) = session
                    .next_greedy_token()
                    .map_err(|e| format!("generate: {e:?}"))?
                else {
                    break;
                };
                generated += 1;
                if session.vocab().gemma4().is_some() {
                    ids.push(token);
                } else if let Some(chunk) = decoder.push_token(session.vocab(), token) {
                    text.push_str(&chunk);
                }
                if generated % TEXT_SNAPSHOT_EVERY == 0 {
                    if let Some(tokenizer) = session.vocab().gemma4() {
                        text = answer(tokenizer, &ids)?;
                        text.truncate(text.trim_end_matches('\u{fffd}').len());
                    }
                    let _ = events.send(WorkerEvent::Text(text.clone()));
                    stage(
                        &format!("decode {generated}/{max_new}"),
                        0.2 + 0.75 * (generated as f64 / max_new as f64),
                    );
                }
            }
            if let Some(tokenizer) = session.vocab().gemma4() {
                text = answer(tokenizer, &ids)?;
            }
            let text = text.trim().to_string();
            let _ = events.send(WorkerEvent::Text(text.clone()));
            Ok(text)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::{Domain, Registry};

    fn params(prompt: &str, input: Vec<u8>) -> GenerateParams {
        let request = crate::protocol::GenerateRequestJson {
            model: "qwen3.8-27b-vision".to_string(),
            domain: Some("vision".to_string()),
            prompt: Some(prompt.to_string()),
            input_b64: Some(
                String::from_utf8(makepad_base64::base64_encode(
                    &input,
                    &makepad_base64::BASE64_STANDARD,
                ))
                .expect("base64 is ascii"),
            ),
            max_tokens: Some(220),
            ..Default::default()
        };
        GenerateParams::from_request(&request).expect("params")
    }

    #[test]
    fn registry_carries_a_servable_vision_entry_sharing_the_text_gguf() {
        let registry = Registry::embedded().unwrap();
        let vision = registry.find("qwen3.8-27b-vision").expect("vision entry");
        assert_eq!(vision.domain, Domain::Vision);
        assert_eq!(vision.backend, "vision");
        assert!(vision.available && !vision.gated);
        // Honest VRAM: the small-sheet peak is what a 24 GB card must fit,
        // and the hard floor keeps this off a card that cannot hold it.
        assert_eq!(vision.vram_gb, Some(21.0));
        assert_eq!(vision.min_vram_gb, Some(22.0));
        assert_eq!(vision.files.len(), 2);

        // The language GGUF is byte-for-byte the text domain's file, at the
        // same cache path: a box that already serves qwen3.8-27b downloads
        // only the tower. (Registry::parse also refuses two entries that
        // claim one cache path with conflicting identities, so this is the
        // sharing contract, not a coincidence.)
        let text = registry.find("qwen3.8-27b").expect("text entry");
        let text_gguf = text.file_by_role("llm-gguf").unwrap();
        let vision_gguf = vision.file_by_role("llm-gguf").unwrap();
        assert_eq!(vision_gguf.cache_as, text_gguf.cache_as);
        assert_eq!(vision_gguf.repo, text_gguf.repo);
        assert_eq!(vision_gguf.path, text_gguf.path);
        assert_eq!(vision_gguf.revision, text_gguf.revision);
        assert_eq!(vision_gguf.size, text_gguf.size);
        assert_eq!(vision_gguf.sha256, text_gguf.sha256);

        let mmproj = vision.file_by_role("mmproj").expect("mmproj role");
        assert_eq!(mmproj.repo, "unsloth/Qwen3.8-27B-GGUF");
        assert_eq!(mmproj.path, "mmproj-F16.gguf");
        assert_eq!(mmproj.cache_as, "llm/Qwen3.8-27B-mmproj-F16.gguf");
        assert_eq!(mmproj.size, Some(927_607_488));
        assert_eq!(
            mmproj.sha256.as_deref(),
            Some("cbb841a9ee0636b2ec172f5bb8df2ea8dfeb01e90fe7c6126581d662a0b4e43e")
        );
        assert!(!mmproj.local);
        assert_eq!(mmproj.revision, vision_gguf.revision);

        spec_is_servable(vision).unwrap();
        let text_spec_refused = spec_is_servable(text).unwrap_err();
        assert!(text_spec_refused.contains("not in the vision domain"));
    }

    #[test]
    fn vision_domain_round_trips_through_the_wire_name() {
        assert_eq!(Domain::parse("vision"), Some(Domain::Vision));
        assert_eq!(Domain::Vision.as_str(), "vision");
        assert_eq!(Domain::parse("visionn"), None);
    }

    #[test]
    fn a_request_without_an_image_is_refused() {
        let missing = params("what is this?", Vec::new());
        let err = validate_vision_params(&missing).unwrap_err();
        assert!(matches!(err, AssetAiError::Params(_)), "{err}");
        assert!(err.to_string().contains("input_b64 is required"), "{err}");
    }

    #[test]
    fn a_request_without_a_prompt_is_refused() {
        let png = vec![0x89, b'P', b'N', b'G', 13, 10, 26, 10];
        let err = validate_vision_params(&params("   ", png)).unwrap_err();
        assert!(err.to_string().contains("prompt is required"), "{err}");
    }

    #[test]
    fn a_payload_that_is_not_an_image_is_refused_at_admission() {
        // A cold box must not spend a 16 GB model load discovering this.
        let err = validate_vision_params(&params("describe", b"PK\x03\x04zip".to_vec()))
            .unwrap_err();
        assert!(matches!(err, AssetAiError::Params(_)), "{err}");
        assert!(err.to_string().contains("not a PNG or JPEG"), "{err}");
        assert_eq!(image_kind(&[0x89, b'P', b'N', b'G', 13, 10, 26, 10]), Ok(ImageKind::Png));
        assert_eq!(image_kind(&[0xff, 0xd8, 0xff, 0xe0]), Ok(ImageKind::Jpeg));
        assert!(image_kind(&[0x89, b'P', b'N']).is_err());
    }

    #[test]
    fn an_oversized_payload_is_refused_before_any_decode() {
        // A real PNG header, so this tests the size cap and not the sniff.
        let mut big = vec![0x89, b'P', b'N', b'G', 13, 10, 26, 10];
        big.resize(MAX_INPUT_BYTES + 1, 0);
        let err = validate_vision_params(&params("describe", big.clone())).unwrap_err();
        assert!(matches!(err, AssetAiError::Params(_)), "{err}");
        assert!(err.to_string().contains("byte limit"), "{err}");
        // Exactly at the limit is fine.
        big.truncate(MAX_INPUT_BYTES);
        assert!(validate_vision_params(&params("describe", big)).is_ok());
    }

    #[test]
    fn bad_base64_never_reaches_the_backend() {
        let request = crate::protocol::GenerateRequestJson {
            model: "qwen3.8-27b-vision".to_string(),
            domain: Some("vision".to_string()),
            prompt: Some("describe".to_string()),
            input_b64: Some("not base64 at all!!".to_string()),
            ..Default::default()
        };
        let err = GenerateParams::from_request(&request).unwrap_err();
        assert!(matches!(err, AssetAiError::Params(_)), "{err}");
    }

    #[test]
    fn a_pull_job_needs_neither_prompt_nor_image() {
        let request = crate::protocol::GenerateRequestJson {
            model: "qwen3.8-27b-vision".to_string(),
            domain: Some("vision".to_string()),
            pull_only: Some(true),
            ..Default::default()
        };
        let params = GenerateParams::from_request(&request).unwrap();
        validate_vision_params(&params).unwrap();
    }

    #[test]
    fn tier_follows_free_vram_beside_the_weights_and_treats_no_nvml_as_unified_memory() {
        // the 27B (17.2 GB of files): about the 30 GB free it was measured to need
        let big = 17_199;
        assert_eq!(tier_for_free_vram(Some(80 * 1024), big), LARGE_SHEET);
        assert_eq!(tier_for_free_vram(Some(big + LARGE_SHEET_WORK_MB), big), LARGE_SHEET);
        assert_eq!(
            tier_for_free_vram(Some(big + LARGE_SHEET_WORK_MB - 1), big),
            SMALL_SHEET
        );
        // A GPU-A with the box otherwise idle: the small sheet for the 27B ...
        assert_eq!(tier_for_free_vram(Some(24_000), big), SMALL_SHEET);
        assert_eq!(tier_for_free_vram(Some(0), big), SMALL_SHEET);
        // ... and the large one for the 4B (3.6 GB of files): every hub judges
        // the same grab at the same sheet
        assert_eq!(tier_for_free_vram(Some(24_000), 3_637), LARGE_SHEET);
        // No nvidia-smi (mac/Metal): the large sheet, which is what that box
        // class was measured on.
        assert_eq!(tier_for_free_vram(None, big), LARGE_SHEET);
        // The tiers themselves are the measured pair, not adjustable prose.
        assert_eq!(LARGE_SHEET.sheet_px, 512);
        assert_eq!(LARGE_SHEET.max_context, 4096);
        assert_eq!(SMALL_SHEET.sheet_px, 256);
        assert_eq!(SMALL_SHEET.max_context, 2048);
    }

    #[test]
    fn oversized_dimensions_are_refused() {
        assert!(check_image_dimensions(1024, 1024).is_ok());
        assert!(check_image_dimensions(0, 16).is_err());
        assert!(check_image_dimensions(16, 0).is_err());
        let err = check_image_dimensions(MAX_INPUT_PIXELS, 2).unwrap_err();
        assert!(err.to_string().contains("pixel limit"), "{err}");
    }

    #[test]
    fn png_and_jpeg_decode_to_rgb_and_anything_else_is_refused() {
        // A 4x2 RGB PNG encoded by the same encoder the service ships.
        let mut rgb = Vec::new();
        for i in 0..8u8 {
            rgb.extend_from_slice(&[i * 30, 255 - i * 30, 128]);
        }
        let png = crate::testpattern::encode_png_rgb8(&rgb, 4, 2).expect("encode");
        let (decoded, w, h) = decode_image_rgb8(&png).expect("decode png");
        assert_eq!((w, h), (4, 2));
        assert_eq!(decoded, rgb);

        let err = decode_image_rgb8(b"PK\x03\x04 not an image").unwrap_err();
        assert!(err.to_string().contains("not a PNG or JPEG"), "{err}");
        // A JPEG magic with no frame behind it is a decode error, not a panic.
        assert!(decode_image_rgb8(&[0xff, 0xd8, 0x00, 0x01]).is_err());
    }

    #[test]
    fn downscale_hits_the_tier_edge_and_averages_instead_of_dropping_pixels() {
        // 1024x512 sheet -> 512x256 at the large tier: aspect preserved.
        let src = vec![0u8; 1024 * 512 * 3];
        let (_, w, h) = downscale_to_fit(&src, 1024, 512, 512);
        assert_eq!((w, h), (512, 256));

        // 2x1 of pure black and pure white must average to mid grey, not
        // whichever pixel a nearest-neighbour sample happened to land on.
        let pair = vec![0, 0, 0, 255, 255, 255];
        let (out, w, h) = downscale_to_fit(&pair, 2, 1, 1);
        assert_eq!((w, h), (1, 1));
        assert_eq!(out, vec![127, 127, 127]);

        // Already inside the budget: untouched, never upscaled.
        let small = vec![9u8; 8 * 8 * 3];
        let (out, w, h) = downscale_to_fit(&small, 8, 8, 512);
        assert_eq!((w, h), (8, 8));
        assert_eq!(out, small);
    }

    #[test]
    fn the_prompt_wraps_the_caller_text_in_the_vision_turn() {
        let suffix = vision_suffix("What piece is this?");
        assert!(suffix.starts_with("<|vision_end|>What piece is this?<|im_end|>"));
        assert!(suffix.ends_with("<|im_start|>assistant\n<think>\n\n</think>\n\n"));
        assert!(VISION_PREFIX.ends_with("<|vision_start|>"));
    }
}
