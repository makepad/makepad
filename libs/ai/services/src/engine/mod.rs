//! The engine: one conversation that drives every connected service.
//!
//! Three parts, all free of `Cx` so they are tested with a scripted model
//! and no window:
//!
//! - [`registry`] — the connected services: issues endpoints, keeps the
//!   manifests and where each instance lives, pumps their up-frames;
//! - [`pictures`] — the pictures the person sent, kept with the conversation;
//! - [`core`] — the conversation: builds the system prompt from the
//!   registry, runs the model, routes each tool call to the instance that
//!   owns it (risk gate, deadlines, dispositions), and keeps the
//!   [`crate::state::EngineState`] a panel draws;
//! - [`Model`] — the seam to whatever answers: the local engine through
//!   the hub, a cloud provider, or a scripted model in tests. Real models
//!   live behind the `engine` cargo feature (`models`), the local one
//!   the hub chat client with `engine` (`local_model`), its in-process runtime
//!   behind `localai`; the core does not need them.
//!
//! A host (the aichat app, the Window overlay) wraps the core in a thin
//! `Cx` adapter: it calls `pump` on every event and redraws when the
//! state's generation moved.

pub mod core;
pub mod no_model;
pub mod pictures;
pub mod registry;

#[cfg(feature = "engine")]
pub mod cli_model;
#[cfg(feature = "engine")]
pub mod local_model;
#[cfg(feature = "engine")]
pub mod models;

pub use core::{
    EngineCore, EngineEvent, ReturnedPicture, DOCTRINE, MAX_SUBSCRIPTIONS, MAX_SUBSCRIPTION_QUEUE,
    WAKE_INTERVAL_SECS,
};
pub use no_model::{ClaudeDesktopModel, NoModel, NoModelWithReason};
pub use pictures::{picture_file, NewPicture, PictureWrite, SentPicture};
pub use registry::{RegistryUp, ServiceRegistry, MAX_INSTANCES};

/// One tool as the model is told about it: the canonical dotted name, a
/// description, and the argument schema as JSON text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: String,
}

impl ToolDefinition {
    /// The argument schema as a model request carries it, read at the tool depth.
    /// Admission refuses a schema that does not read, so this fails only for a tool
    /// that skipped admission: the model then gets an object schema saying why and
    /// the log names the tool, never a silent empty schema.
    pub fn schema_value(&self) -> makepad_strict_json::Value {
        use makepad_strict_json::Value;
        crate::wire::parse_tool_json(&self.parameters).unwrap_or_else(|error| {
            let why = format!(
                "the schema of tool '{}' could not be read ({error}; it nests {} levels deep, the limit is {})",
                self.name, makepad_strict_json::nesting_depth(self.parameters.as_bytes()), makepad_strict_json::TOOL_JSON_DEPTH,
            );
            makepad_platform::error!("{why}");
            Value::Obj(vec![("type".into(), Value::Str("object".into())), ("description".into(), Value::Str(why))])
        })
    }
}

/// A picture for the model to look at with its next input: a reference
/// image the person dropped into the chat, or a capture a tool made.
/// PNG or JPEG, normalised by whoever attaches it (at most 1024 px a side).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelImage {
    /// What it is, in a few words (`reference: keys.webp`, `screenshot`).
    pub label: String,
    pub png: std::sync::Arc<[u8]>,
}

/// A PCM16 WAV that belongs to one user input or tool result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelAudio {
    pub label: String,
    pub wav: std::sync::Arc<[u8]>,
}

impl ModelAudio {
    const PREFIX: &'static str = "data:audio/wav;base64,";

    /// Structured ToolResult::data. The transcript keeps just the result's text.
    /// Encode on the rendering worker and budget the data alongside the text.
    pub fn tool_data(&self) -> String {
        use makepad_strict_json as json;
        let bytes = makepad_base64::base64_encode(&self.wav, &makepad_base64::BASE64_STANDARD);
        let data = String::from_utf8(bytes).expect("base64 is ASCII");
        json::obj(vec![
            ("type", json::s("input_audio")), ("label", json::s(&self.label)),
            ("audio_url", json::s(format!("{}{data}", Self::PREFIX))),
        ]).to_json()
    }

    fn from_tool_data(data: &str) -> Option<Self> {
        let item = makepad_strict_json::parse(data.as_bytes()).ok()?;
        if item.get("type")?.as_str()? != "input_audio" { return None; }
        let label = item.get("label")?.as_str()?.to_string();
        let data = item.get("audio_url")?.as_str()?.strip_prefix(Self::PREFIX)?;
        let wav = makepad_base64::base64_decode(data.as_bytes()).ok()?.into();
        Some(Self { label, wav })
    }
}

/// How many of the person's pictures the model takes with one line, by its own report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PictureRoom {
    NoPictures,
    Fits(usize),
    Unknown,
}

/// What a model reports back, in order.
#[derive(Clone, Debug, PartialEq)]
pub enum ModelEvent {
    /// Weights streaming, prefix prefilling.
    Loading { phase: String, fraction: f64 },
    /// Ready to take a turn.
    Ready,
    /// A note from the model to the person, shown in the transcript.
    Note(String),
    /// A piece of the visible answer.
    Delta(String),
    /// A piece of the model's reasoning, when the provider shows it.
    Thinking(String),
    /// What the model is writing that the person does not see (its reasoning,
    /// a tool call's arguments), for the line that says what the chat waits for.
    Working(String),
    /// Whole JSON argument prefix for a preview, before the tool is dispatched.
    ToolCallPartial { call_id: String, name: String, partial_json: String },
    /// The model asks for a tool. `call_id` is the model's own id for the
    /// call; the engine answers with exactly one result per call. `args`
    /// is a JSON object as text.
    ToolCall { call_id: String, name: String, args: String },
    /// Tokens per second for the answer so far, when known.
    Rate(f32),
    /// The turn ended. `tool_calls` says how many results are now owed.
    TurnDone { tool_calls: usize },
    /// The turn (or the load) failed. The model is idle afterwards.
    Error(String),
}

/// The seam to whatever answers. Every method is non-blocking; work
/// happens on the model's own threads and surfaces through `poll`.
pub trait Model {
    /// A label for the chip: `Local · Qwen3.5 9B`, `Claude`.
    fn label(&self) -> String;

    /// Bind the system prompt and the tool table. Called before the first
    /// turn and again whenever the registry changes. A model that cannot
    /// rebind mid-conversation must say so with `Err` — the core then
    /// restarts the conversation rather than letting the table drift.
    fn configure(&mut self, system: &str, tools: &[ToolDefinition]) -> Result<(), String>;

    /// Start a turn. `dynamic_context` is the volatile per-turn state of
    /// the services (bounded); a stateless provider folds it into the
    /// system, a KV-holding one renders it inside the turn.
    fn send_user(&mut self, text: &str, dynamic_context: &str);

    /// Answer one tool call the model asked for.
    fn send_tool_result(&mut self, call_id: &str, text: &str, is_error: bool);

    /// Abort the in-flight turn, if any. The model stays usable.
    fn cancel(&mut self);

    /// Drop the conversation. The next `send_user` starts fresh.
    fn reset(&mut self);

    fn poll(&mut self) -> Vec<ModelEvent>;

    /// Whether `configure` may be called while a turn is in flight without
    /// losing it — a template-prompted model folds a new tool table into
    /// its next message; a native-tool API rebuilds its session. The
    /// engine only rebinds mid-turn when this is true.
    fn can_rebind_mid_turn(&self) -> bool {
        false
    }

    fn picture_room(&self) -> PictureRoom {
        PictureRoom::NoPictures
    }

    fn takes_audio(&self) -> bool { false }

    fn attach_audio(&mut self, audio: Vec<ModelAudio>) -> Result<(), String> {
        if audio.is_empty() { Ok(()) } else { Err("this model does not take audio".into()) }
    }

    /// Check whether these pictures can go with an input, without staging them.
    fn admit_images(&self, images: &[ModelImage]) -> Result<(), String> {
        if images.is_empty() { Ok(()) } else { Err("this model cannot look at images".into()) }
    }

    /// Images the model sees with its next input (a user line or the
    /// results of the tool round in flight). A model without vision says
    /// so rather than pretending: the default refuses.
    fn attach_images(&mut self, images: Vec<ModelImage>) -> Result<(), String> {
        if images.is_empty() {
            Ok(())
        } else {
            Err("this model cannot look at images".into())
        }
    }
}
