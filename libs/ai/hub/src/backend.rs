//! The `ContentBackend` trait: one impl per runtime.
//!
//! Shipped impls:
//! - `testpattern` (src/testpattern.rs): procedural PNG from the prompt hash.
//!   No GPU, no downloads — it makes the whole service (queue, artifacts,
//!   endpoints) testable end-to-end on any machine and IS the CI test.
//! - `flux` (src/flux_backend.rs, cargo feature `flux`): real image
//!   generation through libs/diffusion's `FluxPipeline`.
//!
//! Adding a runtime = implementing this trait and matching its registry
//! `backend` string in `create_backend`.

use crate::download::{DownloadProgress, Downloader};
use crate::error::AssetAiError;
use crate::gpu_qos::PreemptGate;
use crate::protocol::GenerateRequestJson;
use crate::registry::{FileSpec, ModelSpec};
use std::path::{Path, PathBuf};

/// Minimum splat-domain Gaussian budget, enforced without `splat-native` too.
pub const SPLAT_GAUSSIANS_MIN: u32 = 32_768;
/// The widest model's maximum (Idol); each model clamps to its own range in
/// `makepad_ai_splat::resolve_num_gaussians`.
pub const SPLAT_GAUSSIANS_MAX: u32 = 1_048_576;

/// Normalized generation parameters. Ranges are clamped here; `None` means
/// "not requested" so each backend can apply its own domain default (image
/// 512x512/4 steps, video 640x352/50 steps/124 frames, ...).
#[derive(Clone)]
pub struct GenerateParams {
    pub model: String,
    pub prompt: String,
    pub negative_prompt: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub seed: u64,
    pub steps: Option<u32>,
    /// None = model default (flux1 3.5, flux2-dev 4.0, ...).
    pub guidance: Option<f32>,
    /// Test hook (testpattern backend only): artificial generation time.
    pub delay_ms: u64,
    /// Download/verify files then stop before generating (pull job).
    pub pull_only: bool,
    /// A control-panel job (`POST /control/model`): load the model and stop,
    /// or unload it. Never set from `/generate`.
    pub control: Option<ModelControl>,

    // Binary input for chained stages (image->mesh, i2v, image->world, STT).
    /// Decoded `input_b64` bytes; empty when the request carried none.
    pub input_bytes: Vec<u8>,
    /// Content type of `input_bytes`, e.g. "image/png".
    pub input_content_type: String,
    /// Decoded named inputs (multi-input models); empty when none were sent.
    pub inputs: Vec<NamedInput>,
    /// Image-to-image denoise strength 0..=1 (see the wire doc); `None` =
    /// model default. Clamped at parse time.
    pub strength: Option<f32>,

    // Video domain (h3 backend).
    /// Frame count at the model's native fps.
    pub frames: Option<u32>,
    /// "" = backend default (h265); "h264" for the compatibility codec.
    pub codec: String,
    /// `None`/`Some(true)` = decode + mux the jointly-denoised audio track
    /// (H3 default). `Some(false)` = skip the audio VAE decode and the AAC
    /// mux, producing a silent mp4 — the joint DiT still denoises the audio
    /// rows (no upstream mode drops them from the packed sequence).
    pub audio: Option<bool>,
    /// Frame-rate multiplier for the RIFE interpolation post-stage: `None`
    /// or `Some(1)` = off, `Some(2)` = 24 -> 48 fps, `Some(4)` = 24 -> 96
    /// fps. Same clip duration, same audio; only the frame cadence changes.
    pub interpolate: Option<u32>,

    // Image upscale and video enhance.
    /// Resolution multiplier. For video, 1 means off. For ImageSR it means
    /// enhance at the input resolution.
    pub upscale: Option<u32>,
    /// Append the per-pair RIFE motion field to the output mp4 as a
    /// trailing `mkfl` box (arbitrary-timestep playback warping).
    pub flow_map: bool,

    // Text domain (llm backend).
    /// Domain the expanded prompt targets: "image" | "video" | "mesh".
    pub target_domain: String,
    /// Conversation identity for KV stickiness (wire `chat_session`).
    /// Empty on legacy clients.
    pub chat_session: String,
    /// Optional shared-prefix identity (wire `prefix_id`) for sticky swarm
    /// routing and cross-slot prefix sharing.
    pub prefix_id: String,
    /// Explicit reasoning effort requested for chat generation, if any.
    pub reasoning_effort: Option<crate::protocol::ReasoningEffort>,
    /// The chat request as sent (`chat_system`, `chat_messages`), for
    /// backends that take a structured conversation rather than the
    /// rendered prompt (the claude-cli backend). Empty for non-chat jobs.
    pub chat_system: String,
    pub chat_messages: Vec<crate::protocol::ChatMessageJson>,
    /// The request's `claude_model` (empty when it named none): the Claude model a claude-cli
    /// turn runs.
    pub claude_model: String,
    /// Pictures the chat turns carry (`chat_messages[].images`), decoded,
    /// one per distinct key; the rendered prompt holds their markers
    /// (`crate::protocol::chat_image_marker`).
    pub chat_images: Vec<ChatImage>,
    /// Exact subject identity which the LLM must preserve verbatim.
    pub identity_anchor: String,
    pub style: String,
    pub max_tokens: u32,
    /// 0.0 = greedy/deterministic.
    pub temperature: f32,
    pub variants: u32,

    // Speech domain (kokoro + indextts backends).
    pub text: String,
    pub voice: String,
    pub speed: f32,
    /// Speech: publish each clause as it is rendered (see `ContentBackend::set_chunk_sink`).
    pub stream: bool,
    /// The results stay in memory, never on disk (`memory_only` on the wire).
    pub memory_only: bool,
    /// Speech language hint (`language` on the wire); "" = model default.
    pub language: String,
    /// The request's `domain` as given: speech-to-text reads its output mode
    /// from it (`words`, `force_align`; "" = the plain transcript).
    pub request_domain: String,
    /// 8-slot emotion vector (indextts), validated to length 8 and clamped
    /// per-slot to [0, 1.2]; `None` = neutral.
    pub emotion: Option<[f32; 8]>,

    // Audio domain (sa3 backend); also the music domain's song duration.
    /// Clip duration in seconds, clamped to the wire's 0.5..=300 s; `None` = backend default.
    pub seconds: Option<f64>,
    /// `seconds` exactly as the request sent it (unclamped; a non-finite value is kept so the
    /// backend refuses it rather than taking its default), for a backend with its own
    /// duration policy: mrt3 takes any length from one 40 ms frame up, with no upper cap.
    pub requested_seconds: Option<f64>,

    // Music domain (music3 backend).
    /// Song lyrics, optionally with `[Verse]`-style section tags on their
    /// own lines; empty = generation driven by the description alone.
    pub lyrics: String,
    /// Supplied ABC score (yue2); empty = the model plans one.
    pub score: String,
    /// Score planning mode (yue2): "" = model default.
    pub score_mode: String,
    /// Return the planned score without rendering audio (yue2).
    pub score_only: bool,
    /// Audio-to-audio accompaniment controls (mrt3), as sent; the backend
    /// validates them. `None` = model defaults.
    pub accompaniment: Option<crate::realtime_wire::AudioControlUpdateJson>,

    // Mesh domain (trellis backend).
    /// FaithC retopo grid resolution for the output GLB; `None` = raw mesh.
    pub remesh_resolution: Option<u32>,
    /// Mesh texturing (tex SLAT flow + decode -> baked atlas / vertex
    /// colors); `None` = backend default (trellis: on).
    pub texture: Option<bool>,
    /// Face target for decimated mesh output; `None` = backend default.
    pub decimation_target: Option<u32>,
    /// Baked texture atlas size; `None` = backend default.
    pub texture_size: Option<u32>,
    pub pixal: Option<crate::protocol::PixalOptionsJson>,

    // Splat domain (triposplat backend).
    /// Target gaussian count; `None` = backend default (262144). Clamped and
    /// rounded to the decoder stride by the model crate.
    pub gaussians: Option<u32>,

    // Motion domain (hy-motion backend).
    /// `"prompt"` = one clip from `prompt`; anything else/None = the fixed
    /// playable set (see `GenerateRequestJson::motion_mode`).
    pub motion_mode: Option<String>,

    // Control domain (control backend: FLUX.1-Depth-dev / FLUX.1-Canny-dev).
    /// Canny low threshold (flux1-canny-dev only). `None` = backend default
    /// (`control_image::CANNY_DEFAULT_LOW`, 50).
    pub canny_low: Option<f32>,
    /// Canny high threshold. `None` = backend default
    /// (`control_image::CANNY_DEFAULT_HIGH`, 200).
    pub canny_high: Option<f32>,

    // Image domain (flux backend).
    /// LoRA adapters as (name, strength). Resolved against
    /// `<cache-dir>/loras/` by the backend; empty for every request that
    /// asked for none. Backends other than `flux` refuse a non-empty list
    /// (see [`validate_loras_for_backend`]).
    pub loras: Vec<(String, f32)>,

    // Peer-assisted model distribution (see crate::peer / crate::peer_fetch).
    /// Coordinator-selected source-box base URLs, tried before Hugging Face.
    pub peer_sources: Vec<String>,
    /// Coordinator-minted transfer tickets (self-describing scope).
    pub peer_tickets: Vec<String>,
}

/// What a control job does to its model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelControl {
    Load,
    Unload,
    /// Give `mb` of GPU memory back to the UI (`crate::gpu_yield`); the chat
    /// model itself is unloaded only with `unload`. `free_mb`: the device's
    /// free memory when the UI asked, so what came free before the yield
    /// runs counts toward it (None: no reading).
    Yield { mb: u64, unload: bool, free_mb: Option<u64> },
}

/// One picture of a chat request: its key in the rendered prompt and its
/// PNG/JPEG bytes.
#[derive(Clone)]
pub struct ChatImage {
    pub key: String,
    pub bytes: std::sync::Arc<Vec<u8>>,
}

impl std::fmt::Debug for ChatImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ChatImage({}, {} bytes)", self.key, self.bytes.len())
    }
}

/// Decodes `chat_messages[].images` into one entry per distinct picture.
fn decode_chat_images(
    messages: Option<&[crate::protocol::ChatMessageJson]>,
) -> Result<Vec<ChatImage>, AssetAiError> {
    let mut out: Vec<ChatImage> = Vec::new();
    for b64 in messages.into_iter().flatten().flat_map(|m| m.images.iter().flatten()) {
        let key = crate::protocol::chat_image_key(b64);
        if out.iter().any(|image| image.key == key) {
            continue;
        }
        if out.len() >= crate::protocol::MAX_CHAT_IMAGES {
            return Err(AssetAiError::Params(format!(
                "chat_messages: at most {} pictures per request",
                crate::protocol::MAX_CHAT_IMAGES
            )));
        }
        let text = b64.trim();
        if text.is_empty() || text.len() % 4 != 0 {
            return Err(AssetAiError::Params(
                "chat_messages[].images: base64 length is not a non-empty multiple of 4".to_string(),
            ));
        }
        let bytes = makepad_base64::base64_decode(text.as_bytes()).map_err(|e| {
            AssetAiError::Params(format!("chat_messages[].images: bad base64: {e:?}"))
        })?;
        if bytes.len() > crate::control_image::MAX_INPUT_BYTES {
            return Err(AssetAiError::Params(format!(
                "chat_messages[].images: a picture is {} bytes, over the {} byte limit",
                bytes.len(),
                crate::control_image::MAX_INPUT_BYTES
            )));
        }
        crate::control_image::image_kind(&bytes)?;
        out.push(ChatImage { key, bytes: std::sync::Arc::new(bytes) });
    }
    Ok(out)
}

/// One decoded named input (see `GenerateRequestJson::inputs`).
#[derive(Clone)]
pub struct NamedInput {
    pub name: String,
    pub content_type: String,
    pub bytes: Vec<u8>,
}

impl std::fmt::Debug for GenerateParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GenerateParams")
            .field("model", &self.model)
            .field("prompt", &self.prompt)
            .field("pull_only", &self.pull_only)
            .field("input_bytes_len", &self.input_bytes.len())
            .field("inputs_len", &self.inputs.len())
            .field("peer_sources_len", &self.peer_sources.len())
            .field("peer_tickets", &format_args!("{} redacted", self.peer_tickets.len()))
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ImageUpscale {
    pub upscale_factor: Option<u32>,
    pub creativity: Option<u32>,
}

impl GenerateParams {
    /// ImageSR's nine discrete strength levels are exact eighths in the
    /// normalized image strength stored by a generation.
    pub fn image_upscale(&self) -> ImageUpscale {
        ImageUpscale {
            upscale_factor: self.upscale,
            creativity: self.strength.map(|strength| (strength * 8.0) as u32),
        }
    }

    /// Builds params from the wire request. `input_b64` that fails to decode
    /// is an error (a chained stage relaying an artifact must not silently
    /// generate from nothing).
    pub fn from_request(request: &GenerateRequestJson) -> Result<Self, AssetAiError> {
        if let (Some(a), Some(b)) = (request.upscale, request.upscale_factor) {
            if a != b {
                return Err(AssetAiError::Params("upscale and upscale_factor disagree".into()));
            }
        }
        if let Some(level) = request.creativity.filter(|&level| level > 8) {
            return Err(AssetAiError::Params(format!("creativity: expected 0 to 8, got {level}")));
        }
        let image_sr = request.model == "kandinsky-imagesr-2";
        let seed = request.seed.unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0)
        });
        let temperature = request.temperature.unwrap_or(0.7);
        let speed = request.speed.unwrap_or(1.0);
        let input_bytes = match request.input_b64.as_deref() {
            None | Some("") => Vec::new(),
            Some(b64) => makepad_base64::base64_decode(b64.as_bytes())
                .map_err(|e| AssetAiError::Params(format!("input_b64: bad base64: {e:?}")))?,
        };
        let inputs = match request.inputs.as_deref() {
            None => Vec::new(),
            Some(list) => {
                if list.len() > 4 {
                    return Err(AssetAiError::Params(format!(
                        "inputs: at most 4 named inputs, got {}",
                        list.len()
                    )));
                }
                let mut inputs: Vec<NamedInput> = Vec::with_capacity(list.len());
                for input in list {
                    if input.name.is_empty() || input.name.len() > 64 {
                        return Err(AssetAiError::Params(
                            "inputs: name must be 1..=64 chars".to_string(),
                        ));
                    }
                    if inputs.iter().any(|prev| prev.name == input.name) {
                        return Err(AssetAiError::Params(format!(
                            "inputs: duplicate name {:?}",
                            input.name
                        )));
                    }
                    if input.content_type.is_empty() || input.content_type.len() > 128 {
                        return Err(AssetAiError::Params(format!(
                            "inputs[{}]: content_type must be 1..=128 chars",
                            input.name
                        )));
                    }
                    // The in-repo decoder assumes 4-char groups; reject other
                    // lengths here so hostile wire input refuses instead of
                    // panicking the worker.
                    if input.data_b64.is_empty() || input.data_b64.len() % 4 != 0 {
                        return Err(AssetAiError::Params(format!(
                            "inputs[{}]: base64 length {} is not a non-empty multiple of 4",
                            input.name,
                            input.data_b64.len()
                        )));
                    }
                    let bytes = makepad_base64::base64_decode(input.data_b64.as_bytes())
                        .map_err(|e| {
                            AssetAiError::Params(format!(
                                "inputs[{}]: bad base64: {e:?}",
                                input.name
                            ))
                        })?;
                    if bytes.is_empty() || bytes.len() > 128 * 1024 * 1024 {
                        return Err(AssetAiError::Params(format!(
                            "inputs[{}]: decoded size {} outside 1..=134217728 bytes",
                            input.name,
                            bytes.len()
                        )));
                    }
                    inputs.push(NamedInput {
                        name: input.name.clone(),
                        content_type: input.content_type.clone(),
                        bytes,
                    });
                }
                inputs
            }
        };
        let is_chat = request.domain.as_deref() == Some("chat")
            || request
                .chat_messages
                .as_ref()
                .is_some_and(|messages| !messages.is_empty());
        let prompt = if is_chat {
            crate::protocol::render_chat(
                request.chat_system.as_deref().unwrap_or(""),
                request.chat_messages.iter().flatten().map(|m| (
                    m.role.as_str(), m.text.as_str(), m.images.iter().flatten().map(|b64| crate::protocol::chat_image_key(b64)),
                )),
                crate::protocol::think_prefill_for_effort(
                    &request.model,
                    request.thinking,
                    request.reasoning_effort,
                ),
                Some(request.prompt.as_deref().unwrap_or("")), |_| {},
            )
        } else {
            request.prompt.clone().unwrap_or_default()
        };
        let target_domain = if is_chat {
            "chat".to_string()
        } else {
            request
                .target_domain
                .clone()
                .unwrap_or_else(|| "image".to_string())
        };

        Ok(Self {
            model: request.model.clone(),
            prompt,
            negative_prompt: request.negative_prompt.clone().unwrap_or_default(),
            width: request.width.map(|v| v.clamp(16, 8192)),
            height: request.height.map(|v| v.clamp(16, 8192)),
            seed,
            steps: request.steps.map(|v| v.clamp(1, 200)),
            guidance: request.guidance.map(|v| v as f32),
            delay_ms: request.delay_ms.unwrap_or(0).min(60_000),
            pull_only: request.pull_only.unwrap_or(false),
            control: None,

            input_bytes,
            input_content_type: request
                .input_content_type
                .clone()
                .unwrap_or_else(|| "image/png".to_string()),
            inputs,
            strength: if image_sr {
                request.creativity.map(|level| level as f32 / 8.0)
            } else {
                request.strength.filter(|v| v.is_finite()).map(|v| v.clamp(0.0, 1.0))
            },

            frames: request.frames.map(|v| v.clamp(1, 1024)),
            codec: request.codec.clone().unwrap_or_default(),
            audio: request.audio,
            interpolate: match request.interpolate {
                None | Some(1) => None,
                Some(factor @ (2 | 4)) => Some(factor),
                Some(other) => {
                    return Err(AssetAiError::Params(format!(
                        "interpolate: expected 1 (off), 2 or 4, got {other}"
                    )))
                }
            },
            upscale: match request.upscale_factor.or(request.upscale) {
                Some(1) if !image_sr => None,
                None => None,
                Some(factor @ (1 | 2 | 4)) => Some(factor),
                Some(other) => {
                    return Err(AssetAiError::Params(format!(
                        "upscale: expected 1, 2 or 4, got {other}"
                    )))
                }
            },
            flow_map: request.flow_map.unwrap_or(false),

            target_domain,
            chat_session: request.chat_session.clone().unwrap_or_default(),
            prefix_id: request.prefix_id.clone().unwrap_or_default(),
            reasoning_effort: request.reasoning_effort,
            chat_system: if is_chat { request.chat_system.clone().unwrap_or_default() } else { String::new() },
            chat_messages: if is_chat { request.chat_messages.clone().unwrap_or_default() } else { Vec::new() },
            claude_model: request.claude_model.as_deref().unwrap_or_default().trim().to_string(),
            chat_images: if is_chat {
                decode_chat_images(request.chat_messages.as_deref())?
            } else {
                Vec::new()
            },
            identity_anchor: request.identity_anchor.clone().unwrap_or_default(),
            style: request.style.clone().unwrap_or_default(),
            // No policy ceiling (2026-08-27, user: "if the ai wants to
            // write 20k tokens it should be able to"). The reply budget is
            // physics: the LLM lane clamps to its context minus the prompt
            // at admission. The default stays modest for the non-chat
            // domains (captions, expansions) that never asked for a number.
            max_tokens: crate::protocol::requested_tokens(request.max_tokens),
            temperature: if temperature.is_finite() {
                temperature.clamp(0.0, 2.0) as f32
            } else {
                0.7
            },
            variants: request.variants.unwrap_or(1).clamp(1, 8),

            text: request.text.clone().unwrap_or_default(),
            voice: request.voice.clone().unwrap_or_default(),
            language: request.language.clone().unwrap_or_default(),
            request_domain: request.domain.clone().unwrap_or_default(),
            stream: request.stream.unwrap_or(false),
            memory_only: request.memory_only.unwrap_or(false),
            speed: if speed.is_finite() && speed > 0.0 {
                speed.clamp(0.25, 4.0) as f32
            } else {
                1.0
            },
            emotion: match request.emotion.as_deref() {
                None | Some([]) => None,
                Some(values) => {
                    if values.len() != 8 {
                        return Err(AssetAiError::Params(format!(
                            "emotion: expected 8 floats [happy, angry, sad, afraid, \
                             disgusted, melancholic, surprised, calm], got {}",
                            values.len()
                        )));
                    }
                    let mut emotion = [0f32; 8];
                    for (slot, value) in emotion.iter_mut().zip(values) {
                        if !value.is_finite() {
                            return Err(AssetAiError::Params(
                                "emotion: non-finite value".to_string(),
                            ));
                        }
                        *slot = value.clamp(0.0, 1.2) as f32;
                    }
                    Some(emotion)
                }
            },

            // Wire-level sanity range only; each backend clamps to its own
            // supported span (sa3/moss/woosh <=120s clips, music3 <=300s
            // songs).
            seconds: request
                .seconds
                .filter(|v| v.is_finite())
                .map(|v| v.clamp(0.5, 300.0)),
            requested_seconds: request.seconds,

            lyrics: request.lyrics.clone().unwrap_or_default(),
            score: request.score.clone().unwrap_or_default(),
            score_mode: request.score_mode.clone().unwrap_or_default(),
            score_only: request.score_only.unwrap_or(false),
            accompaniment: request.accompaniment.clone(),

            // 0 = raw decode mesh (escape hatch — must survive the clamp);
            // None = backend default (trellis: FaithC retopo at 256).
            remesh_resolution: request
                .remesh_resolution
                .map(|v| if v == 0 { 0 } else { v.clamp(16, 512) }),
            texture: request.texture,
            decimation_target: request
                .decimation_target
                .map(|v| v.clamp(1_000, 2_000_000)),
            texture_size: request.texture_size.map(|v| v.clamp(256, 4096)),
            pixal: request.pixal.clone(),
            gaussians: request
                .gaussians
                .map(|v| v.clamp(SPLAT_GAUSSIANS_MIN, SPLAT_GAUSSIANS_MAX)),

            motion_mode: request.motion_mode.clone(),

            // Wire-level sanity range only (matches the Sobel-magnitude
            // scale documented on `control_image::canny_edges_u8`); the
            // backend re-clamps low <= high itself.
            canny_low: request
                .canny_low
                .filter(|v| v.is_finite())
                .map(|v| v.clamp(0.0, 2000.0) as f32),
            canny_high: request
                .canny_high
                .filter(|v| v.is_finite())
                .map(|v| v.clamp(0.0, 2000.0) as f32),
            loras: parse_loras(request.loras.as_deref())?,

            peer_sources: {
                let sources = request.peer_sources.clone().unwrap_or_default();
                if sources.len() > 32 {
                    return Err(AssetAiError::Params(format!(
                        "peer_sources: at most 32 entries, got {}",
                        sources.len()
                    )));
                }
                if let Some(bad) = sources.iter().find(|s| s.len() > 256) {
                    return Err(AssetAiError::Params(format!(
                        "peer_sources: entry longer than 256 chars ({} chars)",
                        bad.len()
                    )));
                }
                sources
            },
            peer_tickets: {
                let tickets = request.peer_tickets.clone().unwrap_or_default();
                if tickets.len() > crate::peer::MAX_PLAN_TICKETS {
                    return Err(AssetAiError::Params(format!(
                        "peer_tickets: at most {} entries, got {}",
                        crate::peer::MAX_PLAN_TICKETS,
                        tickets.len()
                    )));
                }
                if tickets.iter().any(|t| t.len() > 512) {
                    return Err(AssetAiError::Params(
                        "peer_tickets: entry longer than 512 chars".to_string(),
                    ));
                }
                tickets
            },
        })
    }
}

/// The first sampler step an img2img init actually executes: the Klein
/// schedule runs `start..steps` where `start = floor((1 - strength) *
/// steps)` (see `flux2_img2img_start`). At 4 steps that makes `strength` a
/// five-position switch, not a dial — 0.45 starts at step 2 (half the
/// schedule re-denoised, the composition survives), 0.75 starts at step 1,
/// and anything ABOVE 0.75 starts at step 0, where the init is never VAE-
/// encoded at all: the sampler starts from pure noise and the frame is a
/// fresh edit of the reference, not a continuation of the loop. That cliff
/// is why the feedback default sits at 0.45 and why `flux2_backend` warns
/// when a feedback session asks for a strength that lands on step 0.
pub fn img2img_start_step(strength: f32, steps: u32) -> u32 {
    let strength = strength.clamp(0.0, 1.0);
    (((1.0 - strength) * steps as f32).floor() as u32).min(steps)
}

/// Maximum adapters one job may stack. Each one is merged into the resident
/// weights at load, so this bounds both the merge cost and how many
/// distinct patched checkpoints a box can be asked to build.
pub const MAX_LORAS: usize = 8;

/// Wire `loras` -> `(name, strength)`. Names are file names, so they are
/// screened for path traversal HERE rather than deep in the backend.
fn parse_loras(
    requested: Option<&[crate::protocol::LoraRefJson]>,
) -> Result<Vec<(String, f32)>, AssetAiError> {
    let Some(requested) = requested else {
        return Ok(Vec::new());
    };
    if requested.len() > MAX_LORAS {
        return Err(AssetAiError::Params(format!(
            "loras: at most {MAX_LORAS} adapters, got {}",
            requested.len()
        )));
    }
    let mut out: Vec<(String, f32)> = Vec::with_capacity(requested.len());
    for entry in requested {
        let name = entry.name.trim();
        if name.is_empty() || name.len() > 128 {
            return Err(AssetAiError::Params(
                "loras: name must be 1..=128 chars".to_string(),
            ));
        }
        // The name indexes one flat directory; anything that could escape it
        // is refused rather than normalized.
        if name.contains('/')
            || name.contains('\\')
            || name.contains("..")
            || name.starts_with('.')
        {
            return Err(AssetAiError::Params(format!(
                "loras: {name:?} must be a plain file name in the loras dir"
            )));
        }
        if out.iter().any(|(prev, _)| prev == name) {
            return Err(AssetAiError::Params(format!(
                "loras: duplicate adapter {name:?}"
            )));
        }
        let strength = entry.strength.unwrap_or(1.0);
        if !strength.is_finite() {
            return Err(AssetAiError::Params(format!(
                "loras: {name:?} strength must be finite"
            )));
        }
        out.push((name.to_string(), strength.clamp(-4.0, 4.0) as f32));
    }
    Ok(out)
}

/// One generated output. `content_type` drives the `/artifact` response;
/// `ext` names the file on disk.
#[derive(Clone, Debug)]
pub struct ArtifactData {
    pub content_type: &'static str,
    pub ext: &'static str,
    pub bytes: Vec<u8>,
}

/// `(stage, progress 0..=1)` — forwarded into the job state so `/job/<id>`
/// shows e.g. running{stage:"denoise 3/50", progress:0.4}.
///
/// PROGRESS CONVENTION (every backend follows it): the stage string names
/// the phase and carries the within-stage count where one exists
/// ("denoise 3/50", "vae-clip 12/42", "load unet 8.2/23.8GB"); the f64 is
/// the OVERALL job fraction. Long phases (weight stream-in, per-step
/// denoise, per-tile decode) must report per component/step/tile — an
/// opaque multi-second stage is a bug.
pub type ProgressSink<'a> = &'a mut dyn FnMut(&str, f64);

/// Backend checkpoints use the same error type as the hub's model APIs.
pub type BackendError = AssetAiError;

/// Shared cancel flag for one job: raised by `POST /job/<id>/cancel` while
/// the job runs; backends check it at every natural boundary (between
/// denoise steps, VAE tiles/clips, weight-load components, pipeline stages)
/// and unwind with [`AssetAiError::Cancelled`] promptly — seconds, not
/// end-of-job. A single in-flight kernel/forward is the granularity floor.
#[derive(Clone, Debug, Default)]
pub struct CancelToken {
    cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    preempt_gate: Option<std::sync::Arc<PreemptGate>>,
    activity: Option<(std::sync::Arc<crate::activity::ActivityGate>, u64)>,
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    /// Only workers that can yield share the gate. Speech never waits on itself.
    pub fn with_preempt_gate(gate: std::sync::Arc<PreemptGate>) -> Self {
        Self { preempt_gate: Some(gate), ..Self::default() }
    }

    /// A cancellation checkpoint that also yields the GPU at a safe boundary.
    /// The idle path adds one atomic load to the ordinary cancellation check.
    #[inline]
    pub fn yield_if_preempted(&self) -> Result<(), BackendError> {
        self.check()?;
        if let Some(gate) = &self.preempt_gate {
            if gate.is_preempted() {
                return gate.pause(self);
            }
        }
        Ok(())
    }

    /// Raise the flag (idempotent).
    pub fn cancel(&self) {
        if !self.cancelled.swap(true, std::sync::atomic::Ordering::Relaxed) {
            if let Some(gate) = &self.preempt_gate {
                gate.wake_workers();
            }
        }
    }

    pub fn is_cancelled(&self) -> bool {
        if self.activity_interrupted() { self.cancel(); }
        self.cancelled.load(std::sync::atomic::Ordering::Relaxed)
    }

    #[cfg(feature = "server")]
    pub(crate) fn bind_activity(&mut self, gate: std::sync::Arc<crate::activity::ActivityGate>) {
        let epoch = gate.epoch();
        self.activity = Some((gate, epoch));
    }

    pub(crate) fn activity_interrupted(&self) -> bool {
        self.activity.as_ref().is_some_and(|(gate, epoch)| !gate.allows_work() || gate.epoch() != *epoch)
    }

    /// `Err(AssetAiError::Cancelled)` once the flag is raised — the one-liner
    /// backends call between steps: `cancel.check()?;`
    pub fn check(&self) -> Result<(), AssetAiError> {
        if self.is_cancelled() {
            Err(AssetAiError::Cancelled)
        } else {
            Ok(())
        }
    }
}

/// What a backend gets to work with while loading: the registry entry, the
/// cache dir, and the downloader (with a progress hook the server uses to
/// surface per-model download state on `/models`).
pub struct BackendCtx<'a> {
    pub spec: &'a ModelSpec,
    pub cache_dir: &'a Path,
    pub downloader: &'a Downloader,
    pub download_progress: &'a mut dyn FnMut(DownloadProgress),
    /// The job cancellation token is available during artifact download,
    /// verification, conversion and resident loading — not only generation.
    pub cancel: &'a CancelToken,
    /// Load-phase progress, same convention as [`ProgressSink`]: any
    /// ensure_loaded work beyond a presence check (weight parse, worker
    /// spawn, subprocess warmup) names what it's doing so a cold load is
    /// never a silent "load 0%".
    pub progress: &'a mut dyn FnMut(&str, f64),
}

impl<'a> BackendCtx<'a> {
    /// Downloads any registry files missing from the cache; returns their
    /// resolved local paths in registry order.
    pub fn ensure_files(&mut self) -> Result<Vec<PathBuf>, AssetAiError> {
        crate::disk_space::check_model(self.spec, self.cache_dir)?;
        let mut paths = Vec::new();
        for file in &self.spec.files {
            self.cancel.check()?;
            // A file fetched on demand comes when a job first needs it
            // (`local::fetch_on_demand`), never with a load.
            if self.spec.fetched_on_demand(file) {
                continue;
            }
            // Legacy converters treated a final converted path as sufficient
            // and often deleted/never retained the upstream. Preserve that
            // behavior. Structured conversions require their strict receipt;
            // otherwise preparation downloads/verifies the source so the
            // backend converter can run.
            if file.conversion.is_none() {
                if let Some(converted) = file.converted_path(self.cache_dir) {
                    if converted.is_file() {
                        paths.push(converted);
                        continue;
                    }
                }
            } else if crate::download::converted_file_is_verified(file, self.cache_dir) {
                paths.push(file.converted_path(self.cache_dir).unwrap());
                continue;
            }
            match self.downloader.ensure_file(
                file,
                self.cache_dir,
                self.download_progress,
                self.cancel,
            ) {
                Ok(path) => paths.push(path),
                Err(AssetAiError::Cancelled) => return Err(AssetAiError::Cancelled),
                // An optional role (Music3's reference-audio encoder) must
                // never take the model down with it: the job that needs the
                // file names the missing role itself.
                Err(err) if file.optional => {
                    let role = file.role.as_deref().unwrap_or(&file.path);
                    (self.progress)(&format!("optional {role} unavailable: {err}"), 0.0);
                }
                Err(err) => return Err(err),
            }
        }
        Ok(paths)
    }

    pub fn file_by_role(&self, role: &str) -> Result<&FileSpec, AssetAiError> {
        self.spec.file_by_role(role).ok_or_else(|| {
            AssetAiError::Backend(format!(
                "model {}: registry has no artifact with role {:?}",
                self.spec.id, role
            ))
        })
    }

    /// Resolve a prepared runtime artifact by semantic role. Structured
    /// conversions resolve to their verified final output; legacy converted
    /// files resolve there when present, otherwise to their source.
    pub fn path_by_role(&self, role: &str) -> Result<PathBuf, AssetAiError> {
        let file = self.file_by_role(role)?;
        if let Some(converted) = file.converted_path(self.cache_dir) {
            if converted.is_file() {
                if file.conversion.is_none()
                    || crate::download::converted_file_is_verified(file, self.cache_dir)
                {
                    return Ok(converted);
                }
            }
        }
        let source = file.dest_path(self.cache_dir);
        if crate::download::source_file_is_verified(file, self.cache_dir) {
            Ok(source)
        } else {
            Err(AssetAiError::Backend(format!(
                "model {}: artifact role {:?} is not prepared/verified at {}",
                self.spec.id,
                role,
                source.display()
            )))
        }
    }
}

pub trait ContentBackend: Send {
    fn model_id(&self) -> &str;

    /// Download, verify and (for backend-specific formats) convert artifacts.
    /// Backend construction must be cheap: a pull job creates the object and
    /// calls this hook, but deliberately stops before `ensure_loaded`.
    fn prepare_artifacts(&mut self, ctx: &mut BackendCtx) -> Result<(), AssetAiError> {
        ctx.ensure_files().map(|_| ())
    }

    /// Brings the model to a usable state; may trigger downloads through
    /// `ctx.ensure_files()`. Must be idempotent — the worker calls it before
    /// every job and keeps backend instances alive across jobs, so a loaded
    /// backend should return quickly.
    fn ensure_loaded(&mut self, ctx: &mut BackendCtx) -> Result<(), AssetAiError>;

    /// True only while this backend genuinely retains usable model runtime
    /// state (normally GPU/host weights or a live resident worker). Merely
    /// being callable as a subprocess is not residency.
    fn is_resident(&self) -> bool {
        false
    }

    /// Whether the backend keeps GPU memory between jobs. False for one that
    /// uploads its weights for a job and gives them back when it ends
    /// (Kokoro): its retire frees no GPU memory, and nothing waits for any.
    fn holds_gpu_between_jobs(&self) -> bool {
        true
    }

    /// Release resident runtime state. Default is appropriate for stateless
    /// and subprocess backends; native heavy backends override both hooks.
    fn unload(&mut self) -> Result<(), AssetAiError> {
        Ok(())
    }

    /// Whether a failed `generate` left resident runtime state safe to reuse.
    /// Cancellation is assumed clean by default because backends are required
    /// to unwind at natural boundaries, and so is a refused request
    /// (`Params`: the backend said no before touching its runtime, e.g. a
    /// prompt too long for the context); other errors are conservative and
    /// retire residency unless a backend explicitly proves recovery.
    fn resident_is_healthy_after_error(&self, error: &AssetAiError) -> bool {
        matches!(error, AssetAiError::Cancelled | AssetAiError::Params(_))
    }

    /// Runs one generation. `progress` reports fine-grained stages (see
    /// [`ProgressSink`] convention); `cancel` must be checked at every
    /// natural boundary and unwound promptly with
    /// [`AssetAiError::Cancelled`] (partial work discarded; GPU pools
    /// released; resident weights may stay — that's the warm cache).
    fn generate(
        &mut self,
        params: &GenerateParams,
        progress: ProgressSink,
        cancel: &CancelToken,
    ) -> Result<Vec<ArtifactData>, AssetAiError>;

    /// As [`generate`](Self::generate), with a live text sink: backends
    /// that produce text incrementally (the LLM chat lane) call `on_text`
    /// with the FULL text so far — prefix-stable snapshots, never deltas —
    /// which the server publishes as the job's `partial_text` so chat
    /// clients stream instead of receiving one burst at completion.
    /// Default: text does not stream; identical to `generate`.
    /// Where a backend that renders in pieces (speech: one per clause) sends each
    /// finished piece while the job runs; the server publishes it as a partial
    /// artifact. Set before a job and cleared after. Default: ignored.
    fn set_chunk_sink(&mut self, sink: Option<Box<dyn FnMut(ArtifactData) + Send>>) {
        let _ = sink;
    }

    fn generate_streamed(
        &mut self,
        params: &GenerateParams,
        progress: ProgressSink,
        on_text: &mut dyn FnMut(&str),
        cancel: &CancelToken,
    ) -> Result<Vec<ArtifactData>, AssetAiError> {
        let _ = on_text;
        self.generate(params, progress, cancel)
    }

    /// Generation that can also report chat serving facts.
    ///
    /// Defaults to [`Self::generate_streamed`] and drops them, which is the
    /// honest answer for every backend that has none: warmth and think blocks
    /// are properties of a chat turn, not of image or mesh generation.
    #[cfg(feature = "server")]
    fn generate_streamed_serving(
        &mut self,
        params: &GenerateParams,
        progress: ProgressSink,
        on_text: &mut dyn FnMut(&str),
        serving: ServingSink,
        cancel: &CancelToken,
    ) -> Result<Vec<ArtifactData>, AssetAiError> {
        let _ = serving;
        self.generate_streamed(params, progress, on_text, cancel)
    }

    /// A handle that can run this backend's generation **without holding the
    /// backend registry**.
    ///
    /// The registry is one map behind one lock because residency is a
    /// whole-device decision: admitting a model may evict another, and two
    /// threads each keeping their own map would each believe they owned the
    /// GPU. But `generate_streamed` takes `&mut self` and runs for the whole
    /// generation, so holding that lock across it would serialise everything
    /// the map protects — which is the "one GPU, one job" rule the class split
    /// exists to lift.
    ///
    /// A backend that can genuinely run several generations at once returns a
    /// handle here. The handle is taken under the lock and used after it is
    /// released, so residency stays serialised and generation does not.
    ///
    /// `None` (the default, and the honest answer for every backend that owns
    /// a single GPU context) means "generate me through `&mut self`", i.e.
    /// exactly today's behaviour.
    ///
    /// Returned **owned** rather than shared: the LLM handle is an
    /// `mpsc::Sender`, which is `Send` but not `Sync`, so each caller needs its
    /// own clone rather than a reference to one.
    #[cfg(feature = "server")]
    fn concurrent(&self) -> Option<Box<dyn ConcurrentBackend>> {
        None
    }

    /// One scheduling point of an `stt_stream` utterance (`POST /realtime`): the partial that
    /// is due, or with `end` the final, as the JSON message for the socket. `gate` is held only
    /// while decoding. Speech-to-text backends only.
    #[cfg(feature = "stt")]
    fn stt_stream(
        &mut self,
        stream: &mut crate::whisper_backend::SttStream,
        end: bool,
        cancel: &CancelToken,
        gate: &PreemptGate,
    ) -> Result<Option<String>, AssetAiError> {
        let _ = (stream, end, cancel, gate);
        Err(AssetAiError::Backend(format!("{} has no streaming speech-to-text", self.model_id())))
    }

    /// Live-session capability (see [`LiveConfig`] / `crate::realtime`).
    /// Default: not supported — `POST /realtime` refuses such models with
    /// 400 before ever constructing a session.
    #[cfg(feature = "server")]
    fn live_supported(&self) -> bool {
        false
    }

    /// Whether a live step needs an init or anchor image. Image-driven
    /// backends wait for a source; generators that can cold-start without
    /// one override this so feedback can begin with both images absent.
    #[cfg(feature = "server")]
    fn live_requires_image(&self) -> bool {
        true
    }

    /// The medium a live session of this backend streams: video frames
    /// (`live_step`) or audio frames (`live_audio_step`, see
    /// `crate::realtime_audio`). Decides the session's encodings and which
    /// binary frames it accepts.
    #[cfg(feature = "server")]
    fn live_media_kind(&self) -> LiveMediaKind {
        LiveMediaKind::Video
    }

    /// One live audio step (sessions of [`LiveMediaKind::Audio`] only):
    /// given the next queued input frame (or `None` when an autonomous
    /// session has no input queued), produce the next output frame. Called
    /// by `crate::realtime_audio::run_live_audio` on the worker thread, with
    /// the same speed and residency rules as [`Self::live_step`].
    #[cfg(feature = "server")]
    fn live_audio_step(
        &mut self,
        frame: LiveAudioIn<'_>,
        cancel: &CancelToken,
    ) -> Result<LiveAudioOut, AssetAiError> {
        let _ = (frame, cancel);
        Err(AssetAiError::Backend(format!(
            "{} has no live audio mode",
            self.model_id()
        )))
    }

    /// One live-session step: given the (optional) init image and the
    /// current config, produce the next output frame. Called at frame rate
    /// by `crate::realtime::run_live` on the single worker thread — it MUST
    /// be fast (no multi-second internal denoise loop without checking
    /// `cancel` between steps) and MUST reuse the resident weights loaded by
    /// `ensure_loaded` (no per-frame reload).
    #[cfg(feature = "server")]
    fn live_step(
        &mut self,
        frame: LiveFrameIn<'_>,
        cancel: &CancelToken,
    ) -> Result<LiveFrameOut, AssetAiError> {
        let _ = (frame, cancel);
        Err(AssetAiError::Backend(format!(
            "{} has no live mode",
            self.model_id()
        )))
    }
}

#[cfg(feature = "server")]
#[path = "backend_server.rs"]
mod server_only;
#[cfg(feature = "server")]
pub use server_only::*;
#[cfg(feature = "server")]
pub(crate) use server_only::fetch_on_demand;
#[cfg(all(feature = "server", feature = "audio"))]
pub(crate) use server_only::cuda_device_available;

// Admission happens before constructing the resident backend. Use the same
// audio transport for the POST and the subsequent websocket steps.
#[cfg(feature = "server")]
pub fn backend_live_supported(spec: &ModelSpec) -> bool {
    match spec.backend.as_str() {
        "omni" => cfg!(feature = "omni"),
        _ => server_only::backend_live_supported(spec),
    }
}

#[cfg(feature = "server")]
pub fn backend_live_media_kind(spec: &ModelSpec) -> LiveMediaKind {
    match spec.backend.as_str() {
        #[cfg(feature = "omni")]
        "omni" => LiveMediaKind::Audio,
        _ => server_only::backend_live_media_kind(spec),
    }
}

#[cfg(feature = "server")]
pub fn backend_compiled(name: &str) -> bool {
    match name {
        "omni" => cfg!(feature = "omni"),
        crate::sr_backend::BACKEND => cfg!(feature = "sr-native"),
        _ => server_only::backend_compiled(name),
    }
}

#[cfg(feature = "server")]
pub fn backend_provisioned(name: &str) -> bool {
    match name {
        #[cfg(feature = "omni")]
        "omni" => matches!(crate::vision_backend::llm_device(), Some(makepad_ai_llm::ExecBackendKind::Metal | makepad_ai_llm::ExecBackendKind::Cuda)),
        #[cfg(not(feature = "omni"))]
        "omni" => false,
        crate::sr_backend::BACKEND => crate::sr_backend::provisioned(),
        _ => server_only::backend_provisioned(name),
    }
}

#[cfg(feature = "server")]
pub fn model_availability(
    spec: &ModelSpec,
    gpu: &crate::gpu::GpuInfo,
    vram_reserve_mb: u64,
) -> Result<(), String> {
    if !spec.available || !matches!(spec.backend.as_str(), crate::sr_backend::BACKEND | "omni") {
        return server_only::model_availability(spec, gpu, vram_reserve_mb);
    }
    if !backend_compiled(&spec.backend) {
        if spec.backend == "omni" {
            return Err("backend omni needs the omni cargo feature".into());
        }
        return Err("backend kandinsky-sr needs the sr-native cargo feature".into());
    }
    if !backend_provisioned(&spec.backend) {
        if spec.backend == "omni" {
            return Err("backend omni needs a Metal or CUDA GPU".into());
        }
        return Err("backend kandinsky-sr needs a CUDA or Metal GPU and mapped model files".into());
    }
    check_gpu_requirements(&spec.id, spec.min_vram_gb, spec.min_compute_cap, gpu)?;
    let estimate = crate::residency::estimated_peak_mb(spec);
    if estimate > 0 && !gpu.unified {
        let required = estimate.saturating_add(vram_reserve_mb);
        if let Some(total) = gpu.vram_total_mb.filter(|&total| total < required) {
            return Err(format!("requires {required} MB total VRAM (estimate {estimate} MB + reserve {vram_reserve_mb} MB), but this machine reports {total} MB"));
        }
    }
    Ok(())
}

#[cfg(feature = "server")]
pub fn create_backend(spec: &ModelSpec) -> Result<Box<dyn ContentBackend>, AssetAiError> {
    if spec.backend == "omni" {
        #[cfg(feature = "omni")]
        { return Ok(Box::new(crate::omni_backend::OmniBackend::new(&spec.id))); }
        #[cfg(not(feature = "omni"))]
        { return Err(AssetAiError::Unavailable(format!("model {} needs the omni cargo feature", spec.id))); }
    }
    if spec.backend != crate::sr_backend::BACKEND {
        return server_only::create_backend(spec);
    }
    #[cfg(feature = "sr-native")]
    { Ok(Box::new(crate::sr_backend::SrBackend::new_native(&spec.id))) }
    #[cfg(not(feature = "sr-native"))]
    { Err(AssetAiError::Unavailable(format!("model {} needs the sr-native cargo feature", spec.id))) }
}
