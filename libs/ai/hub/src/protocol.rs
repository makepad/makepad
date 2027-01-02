//! Wire types for the HTTP API, shared by the server and the `client` module.
//!
//! Shapes are deliberately flat (state as a string plus optional detail
//! fields, not nested enums) so any client — sandbox toolcalls, curl, a
//! browser — can consume them without a schema.

use makepad_micro_serde::*;
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub(crate) fn requested_tokens(requested: Option<u32>) -> u32 {
    requested.unwrap_or(512).max(16)
}

pub const BLOB_PATH_PREFIX: &str = "/v1/model_blob/";

/// Default admission safety reserve on top of a model's estimated peak.
pub const DEFAULT_RESERVE_MB: u64 = 2048;

/// Default canvas for a fleet video request.
pub const DEFAULT_WIDTH: u32 = 640;
pub const DEFAULT_HEIGHT: u32 = 352;
pub const DEFAULT_FRAMES: u32 = 124;

/// The tier's measured canvas ceiling, shared by the fleet and the backend.
pub fn video_max_pixel_frames(spec: &crate::registry::ModelSpec) -> Option<u64> {
    video_tier::tier_plan_for_spec(spec).ok()?.max_pixel_frames
}

pub(crate) mod video_tier {
    use crate::error::AssetAiError;
    use crate::registry::ModelSpec;

    /// Semantic file roles a quantized H3 tier manifest must carry. Their
    /// presence — not the model id — selects the weight pipeline, so new tiers
    /// are registry data, not code.
    pub const ROLE_DIT_GGUF: &str = "dit-gguf";
    pub const ROLE_TE_GGUF: &str = "te-gguf";
    pub const ROLE_DIT_NVFP4: &str = "dit-nvfp4";
    pub const ROLE_TE_NVFP4: &str = "te-nvfp4";
    pub const ROLE_VIDEO_VAE: &str = "video-vae";
    pub const ROLE_AUDIO_VAE: &str = "audio-vae";
    pub const ROLE_AUDIO_VAE_CONFIG: &str = "audio-vae-config";
    pub const ROLE_TOKENIZER_JSON: &str = "tokenizer-json";
    /// A bf16 diffusers DiT swapped under the canonical bf16 tree: the role
    /// names the shard set's `diffusion_pytorch_model.safetensors.index.json`,
    /// and its directory becomes the DiT source while the text encoder, VAEs,
    /// tokenizer and processor stay the tree's own. This is how the `fast`
    /// backend (FastVideo FastH3, a DMD2-distilled MiniMax H3 transformer with
    /// identical architecture) shares ~77 GB of unchanged components with the
    /// H3 tiers instead of duplicating them. Exclusive with the quantized DiT
    /// roles.
    pub const ROLE_DIT_BF16: &str = "dit-bf16";

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum H3TierKind {
        /// The canonical bf16 diffusers tree (96GB class) — legacy manifests
        /// anchored on `model_index.json`.
        Bf16Tree,
        /// GGUF Q4_K family (24GB class): pruned DiT + Q4_K_M TE, staged.
        GgufQ4,
        /// ComfyUI/ModelOpt NVFP4 (Blackwell 32GB class), staged.
        Nvfp4,
        /// The canonical bf16 tree with its DiT replaced by another bf16 shard
        /// set ([`ROLE_DIT_BF16`]) — unstaged like the tree, same VRAM class.
        Bf16Dit,
    }

    /// Everything `ensure_loaded` derives from a registry entry before any file
    /// or GPU work: which weight pipeline runs and its hard canvas ceiling.
    #[derive(Clone, Copy, Debug)]
    pub struct H3TierPlan {
        #[allow(dead_code)] // Clients only read the canvas ceiling.
        pub kind: H3TierKind,
        /// Sequential component residency (load/unload per phase).
        #[allow(dead_code)] // Read by the video backend.
        pub staged: bool,
        /// Hard `width*height*frames` ceiling measured for the tier's VRAM
        /// class; requests above it are refused (fail closed, no WDDM thrash).
        pub max_pixel_frames: Option<u64>,
    }

    /// Measured tier ceilings (h3-tiers ladder, 2026-08-12): pruned-Q4 tops out
    /// at 960x544x124 on 24GB; the full ladder passes up to 1344x768x124 within
    /// 32GB.
    const GGUF_Q4_MAX_PIXEL_FRAMES: u64 = 960 * 544 * 124;
    const NVFP4_MAX_PIXEL_FRAMES: u64 = 1344 * 768 * 124;

    /// Derives the tier plan from a registry entry's file roles. Fails closed on
    /// contradictory or incomplete quantized manifests.
    pub fn tier_plan_for_spec(spec: &ModelSpec) -> Result<H3TierPlan, AssetAiError> {
        let has = |role: &str| spec.file_by_role(role).is_some();
        let dit_roles = [ROLE_DIT_GGUF, ROLE_DIT_NVFP4, ROLE_DIT_BF16]
            .into_iter()
            .filter(|role| has(role))
            .collect::<Vec<_>>();
        if dit_roles.len() > 1 {
            return Err(AssetAiError::Registry(format!(
                "model {}: {} present — a tier manifest carries exactly one DiT",
                spec.id,
                dit_roles.join(" and ")
            )));
        }
        let quant_kind = match dit_roles.first().copied() {
            None => {
                return Ok(H3TierPlan {
                    kind: H3TierKind::Bf16Tree,
                    staged: false,
                    max_pixel_frames: None,
                })
            }
            Some(ROLE_DIT_BF16) => {
                // The swapped DiT streams like the tree's own; everything else
                // IS the tree, so the tree's residency and (absent) ceiling apply.
                return Ok(H3TierPlan {
                    kind: H3TierKind::Bf16Dit,
                    staged: false,
                    max_pixel_frames: None,
                });
            }
            Some(ROLE_DIT_GGUF) => H3TierKind::GgufQ4,
            Some(_) => H3TierKind::Nvfp4,
        };
        let te_role = match quant_kind {
            H3TierKind::GgufQ4 => ROLE_TE_GGUF,
            _ => ROLE_TE_NVFP4,
        };
        for role in [
            te_role,
            ROLE_VIDEO_VAE,
            ROLE_AUDIO_VAE,
            ROLE_AUDIO_VAE_CONFIG,
            ROLE_TOKENIZER_JSON,
        ] {
            if !has(role) {
                return Err(AssetAiError::Registry(format!(
                    "model {}: quantized tier manifest is missing the {role:?} file role",
                    spec.id
                )));
            }
        }
        Ok(H3TierPlan {
            kind: quant_kind,
            staged: true,
            max_pixel_frames: Some(match quant_kind {
                H3TierKind::GgufQ4 => GGUF_Q4_MAX_PIXEL_FRAMES,
                _ => NVFP4_MAX_PIXEL_FRAMES,
            }),
        })
    }
}

// ---------------------------------------------------------------------------
// GET /health
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, SerJson, DeJson)]
pub struct HealthJson {
    pub service: String,
    pub version: String,
    /// Additive fleet visibility; absent on older hubs.
    pub serving_fleet: Option<bool>,
    pub lan_listening: Option<bool>,
    /// `server` or `user`, independent of the user networking toggle.
    pub role: Option<String>,
    /// GPU name when cheaply obtainable (Metal or nvidia-smi), else null.
    pub gpu: Option<String>,
    pub vram_free_mb: Option<u64>,
    pub vram_total_mb: Option<u64>,
    /// `true`: the memory figures are a unified device's advisory working set (they guide eviction and sizing,
    /// never refuse). Absent on older nodes, which reads as not unified.
    pub vram_unified: Option<bool>,
    /// Maximum VRAM this service can make free after retiring all of its
    /// residents. Missing on older services; schedulers then fall back to
    /// `vram_total_mb` for the permanent card-size compatibility check.
    pub vram_usable_mb: Option<u64>,
    /// Model ids currently in the "loaded" state.
    pub models_loaded: Vec<String>,
    /// Jobs queued or running right now. `None` on services predating the
    /// field; fleet schedulers treat that as 0 for tiebreaks.
    pub jobs_pending: Option<u64>,
    /// Random per-service-start id, matching the discovery beacon's — lets
    /// clients collapse one box reachable under several addresses. `None` on
    /// services predating discovery.
    pub node_id: Option<u64>,
    /// Durable node identity: 32 lowercase hex chars persisted in the cache
    /// dir (`node-key` file), stable across restarts and redeploys — the
    /// identity a coordinator should key a worker on. `None` on services
    /// predating the field. `node_id` changing while `node_key` stays put is
    /// how an observer detects a service restart.
    pub node_key: Option<String>,
    /// Unix ms when this service process started (restart observability for
    /// supervisors and coordinators).
    pub started_ms: Option<u64>,
    /// Sorted domain names provisioned by this build + machine:
    /// only domains with at least one model that is registry-available AND
    /// backend-compiled AND machine-provisioned. Temporary machine-use
    /// admission is reported separately in `activity`.
    pub capabilities: Option<Vec<String>>,
    /// VRAM admission safety reserve in MB (see the server residency policy);
    /// discrete-memory loads require fresh free VRAM >= estimate + reserve.
    pub vram_reserve_mb: Option<u64>,
    /// Host memory free now and in all, in MB (`crate::ram::query_ram`; on Linux the kernel's
    /// MemAvailable). Absent where unmeasured and on services predating them.
    pub ram_free_mb: Option<u64>,
    pub ram_total_mb: Option<u64>,
    /// The host memory a load leaves free beside its estimate (`crate::ram::host_reserve_mb`).
    /// Present only where a load waits for host memory (`crate::ram::HOST_GATE`): routing
    /// weighs a box's host memory only when it does.
    pub ram_reserve_mb: Option<u64>,
    /// Host memory this hub's idle models hold, by their estimates (`crate::ram::host_estimate`),
    /// in MB: what unloading them frees for a load, beside `ram_free_mb`. Routing counts it, never
    /// memory other processes hold. Absent on services predating it.
    pub ram_idle_mb: Option<u64>,
    /// The box's OS, as Rust names it (`linux`, `macos`, `windows`): its models' measured host
    /// peaks (`/models` `ram_mb`) are that OS's, and a router uses them only for boxes of the
    /// same OS (`crate::ram::HostPeaks`). Absent on services predating it.
    pub os: Option<String>,
    /// The chat model's context window set through `POST /llm/context`
    /// (absent until set), the window of the loaded session (absent when none),
    /// and the largest the node accepts. Absent on services predating the op.
    pub llm_context_configured: Option<u64>,
    pub llm_context_loaded: Option<u64>,
    pub llm_context_max: Option<u64>,
    /// Attention KV precision ("q8" | "f16") a session built now gets, and
    /// the one of the loaded session (absent when none). Absent on services
    /// predating the setting.
    pub llm_kv: Option<String>,
    pub llm_kv_loaded: Option<String>,
    /// Largest accepted JSON body for job submission. Missing on services
    /// predating per-endpoint upload limits.
    pub max_job_body_bytes: Option<u64>,
    /// Partition this process belongs to (`--fleet` / `MAKEPAD_ASSET_AI_FLEET`).
    /// Missing on services predating the field; clients treat that as `default`.
    pub fleet: Option<String>,
    /// Realtime/live wire features this build understands, sorted. A client
    /// asks before it uses one: an unknown message type is a hard protocol
    /// error that ENDS the session, so "try it and see" costs a live feed.
    /// `None` on services predating the field — treat as none of them.
    pub realtime: Option<Vec<String>>,
    /// Concurrent-decode lane facts for the resident LLM.
    ///
    /// **Absence means one lane, no queue, unknown context ceiling** — which is
    /// exactly how every service predating this field behaves, so a mixed fleet
    /// needs no flag day. Present only when an LLM is actually resident;
    /// a box that has not loaded one has no lanes to describe.
    pub lanes: Option<LanesJson>,
    /// Machine-use admission policy. Missing on older services; model and
    /// hardware capability remain separate from this temporary gate.
    pub activity: Option<ActivityJson>,
}

/// Versioned, privacy-preserving machine activity snapshot. No session names,
/// process names, input values, or foreground window details go on the wire.
#[derive(Clone, Debug, Default, SerJson, DeJson)]
pub struct ActivityJson {
    pub version: u32,
    pub enabled: bool,
    /// `idle`, `busy`, `unknown`, `disabled`, or `unsupported`.
    pub state: String,
    pub reason: String,
    pub idle_seconds: Option<u64>,
    pub foreign_gpu_percent: Option<f64>,
    pub admission_open: bool,
    pub idle_threshold_seconds: u64,
    pub quiet_seconds: u64,
    pub gpu_threshold_percent: f64,
    pub sample_age_ms: u64,
    /// The failing probe step behind an `unknown` state (a fixed identifier
    /// such as `gpu_counter_array_unknown`), so operators can tell causes apart.
    pub probe_error: Option<String>,
    /// The node's compute mode as its hosting WM set it (`auto`, `ui-first`,
    /// `ai-first`, `unavailable`). Missing on older services.
    pub mode: Option<String>,
    /// Who holds the machine quiet now (a timed run, as its lease hub names
    /// it; `crate::activity::ActivityGate::set_quiet`). Missing when nobody
    /// does, and on older services.
    pub quiet: Option<String>,
    /// In the answer that ended a quiet: how many requests it refused, and
    /// the first of them by route and caller.
    pub refused: Option<u64>,
    pub refused_said: Option<Vec<String>>,
}

/// What a box advertises about its concurrent decode capacity.
///
/// Read through the broker's shared `/health` probe, which caches for ~20 s, so
/// **these numbers are stale by construction and are a PREFERENCE signal, not a
/// reservation**. Whether work actually runs is answered only by the response
/// to the real request: accepted, or honest backpressure. A dispatcher that
/// treats `slots_free` as a guarantee will oversubscribe a box.
///
/// Deliberately absent, and not an oversight: **no tok/s and no predicted
/// latency** (a number that looks authoritative on a health endpoint gets
/// trusted long after it stops being true), and **no speculative draft depth**
/// (internal, changes every step, changes no consumer decision — `lanes_active`
/// already carries the honest contention signal).
#[derive(Clone, Debug, SerJson, DeJson)]
pub struct LanesJson {
    /// Which resident model these facts describe. Lane capacity belongs to the
    /// model, not the box, so a future multi-resident box can report per model.
    pub model: String,
    /// Lanes this service is configured for.
    pub slots_total: u64,
    /// Lanes currently holding a conversation's KV, whether or not that
    /// conversation is generating right now. A claimed-but-idle lane costs no
    /// SPEED — that is the whole dynamic-degradation property — but it does
    /// hold context, which is why this is separate from `lanes_active`.
    pub slots_claimed: u64,
    /// Lanes that could be claimed right now. `slots_total - slots_claimed`.
    pub slots_free: u64,
    /// Lanes generating at this instant. The contention signal: how much a new
    /// conversation would slow the ones already here, and what a scheduler
    /// should prefer the lowest of when choosing between boxes with free lanes.
    pub lanes_active: u64,
    /// Hard per-conversation token ceiling. With N lanes the arena is divided N
    /// ways, so a 4-lane box at 16k **cannot** accept a 32k prompt at all — this
    /// is a constraint to check before dispatching, not a hint.
    pub context_per_slot: u64,
    /// Requests waiting for a lane right now.
    pub queue_depth: u64,
}

// ---------------------------------------------------------------------------
// GET /models
// ---------------------------------------------------------------------------

pub const MODEL_STATE_ABSENT: &str = "absent";
pub const MODEL_STATE_DOWNLOADING: &str = "downloading";
pub const MODEL_STATE_READY: &str = "ready";
pub const MODEL_STATE_LOADED: &str = "loaded";
pub const MODEL_STATE_ERROR: &str = "error";
pub const MODEL_STATE_TOO_SMALL: &str = "too_small";

// Preserve the model record's literal constructors in providers and in
// the server. Publish the selection policy alongside the same set of fields.
macro_rules! model_info {
    ($($(#[$attr:meta])* pub $field:ident: $kind:ident $(<$value:ident>)?,)*) => {
        #[derive(Clone, Debug)]
        pub struct ModelInfoJson {
            $($(#[$attr])* pub $field: $kind $(<$value>)?,)*
        }

        #[derive(SerJson, DeJson)]
        struct ModelInfoWire {
            $($field: $kind $(<$value>)?,)*
            explicit_only: Option<bool>,
        }

        impl SerJson for ModelInfoJson {
            fn ser_json(&self, d: usize, s: &mut SerJsonState) {
                ModelInfoWire {
                    $($field: self.$field.clone(),)*
                    explicit_only: self.explicit_only().then_some(true),
                }.ser_json(d, s);
            }
        }

        impl DeJson for ModelInfoJson {
            fn de_json(s: &mut DeJsonState, i: &mut std::str::Chars) -> Result<Self, DeJsonErr> {
                let info = ModelInfoWire::de_json(s, i)?;
                Ok(Self { $($field: info.$field,)* })
            }
        }
    };
}

model_info! {
    pub id: String,
    pub domain: String,
    pub backend: String,
    /// False for placeholder entries (flux1-dev, trellis-2) and for models
    /// whose backend is not compiled into this build. A temporary machine-use
    /// pause is false with a `local-use:` unavailable reason for legacy clients.
    pub available: bool,
    pub gated: bool,
    pub vram_gb: Option<f64>,
    pub note: Option<String>,
    /// One of the MODEL_STATE_* constants, including `too_small` when this
    /// node's measured usable-VRAM ceiling cannot satisfy admission.
    pub state: String,
    /// Download progress in bytes while state == "downloading".
    pub progress_done: Option<u64>,
    pub progress_total: Option<u64>,
    /// Name of the file currently downloading.
    pub downloading_file: Option<String>,
    pub error: Option<String>,
    /// Distinct pinned registry revision(s) of this model's files, comma
    /// separated when several files pin different revisions. `None` when the
    /// registry pins no revision (files tracked on a mutable "main").
    pub revision: Option<String>,
    /// Present exactly when `available == false`: the explicit reason —
    /// backend not compiled into this build, python stack not provisioned on
    /// this machine, disabled in the registry, or a temporary local-use pause — so schedulers and UIs
    /// report *why* instead of guessing.
    pub unavailable_reason: Option<String>,
    /// Weight-license identity. Optional so older `/models` payloads still
    /// parse; the Asset UI falls back to the embedded registry by model id.
    pub license_name: Option<String>,
    pub license_url: Option<String>,
    pub license_summary: Option<String>,
    /// `none` / `non-commercial` / `community` / `restricted`.
    pub license_restriction: Option<String>,
    pub license_sha256: Option<String>,
    /// The host memory this model is expected to take on this box, in MB
    /// (`crate::ram::host_estimate`): the newest peak measured for it on this box's OS, else its
    /// weight files as its registry entry declares its loader takes them, else the files
    /// themselves.
    /// Absent when it counts none.
    pub ram_mb: Option<u64>,
    /// When `ram_mb` was measured (ms since the epoch); absent when it comes from the files.
    pub ram_measured_ms: Option<u64>,
}

impl ModelInfoJson {
    pub fn explicit_only(&self) -> bool {
        crate::registry::explicit_only(&self.id)
    }
}

#[derive(Clone, Debug, SerJson, DeJson)]
pub struct ModelsJson {
    pub models: Vec<ModelInfoJson>,
}

// ---------------------------------------------------------------------------
// GET /loras
// ---------------------------------------------------------------------------

/// One adapter file the box operator dropped into `<cache-dir>/loras/`.
#[derive(Clone, Debug, SerJson, DeJson)]
pub struct LoraInfoJson {
    /// File stem — exactly what `GenerateRequestJson::loras[].name` takes.
    pub name: String,
    pub bytes: u64,
}

#[derive(Clone, Debug, SerJson, DeJson)]
pub struct LorasJson {
    /// Sorted by name.
    pub loras: Vec<LoraInfoJson>,
}

// ---------------------------------------------------------------------------
// POST /generate
// ---------------------------------------------------------------------------

/// One turn of a conversational `/generate` request (`role` + `text`, and
/// on a user turn optionally `images`: base64 PNG or JPEG pictures the turn
/// shows the model, placed before its text the way Qwen-VL's template does).
///
/// A client resends a turn's images with that turn on every later request
/// (the history is re-sent whole); the node identifies each picture by its
/// bytes, so a conversation that keeps them stays a prefix hit and nothing is
/// encoded twice.
///
/// Mistral accepts a leading `tools` row (JSON array), `reasoning` followed by
/// `assistant` or `tool_call` (JSON object with `name` and `arguments`), and
/// `tool` for the result. A verbatim assistant reply can also carry its own
/// reasoning and tool calls, preserving the cached prefix. Gemma 4 accepts the
/// same rows, and the tools block, `<tool_call>` replies and `<tool_response>`
/// turns the hub's own chat writes. Each of its calls needs one result, in
/// order; a `tool` row can hold any text, a `<tool_response>` block all but its
/// own closing tag. The outcome of a call the history does not have (trimmed to
/// save room, or never readable) is a `tool_note` row: Gemma 4 reads it as the
/// user's text after the results.
///
/// ChatML models read a `tool` row as a user turn in `<tool_response>` tags.
///
/// A Gemma 4 reply is markup when the request declares tools, has calls in its
/// history or asks for reasoning. There a tag the model only quotes has a
/// `\u{1}` after its `<`, which a client takes off after it has split the
/// markup, and leaves in the history it sends back. Any other reply is plain
/// text, and no other model's request or reply has the escape.
#[derive(Clone, Debug, Default, SerJson, DeJson)]
pub struct ChatMessageJson {
    pub role: String,
    pub text: String,
    pub images: Option<Vec<String>>,
}

/// The chat subset of a generate body. Pictures carry the key of their base64
/// and the original dimensions, so asking for room uploads no pixels.
#[derive(Clone, Debug, Default, SerJson, DeJson)]
pub struct ChatRoomRequest {
    pub model: String,
    pub prompt: Option<String>,
    pub chat_system: Option<String>,
    pub chat_messages: Option<Vec<ChatRoomRow>>,
    pub thinking: Option<bool>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub max_tokens: Option<u32>,
}

#[derive(Clone, Debug, SerJson, DeJson)]
pub struct ChatRoomRow {
    pub role: String,
    pub text: String,
    pub images: Option<Vec<ChatPictureSize>>,
}

#[derive(Clone, Debug, SerJson, DeJson)]
pub struct ChatPictureSize {
    pub key: String,
    pub w: u32,
    pub h: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, SerJson, DeJson)]
pub struct PictureTokens {
    pub key: String,
    pub tokens: Option<u64>,
}

/// Counts that need an unavailable vocabulary or tower geometry are absent.
#[derive(Clone, Debug, PartialEq, Eq, SerJson, DeJson)]
pub struct ChatMeasure {
    pub model: String,
    pub window: u64,
    pub reserve: u64,
    pub prompt_tokens: Option<u64>,
    pub tail_tokens: Option<u64>,
    pub pictures: Vec<PictureTokens>,
    pub sees: String,
    pub fits: Option<bool>,
}

/// Empty-think prefill so Qwen3 / Qwen3.6 skip the think block.
pub const CHAT_THINK_PREFILL: &str = "<think>\n\n</think>\n\n";
/// Qwen3.8 official generation prompt: thinking is on by default. Closing
/// `</think>` in the prefill makes 3.8 emit `<|im_end|>` immediately
/// (empty expansion). Open the block and let `clean_expansion` strip it.
pub const CHAT_THINK_PREFILL_OPEN: &str = "<think>\n";
/// Official Qwen3.8 / Qwen4 `reasoning_effort=low` system line so an open think
/// block stays brief without eating the token budget on `xhigh`.
pub const QWEN38_LOW_EFFORT: &str = "Reasoning effort is set to low. Keep your thinking brief and focused, moving directly to the conclusion without unnecessary elaboration.";
/// Qwen4 `reasoning_effort=high` system line.
pub const QWEN4_HIGH_EFFORT: &str = "Reasoning effort is set to high. Think carefully through the problem step by step and verify key details before answering.";
/// Qwen4 `reasoning_effort=xhigh` system line.
pub const QWEN4_XHIGH_EFFORT: &str = "Reasoning effort is set to xhigh. Please think thoroughly through the task, validate key assumptions, consider plausible alternatives, and prioritize correctness, consistency, and clarity in the final answer.";

/// Configurable reasoning effort for chat models (e.g. Qwen4 / Qwen3.8).
///
/// Serializes canonically as `"off"`, `"low"`, `"high"`, or `"xhigh"`.
/// Deserialization accepts those strings (case-insensitive, plus `"none"` as
/// an alias for `Off` and `"max"` for `XHigh`) as well as legacy booleans (`false` -> `Off`,
/// `true` -> `High`) so callers can migrate without breaking wire compatibility.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReasoningEffort {
    Off,
    Low,
    High,
    XHigh,
}

impl ReasoningEffort {
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "off" | "none" | "false" => Some(Self::Off),
            "low" => Some(Self::Low),
            "high" | "true" => Some(Self::High),
            "xhigh" | "extra_high" | "extra-high" | "max" => Some(Self::XHigh),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Low => "low",
            Self::High => "high",
            Self::XHigh => "xhigh",
        }
    }

    pub fn from_bool(thinking: bool) -> Self {
        if thinking {
            Self::High
        } else {
            Self::Off
        }
    }

    pub fn is_thinking_enabled(self) -> bool {
        !matches!(self, Self::Off)
    }

    pub fn system_instruction(self) -> Option<&'static str> {
        match self {
            Self::Off => None,
            Self::Low => Some(QWEN38_LOW_EFFORT),
            Self::High => Some(QWEN4_HIGH_EFFORT),
            Self::XHigh => Some(QWEN4_XHIGH_EFFORT),
        }
    }

    fn mistral_settings(self) -> &'static str {
        match self {
            Self::Off | Self::Low => r#"[MODEL_SETTINGS]{"reasoning_effort":"low"}[/MODEL_SETTINGS]"#,
            Self::High => r#"[MODEL_SETTINGS]{"reasoning_effort":"high"}[/MODEL_SETTINGS]"#,
            Self::XHigh => r#"[MODEL_SETTINGS]{"reasoning_effort":"max"}[/MODEL_SETTINGS]"#,
        }
    }
}

impl SerJson for ReasoningEffort {
    fn ser_json(&self, d: usize, s: &mut SerJsonState) {
        self.as_str().ser_json(d, s);
    }
}

impl DeJson for ReasoningEffort {
    fn de_json(s: &mut DeJsonState, i: &mut std::str::Chars) -> Result<Self, DeJsonErr> {
        match s.tok {
            DeJsonTok::Bool(b) => {
                s.next_tok(i)?;
                Ok(Self::from_bool(b))
            }
            DeJsonTok::Str => {
                let raw = s.as_string()?;
                s.next_tok(i)?;
                Self::parse(&raw).ok_or_else(|| {
                    s.err_msg(&format!(
                        "invalid reasoning_effort {:?} (expected off|low|high|xhigh|max or bool)",
                        raw
                    ))
                })
            }
            _ => Err(s.err_msg("expected reasoning_effort string (off|low|high|xhigh|max) or boolean")),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChatFormat {
    ChatMl,
    MistralV15,
    Gemma4,
}

impl ChatFormat {
    /// Admission and room measurement also work before the GGUF is resident.
    pub fn for_model(model: &str) -> Self {
        let mut parts = model.rsplit('/').next().unwrap_or(model).split('-');
        let family = parts.next().unwrap_or("");
        if family.eq_ignore_ascii_case("nemochonk") {
            Self::MistralV15
        } else if family.eq_ignore_ascii_case("gemma") && parts.next() == Some("4") {
            Self::Gemma4
        } else {
            Self::ChatMl
        }
    }

    #[cfg(feature = "llm")]
    pub fn for_architecture(arch: &makepad_ai_llm::LlamaArchitecture) -> Self {
        match arch {
            makepad_ai_llm::LlamaArchitecture::NemoChonk => Self::MistralV15,
            makepad_ai_llm::LlamaArchitecture::Gemma4 => Self::Gemma4,
            _ => Self::ChatMl,
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        [Self::ChatMl, Self::MistralV15, Self::Gemma4].into_iter().find(|format| format.as_str() == name)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ChatMl => "chatml",
            Self::MistralV15 => "mistral-v15",
            Self::Gemma4 => "gemma4",
        }
    }

    /// The tags around reasoning as the model writes it. A Gemma 4 reply
    /// reaches the client with ChatML's.
    pub fn think_tags(self) -> (&'static str, &'static str) {
        match self {
            Self::ChatMl => ("<think>", "</think>"),
            Self::MistralV15 => ("[THINK]", "[/THINK]"),
            Self::Gemma4 => ("<|channel>", "<channel|>"),
        }
    }

    pub fn stop_marker(self) -> &'static str {
        match self {
            Self::ChatMl => "<|im_end|>",
            Self::MistralV15 => "</s>",
            Self::Gemma4 => "<turn|>",
        }
    }

    pub(crate) fn generation_control(self, model: &str, effort: Option<ReasoningEffort>) -> &'static str {
        if self == Self::MistralV15 {
            return effort.unwrap_or(ReasoningEffort::High).mistral_settings();
        }
        if self == Self::Gemma4 {
            // Off unless asked for, as in the model's own template.
            let thinking = effort.is_some_and(ReasoningEffort::is_thinking_enabled);
            return if thinking { GEMMA4_THINKING } else { GEMMA4_REPLY };
        }
        if !model_uses_open_think(model) {
            return CHAT_THINK_PREFILL;
        }
        match effort {
            Some(ReasoningEffort::Off) => CHAT_THINK_PREFILL_BRIEF_38,
            None if chat_think_mode() == "brief" => CHAT_THINK_PREFILL_BRIEF_38,
            _ => CHAT_THINK_PREFILL_OPEN,
        }
    }
}

/// The generation controls of [`ChatFormat::Gemma4`].
const GEMMA4_REPLY: &str = "<|turn>model\n";
const GEMMA4_THINKING: &str = "<|think|>";

/// Opens a Gemma 4 conversation on its way to the worker. Only the model's
/// vocabulary can tell a marker from text that spells one, so the rows travel
/// as they are, as JSON, and the worker writes the turns.
/// The row of a tool outcome whose call the history does not have.
pub(crate) const TOOL_NOTE: &str = "tool_note";
pub(crate) const GEMMA4_CONVERSATION: &str = "gemma4-conversation:";

#[derive(Clone, Debug, Default, SerJson, DeJson)]
pub struct Gemma4Conversation {
    pub system: String,
    pub thinking: bool,
    pub rows: Vec<Gemma4Row>,
}

#[derive(Clone, Debug, SerJson, DeJson)]
pub struct Gemma4Row {
    pub role: String,
    pub text: String,
    /// Picture keys ([`chat_image_key`]).
    pub images: Vec<String>,
}

pub fn model_uses_open_think(model_id: &str) -> bool {
    let id = model_id.to_ascii_lowercase();
    id.contains("qwen3.8")
        || id.contains("qwen38")
        || id.contains("qwen4")
        || id.contains("minimax-m3")
}

/// A CLOSED one-line thought for chat, the same shape that already works for
/// expander jobs.
///
/// The obvious way to turn thinking off — an empty `</think>` prefill — does
/// not work on 3.8: it emits `<|im_end|>` immediately and the reply is empty.
/// That is recorded beside [`CHAT_THINK_PREFILL_EXPAND_38`] and was learned the
/// expensive way. Seeding a SHORT closed thought instead leaves the block
/// satisfied and starts the model on the answer.
///
/// Why it matters here: with an open block the model reasons before one
/// readable character, and a measured 86 % of a short reply's tokens are
/// invisible. The rate a person sees is the box's rate times the visible
/// fraction, so no amount of decode speed reaches a visible-tokens target
/// while that fraction stays low.
pub const CHAT_THINK_PREFILL_BRIEF_38: &str = "<think>\nAnswer the user directly.\n</think>\n\n";

/// How much a chat turn should think, from `MAKEPAD_ASSET_AI_CHAT_THINK`.
///
/// `open` (the default) is today's behaviour exactly. `brief` seeds the closed
/// one-liner above. A knob rather than a decision because it trades quality for
/// perceived speed, and that trade belongs to whoever runs the box — measured
/// per model, not assumed.
pub fn chat_think_mode() -> &'static str {
    match std::env::var("MAKEPAD_ASSET_AI_CHAT_THINK")
        .map(|v| v.trim().to_ascii_lowercase())
        .as_deref()
    {
        Ok("brief") => "brief",
        _ => "open",
    }
}

pub fn think_prefill_for_model(model_id: &str) -> &'static str {
    think_prefill_for_effort(model_id, None, None)
}

/// The prefill for one chat request: `thinking: Some(false)` closes the think block
/// on models that open it by default (Qwen3.8 ignores `/no_think`), `Some(true)`
/// keeps it open whatever the node's `MAKEPAD_ASSET_AI_CHAT_THINK` says, `None`
/// leaves the node's setting.
pub fn think_prefill_for_request(model_id: &str, thinking: Option<bool>) -> &'static str {
    think_prefill_for_effort(model_id, thinking, None)
}

/// Resolves the effective [`ReasoningEffort`] from explicit `reasoning_effort`
/// and legacy boolean `thinking`. Explicit `reasoning_effort` takes precedence.
pub fn effective_reasoning_effort(
    thinking: Option<bool>,
    reasoning_effort: Option<ReasoningEffort>,
) -> Option<ReasoningEffort> {
    reasoning_effort.or_else(|| thinking.map(ReasoningEffort::from_bool))
}

/// The prefill for one chat request carrying `thinking` and/or `reasoning_effort`.
/// Explicit `reasoning_effort` takes precedence over legacy boolean `thinking`;
/// `Off` closes the think block on open-think models, while `Low`/`High`/`XHigh`
/// keep it open. Mistral encodes the effort in a settings block before the
/// conversation. Its opening think tag is generated by the model.
pub fn think_prefill_for_effort(
    model_id: &str,
    thinking: Option<bool>,
    reasoning_effort: Option<ReasoningEffort>,
) -> &'static str {
    let effort = effective_reasoning_effort(thinking, reasoning_effort);
    ChatFormat::for_model(model_id).generation_control(model_id, effort)
}

/// Rewrite a JSON object whose legacy `"thinking"` field holds a string
/// reasoning effort (`"off"|"low"|"high"|"xhigh"`) into `reasoning_effort` so
/// wire callers can send `"thinking": false`, `"thinking": "low"`, or
/// `"reasoning_effort": "low"` interchangeably.
fn normalize_string_thinking_field(text: &str) -> Option<String> {
    let Ok(makepad_strict_json::Value::Obj(mut pairs)) =
        makepad_strict_json::parse(text.as_bytes())
    else {
        return None;
    };
    let pos = pairs.iter().position(|(key, _)| key == "thinking")?;
    let makepad_strict_json::Value::Str(raw) = &pairs[pos].1 else {
        return None;
    };
    let effort = ReasoningEffort::parse(raw)?;
    pairs.remove(pos);
    if !pairs.iter().any(|(key, _)| key == "reasoning_effort") {
        pairs.push((
            "reasoning_effort".to_string(),
            makepad_strict_json::Value::Str(effort.as_str().to_string()),
        ));
    }
    Some(makepad_strict_json::Value::Obj(pairs).to_json())
}

/// Leniently deserialize a `/generate` request, accepting both boolean
/// `thinking` and explicit string/boolean `reasoning_effort` (as well as
/// string `"thinking": "off"|"low"|"high"|"xhigh"`).
pub fn deserialize_generate_request_lenient(
    text: &str,
) -> Result<GenerateRequestJson, DeJsonErr> {
    match GenerateRequestJson::deserialize_json_lenient(text) {
        Ok(request) => Ok(request),
        Err(err) => match normalize_string_thinking_field(text) {
            Some(normalized) => GenerateRequestJson::deserialize_json_lenient(&normalized),
            None => Err(err),
        },
    }
}

/// Leniently deserialize a `/chat/room` request with the same backwards-compatible
/// `thinking` / `reasoning_effort` wire handling as `/generate`.
pub fn deserialize_chat_room_request_lenient(
    text: &str,
) -> Result<ChatRoomRequest, DeJsonErr> {
    match ChatRoomRequest::deserialize_json_lenient(text) {
        Ok(request) => Ok(request),
        Err(err) => match normalize_string_thinking_field(text) {
            Some(normalized) => ChatRoomRequest::deserialize_json_lenient(&normalized),
            None => Err(err),
        },
    }
}

/// Expander jobs need the *answer*, not another think dump. An empty
/// `</think>` prefill makes 3.8 emit `<|im_end|>` immediately; leaving
/// `<think>` open spends the fleet's 220–512 token budget inside the
/// think block. A one-line closed thought starts the model on the prompt.
pub const CHAT_THINK_PREFILL_EXPAND_38: &str =
    "<think>\nWrite the expanded generation prompt next.\n</think>\n\n";

pub fn think_prefill_for_expand(model_id: &str) -> &'static str {
    if ChatFormat::for_model(model_id) == ChatFormat::MistralV15 {
        return ReasoningEffort::Low.mistral_settings();
    }
    if ChatFormat::for_model(model_id) == ChatFormat::Gemma4 {
        return GEMMA4_REPLY;
    }
    if model_uses_open_think(model_id) {
        CHAT_THINK_PREFILL_EXPAND_38
    } else {
        CHAT_THINK_PREFILL
    }
}
/// Closes a historical assistant reply at the start of the next warm prefill.
pub const CHAT_COMMIT_SUFFIX: &str = "<|im_end|>\n";

/// The think block a FINISHED assistant turn is rendered with.
///
/// A historical turn is over, so its block has to be closed: an open `<think>`
/// followed by the answer and `<|im_end|>` reads as reasoning that never
/// concluded, and the model learns to end turns on a planning sentence. When
/// the generation prefill is itself closed — brief mode, or the empty-closed
/// block older Qwens use — that IS what the model saw while producing the turn,
/// so reusing it verbatim makes the rendered history byte-identical to the
/// tokens the KV already holds, which is the whole of prefix reuse.
///
/// When the generation prefill is OPEN (Qwen3.8's default), no rendering can
/// have that property: the KV holds the reasoning and the stored turn does not.
/// The closed empty block is then the honest reconstruction, and warmth has to
/// come from somewhere else.
pub fn history_think_prefill(generation_prefill: &str) -> &str {
    if generation_prefill.contains("</think>") {
        generation_prefill
    } else {
        CHAT_THINK_PREFILL
    }
}

/// A stored assistant turn with any client-side think-block compensation
/// removed.
///
/// Clients that strip reasoning before storing a reply have to put the closing
/// tag back, because the service opens a block on every assistant turn it
/// renders (`libs/asset/chat/src/qwen.rs` prepends `"\n</think>\n\n"`). Two
/// halves of one decision living in two crates is how the rendered turn stops
/// matching what the model produced, so the service takes the text apart again
/// and renders the block itself.
///
/// Only a block with NOTHING in it is stripped. Real reasoning coming back is a
/// client echoing the reply verbatim, and that text is the KV's own content —
/// removing it would break exactly the case it is trying to help.
pub fn assistant_history_text(text: &str) -> &str {
    let Some(close) = text.find("</think>") else {
        return text;
    };
    let (before, after) = text.split_at(close);
    if !before.trim().is_empty() && before.trim() != "<think>" {
        return text;
    }
    after["</think>".len()..].trim_start_matches(['\n', '\r'])
}

/// Opens a picture's place in a rendered chat prompt. The node splits the
/// prompt at these markers and feeds the picture's vision-tower embeddings
/// where the marker stands; the key between open and close names the picture
/// (see [`chat_image_key`]), so identical history renders identically and the
/// resident KV stays a prefix of the next prompt.
pub const CHAT_IMAGE_OPEN: &str = "<|vision_start|><|image_pad|>";
pub const CHAT_IMAGE_CLOSE: &str = "<|vision_end|>";
/// The start of a chat job's error when its model can't take the pictures it was given (no vision
/// tower, or one not fetched yet): a caller may ask again without them.
pub const NO_PICTURES: &str = "this node's chat model has no vision tower";

/// Pictures one chat request may carry (all turns together).
pub const MAX_CHAT_IMAGES: usize = 8;

/// A picture's identity in a rendered prompt: 64-bit FNV-1a of its base64
/// text, as 16 hex digits.
pub fn chat_image_key(b64: &str) -> String {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in b64.trim().as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x1000_0000_01b3);
    }
    format!("{hash:016x}")
}

/// A picture's place in a Gemma 4 prompt; its key stands where its soft tokens go.
pub(crate) const GEMMA4_IMAGE_OPEN: &str = "<|image><|image|>";
const GEMMA4_IMAGE_CLOSE: &str = "<image|>";

pub fn chat_image_marker(key: &str) -> String {
    format!("{CHAT_IMAGE_OPEN}{key}{CHAT_IMAGE_CLOSE}")
}

/// Splits a chat prompt rendered for `format` into text pieces and picture
/// keys, in order. Shown for ChatML; Gemma 4's `<|image>` / `<image|>` work the
/// same. The `<|vision_start|>` / `<|vision_end|>` tokens stay in the text on
/// either side of the picture (that is what the model was trained on); the
/// `<|image_pad|>` + key between them is where the picture's embeddings go.
/// A marker with a malformed key, or of another format, is left as text.
#[derive(Debug, PartialEq, Eq)]
pub enum PromptPiece<'a> {
    Text(&'a str),
    Image(&'a str),
}

pub fn split_chat_images(format: ChatFormat, prompt: &str) -> Vec<PromptPiece<'_>> {
    let (marker, start_len, close) = match format {
        ChatFormat::ChatMl | ChatFormat::MistralV15 => (CHAT_IMAGE_OPEN, "<|vision_start|>".len(), CHAT_IMAGE_CLOSE),
        ChatFormat::Gemma4 => (GEMMA4_IMAGE_OPEN, "<|image>".len(), GEMMA4_IMAGE_CLOSE),
    };
    let mut out = Vec::new();
    let mut text_start = 0usize;
    let mut scan = 0usize;
    while let Some(open) = prompt[scan..].find(marker).map(|at| scan + at) {
        let key_start = open + marker.len();
        let key_end = key_start + 16;
        let well_formed = prompt.len() >= key_end + close.len()
            && prompt.is_char_boundary(key_end)
            && prompt[key_start..key_end].bytes().all(|b| b.is_ascii_hexdigit())
            && prompt[key_end..].starts_with(close);
        if !well_formed {
            scan = key_start;
            continue;
        }
        out.push(PromptPiece::Text(&prompt[text_start..open + start_len]));
        out.push(PromptPiece::Image(&prompt[key_start..key_end]));
        text_start = key_end;
        scan = key_end;
    }
    if text_start < prompt.len() {
        out.push(PromptPiece::Text(&prompt[text_start..]));
    }
    out
}

/// Prefix-stable ChatML for multi-turn chat. Previous assistant turns are
/// reconstructed with the same think-prefill the generation prompt used, so
/// `prompt_{n+1}` extends the lane's `prompt_n + reply` with the closing marker.
pub fn assemble_chat_prompt(system: &str, messages: &[ChatMessageJson]) -> String {
    assemble_chat_prompt_with_think(system, messages, CHAT_THINK_PREFILL)
}

pub fn assemble_chat_prompt_with_think(
    system: &str,
    messages: &[ChatMessageJson],
    think_prefill: &str,
) -> String {
    render_chat(
        system,
        messages.iter().map(|m| (m.role.as_str(), m.text.as_str(), m.images.iter().flatten().map(|b64| chat_image_key(b64)))),
        think_prefill, None, |_| {},
    )
}

fn mistral_tool_call(out: &mut String, text: &str) {
    out.push_str("[TOOL_CALLS]");
    if let Ok(call) = makepad_strict_json::parse(text.as_bytes()) {
        let function = call.get("function").unwrap_or(&call);
        if let (Some(name), Some(args)) = (function.get("name").and_then(|v| v.as_str()), function.get("arguments")) {
            out.push_str(name);
            out.push_str("[ARGS]");
            if let Some(json) = args.as_str() {
                out.push_str(json);
            } else {
                args.write_into(out);
            }
            return;
        }
    }
    // A client can also echo the original name[ARGS]json payload verbatim.
    out.push_str(text.strip_prefix("[TOOL_CALLS]").unwrap_or(text));
}

fn render_mistral<'a, I: IntoIterator<Item = String>>(
    system: &str,
    mut rows: std::iter::Peekable<impl Iterator<Item = (&'a str, &'a str, I)>>,
    settings: &str,
    mut row_end: impl FnMut(usize),
) -> String {
    // The tokenizer adds BOS exactly once, including on a cold replay.
    let format = ChatFormat::MistralV15;
    let (open, close) = format.think_tags();
    let mut out = String::new();
    // Room measurement can supply the ChatML effort line. Only the settings
    // block carries that instruction on Mistral.
    let system = system.trim_end();
    let system = ["/no_think", QWEN38_LOW_EFFORT, QWEN4_HIGH_EFFORT, QWEN4_XHIGH_EFFORT]
        .into_iter().find_map(|line| system.strip_suffix(line)
            .filter(|s| s.is_empty() || s.ends_with('\n'))).unwrap_or(system).trim_end();
    if !system.is_empty() {
        out.push_str("[SYSTEM_PROMPT]");
        out.push_str(system);
        out.push_str("[/SYSTEM_PROMPT]");
    }
    while let Some((role, text, _)) = rows.next_if(|(role, _, _)| matches!(*role, "system" | "tools" | "available_tools")) {
        let (start, end) = if role == "system" {
            ("[SYSTEM_PROMPT]", "[/SYSTEM_PROMPT]")
        } else {
            ("[AVAILABLE_TOOLS]", "[/AVAILABLE_TOOLS]")
        };
        out.push_str(start);
        out.push_str(text);
        out.push_str(end);
    }
    out.push_str(settings);
    row_end(out.len());
    while let Some((role, text, keys)) = rows.next() {
        match role {
            "assistant" | "tool_call" => {
                let text = text.strip_suffix(format.stop_marker()).unwrap_or(text);
                if role == "tool_call" {
                    mistral_tool_call(&mut out, text);
                } else {
                    // A client may have stripped the opening block, or echoed
                    // every generated byte. Never fabricate lost reasoning.
                    let text = assistant_history_text(text);
                    out.push_str(text.strip_prefix(close).unwrap_or(text));
                }
                if !matches!(rows.peek(), Some(("tool_call", _, _))) {
                    out.push_str(format.stop_marker());
                }
            }
            "reasoning" => {
                out.push_str(open);
                out.push_str(text);
                out.push_str(close);
            }
            "tool" | "tool_results" | TOOL_NOTE => {
                out.push_str("[TOOL_RESULTS]");
                for key in keys {
                    out.push_str(&chat_image_marker(&key));
                }
                out.push_str(text);
                out.push_str("[/TOOL_RESULTS]");
            }
            "system" => {
                out.push_str("[SYSTEM_PROMPT]");
                out.push_str(text);
                out.push_str("[/SYSTEM_PROMPT]");
            }
            _ => {
                out.push_str("[INST]");
                for key in keys {
                    out.push_str(&chat_image_marker(&key));
                }
                out.push_str(text);
                out.push_str("[/INST]");
            }
        }
        row_end(out.len());
    }
    out
}

/// Both job admission and room measurement render these bytes. The measure
/// also uses each row boundary for memoizing text between control tokens.
pub(crate) fn render_chat<'a, I: IntoIterator<Item = String>>(
    system: &str,
    rows: impl Iterator<Item = (&'a str, &'a str, I)>,
    think_prefill: &str,
    fallback: Option<&str>,
    mut row_end: impl FnMut(usize),
) -> String {
    let mut rows = rows.peekable();
    if let Some(fallback) = fallback.filter(|_| rows.peek().is_none()) {
        row_end(fallback.len());
        return fallback.to_string();
    }
    if think_prefill.starts_with("[MODEL_SETTINGS]") {
        return render_mistral(system, rows, think_prefill, row_end);
    }
    if matches!(think_prefill, GEMMA4_REPLY | GEMMA4_THINKING) {
        let conversation = Gemma4Conversation {
            system: system.to_string(),
            thinking: think_prefill == GEMMA4_THINKING,
            rows: rows
                .map(|(role, text, keys)| Gemma4Row { role: role.into(), text: text.into(), images: keys.into_iter().collect() })
                .collect(),
        };
        let out = format!("{GEMMA4_CONVERSATION}{}", conversation.serialize_json());
        row_end(out.len());
        return out;
    }
    let history_prefill = history_think_prefill(think_prefill);
    let mut out = String::new();
    out.push_str("<|im_start|>system\n");
    let sys = system.trim_end();
    if sys.is_empty() {
        out.push_str("You are Qwen, a helpful assistant.");
    } else {
        out.push_str(sys);
    }
    out.push_str("<|im_end|>\n");
    row_end(out.len());
    for (role, text, keys) in rows {
        let is_result = matches!(role, "tool" | "tool_results" | TOOL_NOTE);
        let role = match role {
            "assistant" => "assistant",
            "system" => "system",
            _ => "user",
        };
        out.push_str("<|im_start|>");
        out.push_str(role);
        out.push('\n');
        if role == "assistant" {
            let kept = assistant_history_text(text);
            if kept.contains("</think>") {
                // The client echoed the reply VERBATIM — reasoning included.
                // That text is the KV's own content: render it after the
                // OPEN prefill the generation prompt used, and the turn is
                // byte-identical to the tokens the lane already holds. This
                // is the warmth the open-think doc block said had to come
                // from somewhere else.
                out.push_str(CHAT_THINK_PREFILL_OPEN);
                out.push_str(kept);
            } else {
                out.push_str(history_prefill);
                out.push_str(kept);
            }
        } else {
            for key in keys {
                out.push_str(&chat_image_marker(&key));
            }
            out.push_str(if is_result { "<tool_response>\n" } else { "" });
            out.push_str(text);
            out.push_str(if is_result { "\n</tool_response>" } else { "" });
        }
        out.push_str("<|im_end|>\n");
        row_end(out.len());
    }
    out.push_str("<|im_start|>assistant\n");
    out.push_str(think_prefill);
    row_end(out.len());
    out
}

/// Settings specific to pixel-aligned image-to-3D conditioning.
#[derive(Clone, Debug, Default, SerJson, DeJson)]
pub struct PixalOptionsJson {
    /// Cascade output resolution: 1024 or 1536 (default 1024).
    pub resolution: Option<u32>,
    /// Horizontal camera field of view in degrees; default 49.13.
    pub camera_fov: Option<f64>,
    /// Override the sparse-structure noise stream independently.
    pub structure_seed: Option<u64>,
    /// Override texture noise independently of the shape request seed.
    pub texture_seed: Option<u64>,
    /// High-resolution shape sampling steps (default 20).
    pub shape_steps: Option<u32>,
}

impl GenerateRequestJson {
    /// Whether it carries input bytes: a picture, a recording or a file, in any of its fields.
    pub fn carries_media(&self) -> bool {
        self.input_b64.as_deref().is_some_and(|input| !input.is_empty())
            || self.inputs.as_deref().is_some_and(|inputs| !inputs.is_empty())
            || self.chat_messages.iter().flatten().any(|message| message.images.as_deref().is_some_and(|images| !images.is_empty()))
    }
}

#[derive(Clone, Debug, Default, SerJson, DeJson)]
pub struct GenerateRequestJson {
    pub model: String,
    /// With an empty model, allow fleet routing to choose a different model
    /// for each node, including on admission retries.
    pub any_model: Option<bool>,
    /// Lease origin (aicore §8): the submitter's durable node key. Absent on
    /// every legacy client — no origin, no lease, exactly today's behavior.
    pub origin_key: Option<String>,
    /// The origin's per-start epoch; with `origin_key`, a new epoch under
    /// the same key cancels the previous incarnation's jobs.
    pub origin_epoch: Option<u64>,
    pub prompt: Option<String>,
    pub negative_prompt: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub seed: Option<u64>,
    /// Sampler steps in the model's own unit: sigma-grid points for the H3
    /// tiers (`minimax-h3*`, default 50 = 49 DiT forwards), DiT FORWARDS
    /// for the distilled `fasth3-4step` (default 4; 1..=8 honoured, larger
    /// H3-style counts run the trained 4 — see `fast_backend`).
    pub steps: Option<u32>,
    pub guidance: Option<f64>,
    /// "queue" (default): wait for a worker. "reject": fail with
    /// "busy" when any job is queued or running.
    pub queue_policy: Option<String>,
    /// "interactive" or "batch". The heavy worker takes waiting interactive jobs first.
    /// Chat replies default to interactive and other requests default to batch.
    pub queue_class: Option<String>,
    /// `"fleet"`: this hub routes the job for its caller, an app on this machine, the way
    /// `/talk` routes its stages (this hub first, then the pinned hubs and the LAN fleet, by
    /// ETA; images and videos without a queue policy try an idle GPU first), and keeps a job of its own
    /// that mirrors the routed one: progress, streamed text and pieces, the artifacts (copied
    /// here) and the end. The client polls, fetches and cancels that job as any other. The
    /// node gets a plain request, so a job is routed once at most. Such a request does no work
    /// here, so this machine's local use and a timed run's quiet do not refuse it (the node
    /// applies its own); `queue_policy: "reject"` fails the job with the node's busy answer
    /// instead of a 409. Absent: the job runs on this hub, as always.
    pub route: Option<String>,
    /// The generation domain of a routed request (`"image"`, `"music"`, ...). Required when
    /// `model` is empty or unknown to this hub; when this hub knows the model, they must agree.
    pub route_domain: Option<String>,

    // -- binary input (cross-stage chaining: image->mesh, image->video i2v,
    //    image->world; also audio analysis such as stems) --
    /// Base64 input payload, typically a PNG from an earlier pipeline stage
    /// (fetched from another box's /artifact and relayed by the client).
    /// Stems (`bs-roformer-4stem`): a 44.1 kHz stereo PCM WAV. The result is
    /// one [`STEMS_ARTIFACT_CONTENT_TYPE`] artifact containing four planar
    /// stereo f32 stems in model order (drums, bass, other, vocals).
    ///
    /// Music (`minimax-music3*`): an optional REFERENCE CLIP — any audio
    /// file the service decodes (WAV, MP3, FLAC, Ogg Vorbis; sniffed from
    /// the bytes), <= 50 MB, 2..60 s after decode (longer keeps its loudest
    /// 60 s). The song follows the clip's semantic content on every Nth
    /// frame (see `strength`); empty = text-only generation.
    pub input_b64: Option<String>,
    /// Content type of `input_b64`, e.g. "image/png". Default "image/png".
    pub input_content_type: Option<String>,
    /// Named binary inputs for multi-input models (paint: "mesh" GLB +
    /// "reference_image" PNG). Single-input models keep using `input_b64`;
    /// a model that requires named inputs visibly refuses requests missing
    /// them — it never infers or falls back to `input_b64`.
    ///
    /// H3 video reads one optional name here, `last_frame` (`image/png`):
    /// the LAST-frame keyframe, beside the first frame on `input_b64`. The
    /// weights are FL2VA, so first only, last only, both or neither are all
    /// valid — see `h3_backend::H3_LAST_FRAME_INPUT`. Names H3 does not know
    /// stay ignored rather than failing the job, so a caller can send
    /// `last_frame` to a node that may predate it.
    pub inputs: Option<Vec<NamedInputJson>>,
    /// Image-to-image denoise strength 0..=1 for image/edit models that
    /// start from `input_b64` instead of pure noise (1.0 = ignore the
    /// input's pixels, only its size; 0.0 = return it unchanged). `None` =
    /// the model's default (instruction editors condition on the reference
    /// tokens and generate fully; plain image models ignore the input).
    /// Extra edit references ride in `inputs` as `reference_1..N`
    /// (`image/png`) next to the primary `input_b64` reference.
    /// Music (`minimax-music3*`): how tightly a reference clip steers the
    /// song — 1.0 constrains every frame's semantic draw to the clip, 0.0
    /// every tenth frame; `None` = every fifth (the encoder's tested
    /// default). Ignored without `input_b64`.
    pub strength: Option<f32>,

    // -- video domain (h3 backend) --
    /// Frame count at the model's native fps (H3: 24 fps, frames snapped up
    /// to the video VAE's 17n+5 alignment). Default 124 (~5.2 s).
    pub frames: Option<u32>,
    /// Video codec: "h265"/"hevc" (default, hardware-decodable on Quest-class
    /// devices) or "h264" (compatibility fallback).
    pub codec: Option<String>,
    /// H3 generates video and audio jointly in one denoising pass — the
    /// audio latents cannot be dropped from the DiT's packed sequence
    /// (no such mode exists upstream). Default true = decode the denoised
    /// audio latents through the audio VAE and mux an AAC track. false =
    /// skip both: silent mp4, no audio track (saves the audio VAE decode
    /// and the AAC mux work, not the joint denoise itself).
    pub audio: Option<bool>,
    /// Frame-rate multiplier for the optional RIFE interpolation post-stage:
    /// `2` doubles the frame count (24 -> 48 fps), `4` quadruples it
    /// (24 -> 96 fps). Absent or `1` = off. The clip's DURATION is
    /// unchanged — only the frame cadence gets denser; the audio track is
    /// untouched. Any other value is refused.
    pub interpolate: Option<u32>,

    // -- image upscale and video enhance --
    /// Resolution multiplier (1, 2 or 4). ImageSR defaults to 4 and
    /// enhances at 1. Video enhance treats an absent value or 1 as off.
    pub upscale: Option<u32>,
    /// Explicit image factor, also accepted as `upscale`. If both are sent they must agree.
    pub upscale_factor: Option<u32>,
    /// ImageSR's detail strength, from 0 to 8 inclusive. Defaults to 4.
    pub creativity: Option<u32>,
    /// Enhance stage: also compute a per-frame-pair RIFE motion field
    /// (flow + occlusion mask at t=0.5) and append it to the mp4 itself as
    /// a trailing `mkfl` box, for arbitrary-timestep playback warping.
    /// Decoders skip unknown top-level boxes, so the file stays a plain
    /// playable video.
    pub flow_map: Option<bool>,
    /// Test hook honored by the testpattern backend only: sleep this long
    /// during generation so queue/reject behavior can be exercised.
    pub delay_ms: Option<u64>,
    /// True = download/verify the model's files and stop before generating —
    /// the fleet's "pull a model to this box" primitive. Rides the normal
    /// job queue, so download progress and cancel come with it.
    pub pull_only: Option<bool>,

    // -- text domain (llm backend: prompt expander) --
    /// Which generation domain the expanded prompt is FOR ("image", "video",
    /// "mesh"); picks the system prompt. Default "image".
    pub target_domain: Option<String>,
    /// Exact subject/character identity the expander must carry verbatim into
    /// its result.  This is separate from descriptive style so an orchestrator
    /// can validate that a terse named intent (for example `yoshi`) was not
    /// creatively replaced while expanding it.
    pub identity_anchor: Option<String>,
    /// Optional style direction woven into the expansion request.
    pub style: Option<String>,
    /// Cap on generated tokens per expansion. Default 512.
    pub max_tokens: Option<u32>,
    /// Zero selects greedy generation. Sampling defaults to 1.0 for NemoChonk
    /// and 0.7 for other models.
    pub temperature: Option<f64>,
    /// Number of alternative expansions (1..=8). When > 1 the job emits a
    /// second application/json artifact with all variants. Default 1.
    pub variants: Option<u32>,
    /// Request domain. `"chat"` selects conversational generation on an
    /// llm backend instead of prompt expansion. Other backends ignore it.
    /// Conversation identity for KV stickiness (aicore §7: chats are sticky
    /// to their lane, otherwise we get repeat prefill). Opaque, chosen by
    /// the client, stable for one conversation's life. Absent on legacy
    /// clients — the box then falls back to the job kind, which serializes
    /// every conversation onto one identity and loses stickiness, exactly
    /// today's behavior.
    pub chat_session: Option<String>,
    /// Optional shared-prefix identity for multi-worker swarm KV/DeltaNet
    /// routing and warm prefix reuse across sessions sharing a system prompt.
    pub prefix_id: Option<String>,
    /// Existing chat clients already send this (and `chat_messages`); the
    /// previous schema dropped the field, so every chat turn was wrapped as
    /// an image-expander job.
    pub domain: Option<String>,
    /// System prompt for conversational generation.
    pub chat_system: Option<String>,
    /// Full transcript for conversational generation. When present and
    /// non-empty the llm backend uses this (not the expander ChatML wrap)
    /// even if `domain` was omitted, so today's FleetQwen text-fallback
    /// body is enough to take the chat path.
    pub chat_messages: Option<Vec<ChatMessageJson>>,
    /// Conversational reasoning control. Absent preserves the model/node
    /// default; `false` asks Qwen to answer without a generated think phase.
    pub thinking: Option<bool>,
    /// Explicit reasoning effort level (`"off"|"low"|"high"|"xhigh"|"max"`, or
    /// legacy booleans `false|true`). Takes precedence over `thinking` when both
    /// are supplied.
    pub reasoning_effort: Option<ReasoningEffort>,
    /// The Claude model a `claude-cli` chat turn runs (`claude_cli::CLAUDE_MODELS`, e.g.
    /// `claude-fable-5-2`). The claude-cli backend refuses a turn without one, or with one it
    /// does not list; other backends ignore it.
    pub claude_model: Option<String>,

    // -- speech domain (kokoro + indextts backends) --
    /// Text to speak. (`prompt` is accepted as a fallback when empty.)
    pub text: Option<String>,
    /// Voice pack name, e.g. "bm_daniel", "bm_fable", "af_heart" (kokoro),
    /// or a reference-voice wav name from the model's voices/ cache dir
    /// (indextts voice cloning; `input_b64` audio/wav overrides it).
    pub voice: Option<String>,
    /// Speaking-rate multiplier, 0.25..=4.0. Default 1.0.
    pub speed: Option<f64>,
    /// Speech: stream the audio. The node publishes each clause as its own
    /// `audio/wav` artifact in `JobStatusJson::partial_artifacts` as soon as it is
    /// rendered, so playback can start at the first clause; the final artifacts
    /// (the whole take and its word timings) are unchanged.
    pub stream: Option<bool>,
    /// The job's results stay in this hub's memory and never touch its disk
    /// (people's voices and faces, say): the client fetches them and then
    /// discards the job, which frees them. Default false: results are files.
    pub memory_only: Option<bool>,
    /// Language for speech models: ISO 639-1 (`"en"`) or a BCP-47 tag.
    /// STT (`whisper`): the spoken language; TTS: the voice language when
    /// `voice` is unset. Absent = the model default (English).
    pub language: Option<String>,
    /// Emotion vector for emotion-controllable TTS (indextts): exactly 8
    /// floats in [0,1.2], order [happy, angry, sad, afraid, disgusted,
    /// melancholic, surprised, calm]. Omitted = neutral (the reference
    /// voice's own affect).
    pub emotion: Option<Vec<f64>>,

    // -- audio domain (sa3 backend: sound effects) --
    /// Requested clip duration in seconds (sa3-sfx: 0.5..=120, default 4).
    /// Also the music domain's song duration (music3: 5..=300, default 60).
    pub seconds: Option<f64>,

    // -- music domain (music3 backend) --
    /// Song lyrics; may carry section tags such as `[Verse]` / `[Chorus]` /
    /// `[Bridge]` / `[Instrumental]` / `[Outro]` on their own lines (the
    /// official Music3 control contract). Empty = instrumental-leaning
    /// generation driven by `prompt` alone. The music description (genre,
    /// BPM, key, vocal and arrangement detail) rides in `prompt`.
    pub lyrics: Option<String>,
    /// Music domain, score-planning models (yue2): an ABC-notation score to
    /// render instead of planning one — typically a score returned by an
    /// earlier job, with chords/melody edited. Absent = the model plans it.
    pub score: Option<String>,
    /// Score planning mode (yue2): `"full"` (chord-annotated ABC, default),
    /// `"melody"` (melody-only ABC, recommended for covers) or `"off"` (no
    /// symbolic plan).
    pub score_mode: Option<String>,
    /// `true` = plan and return the score only (no audio), so it can be
    /// shown/edited and rendered later with `score`.
    pub score_only: Option<bool>,

    // -- mesh domain (trellis backend) --
    /// FaithC retopo grid resolution (16..=512) applied to the output GLB;
    /// `None` = the raw decode mesh (~10M faces on typical outputs).
    pub remesh_resolution: Option<u32>,
    /// Mesh texturing: run the tex SLAT flow + decode and bake the per-voxel
    /// PBR attrs onto the mesh (UV atlas on retopo'd outputs, COLOR_0 vertex
    /// colors on the raw mesh). Default true; false = untextured (faster).
    pub texture: Option<bool>,
    /// Face target for the retopo'd + decimated output mesh (game-asset
    /// density). Default 80000, clamped 1000..=2000000. Only applies when
    /// texturing a retopo'd mesh (the bake chain decimates).
    pub decimation_target: Option<u32>,
    /// Baked texture atlas size in texels. Default 1024, clamped 256..=4096.
    pub texture_size: Option<u32>,

    /// Native Pixal3D projection and cascade controls.
    pub pixal: Option<PixalOptionsJson>,

    // -- splat domain (triposplat backend) --
    /// Target gaussian count for the splat PLY. TripoSplat clamps to
    /// 32768..=262144, Idol to 32768..=1048576; default 262144.
    /// Rounded to a multiple of 32,
    /// the decoder's gaussians-per-anchor stride. More gaussians = more
    /// detail at linear storage and render cost; the denoiser runs once
    /// regardless, only the decode scales.
    pub gaussians: Option<u32>,

    // -- motion domain (hy-motion backend) --
    /// `"playable"` (default): the fixed playable-character clip set
    /// (idle/walk/jump/run/dance) from the backend's own prompts — the
    /// request prompt is trace metadata. `"prompt"`: ONE finite performance
    /// clip generated from `prompt` (e.g. "A person dances the robot"),
    /// retargeted onto the rig as clip `prompt`; viewers play it as the idle.
    pub motion_mode: Option<String>,

    // -- control domain (control backend: FLUX.1-Depth-dev / FLUX.1-Canny-dev) --
    /// Canny low threshold (flux1-canny-dev only; ignored elsewhere).
    /// `None` = the backend default (50, matching OpenCV's usual default).
    /// Only meaningful together with `canny_high`.
    pub canny_low: Option<f64>,
    /// Canny high threshold. `None` = the backend default (200).
    pub canny_high: Option<f64>,

    // -- image domain (flux backend) --
    /// LoRA adapters to apply, by file name under `<cache-dir>/loras/`
    /// (`GET /loras` lists what this box has). Honored by the `flux`
    /// backend only; any other backend REFUSES a non-empty list rather
    /// than silently ignoring it. Order does not matter — the deltas sum.
    pub loras: Option<Vec<LoraRefJson>>,

    // -- peer-assisted model distribution (all domains; used by pull jobs
    //    and by any generate that must first download model files) --
    /// Coordinator-selected source boxes to try BEFORE Hugging Face: service
    /// base URLs, e.g. ["http://192.0.2.89:8765"]. Peer selection stays
    /// centrally controlled — this field (or the operator's
    /// `MAKEPAD_AI_PEER_SOURCES` env) is the only way peers enter a job.
    pub peer_sources: Option<Vec<String>>,
    /// Coordinator-minted transfer tickets (self-describing scope:
    /// source node/receiver node/artifact digest + expiry). Request-provided
    /// sources always require these tickets. A receiver self-mints only for
    /// operator-configured `MAKEPAD_AI_PEER_SOURCES` when the fleet shares a
    /// transfer secret.
    pub peer_tickets: Option<Vec<String>>,

    /// Music domain, audio-to-audio accompaniment models (`mrt3`): the
    /// accompaniment controls (role, style, CFG, Mirror, sampling) for the
    /// clip on `input_b64`, or for autonomous generation without one.
    pub accompaniment: Option<crate::realtime_wire::AudioControlUpdateJson>,
}

/// One requested LoRA adapter (see `GenerateRequestJson::loras`).
#[derive(Clone, Debug, SerJson, DeJson)]
pub struct LoraRefJson {
    /// File stem or file name under `<cache-dir>/loras/`, e.g. "frosting"
    /// or "frosting.safetensors".
    pub name: String,
    /// Multiplier on the adapter's own `alpha/rank` scale. Default 1.0;
    /// 0.0 is exactly the pristine model.
    pub strength: Option<f64>,
}

/// One named binary input (see `GenerateRequestJson::inputs`).
#[derive(Clone, Debug, SerJson, DeJson)]
pub struct NamedInputJson {
    /// Semantic input name, e.g. "mesh", "reference_image".
    pub name: String,
    /// Exact content type, e.g. "model/gltf-binary", "image/png".
    pub content_type: String,
    pub data_b64: String,
}

#[derive(Clone, Debug, SerJson, DeJson)]
pub struct GenerateResponseJson {
    pub job_id: Option<String>,
    pub error: Option<String>,
    /// Whether the accepted chat job's generation prompt ends inside an open
    /// think block. Absent on older services and on non-chat jobs.
    pub think_open: Option<bool>,
}

// ---------------------------------------------------------------------------
// Stems artifact wire
// ---------------------------------------------------------------------------

/// Binary artifact returned by the stems domain. This is deliberately a
/// transport format, not the VJ cache format: the client writes the received
/// f32 samples through `StemCache`, preserving that cache's span-local gain
/// quantization and completeness rules.
pub const STEMS_ARTIFACT_CONTENT_TYPE: &str = "application/vnd.makepad.stems-f32";
const STEMS_ARTIFACT_MAGIC: &[u8; 4] = b"MPST";
const STEMS_ARTIFACT_VERSION: u16 = 1;
const STEMS_ARTIFACT_CHANNELS: usize = 8;
const STEMS_ARTIFACT_HEADER: usize = 20;

#[derive(Clone, Debug, PartialEq)]
pub struct StemsArtifact {
    pub sample_rate: u32,
    pub frames: usize,
    /// Stem-major planar channels: drums L/R, bass L/R, other L/R, vocals L/R.
    pub channels: [Vec<f32>; STEMS_ARTIFACT_CHANNELS],
}

/// Encode a checked stems result. The exact-length check keeps a malformed
/// backend result from becoming a wire artifact another process could trust.
pub fn encode_stems_artifact(value: &StemsArtifact) -> Result<Vec<u8>, String> {
    if value.sample_rate == 0 || value.frames == 0 {
        return Err("stems artifact needs a non-zero rate and frame count".to_string());
    }
    if value.channels.iter().any(|channel| channel.len() != value.frames) {
        return Err("stems artifact channel length mismatch".to_string());
    }
    let payload = value
        .frames
        .checked_mul(STEMS_ARTIFACT_CHANNELS)
        .and_then(|samples| samples.checked_mul(4))
        .ok_or_else(|| "stems artifact size overflow".to_string())?;
    let mut out = Vec::with_capacity(
        STEMS_ARTIFACT_HEADER
            .checked_add(payload)
            .ok_or_else(|| "stems artifact size overflow".to_string())?,
    );
    out.extend_from_slice(STEMS_ARTIFACT_MAGIC);
    out.extend_from_slice(&STEMS_ARTIFACT_VERSION.to_le_bytes());
    out.extend_from_slice(&(4u16).to_le_bytes());
    out.extend_from_slice(&value.sample_rate.to_le_bytes());
    out.extend_from_slice(&(value.frames as u64).to_le_bytes());
    for channel in &value.channels {
        for sample in channel {
            out.extend_from_slice(&sample.to_le_bytes());
        }
    }
    Ok(out)
}

/// Decode the exact, bounded artifact shape. Length is validated before any
/// sample allocation, so hostile frame counts cannot drive an allocation.
pub fn decode_stems_artifact(bytes: &[u8]) -> Result<StemsArtifact, String> {
    if bytes.len() < STEMS_ARTIFACT_HEADER || &bytes[..4] != STEMS_ARTIFACT_MAGIC {
        return Err("not a Makepad stems artifact".to_string());
    }
    let version = u16::from_le_bytes([bytes[4], bytes[5]]);
    let stems = u16::from_le_bytes([bytes[6], bytes[7]]);
    if version != STEMS_ARTIFACT_VERSION || stems != 4 {
        return Err(format!("unsupported stems artifact version/count {version}/{stems}"));
    }
    let sample_rate = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
    let frames_u64 = u64::from_le_bytes(bytes[12..20].try_into().unwrap());
    let frames = usize::try_from(frames_u64)
        .map_err(|_| "stems artifact frame count does not fit this machine".to_string())?;
    if sample_rate == 0 || frames == 0 {
        return Err("stems artifact needs a non-zero rate and frame count".to_string());
    }
    let payload = frames
        .checked_mul(STEMS_ARTIFACT_CHANNELS)
        .and_then(|samples| samples.checked_mul(4))
        .ok_or_else(|| "stems artifact size overflow".to_string())?;
    let expected = STEMS_ARTIFACT_HEADER
        .checked_add(payload)
        .ok_or_else(|| "stems artifact size overflow".to_string())?;
    if bytes.len() != expected {
        return Err(format!(
            "stems artifact length mismatch: got {}, expected {expected}",
            bytes.len()
        ));
    }
    let mut at = STEMS_ARTIFACT_HEADER;
    let channels = std::array::from_fn(|_| {
        let mut channel = Vec::with_capacity(frames);
        for _ in 0..frames {
            channel.push(f32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()));
            at += 4;
        }
        channel
    });
    Ok(StemsArtifact { sample_rate, frames, channels })
}

#[cfg(test)]
mod stems_artifact_tests {
    use super::*;

    #[test]
    fn stems_artifact_round_trip_and_length_refusal() {
        let artifact = StemsArtifact {
            sample_rate: 44_100,
            frames: 3,
            channels: std::array::from_fn(|channel| {
                (0..3).map(|frame| channel as f32 + frame as f32 / 10.0).collect()
            }),
        };
        let bytes = encode_stems_artifact(&artifact).unwrap();
        assert_eq!(decode_stems_artifact(&bytes).unwrap(), artifact);
        assert!(decode_stems_artifact(&bytes[..bytes.len() - 1]).is_err());
    }
}

// ---------------------------------------------------------------------------
// GET /job/<id>
// ---------------------------------------------------------------------------

#[cfg(test)]
mod health_tests {
    use super::*;

    #[test]
    fn unified_memory_health_round_trips_and_older_nodes_read_not_unified() {
        let old = r#"{"service":"makepad-asset-ai","version":"test","models_loaded":[]}"#;
        let mut health = HealthJson::deserialize_json(old).unwrap();
        assert_eq!(health.vram_unified, None);
        for unified in [false, true] {
            health.vram_unified = Some(unified);
            health.vram_free_mb = Some(0);
            health.vram_total_mb = Some(1);
            let encoded = health.serialize_json();
            let decoded = HealthJson::deserialize_json(&encoded).unwrap();
            assert_eq!(decoded.vram_unified, Some(unified));
            assert_eq!(decoded.vram_free_mb, Some(0));
            assert_eq!(decoded.vram_total_mb, Some(1));
            assert_eq!(decoded.serialize_json(), encoded);
        }
    }
}

pub const JOB_STATE_QUEUED: &str = "queued";
pub const JOB_STATE_RUNNING: &str = "running";
/// A live/realtime session (`POST /realtime`) that has started: the worker
/// owns it (one GPU = one job) and loops `live_step` until stopped. See
/// `LiveStatusJson` for the counters surfaced alongside `stage` while in
/// this state, and the "Realtime session wire protocol" doc block below for
/// the websocket contract.
pub const JOB_STATE_LIVE: &str = "live";
pub const JOB_STATE_DONE: &str = "done";
pub const JOB_STATE_ERROR: &str = "error";
/// Cancelled via POST /job/<id>/cancel — either while still queued or
/// mid-run (the worker unwinds at the next step/tile boundary, usually
/// within seconds). Partial artifacts are discarded.
pub const JOB_STATE_CANCELLED: &str = "cancelled";

/// `POST /job/<id>/cancel` body. `{}` stops the job and keeps its model
/// warm (a reroute, a superseded request); `{"free": true}` is a person
/// stopping it: once the job unwinds its model is unloaded and the device
/// memory freed, unless a queued or running job wants the same model.
#[derive(Clone, Debug, Default, SerJson, DeJson)]
pub struct CancelRequestJson {
    pub free: Option<bool>,
}

#[derive(Clone, Debug, SerJson, DeJson)]
pub struct ArtifactRefJson {
    pub id: String,
    /// Path on this service, e.g. "/artifact/art-3-0".
    pub url: String,
    pub content_type: String,
    /// SHA-256 of the artifact bytes (lowercase hex), computed when the
    /// artifact was persisted. Fetchers verify the downloaded bytes against
    /// it (see `client::verify_artifact_bytes`); the `/artifact` response
    /// also carries it as an `X-Artifact-Sha256` header. `None` only on
    /// services predating hashed handoff.
    pub sha256: Option<String>,
    /// Exact artifact byte length.
    pub byte_len: Option<u64>,
}

/// `GET /jobs`: every job the service currently holds that is not finished
/// (the running one first, then the queue in order), so a fleet client can
/// SEE other clients' work on a box and cancel it (`POST /job/<id>/cancel`).
#[derive(Clone, Debug, Default, SerJson, DeJson)]
pub struct JobsJson {
    pub jobs: Vec<JobStatusJson>,
}

#[derive(Clone, Debug, SerJson, DeJson)]
pub struct JobStatusJson {
    pub job_id: String,
    /// One of the JOB_STATE_* constants.
    pub state: String,
    /// Present while running, e.g. "download", "load", "denoise", "encode".
    pub stage: Option<String>,
    /// 0.0..=1.0 while running.
    pub progress: Option<f64>,
    pub artifacts: Vec<ArtifactRefJson>,
    pub error: Option<String>,
    /// Model id this job targets (observer metadata).
    pub model: Option<String>,
    /// Unix ms timestamps of the job's lifecycle transitions.
    pub queued_ms: Option<u64>,
    pub started_ms: Option<u64>,
    pub finished_ms: Option<u64>,
    /// Bounded recent stage-transition log, oldest first, lines like
    /// "t+3.2s load unet 8.2/23.8GB 12%" (t+ is seconds since the job
    /// started). Phase transitions and slow ticks only — full-rate progress
    /// stays in `stage`/`progress`; this is the durable trail an observer
    /// reads after the fact (VRAM admission/eviction decisions included).
    pub log: Option<Vec<String>>,
    /// Assistant text so far for LLM/chat jobs. Chat clients stream this
    /// instead of fetching the text artifact. Absent on image/audio/mesh
    /// jobs and on services that have not implemented the chat contract.
    pub partial_text: Option<String>,
    /// Artifacts a streaming job has produced so far, oldest first (see
    /// `GenerateRequestJson::stream`). Absent on jobs that do not stream and on
    /// services that predate the field.
    pub partial_artifacts: Option<Vec<ArtifactRefJson>>,
    /// Present exactly while `state == "live"`: live-session frame counters,
    /// updated at up to 10 Hz by the worker (the same rate the `stats`
    /// websocket message uses for the per-frame timing detail this doesn't
    /// carry).
    pub live: Option<LiveStatusJson>,
    /// Chat serving facts: conversation warmth and the think/visible split.
    ///
    /// Additive and optional, same compatibility law as every other block
    /// here: a client that does not know it ignores it, and a service that
    /// does not fill it is simply an older service. Absent on non-chat jobs.
    pub serving: Option<ServingStatusJson>,
    /// The FINAL text answer of a text-producing job (the vision domain's
    /// answer, an llm expansion or chat reply), present from the moment the
    /// job reaches `done`.
    ///
    /// Distinct from `partial_text` on purpose: `partial_text` is a snapshot
    /// that exists to be watched and may be a prefix of anything, while this
    /// is the completed answer a caller can act on without also having to
    /// check `state`, fetch `/artifact/<id>` and decode the bytes. Absent on
    /// jobs that produce no text, and while one is still running.
    pub text: Option<String>,
}

/// What a chat turn is actually doing, for a client that would otherwise have
/// to infer it from latency.
///
/// Two questions a chat UI cannot answer on its own, and both of them look
/// like "the box is slow" when they go unanswered:
///
/// **Is my conversation warm?** `prefix_resumed` says the lane kept this
/// conversation's cache and `prefix_ingested` says how few tokens the turn
/// actually had to put in. A cold turn re-ingests thousands; a warm one
/// ingests a handful, and the difference is seconds the user feels but cannot
/// attribute.
///
/// **Is it thinking?** Qwen3.8 runs an open think block, so a turn generates
/// its reasoning BEFORE any visible text. Counted rather than flagged, because
/// counts give a client both answers: `think_tokens` with no
/// `visible_tokens` means the block is still open (show "thinking · N"), and
/// afterwards the two together are the rate the user actually perceives
/// against the rate the box achieved.
#[derive(Clone, Debug, SerJson, DeJson)]
pub struct ServingStatusJson {
    /// Tokens this turn ingested at prefill — the DELTA when resumed.
    pub prefix_ingested: Option<u64>,
    /// True when the lane kept this conversation's cache and appended.
    pub prefix_resumed: Option<bool>,
    /// Tokens generated inside the think block. Rises while it is open.
    pub think_tokens: Option<u64>,
    /// Tokens generated after it closed — what the user can actually read.
    /// Absent while the block is still open.
    pub visible_tokens: Option<u64>,
    /// Tokens generated so far this turn, think block included — the number a
    /// client's tok/s meter divides by time.
    ///
    /// It exists because the only place this count used to appear was the
    /// `decode k/n` PROGRESS STRING, and a client had to scrape it back out.
    /// Every moment the stage said something else — `starting`, `prefill
    /// k/n tok`, `encode` — the scrape returned nothing while the think/visible
    /// counters kept moving, so the client published serving facts carrying a
    /// generated count of zero and its meter read an authoritative-looking
    /// `0 tok/s`. A counter is a counter; it does not belong in a label.
    pub gen_tokens: Option<u64>,
    pub measure: Option<ChatMeasure>,
}

/// Live-session counters mirrored on `GET /job/<id>` (see
/// `JobStatusJson::live`) — a poller that never opens the websocket still
/// sees the session is alive and roughly how fast it is running.
#[derive(Clone, Debug, SerJson, DeJson)]
pub struct LiveStatusJson {
    pub frames_in: u64,
    pub frames_out: u64,
    pub fps: f64,
}

// ---------------------------------------------------------------------------
// POST /realtime, GET /realtime/<id> (websocket) — the live session
// ---------------------------------------------------------------------------
//
// `POST /realtime` admits a live session exactly like `POST /generate`
// admits an ordinary job (same FIFO / `queue_policy=reject` gate in
// `jobs::JobStore`): a live session occupies the box's single GPU worker
// slot until it stops, and every other submitted job stays queued behind it
// — that is intended, the box is dedicated to the live feed while one runs.
// A model whose backend does not implement `ContentBackend::live_step`
// (`backend::backend_live_supported` returns false) is refused with 400
// before a job is even created.
//
// On success the response carries `ws_path`; the client then opens a
// websocket to that path (the in-repo `HttpServer` upgrades any GET whose
// headers carry `Sec-WebSocket-Key`, matched on `path` in server.rs). Any
// number of sockets may be connected to the same session at once — all of
// them receive every output frame and stats message, and any of them may
// send control updates or input frames. A dead/full socket is dropped
// (never blocks the frame loop); see `realtime::RealtimeSession`.
//
// Binary frames (both directions) share one 16-byte little-endian header
// (see `realtime_wire::FrameHeader` / `FRAME_MAGIC`):
//   [ magic:u32 = 0x4C465246 ("FRFL")
//   , kind:u8   (0 = raw RGB8, 1 = PNG, 2 = H.264 Annex-B access unit)
//   , reserved:u8
//   , reserved:u16
//   , width:u16
//   , height:u16
//   , frame_index:u32
//   ] ++ payload
// Client -> server: an input frame (`frame_index` is the client's own input
// counter; not otherwise interpreted). Raw RGB8 is the fast/uncompressed
// path; kind 2 (H.264) is decoded by a per-session `makepad-video`
// `VideoStreamDecoder` (see `realtime::RealtimeSession::handle_binary`) —
// width/height in the header are ignored for kind 2 (the decoder reports
// its own, parsed from the bitstream's SPS); a packet that fails to decode
// is dropped and counted (`stats.codec.dropped_decode`), never treated as a
// protocol error. The session keeps only the LATEST unconsumed DECODED
// input frame — a newer one replaces an older unconsumed one and `dropped`
// increments (see the `stats` message).
// Server -> client: an output frame; `kind` follows the session's
// `output_encoding` (`{"type":"control","output_encoding":"png"}` switches
// it; `"none"` sends no output frames while JSON messages continue; default
// is "h264" when the service was built with the `video` cargo feature,
// "raw" otherwise - see `RealtimeRequestJson::output_encoding`).
//
// Audio sessions (a model whose live medium is audio, e.g. `mrt3`; `/health`
// lists `"audio_stream"` in `realtime` when the build has one) keep the same
// header with kind 4 (interleaved LE i16) or 5 (interleaved LE f32), and
// bytes 5..12 read `channels:u8 (1|2), frames_per_ch:u16, sample_rate_hz:u32`
// (see `realtime_wire::AudioFrameHeader`). Live input must be 48 kHz; mono is
// duplicated to stereo. Input queues in order (never coalesced) up to
// `audio.max_queue_ms` (default 320; whole 1920-sample codec frames drop from
// the front past it; 0 = lossless). Encodings: "pcm16" (default) | "f32" |
// "none"; a video frame or video encoding on an audio session (and the
// reverse) is refused. See `crate::realtime_audio`.
// `frame_index` is the session's output counter. When a NEW socket
// connects to an H.264-output session, the encoder is asked for a fresh
// keyframe (SPS/PPS + IDR) so the new client can start decoding
// immediately rather than waiting for the next scheduled one.
//
// Text (JSON) frames, client -> server:
//   {"type":"control", ...any subset of: prompt, negative_prompt, strength,
//    steps, guidance, seed, seed_mode, width, height, camera:{dolly,pan_x,
//    pan_y,roll}, loop_mode, input_encoding, output_encoding, max_fps,
//    idle_timeout_s, feedback, noise_mode, drift:{hue,gain,anchor,grain,
//    sharpen,border}, reset}
//   {"type":"reference", "slot":0, "png_b64":"..."}
//   {"type":"stop"}
// A `control` message only touches the fields it sets (see
// `realtime::apply_control_to_config`) — every other tunable keeps its
// current value.
//
// Feedback loop (`loop_mode:"feedback"`, see `realtime::run_live`):
// the session's SOURCE is reference slot 0, or — for a client that pushes
// raw frames instead — the latest pushed input frame (each new push
// becomes the new source; a `{"type":"control","loop_mode":"feed"}` round
// trip is not required to retarget). The first frame is one full edit of
// the source (strength forced to 1.0). Every frame after that: the previous
// output is camera-warped (`camera`, border per `drift.border`), colour-
// drifted (`drift`: hue rotation, gain about mid-grey, per-channel mean/std
// pulled `anchor` of the way toward the source's statistics, grain,
// unsharp), blended `init = lerp(source, drifted, feedback)`, and sampled
// from that init at `strength` while the UNTOUCHED source conditions the
// edit as the reference. `noise_mode:"hold"` (the feedback default) keeps
// the base seed's noise field for every frame; `"reroll"` lets `seed_mode`
// re-draw it. `{"type":"control","reset":true}` drops the previous output
// so the next frame is a cold start from the current source. `strength` at
// 4 steps is a 5-position switch (start step = floor((1-strength)*4)):
// above 0.75 the init is never encoded and every frame is a fresh edit.
//
// JSON messages, server -> client:
//   {"type":"aux", "frame_index":N, "data":<backend JSON>}
//    (when a backend produces structured per-frame data; sent before that
//    frame, and still sent when output_encoding is "none")
//   {"type":"stats", "frame_index":N, "fps":.., "frame_ms":..,
//    "stage_ms":{"prep":..,"model":..,"text_encode":..,"encode":..,
//    "denoise":..,"decode":..,"post":..},
//    "frames_in":.., "frames_out":.., "dropped":..,
//    "codec":{"input":"h264","output":"h264","dropped_decode":N},
//    "loop_mode":"feed"|"feedback", "frame_diff":<mean |out - previous
//    out| in 0..255, null on the first frame or a size change>}
//    (sent every produced frame)
//   {"type":"error", "message":".."}
//   {"type":"stopped", "reason":"stopped"|"cancelled"|"error"}  (once, as
//    the session ends; sockets are then closed from the server side)
//
// Realtime sends control JSON and output frames with the WebSocket Binary opcode.
// Every server -> client push is self-describing:
// if the first 4 bytes equal `FRAME_MAGIC` it is a binary frame per the
// layout above; otherwise the whole payload is UTF-8 JSON. Clients MUST
// dispatch on this signature, not the WS opcode (`realtime_wire::
// is_frame_message`). Client -> server text messages are NOT affected —
// the server's read path parses the client's real WS opcode, so JS/browser
// `ws.send(jsonString)` (Text) vs `ws.send(arrayBuffer)` (Binary) both
// arrive correctly split as `HttpServerRequest::TextMessage` /
// `BinaryMessage`.

#[derive(Clone, Debug, Default, SerJson, DeJson)]
pub struct RealtimeRequestJson {
    pub model: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub prompt: Option<String>,
    pub negative_prompt: Option<String>,
    pub strength: Option<f64>,
    pub steps: Option<u32>,
    pub guidance: Option<f64>,
    pub seed: Option<u64>,
    /// "fixed" (default) | "increment" | "random".
    pub seed_mode: Option<String>,
    /// 0 (default) = as fast as possible.
    pub max_fps: Option<f64>,
    /// "feed" (default): wait for client-pushed input frames. "feedback":
    /// the session's own previous output (camera-warped) is the next init.
    pub loop_mode: Option<String>,
    /// "none" | "raw" | "png" | "h264" - output frame payload format
    /// ("none" | "pcm16" | "f32" on an audio session, default "pcm16").
    /// "none" suppresses output frames while stats/aux/error/stopped continue
    /// and is refused with `loop_mode = "feedback"`. Default:
    /// "h264" when this service was built with the `video` cargo feature
    /// (`makepad-video`'s hardware H.264 codec), "raw" otherwise. Requesting
    /// "h264" on a build without that feature is refused (400).
    pub output_encoding: Option<String>,
    /// "raw" | "png" | "h264" — advisory only (the wire is self-describing
    /// per input frame; nothing rejects a client sending a different kind).
    /// Same default rule as `output_encoding`.
    pub input_encoding: Option<String>,
    /// Session ends after this many seconds with zero connected sockets.
    /// Default 30; 0 = never.
    pub idle_timeout_s: Option<u64>,
    /// Same admission policy as `/generate`: "queue" (default) or "reject".
    pub queue_policy: Option<String>,
    /// Feedback loop only — see the wire doc block's "Feedback loop"
    /// section. All optional; the same fields are live-updatable through
    /// `{"type":"control"}`. `feedback` 0..1 (default 0.7): share of the
    /// warped previous output in the next init. `noise_mode`: "hold"
    /// (default in feedback) | "reroll". `camera` / `drift`: partial
    /// objects, every field optional.
    pub feedback: Option<f64>,
    pub anchor_follow: Option<f64>,
    pub noise_mode: Option<String>,
    pub camera: Option<crate::realtime_wire::CameraUpdateJson>,
    pub drift: Option<crate::realtime_wire::DriftUpdateJson>,
    /// "stored" (default): the model computes as its weights are stored,
    /// as its jobs do. "fast": the faster arithmetic the backend has for
    /// live loops, speed over the last bits (flux2-klein: FP8 MLPs and f16
    /// tensor-core VAE convs). Set at open only.
    pub arithmetic: Option<String>,
    /// How many rows of the prompt's text window the model reads: the
    /// prompt's own tokens always, then pad rows up to this many (0: the
    /// prompt's tokens alone). Absent: the whole window, as the reference
    /// reads it (flux2-klein: 512). Fewer is less work every step. Set at
    /// open only; a backend without a text window reads the prompt as ever.
    pub text_rows: Option<u32>,
    /// Audio sessions only (models whose live medium is audio): the initial
    /// accompaniment controls. A malformed block is refused (400).
    pub audio: Option<crate::realtime_wire::AudioControlUpdateJson>,
}

#[derive(Clone, Debug, SerJson, DeJson)]
pub struct RealtimeResponseJson {
    pub job_id: Option<String>,
    /// Present on success: `GET`-upgrade this path to a websocket.
    pub ws_path: Option<String>,
    pub error: Option<String>,
}

// ---------------------------------------------------------------------------
// GET /v1/model_inventory
// ---------------------------------------------------------------------------

/// The coordinator-facing digest inventory: every fetchable registry source
/// this box holds in verified form, addressable over the peer blob endpoint.
/// Structured conversions are omitted until receivers can install them.
/// Computed live from the on-disk verification receipts, so a successful
/// install (peer-fed or Hugging Face) registers here immediately.
#[derive(Clone, Debug, SerJson, DeJson)]
pub struct ModelInventoryJson {
    /// Durable node identity (same value as `/health` `node_key`) — the
    /// ticket source scope a coordinator mints against.
    pub node_key: String,
    /// True when this box will actually serve blobs (a transfer secret is
    /// provisioned and serving is enabled).
    pub peer_serving: bool,
    /// Max bytes per blob response; receivers loop ranged requests.
    pub chunk_bytes: u64,
    /// The serve pacing in MB/s (`MAKEPAD_AI_PEER_MBPS`), 0 = unpaced; absent
    /// from older hubs (pacing unknown). A prefetching receiver prefers fast
    /// holders and leaves a trickle (or an unknown) to upstream.
    pub serve_mbps: Option<f64>,
    pub artifacts: Vec<ModelInventoryArtifactJson>,
}

#[derive(Clone, Debug, SerJson, DeJson)]
pub struct ModelInventoryArtifactJson {
    /// Lowercase-hex SHA-256 — the blob endpoint's only address form.
    pub digest: String,
    pub size: u64,
    /// Canonical cache-relative path (identical on every box).
    pub cache_as: String,
    /// Currently always "source". Reserved for future installable artifact
    /// kinds without changing the wire shape.
    pub kind: String,
    /// Model ids that reference this artifact.
    pub models: Vec<String>,
}

// ---------------------------------------------------------------------------
// Generic error body (non-200 responses)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, SerJson, DeJson)]
pub struct ErrorJson {
    pub error: String,
}

#[cfg(test)]
mod warm_history_tests {
    use super::*;

    #[test]
    fn chat_images_render_as_markers_and_split_back() {
        let png = "iVBORw0KGgo=".to_string();
        let messages = vec![ChatMessageJson {
            role: "user".into(),
            text: "what is this?".into(),
            images: Some(vec![png.clone()]),
        }];
        let prompt = assemble_chat_prompt("sys", &messages);
        let key = chat_image_key(&png);
        assert!(prompt.contains(&chat_image_marker(&key)));
        let pieces = split_chat_images(ChatFormat::ChatMl, &prompt);
        assert_eq!(pieces.len(), 3);
        match (&pieces[0], &pieces[1], &pieces[2]) {
            (PromptPiece::Text(a), PromptPiece::Image(k), PromptPiece::Text(b)) => {
                assert!(a.ends_with("<|im_start|>user\n<|vision_start|>"));
                assert_eq!(*k, key);
                assert!(b.starts_with("<|vision_end|>what is this?<|im_end|>"));
            }
            _ => panic!("unexpected pieces"),
        }
        // No pictures: one text piece, the whole prompt.
        assert_eq!(split_chat_images(ChatFormat::ChatMl, "plain"), vec![PromptPiece::Text("plain")]);
        // A malformed key stays text.
        let odd = format!("{CHAT_IMAGE_OPEN}zz{CHAT_IMAGE_CLOSE}");
        assert_eq!(split_chat_images(ChatFormat::ChatMl, &odd), vec![PromptPiece::Text(&odd)]);
    }

    fn msg(role: &str, text: &str) -> ChatMessageJson {
        ChatMessageJson { images: None,
            role: role.to_string(),
            text: text.to_string(),
        }
    }

    #[test]
    fn chat_formats_round_trip_and_follow_the_model_id() {
        for format in [ChatFormat::ChatMl, ChatFormat::MistralV15, ChatFormat::Gemma4] {
            assert_eq!(ChatFormat::parse(format.as_str()), Some(format));
        }
        assert_eq!(ChatFormat::parse("gemma"), None);
        for id in ["gemma-4-e4b", "gemma-4-26b-a4b-vision", "unsloth/gemma-4-E4B-it-GGUF"] {
            assert_eq!(ChatFormat::for_model(id), ChatFormat::Gemma4);
        }
        for id in ["gemma-3-4b", "gemma", "qwen3.5-9b", "my-gemma-4"] {
            assert_eq!(ChatFormat::for_model(id), ChatFormat::ChatMl);
        }
        let key = "0123456789abcdef";
        let prompt = format!("<|turn>user\n{GEMMA4_IMAGE_OPEN}{key}<image|>hi");
        assert_eq!(split_chat_images(ChatFormat::Gemma4, &prompt), vec![
            PromptPiece::Text("<|turn>user\n<|image>"), PromptPiece::Image(key), PromptPiece::Text("<image|>hi"),
        ]);
        // Another format's marker is text the user wrote.
        for format in [ChatFormat::ChatMl, ChatFormat::MistralV15] {
            assert_eq!(split_chat_images(format, &prompt), vec![PromptPiece::Text(&prompt)]);
            assert_eq!(split_chat_images(format, &chat_image_marker(key)).len(), 3);
        }
        let prompt = chat_image_marker(key);
        assert_eq!(split_chat_images(ChatFormat::Gemma4, &prompt), vec![PromptPiece::Text(&prompt)]);
    }

    #[test]
    fn mistral_v15_effort_is_in_settings_and_never_a_qwen_system_line() {
        let messages = [msg("user", "One?")];
        for (requested, expected) in [
            (None, "high"),
            (Some(ReasoningEffort::Off), "low"),
            (Some(ReasoningEffort::Low), "low"),
            (Some(ReasoningEffort::High), "high"),
            (Some(ReasoningEffort::XHigh), "max"),
        ] {
            let prefill = think_prefill_for_effort("nemochonk-nano-mxfp4", None, requested);
            assert_eq!(assemble_chat_prompt_with_think("Help.", &messages, prefill),
                format!(r#"[SYSTEM_PROMPT]Help.[/SYSTEM_PROMPT][MODEL_SETTINGS]{{"reasoning_effort":"{expected}"}}[/MODEL_SETTINGS][INST]One?[/INST]"#));
        }
        assert_eq!(think_prefill_for_request("nemochonk-flash-q2k", Some(false)),
            r#"[MODEL_SETTINGS]{"reasoning_effort":"low"}[/MODEL_SETTINGS]"#);
    }

    #[test]
    fn mistral_v15_preserves_echoed_reasoning_and_accepts_stripped_history() {
        let prefill = think_prefill_for_model("nemochonk-nano-ud-q4kxl");
        let user = msg("user", "One?");
        let first = assemble_chat_prompt_with_think("Help.", std::slice::from_ref(&user), prefill);
        let next = |reply: &str| assemble_chat_prompt_with_think("Help.", &[
            user.clone(), msg("assistant", reply), msg("user", "Two?"),
        ], prefill);
        let reply = "[THINK]count[/THINK]1";
        assert_eq!(next(reply), format!("{first}{reply}</s>[INST]Two?[/INST]"));
        assert_eq!(next(&format!("{reply}</s>")), next(reply));
        assert_eq!(next("[/THINK]1"), next("1"));
        assert_eq!(next("1"), format!("{first}1</s>[INST]Two?[/INST]"));
    }

    #[test]
    fn mistral_v15_renders_tools_in_order_and_closes_the_assistant_once() {
        let prefill = think_prefill_for_effort("nemochonk-flash-mxfp4", Some(false), Some(ReasoningEffort::XHigh));
        let messages = [
            msg("tools", r#"[{"name":"lookup"}]"#),
            msg("user", "Check A"),
            msg("reasoning", "look up"),
            msg("tool_call", r#"{"name":"lookup","arguments":{"q":"A"}}"#),
            msg("tool", r#"{"answer":42}"#),
        ];
        let prompt = assemble_chat_prompt_with_think("Help.", &messages, prefill);
        assert_eq!(prompt, concat!(
            "[SYSTEM_PROMPT]Help.[/SYSTEM_PROMPT]",
            r#"[AVAILABLE_TOOLS][{"name":"lookup"}][/AVAILABLE_TOOLS]"#,
            r#"[MODEL_SETTINGS]{"reasoning_effort":"max"}[/MODEL_SETTINGS]"#,
            "[INST]Check A[/INST][THINK]look up[/THINK]",
            r#"[TOOL_CALLS]lookup[ARGS]{"q":"A"}</s>[TOOL_RESULTS]{"answer":42}[/TOOL_RESULTS]"#,
        ));
        let echoed = [
            messages[0].clone(), messages[1].clone(),
            msg("assistant", r#"[THINK]look up[/THINK][TOOL_CALLS]lookup[ARGS]{"q":"A"}"#),
            messages[4].clone(),
        ];
        assert_eq!(assemble_chat_prompt_with_think("Help.", &echoed, prefill), prompt);
    }

    /// A stored assistant turn exactly as the game client sends it.
    ///
    /// `libs/asset/chat/src/qwen.rs` strips reasoning before storing a reply
    /// and puts the closing tag back on the way out, because the service opens
    /// a block on every assistant turn it renders. Any test of warmth that does
    /// not model THAT is testing a client nobody runs — which is why the
    /// existing prefix-cache tests pass while every real turn is cold.
    fn as_the_client_sends_it(visible: &str) -> ChatMessageJson {
        msg("assistant", &format!("\n</think>\n\n{visible}"))
    }

    /// A real game turn: taught system block, a user turn, a tool call and its
    /// result (the client wraps tool outcomes as user-role
    /// `<tool_response>`), and the answer.
    fn a_real_conversation() -> (String, Vec<ChatMessageJson>, String) {
        let system = "You are the world builder. Verbs: place, move, remove.";
        let first = vec![msg("user", "put a lamp by the door")];
        let visible = "place(lamp, near=door)";
        (system.to_string(), first, visible.to_string())
    }

    /// THE WARMTH PROPERTY, stated as the KV sees it: what the lane holds after
    /// a turn — the prompt it ingested plus the tokens it generated — has to be
    /// a prefix of the NEXT turn's prompt. Anything less and the whole
    /// conversation is re-ingested, which at a 7,900-token taught context is
    /// seconds of wall clock on every single message.
    #[test]
    fn a_brief_thought_makes_the_next_turn_extend_the_last_one() {
        let (system, first_turn, visible) = a_real_conversation();
        let think = CHAT_THINK_PREFILL_BRIEF_38;

        // Turn 1: the prompt the lane ingests, then what the model generates.
        // In brief mode the block is already closed when generation starts, so
        // the model produces the answer and nothing else.
        let prompt_1 = assemble_chat_prompt_with_think(&system, &first_turn, think);
        let committed = format!("{prompt_1}{visible}");

        // Turn 2: the client stores the visible answer, adds the tool result
        // and the next user message, and sends the lot back.
        let mut second_turn = first_turn.clone();
        second_turn.push(as_the_client_sends_it(&visible));
        second_turn.push(msg(
            "user",
            "<tool_response>\nplaced lamp #7\n</tool_response>",
        ));
        second_turn.push(msg("user", "now move it left"));
        let prompt_2 = assemble_chat_prompt_with_think(&system, &second_turn, think);

        assert!(
            prompt_2.starts_with(&committed),
            "turn 2 must extend what the lane already holds.\n  held:  {:?}\n  sent:  {:?}",
            &committed[committed.len().saturating_sub(120)..],
            &prompt_2[..prompt_2.len().min(committed.len() + 40)],
        );
        // And the extension is small — that is the whole point.
        assert!(
            prompt_2.len() - committed.len() < 200,
            "the delta should be one tool result and one user turn, got {} bytes",
            prompt_2.len() - committed.len()
        );
    }

    /// The same conversation with thinking OPEN, which is Qwen3.8's default and
    /// what .76 serves today. It CANNOT be warm, and this test exists to say
    /// so out loud rather than let the next reader assume it is a bug in the
    /// matcher.
    ///
    /// The KV holds `<think>` + the reasoning + `</think>` + the answer. The
    /// client stores the answer alone. No rendering of the stored turn can
    /// reproduce reasoning that was thrown away, so the prompt diverges at the
    /// first token after the open block — which is the LAST token of the
    /// previous prompt, so the common prefix is the entire conversation and the
    /// match still fails.
    #[test]
    fn an_open_thought_cannot_be_warm_and_the_divergence_is_at_the_block() {
        let (system, first_turn, visible) = a_real_conversation();
        let think = CHAT_THINK_PREFILL_OPEN;

        let prompt_1 = assemble_chat_prompt_with_think(&system, &first_turn, think);
        let reasoning = "The door is at x=3. A lamp goes beside it.";
        let committed = format!("{prompt_1}{reasoning}\n</think>\n\n{visible}");

        let mut second_turn = first_turn.clone();
        second_turn.push(as_the_client_sends_it(&visible));
        second_turn.push(msg("user", "now move it left"));
        let prompt_2 = assemble_chat_prompt_with_think(&system, &second_turn, think);

        assert!(
            !prompt_2.starts_with(&committed),
            "if this ever passes, open-think warmth became possible and the \
             brief-mode workaround can be retired"
        );
        let shared = committed
            .bytes()
            .zip(prompt_2.bytes())
            .take_while(|(a, b)| a == b)
            .count();
        assert_eq!(
            shared,
            prompt_1.len(),
            "the divergence is exactly at the end of turn 1's prompt: everything \
             before it matches, and the very next byte is reasoning the client \
             did not keep"
        );
    }

    /// Open-think warmth, achieved: a client that echoes the reply VERBATIM
    /// (reasoning included — the fleet provider's wire transcript does
    /// exactly this) reproduces the prompt and raw reply held in the lane.
    /// The next prefill supplies the closing marker and the new turn.
    #[test]
    fn an_echoed_raw_reply_makes_open_think_warm() {
        let (system, first_turn, visible) = a_real_conversation();
        let think = CHAT_THINK_PREFILL_OPEN;

        let prompt_1 = assemble_chat_prompt_with_think(&system, &first_turn, think);
        let reasoning = "The door is at x=3. A lamp goes beside it.";
        let raw = format!("{reasoning}\n</think>\n\n{visible}");
        let closed_turn = format!("{prompt_1}{raw}{CHAT_COMMIT_SUFFIX}");

        let mut second_turn = first_turn.clone();
        second_turn.push(msg("assistant", &raw));
        second_turn.push(msg("user", "now move it left"));
        let prompt_2 = assemble_chat_prompt_with_think(&system, &second_turn, think);

        assert!(
            prompt_2.starts_with(&closed_turn),
            "the next prompt must close the lane's raw reply.\n  expected:  {:?}\n  sent:  {:?}",
            &closed_turn[closed_turn.len().saturating_sub(120)..],
            &prompt_2[..prompt_2.len().min(closed_turn.len() + 40)],
        );
        assert!(
            prompt_2.len() - closed_turn.len() < 120,
            "only the new user turn should follow the closing marker, got {} bytes",
            prompt_2.len() - closed_turn.len()
        );
    }

    /// The client's closing tag is removed rather than duplicated. Without
    /// this, brief mode renders `<think>..</think>` twice on every historical
    /// turn and the rendered history stops matching the KV for a second,
    /// independent reason.
    #[test]
    fn the_clients_compensation_is_taken_apart_not_stacked() {
        assert_eq!(assistant_history_text("\n</think>\n\nhello"), "hello");
        assert_eq!(assistant_history_text("<think>\n</think>\n\nhello"), "hello");
        assert_eq!(assistant_history_text("plain answer"), "plain answer");
        // Real reasoning coming back is the KV's own content: a client echoing
        // the reply verbatim is the case warmth WANTS, so it is left alone.
        let verbatim = "I should place it.\n</think>\n\nplace(lamp)";
        assert_eq!(assistant_history_text(verbatim), verbatim);
    }

    /// Rendering a finished turn with an OPEN block would teach the model that
    /// turns end mid-thought. Whatever the generation prefill is, history is
    /// closed.
    /// LIVE REGRESSION, 2026-08-21, and the reason this test is here rather
    /// than a fix: turn 1 of an asset-ui chat answered, turn 2 came back
    /// "llm produced an empty expansion". That error means the model sampled
    /// its end-of-turn token as the FIRST token after the prompt.
    ///
    /// The brief seed is a CLOSED think block, so the generation prompt ends
    /// with a finished thought and nothing else. On a long taught context with
    /// a substantive question the model answers (gated: four turns on a node);
    /// on a two-word casual turn it can read the turn as already over. That is
    /// the same trap as the empty `</think>` prefill, in a milder form, and
    /// the guard below is necessary but demonstrably NOT sufficient.
    ///
    /// So this test pins what is actually known, and names what is not: the
    /// seed's shape is fine, and shape is not the whole story. The fix is a
    /// retry — a chat turn whose prefill samples a stop token should be re-run
    /// once with the open prefill rather than handed to the user as an error —
    /// and it is not built.
    #[test]
    fn the_brief_seed_is_well_formed_which_is_necessary_and_not_sufficient() {
        let seed = CHAT_THINK_PREFILL_BRIEF_38;
        assert!(seed.starts_with("<think>") && seed.contains("</think>"));
        assert!(
            seed.trim_end().ends_with("</think>") || seed.ends_with("\n\n"),
            "the seed must hand the model a finished thought and then get out of              the way, or the answer starts inside the block"
        );
        let inner = seed
            .trim_start_matches("<think>")
            .split("</think>")
            .next()
            .unwrap_or("");
        assert!(!inner.trim().is_empty(), "an EMPTY closed block returns nothing at all");
    }

    #[test]
    fn a_finished_turn_is_never_left_thinking() {
        for prefill in [
            CHAT_THINK_PREFILL,
            CHAT_THINK_PREFILL_OPEN,
            CHAT_THINK_PREFILL_BRIEF_38,
        ] {
            assert!(
                history_think_prefill(prefill).contains("</think>"),
                "{prefill:?} rendered an unfinished thought into history"
            );
        }
        // Open mode keeps today's bytes exactly: the client's own
        // reconstruction was `<think>\n` + `\n</think>\n\n`, which is the empty
        // closed block character for character.
        assert_eq!(history_think_prefill(CHAT_THINK_PREFILL_OPEN), CHAT_THINK_PREFILL);
    }
}

#[cfg(test)]
mod think_mode_tests {
    use super::*;

    #[test]
    fn the_brief_thought_is_closed_and_short() {
        // An EMPTY `</think>` prefill makes 3.8 emit `<|im_end|>` at once and
        // the reply is empty — recorded beside CHAT_THINK_PREFILL_EXPAND_38,
        // learned the expensive way. What works is a closed block with
        // something in it, so this must have both properties.
        assert!(CHAT_THINK_PREFILL_BRIEF_38.starts_with("<think>"));
        assert!(CHAT_THINK_PREFILL_BRIEF_38.contains("</think>"));
        let inner = CHAT_THINK_PREFILL_BRIEF_38
            .trim_start_matches("<think>")
            .split("</think>")
            .next()
            .unwrap_or("");
        assert!(
            !inner.trim().is_empty(),
            "an EMPTY closed block is the thing that returns nothing"
        );
        assert!(
            inner.split_whitespace().count() <= 8,
            "the point is to spend no budget thinking"
        );
    }

    #[test]
    fn a_model_without_open_think_is_unaffected_by_the_knob() {
        // The knob is a 3.8 behaviour. Older models already prefill a closed
        // block, and reaching in to change them would be changing something
        // nobody measured.
        assert_eq!(think_prefill_for_model("qwen3.5-9b"), CHAT_THINK_PREFILL);
    }
}


/// `POST /job/<id>/keepalive` body: one origin beat (aicore §8).
#[derive(Clone, Debug, SerJson, DeJson)]
pub struct KeepaliveRequestJson {
    pub origin_key: String,
    pub origin_epoch: u64,
}

/// `POST /job/<id>/keepalive` response. `renewed: false` is an ordinary
/// outcome telling the origin to re-pick, never an HTTP error.
#[derive(Clone, Debug, SerJson, DeJson)]
pub struct KeepaliveResponseJson {
    pub renewed: bool,
    pub reason: Option<String>,
}

/// `POST /bye` body: graceful origin departure.
#[derive(Clone, Debug, SerJson, DeJson)]
pub struct ByeRequestJson {
    pub origin_key: String,
}

/// `POST /bye` response: how many jobs the goodbye released and cancelled.
#[derive(Clone, Debug, SerJson, DeJson)]
pub struct ByeResponseJson {
    pub cancelled: u64,
}

// ---------------------------------------------------------------------------
// Speech-to-text (stt domain) artifact
// ---------------------------------------------------------------------------

/// One timed span of a transcript.
#[derive(Clone, Debug, PartialEq, SerJson, DeJson)]
pub struct TranscriptSegmentJson {
    pub start_ms: i64,
    pub end_ms: i64,
    pub text: String,
}

/// The `application/json` artifact an `stt` job produces: the segments with
/// millisecond timing plus the joined text, so a client that only wants the
/// words never has to walk the segments.
#[derive(Clone, Debug, Default, PartialEq, SerJson, DeJson)]
pub struct TranscriptJson {
    pub text: String,
    pub segments: Vec<TranscriptSegmentJson>,
    /// The detected language (ISO 639-1) when the request asked for
    /// `language: "auto"`; absent otherwise, and from nodes that predate it.
    pub language: Option<String>,
}

/// `domain: "words"` on an stt job: the transcript with every word timed
/// from the decoder's cross-attention (DTW over the alignment heads), and
/// each segment's text tokens, so a client can re-align the same text
/// against a narrower window ([`ForceAlignRequestJson`]) without the
/// transcription changing.
pub const STT_MODE_WORDS: &str = "words";
/// `domain: "force_align"` on an stt job: teacher-forced alignment of known
/// token lists over windows of the input audio. The windows ride as the
/// named input [`FORCE_ALIGN_WINDOWS_INPUT`] (`application/json`,
/// [`ForceAlignRequestJson`]); the answer is one [`ForceAlignJson`].
pub const STT_MODE_FORCE_ALIGN: &str = "force_align";
pub const FORCE_ALIGN_WINDOWS_INPUT: &str = "windows";

/// One word and when it is sung or spoken, in milliseconds.
#[derive(Clone, Debug, PartialEq, SerJson, DeJson)]
pub struct WordSpanJson {
    pub text: String,
    pub start_ms: i64,
    pub end_ms: i64,
    /// Mean attention mass of the word's tokens, 0..1: low means the model
    /// was not looking at the audio when it placed the word.
    pub score: f32,
}

#[derive(Clone, Debug, PartialEq, SerJson, DeJson)]
pub struct AlignedSegmentJson {
    pub start_ms: i64,
    pub end_ms: i64,
    pub text: String,
    pub words: Vec<WordSpanJson>,
    /// The segment's text token ids, in order.
    pub tokens: Vec<i32>,
}

/// The artifact of a [`STT_MODE_WORDS`] job.
#[derive(Clone, Debug, Default, PartialEq, SerJson, DeJson)]
pub struct AlignedTranscriptJson {
    pub segments: Vec<AlignedSegmentJson>,
}

/// One teacher-forced window: input samples (at 16 kHz, after the job's
/// downmix and resample) `start..end`, after `lead_pad` samples of silence.
#[derive(Clone, Debug, PartialEq, SerJson, DeJson)]
pub struct ForceWindowJson {
    pub start: u64,
    pub end: u64,
    pub lead_pad: u64,
    pub tokens: Vec<i32>,
}

#[derive(Clone, Debug, Default, PartialEq, SerJson, DeJson)]
pub struct ForceAlignRequestJson {
    pub windows: Vec<ForceWindowJson>,
}

/// One window's words, times from the window's own start (its pad
/// included); absent when the alignment failed.
#[derive(Clone, Debug, PartialEq, SerJson, DeJson)]
pub struct ForcedWindowJson {
    pub words: Option<Vec<WordSpanJson>>,
}

/// The artifact of a [`STT_MODE_FORCE_ALIGN`] job: one entry per window, in
/// request order.
#[derive(Clone, Debug, Default, PartialEq, SerJson, DeJson)]
pub struct ForceAlignJson {
    pub windows: Vec<ForcedWindowJson>,
}

// ---------------------------------------------------------------------------
// Text-to-speech (speech domain) word timings artifact
// ---------------------------------------------------------------------------

/// One installed text-to-speech voice, as `GET /voices` lists it.
#[derive(Clone, Debug, PartialEq, SerJson, DeJson)]
pub struct VoiceJson {
    /// The pack name a `speech` job takes as `voice` (`bm_daniel`, `zf_001`).
    pub id: String,
    pub name: String,
    /// BCP-47: `en-US`, `en-GB`, `zh-CN`.
    pub language: String,
    /// `female`, `male` or `unknown`.
    pub gender: String,
    /// Which Kokoro release speaks it: `kokoro-v1.0` or `kokoro-v1.1-zh`.
    pub model: String,
}

#[derive(Clone, Debug, Default, PartialEq, SerJson, DeJson)]
pub struct VoicesJson {
    pub voices: Vec<VoiceJson>,
}

/// `SpeechTimingsJson::format`.
pub const SPEECH_TIMINGS_FORMAT: &str = "tts-timings";
/// `SpeechTimingsJson::version`.
pub const SPEECH_TIMINGS_VERSION: u32 = 1;

/// One input word and when it is spoken, seconds from the start of the audio.
#[derive(Clone, Debug, PartialEq, SerJson, DeJson)]
pub struct WordTimingJson {
    pub word: String,
    pub start: f64,
    pub end: f64,
}

/// The `application/json` artifact a speech job adds AFTER its `audio/wav`
/// when the engine knows when it spoke each word (Kokoro does): every
/// whitespace-separated word of the text, in order. Clients that only want
/// the audio keep taking the first artifact.
#[derive(Clone, Debug, Default, PartialEq, SerJson, DeJson)]
pub struct SpeechTimingsJson {
    /// Always [`SPEECH_TIMINGS_FORMAT`].
    pub format: String,
    pub version: u32,
    pub words: Vec<WordTimingJson>,
}

/// `SongTimingJson::format`.
pub const SONG_TIMING_FORMAT: &str = "song-timing";
/// `SongTimingJson::version`.
pub const SONG_TIMING_VERSION: u32 = 1;

/// One section of a song as the model planned it: its name in the score
/// ("verse", "pre-chorus", "" before the first marker), when it starts and
/// ends, and the sung notes in it (empty for an instrumental section).
/// Seconds from the start of the audio.
#[derive(Clone, Debug, Default, PartialEq, SerJson, DeJson)]
pub struct SongSectionJson {
    pub name: String,
    pub start: f64,
    pub end: f64,
    pub notes: Vec<SongNoteJson>,
}

/// One sung note: when it starts and how long it lasts (a tie is one note).
#[derive(Clone, Debug, Default, PartialEq, SerJson, DeJson)]
pub struct SongNoteJson {
    pub start: f64,
    pub length: f64,
}

/// The `application/json` artifact a music job adds after its audio when
/// the model planned the song before singing it (yue2: the timeline of its
/// own score, which the codec stage sings at the score's tempo). A client
/// times lyrics with it: each lyric section to its score section, the
/// lines over the sung notes. `seconds` is the score's length; the audio
/// may be cut shorter by the request's `seconds`.
#[derive(Clone, Debug, Default, PartialEq, SerJson, DeJson)]
pub struct SongTimingJson {
    /// Always [`SONG_TIMING_FORMAT`].
    pub format: String,
    pub version: u32,
    pub seconds: f64,
    pub sections: Vec<SongSectionJson>,
}

#[cfg(test)]
mod reasoning_effort_tests {
    use super::*;

    #[test]
    fn reasoning_effort_round_trips_strings_and_booleans_and_rejects_invalid() {
        for (variant, slug) in [
            (ReasoningEffort::Off, "off"),
            (ReasoningEffort::Low, "low"),
            (ReasoningEffort::High, "high"),
            (ReasoningEffort::XHigh, "xhigh"),
        ] {
            assert_eq!(variant.as_str(), slug);
            assert_eq!(ReasoningEffort::parse(slug), Some(variant));
            let json = variant.serialize_json();
            assert_eq!(json, format!("\"{slug}\""));
            assert_eq!(ReasoningEffort::deserialize_json(&json).unwrap(), variant);
        }

        // Case-insensitive and alias forms.
        assert_eq!(ReasoningEffort::deserialize_json("\"NONE\"").unwrap(), ReasoningEffort::Off);
        assert_eq!(ReasoningEffort::deserialize_json("\"LOW\"").unwrap(), ReasoningEffort::Low);
        assert_eq!(ReasoningEffort::deserialize_json("\"Extra-High\"").unwrap(), ReasoningEffort::XHigh);
        assert_eq!(ReasoningEffort::deserialize_json("\"MAX\"").unwrap(), ReasoningEffort::XHigh);

        // Legacy boolean forms deserialize cleanly.
        assert_eq!(ReasoningEffort::deserialize_json("false").unwrap(), ReasoningEffort::Off);
        assert_eq!(ReasoningEffort::deserialize_json("true").unwrap(), ReasoningEffort::High);

        // Invalid values fail closed.
        assert!(ReasoningEffort::deserialize_json("\"medium\"").is_err());
        assert!(ReasoningEffort::deserialize_json("42").is_err());
    }

    #[test]
    fn generate_and_room_requests_accept_boolean_thinking_and_reasoning_effort() {
        let bool_off = deserialize_generate_request_lenient(
            r#"{"model":"qwen4-35b-a3b-q8","thinking":false}"#,
        )
        .unwrap();
        assert_eq!(bool_off.thinking, Some(false));
        assert_eq!(bool_off.reasoning_effort, None);
        assert_eq!(
            effective_reasoning_effort(bool_off.thinking, bool_off.reasoning_effort),
            Some(ReasoningEffort::Off)
        );

        let explicit = deserialize_generate_request_lenient(
            r#"{"model":"qwen4-35b-a3b-q8","reasoning_effort":"xhigh","prefix_id":"repo-v1"}"#,
        )
        .unwrap();
        assert_eq!(explicit.reasoning_effort, Some(ReasoningEffort::XHigh));
        assert_eq!(explicit.prefix_id.as_deref(), Some("repo-v1"));

        // String sent in legacy `thinking` field normalizes into `reasoning_effort`.
        let str_thinking = deserialize_generate_request_lenient(
            r#"{"model":"qwen4-35b-a3b-q8","thinking":"low"}"#,
        )
        .unwrap();
        assert_eq!(str_thinking.thinking, None);
        assert_eq!(str_thinking.reasoning_effort, Some(ReasoningEffort::Low));

        // Explicit `reasoning_effort` wins over legacy `thinking`.
        let both = deserialize_generate_request_lenient(
            r#"{"model":"qwen4-35b-a3b-q8","thinking":false,"reasoning_effort":"high"}"#,
        )
        .unwrap();
        assert_eq!(
            effective_reasoning_effort(both.thinking, both.reasoning_effort),
            Some(ReasoningEffort::High)
        );

        // Invalid string in legacy `thinking` still errors cleanly.
        assert!(deserialize_generate_request_lenient(
            r#"{"model":"qwen4-35b-a3b-q8","thinking":"bogus"}"#,
        )
        .is_err());

        // ChatRoomRequest accepts the same combinations.
        let room = deserialize_chat_room_request_lenient(
            r#"{"model":"qwen4-35b-a3b-q8","thinking":"low"}"#,
        )
        .unwrap();
        assert_eq!(room.reasoning_effort, Some(ReasoningEffort::Low));
    }

    #[test]
    fn open_think_and_prefill_cover_qwen4_and_minimax_m3() {
        assert!(model_uses_open_think("qwen4-35b-a3b-q8"));
        assert!(model_uses_open_think("qwen4-35b-a3b-iq4xs"));
        assert!(model_uses_open_think("minimax-m3-iq4xs"));
        assert!(!model_uses_open_think("qwen3.5-9b"));

        assert_eq!(
            think_prefill_for_effort("qwen4-35b-a3b-q8", None, Some(ReasoningEffort::Off)),
            CHAT_THINK_PREFILL_BRIEF_38
        );
        for effort in [ReasoningEffort::Low, ReasoningEffort::High, ReasoningEffort::XHigh] {
            assert_eq!(
                think_prefill_for_effort("qwen4-35b-a3b-q8", Some(false), Some(effort)),
                CHAT_THINK_PREFILL_OPEN
            );
        }
        assert_eq!(
            think_prefill_for_effort("qwen4-35b-a3b-q8", Some(false), None),
            CHAT_THINK_PREFILL_BRIEF_38
        );
    }
}
