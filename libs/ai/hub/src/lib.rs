//! makepad-asset-ai: a small HTTP service that wraps AI content generation
//! (image / mesh / video / audio) behind a port, one instance per GPU box.
//!
//! Architecture (see the END DELIVERABLE in the content-gen campaign notes):
//! - `registry`: data-driven model table (model id -> HF repo/files -> local
//!   cache layout). Adding a model = adding a registry entry + a backend impl.
//! - `download`: on-demand, resumable HuggingFace downloader; progress is
//!   surfaced through the `/models` endpoint while a model is fetching.
//! - `backend`: the `ContentBackend` trait; `testpattern` (procedural PNG, no
//!   GPU) always ships, `flux` is behind the `flux` cargo feature and calls
//!   libs/diffusion's `FluxPipeline`.
//! - `jobs`: priority queues and independent speech, chat and heavy workers.
//! - `server`: the HTTP endpoints, built on the in-repo `makepad-network`
//!   `HttpServer` (same pattern as studio/hub gateway.rs).
//! - `client`: the `ContentProvider` abstraction the sandbox integrates
//!   against, with `LocalService` (this service over HTTP) as first impl.
//!   Cloud providers (fal / replicate / hosted image APIs) implement the same
//!   trait later so machines without local GPU boxes work identically.
//!
//! HTTP API summary (JSON via makepad-micro-serde):
//! - `GET  /health`          -> service name, version, GPU name, VRAM, host memory, loaded models
//! - `GET  /fleet`           -> cached peer answers/models and hub network state
//! - `GET  /models`          -> registry list + per-model state
//!                              (absent / downloading{progress} / ready / loaded / error)
//! - `POST /generate`        -> `{model, prompt, width, height, seed, steps, ...}` -> `{job_id}`
//! - `GET  /job/<id>`        -> queued / running{stage, progress} / live{stage, frames_in,
//!                              frames_out, fps} / done{artifacts} / error
//! - `GET  /artifact/<id>`   -> artifact bytes with the right content-type
//! - `GET  /talk` (loopback WebSocket) -> spoken turns at the caller's PCM16 rate; see `talk`.
//! - `POST /realtime`        -> `{model, width, height, prompt, strength, steps, loop_mode,
//!                              ...}` -> `{job_id, ws_path}`; then `GET <ws_path>` (websocket
//!                              upgrade) streams input/output video frames + live control —
//!                              see `protocol.rs`'s wire doc block and `crate::realtime`.

pub mod activity;
pub mod backend;
#[cfg(feature = "beats-native")]
pub mod beats_backend;
#[cfg(feature = "face-native")]
pub mod face_backend;
#[cfg(feature = "stems-native")]
pub mod stems_backend;
#[cfg(feature = "server")]
pub mod body_native_backend;
mod chat_shorten;
pub mod chat_wire;
pub mod claude_cli;
pub mod claude_cli_calls;
pub mod codex_hub;
pub mod intake_scope;
pub use makepad_base64;
pub mod client;
// Client builds use subprocesses for nvidia-smi unless the Metal probe handles it.
#[cfg(any(feature = "server", test, not(all(target_os = "macos", feature = "ai-common"))))]
mod child_process;
pub mod control_image;
#[cfg(feature = "server")]
pub mod depth_backend;
#[cfg(feature = "server")]
pub mod multiview_backend;
pub mod download;
mod disk_space;
mod disk_volume;
pub mod error;
pub mod fabric;
pub mod fleet;
pub mod fleet_report;
// Which hub routes each fleet role reaches (the front itself is
// makepad_network::fleet). Its route lists build on every target: the
// loopback surface's caller check reads them too (server.rs `caller_of`).
pub mod fleet_routes;
pub mod job;
pub mod board;
// Long-running Splash compute programs (`makepad_compute_program`) on fleet nodes: the wire is
// featureless, the client (the node's stream and the remote session) is the `program` feature,
// the node side the `kernel` feature.
pub mod kernel_wire;
#[cfg(feature = "program")]
pub mod kernel_client;
#[cfg(feature = "program")]
pub mod program_client;
#[cfg(feature = "kernel")]
pub mod program_serve;
pub mod gpu;
pub mod gpu_pacing_shm;
pub mod gpu_qos;
pub mod gpu_yield;
pub mod home;
pub mod node_conf;
pub mod hub;
pub mod hub_chat;
pub mod machine;
#[cfg(feature = "server")]
pub mod fast_backend;
#[cfg(feature = "server")]
pub mod h3_backend;
pub mod http_client;
#[cfg(feature = "server")]
pub mod jobs;
pub mod lane_advert;
pub mod lease;
#[cfg(feature = "local")]
pub mod license;
#[cfg(feature = "server")]
pub mod indextts_backend;
#[cfg(any(feature = "tts", feature = "server"))]
pub mod kokoro_backend;
#[cfg(feature = "omni")]
pub mod omni;
#[cfg(feature = "omni")]
pub mod omni_backend;
#[cfg(feature = "stt")]
pub mod whisper_backend;
#[cfg(feature = "speech")]
pub mod speech;
pub mod hub_order;
#[cfg(feature = "server")]
pub mod llm_backend;
pub mod control;
pub mod llm_context;
pub mod local_llm;
#[cfg(feature = "local")]
pub mod local;
#[cfg(feature = "server")]
pub mod matte_backend;
#[cfg(feature = "server")]
pub mod segment_backend;
#[cfg(feature = "server")]
pub mod upscale_backend;
#[cfg(feature = "server")]
pub mod sr_backend;
#[cfg(feature = "server")]
pub mod vision_backend;
#[cfg(feature = "server")]
pub mod ocr_backend;
#[cfg(feature = "server")]
pub mod enhance_backend;
#[cfg(feature = "server")]
pub mod motion_backend;
#[cfg(feature = "motion-native")]
pub mod motion_native_backend;
#[cfg(feature = "motion-native")]
pub mod motion_retarget;
#[cfg(feature = "paint")]
pub mod paint_backend;
pub mod page_gate;
pub mod peer;
pub mod pipe;
#[cfg(feature = "llm")]
pub mod pipe_worker;
pub mod peer_fetch;
#[cfg(feature = "server")]
pub mod peer_serve;
#[cfg(all(feature = "server", not(target_arch = "wasm32")))]
pub mod prefetch;
#[cfg(all(feature = "server", not(target_arch = "wasm32")))]
pub mod catalogue;
pub mod protocol;
#[cfg(any(feature = "server", feature = "speech", test))]
mod progress_watch;
pub mod providers;
#[cfg(feature = "server")]
pub mod realtime;
// Audio live sessions: the input queue and the worker loop (no model crate).
#[cfg(feature = "server")]
pub mod realtime_audio;
pub mod realtime_wire;
pub mod model_store;
pub mod ram;
pub mod registry;
pub mod resample;
#[cfg(feature = "server")]
pub mod residency;
#[cfg(feature = "server")]
pub mod rig_backend;
#[cfg(feature = "rig-native")]
pub mod rig_native_backend;
#[cfg(feature = "server")]
pub mod ace_backend;
#[cfg(feature = "server")]
pub mod ace_flash_backend;
#[cfg(feature = "server")]
pub mod yue2_backend;
#[cfg(feature = "server")]
pub mod moss_backend;
#[cfg(feature = "server")]
pub mod sa3_backend;
#[cfg(not(target_arch = "wasm32"))]
pub mod discovery;
#[cfg(target_arch = "wasm32")]
#[path = "discovery_portable.rs"]
pub mod discovery;
#[cfg(feature = "server")]
pub mod server;
pub mod sha256;
#[cfg(feature = "server")]
pub mod splat_backend;
#[cfg(feature = "server")]
pub mod subproc_img;
pub mod testpattern;
#[cfg(feature = "server")]
pub mod trellis_backend;
pub mod wav;
pub mod web_socket;
#[cfg(feature = "server")]
pub mod talk;
#[cfg(feature = "server")]
pub mod woosh_backend;
#[cfg(feature = "server")]
pub mod music3_backend;
// Magenta RealTime 3 live and offline accompaniment (makepad-ai-music::mrt3).
#[cfg(feature = "audio")]
pub mod mrt3_backend;
#[cfg(feature = "notes-native")]
pub mod notes_backend;
#[cfg(feature = "server")]
pub mod world_backend;

#[cfg(feature = "flux")]
mod warm_slot;
#[cfg(feature = "flux")]
pub mod flux_backend;
#[cfg(feature = "flux")]
pub mod flux2_backend;
#[cfg(feature = "flux")]
pub mod control_backend;
#[cfg(feature = "flux")]
pub mod inpaint_backend;

pub use error::AssetAiError;
#[cfg(feature = "server")]
pub use server::{start_service, ServiceConfig, ServiceHandle};

pub const SERVICE_NAME: &str = "makepad-asset-ai";
pub const SERVICE_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const DEFAULT_PORT: u16 = 8765;
