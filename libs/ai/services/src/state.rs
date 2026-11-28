//! What a chat panel draws: the engine's transcript and status, as plain
//! data. The engine writes it, the panel reads it; nothing here has a side
//! effect. It sits outside the `engine` feature on purpose — a panel crate
//! links only this and the wire, and a host that owns the engine hands the
//! panel a reference to its state each frame.

use crate::card::Card;
use crate::wire::{TaskCard, ToolOutcome};

/// Where the conversation is right now.
#[derive(Clone, Debug, PartialEq, Default)]
pub enum Status {
    #[default]
    Idle,
    /// The model is coming up: weights streaming, prefix prefilling.
    Loading { phase: String, fraction: f64 },
    /// A turn is in flight and the model has not started writing yet.
    Thinking,
    /// The model is writing.
    Streaming,
    /// A named tool is running or asking the person, and the model waits
    /// for it. Once none is, the model has the turn again: [`Status::Thinking`].
    WaitingForTool,
    /// Something the person must read; the next send clears it.
    Error(String),
}

impl Status {
    pub fn is_busy(&self) -> bool {
        matches!(self, Status::Loading { .. } | Status::Thinking | Status::Streaming | Status::WaitingForTool)
    }
}

/// Which model answers. Slugs, so the choice can be persisted and shown
/// without the hub's types.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProviderChoice {
    /// The machine's own model through the hub election.
    Local,
    /// One model an AI hub serves, by its hub id (`qwen3.5-4b`, or
    /// `claude-cli`: the hub's own Claude Code): exactly that model, at the
    /// best-ranked hub that serves it. Slug `hub:<id>`.
    Hub(String),
    /// A cloud or CLI provider by its hub slug (`claude-cli`, `claude-api`, `openai`, …).
    Cloud(String),
}

/// The id a hub serves its own Claude Code under (the hub's
/// `claude_cli::MODEL_ID`): a cloud model, whichever hub relays it.
pub const HUB_CLAUDE_MODEL: &str = "claude-cli";

/// A `Hub` model id that is the hub's Claude: `claude-cli` (`Some(None)`, the default Claude
/// model) or `claude-cli:<id>` (`Some(Some(id))`, that Claude model, as the CLI rows name theirs).
/// `None` for every other hub model.
pub fn hub_claude_pick(model: &str) -> Option<Option<&str>> {
    match model.strip_prefix(HUB_CLAUDE_MODEL)? {
        "" => Some(None),
        rest => rest.strip_prefix(':').map(Some),
    }
}

impl ProviderChoice {
    pub fn slug(&self) -> String {
        match self {
            ProviderChoice::Local => "local".to_string(),
            ProviderChoice::Hub(model) => format!("hub:{model}"),
            ProviderChoice::Cloud(s) => s.clone(),
        }
    }

    pub fn from_slug(s: &str) -> ProviderChoice {
        match s.trim() {
            "" | "local" => ProviderChoice::Local,
            other => match other.strip_prefix("hub:").map(str::trim) {
                Some("") => ProviderChoice::Local,
                Some(model) => ProviderChoice::Hub(model.to_string()),
                None => ProviderChoice::Cloud(other.to_string()),
            },
        }
    }

    pub fn is_local(&self) -> bool {
        matches!(self, ProviderChoice::Local)
    }

    /// The AI hub answers: its election (`Local`) or one model it serves.
    pub fn is_hub(&self) -> bool {
        matches!(self, ProviderChoice::Local | ProviderChoice::Hub(_))
    }

    /// The model runs at a cloud vendor (what "local AI only" refuses):
    /// every cloud row but "none", and the Claude a hub relays.
    pub fn is_cloud(&self) -> bool {
        match self {
            ProviderChoice::Local => false,
            ProviderChoice::Hub(model) => hub_claude_pick(model).is_some(),
            ProviderChoice::Cloud(slug) => slug != "none",
        }
    }
}

/// One provider the person may pick, as the chip's menu lists it.
#[derive(Clone, Debug, PartialEq)]
pub struct ProviderRow {
    pub choice: ProviderChoice,
    /// `Local · Qwen3.5 9B`, `Claude (CLI)`.
    pub label: String,
    /// Why it cannot be picked right now (locked out, not installed);
    /// `None` when selectable.
    pub unavailable: Option<String>,
}

/// One connected (or known) app, for the apps row.
#[derive(Clone, Debug, PartialEq)]
pub struct ServiceInfo {
    /// The app id (`route`).
    pub id: String,
    /// The host-issued endpoint of this instance; empty for an app that
    /// is known but not running.
    pub endpoint: String,
    pub label: String,
    /// The endpoint this instance is nested in, if any.
    pub parent: Option<String>,
    /// One line: where it lives.
    pub location: String,
    /// Its port is up and its tools are in the table.
    pub connected: bool,
    /// The host can bring it up (`os.launch`) when it is not connected.
    pub launchable: bool,
    pub tool_count: usize,
}

/// A tool card's life.
#[derive(Clone, Debug, PartialEq)]
pub enum ToolStatus {
    /// Parked until the person clicks Run or Cancel: a destructive call
    /// (a plain confirm) or a request (a settings card, `ToolEntry::card`).
    Confirm,
    Running { note: String, permille: u16 },
    /// Still running, with no recent progress. Only the person's Stop cancels it.
    NotResponding { note: String, permille: u16 },
    Done { outcome: ToolOutcome, note: String, text: String },
}

impl ToolStatus {
    pub fn is_done(&self) -> bool {
        matches!(self, ToolStatus::Done { .. })
    }
}

/// One tool call in the transcript.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolEntry {
    pub call_id: String,
    pub service: String,
    pub service_label: String,
    /// Short name (`plan`).
    pub tool: String,
    /// What the card says: `Route · plan  Dam → Utrecht`.
    pub title: String,
    /// The argument JSON, for the expanded view.
    pub args: String,
    pub status: ToolStatus,
    /// Draw the service's live preview under the card.
    pub preview: bool,
    /// The person opened the details.
    pub expanded: bool,
    /// The settings card of a parked request: its fields, filled from the
    /// call's arguments. `None` for every other call.
    pub card: Option<Card>,
    /// The call's task card (an AI hub job's picture, stage, host and, once done, what
    /// came of it): drawn in place of the one-line row. `None` for a plain call.
    pub task: Option<TaskCard>,
    /// A question the model asked the person (`chat.ask`): drawn as the question with its
    /// proposed answers to click. `None` for every other call.
    pub ask: Option<Ask>,
}

/// A question of the model's to the person (`chat.ask`). The person answers with a click on
/// one of `choices` or with a line of their own; either is the call's result.
#[derive(Clone, Debug, PartialEq)]
pub struct Ask {
    pub question: String,
    /// Proposed answers, at most [`crate::engine::MAX_ASK_CHOICES`]; empty for an open question.
    pub choices: Vec<String>,
    /// The person's answer once given.
    pub answer: Option<String>,
}

/// A one-click starting point in the empty conversation: clicking it opens
/// `tool` of `app` as a settings card filled from `prefill`, with no model
/// turn — or, for a prompt ([`Suggestion::prompt`], no tool), sends
/// `prefill` as the person's line.
#[derive(Clone, Debug, PartialEq)]
pub struct Suggestion {
    pub label: String,
    /// The app id (`stage`).
    pub app: String,
    /// The tool's short name.
    pub tool: String,
    /// A JSON object of the arguments to start from (`{}` for none); for
    /// a prompt, the line it sends.
    pub prefill: String,
}

impl Suggestion {
    /// A starting point that is a line the person could have typed: the
    /// model takes it from there.
    pub fn prompt(label: &str, line: &str) -> Suggestion {
        Suggestion { label: label.to_string(), app: String::new(), tool: String::new(), prefill: line.to_string() }
    }

    pub fn is_prompt(&self) -> bool {
        self.tool.is_empty()
    }
}

/// What the person is looking at: a chip on the composer. While it is set
/// the turn focuses `app`'s service and `context` goes to the model with
/// each user line (it is not shown as the person's text).
#[derive(Clone, Debug, PartialEq)]
pub struct Target {
    pub label: String,
    pub app: String,
    /// One or a few lines the host keeps current: the page, the document,
    /// the selection.
    pub context: String,
    /// What the person picked on the page to point the model at, as chips on
    /// the composer. Each line sent while they are there carries them in the
    /// transcript, and their details go to the model with it. The host keeps
    /// the list; the panel tells it when the person removes or hovers a chip
    /// (`AiChatPanelAction::AttachmentRemoved` / `AttachmentHovered`).
    pub attachments: Vec<Attachment>,
}

/// One thing the person pointed at on the page: a chip on the composer.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Attachment {
    /// The host's own name for it: what the panel says back when the chip is
    /// removed or hovered.
    pub id: String,
    /// What the chip shows ("knob", "crease body + knob").
    pub label: String,
    /// What kind of thing it is, the chip's first word ("edit", "crease").
    pub kind: String,
    /// What the model is told about it with the person's line: what to write,
    /// what it is, where. Empty: the label alone.
    pub detail: String,
}

/// One asynchronous service publication shown as its own card. It is sent
/// to the provider as a synthetic user-role turn, but is deliberately not a
/// user bubble in the transcript.
#[derive(Clone, Debug, PartialEq)]
pub struct EventEntry {
    pub sub_id: String,
    pub service_label: String,
    pub topic: String,
    pub text: String,
    pub data: Option<String>,
    pub dropped: u32,
    pub final_: bool,
}

/// Whether this visible line belongs to the model's conversation.
#[derive(Clone, Debug, PartialEq)]
pub enum LineDelivery {
    Sent,
    Stopped,
    /// The line reached the model (it answered or called tools), then the turn ended on an error.
    Failed,
    /// The line never took effect (rejected before any reply or tool call).
    /// The note includes any pictures that could not be returned to the composer.
    NotSent(String),
}

/// One line of the transcript.
#[derive(Clone, Debug, PartialEq)]
pub enum Entry {
    /// A line the person sent, with the pictures it carried and what it pointed at
    /// (the composer's attachments when it was sent).
    User { text: String, pictures: Vec<crate::pictures::PictureRef>, attachments: Vec<Attachment>, delivery: LineDelivery },
    Event(EventEntry),
    /// `streaming` while deltas still arrive; the panel draws the landed
    /// text with markup and the streaming text plain.
    Assistant { text: String, streaming: bool },
    Tool(ToolEntry),
    /// The engine talking: "Route connected", an error, a refusal.
    System { text: String },
}

/// The label of a chat no model answers.
pub const NO_MODEL_LABEL: &str = "No model";

/// What became of one of the person's lines, by its id (the engine's `send`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineFate {
    /// The model got the line: its turn starts, at once or when the turn it waited behind ended.
    Started(u64),
    /// The line never reached the model: a stop dropped it while it waited, or its pictures
    /// could not be delivered.
    Dropped(u64),
    /// The person stopped the running turn (Stop, Escape, New chat, or model swap) after it started.
    Stopped(u64),
    /// The running turn ended on a model error after it started.
    Failed(u64),
}

/// Everything the panel draws. `generation` bumps on every change so a
/// panel can skip work when nothing moved.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct EngineState {
    pub entries: Vec<Entry>,
    pub status: Status,
    /// Tokens per second of the current or last answer, when known.
    pub rate: Option<f32>,
    /// The model's own reasoning text while it thinks, bounded; empty
    /// when the provider shows none.
    pub thinking: String,
    /// What the model is writing out of sight (`Writing a tool call · 12 KB`);
    /// empty when it is not.
    pub model_note: String,
    /// How long the model has had the turn without a word, in whole seconds:
    /// a model may reason for minutes and show nothing.
    pub model_secs: u64,
    pub provider: ProviderChoice,
    pub provider_label: String,
    pub providers: Vec<ProviderRow>,
    pub local_only: bool,
    pub services: Vec<ServiceInfo>,
    /// Chips over the composer.
    pub suggestions: Vec<Suggestion>,
    /// The composer's target chip.
    pub target: Option<Target>,
    /// Each line's fate, in the order they happened: one entry per line that reached the model
    /// or was dropped (a started line may later append `Stopped` or `Failed`), none for a console line or a restored one. Append-only for the engine's
    /// whole life, across new conversations (16 bytes a line), so a reader that keeps its own
    /// index never misses one, however many happen between two reads.
    pub line_log: Vec<LineFate>,
    pub generation: u64,
}

impl Default for ProviderChoice {
    fn default() -> Self {
        ProviderChoice::Local
    }
}

/// The most transcript entries kept. A conversation is ephemeral; a
/// transcript that grows without limit is a leak with a scrollbar.
pub const MAX_ENTRIES: usize = 600;
/// Bytes of reasoning text shown at once.
pub const MAX_THINKING_BYTES: usize = 400;

impl EngineState {
    pub fn push(&mut self, entry: Entry) {
        self.entries.push(entry);
        if self.entries.len() > MAX_ENTRIES {
            let cut = self.entries.len() - MAX_ENTRIES;
            self.entries.drain(..cut);
        }
        self.generation += 1;
    }

    pub fn touch(&mut self) {
        self.generation += 1;
    }

    pub fn tool(&self, call_id: &str) -> Option<&ToolEntry> {
        self.entries.iter().rev().find_map(|e| match e {
            Entry::Tool(t) if t.call_id == call_id => Some(t),
            _ => None,
        })
    }

    pub fn tool_mut(&mut self, call_id: &str) -> Option<&mut ToolEntry> {
        self.entries.iter_mut().rev().find_map(|e| match e {
            Entry::Tool(t) if t.call_id == call_id => Some(t),
            _ => None,
        })
    }

    /// The assistant entry still being written, if any.
    pub fn streaming_mut(&mut self) -> Option<&mut String> {
        match self.entries.last_mut() {
            Some(Entry::Assistant { text, streaming: true }) => Some(text),
            _ => None,
        }
    }

    pub fn service(&self, id: &str) -> Option<&ServiceInfo> {
        self.services.iter().find(|s| s.id == id)
    }

    /// Whether a model answers this chat (a line to none fails at once).
    pub fn has_model(&self) -> bool {
        self.provider_label != NO_MODEL_LABEL
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_transcript_is_bounded_and_generation_moves() {
        let mut s = EngineState::default();
        for i in 0..(MAX_ENTRIES + 5) {
            s.push(Entry::User { text: i.to_string(), pictures: Vec::new(), attachments: Vec::new(), delivery: LineDelivery::Sent });
        }
        assert_eq!(s.entries.len(), MAX_ENTRIES);
        assert_eq!(s.generation, (MAX_ENTRIES + 5) as u64);
        assert!(matches!(&s.entries[0], Entry::User { text, .. } if text == "5"));
    }

    #[test]
    fn tool_lookup_finds_the_latest_card_with_that_id() {
        let mut s = EngineState::default();
        let card = |id: &str| {
            Entry::Tool(ToolEntry {
                call_id: id.into(),
                service: "route".into(),
                service_label: "Route".into(),
                tool: "plan".into(),
                title: "Route · plan".into(),
                args: "{}".into(),
                status: ToolStatus::Running { note: String::new(), permille: 0 },
                preview: true,
                expanded: false,
                card: None,
                task: None,
                ask: None,
            })
        };
        s.push(card("a"));
        s.push(card("b"));
        assert!(s.tool_mut("b").is_some());
        assert!(s.tool_mut("zzz").is_none());
        assert!(s.streaming_mut().is_none());
        s.push(Entry::Assistant { text: "hel".into(), streaming: true });
        s.streaming_mut().unwrap().push_str("lo");
        assert!(matches!(s.entries.last(), Some(Entry::Assistant { text, .. }) if text == "hello"));
    }

    #[test]
    fn provider_slugs_round_trip() {
        assert_eq!(ProviderChoice::from_slug("local"), ProviderChoice::Local);
        assert_eq!(ProviderChoice::from_slug(""), ProviderChoice::Local);
        assert_eq!(ProviderChoice::from_slug("claude-cli").slug(), "claude-cli");
        assert_eq!(ProviderChoice::from_slug("hub:claude-cli"), ProviderChoice::Hub("claude-cli".into()));
        assert_eq!(ProviderChoice::Hub("qwen3.5-4b".into()).slug(), "hub:qwen3.5-4b");
        assert_eq!(ProviderChoice::from_slug("hub:"), ProviderChoice::Local);
        assert!(ProviderChoice::Hub("claude-cli".into()).is_cloud() && ProviderChoice::Hub("claude-cli".into()).is_hub());
        assert!(!ProviderChoice::Hub("qwen3.5-4b".into()).is_cloud());
        // The hub's Claude with its model picked, as the CLI rows name theirs: still a cloud model.
        let fable = ProviderChoice::from_slug("hub:claude-cli:claude-fable-5-2");
        assert_eq!(fable, ProviderChoice::Hub("claude-cli:claude-fable-5-2".into()));
        assert!(fable.is_cloud() && fable.is_hub());
        assert_eq!(hub_claude_pick("claude-cli:claude-fable-5-2"), Some(Some("claude-fable-5-2")));
        assert_eq!(hub_claude_pick("claude-cli"), Some(None));
        assert_eq!(hub_claude_pick("claude-clix"), None);
        assert!(!ProviderChoice::Cloud("none".into()).is_cloud() && ProviderChoice::Cloud("claude-cli".into()).is_cloud());
    }
}
