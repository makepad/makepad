//! The AI hub through the hub chat session.
//!
//! [`LocalModel`] runs the residency election, then (only in a build with
//! the `localai` feature, which links the hub's in-process runtime) the
//! machine's own engine. Without `localai` the same session still reaches a
//! hub node on this machine or the fleet on the LAN: chatting through a
//! remote hub needs no model runtime.
//! Its tool table is prefilled into an append-only context, so a change of
//! tools does not restart the session: the next turn carries a tool update
//! block the model reads like any other message. A changed system prompt
//! travels the same way.

use crate::engine::{Model, ModelEvent, ModelImage, PictureRoom, ToolDefinition};
use crate::state::{hub_claude_pick, ProviderChoice, ProviderRow, HUB_CLAUDE_MODEL};
use makepad_ai_hub::hub::REQUIRED_MODEL_ENV;
use makepad_ai_hub::hub_chat::{ChatReach, ChatRoute, HubChatConfig, HubChatSession, HubOffer};
use makepad_ai_hub::local_llm::{ChatEvent, LocalLlmConfig, ToolSpec};
use makepad_ai_hub::providers::provider::{validate_tool_images, ToolImage, MAX_TOOL_IMAGES};
use makepad_platform::thread::SignalToUI;
use makepad_strict_json as json;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Where the local weights live, relative to a checkout or the exe.
pub const DEFAULT_LOCAL_MODEL: &str = "local/models/Qwen3.5-9B-UD-Q4_K_XL.gguf";
/// The environment override for the local model file.
pub const LOCAL_MODEL_ENV: &str = "MAKEPAD_AI_CHAT_MODEL";
const MAX_NEW_TOKENS: usize = 768;

/// Where the local weights are, or `None` when this machine has none.
/// Independent of the working directory — an app launched from a copied
/// binary in some scratch folder must find the same weights as one run
/// from the checkout: the env override, then the makepad home's weights
/// directory (where the hub's registry installs models), then the
/// checkout the executable lives in, then the working directory last.
pub fn local_model_path() -> Option<PathBuf> {
    local_model_path_in(
        std::env::var_os(LOCAL_MODEL_ENV).map(PathBuf::from),
        &makepad_ai_hub::home::weights_dir(),
        std::env::current_exe().ok().as_deref(),
        std::env::current_dir().ok().as_deref(),
    )
}

/// [`local_model_path`] over explicit inputs, so the order is testable.
pub fn local_model_path_in(
    from_env: Option<PathBuf>,
    weights_dir: &Path,
    exe: Option<&Path>,
    cwd: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(path) = from_env {
        return path.is_file().then_some(path);
    }
    if let Some(found) = chat_gguf_under(weights_dir, 0) {
        return Some(found);
    }
    let relative = Path::new(DEFAULT_LOCAL_MODEL);
    if let Some(root) = exe.and_then(repo_root_of) {
        let candidate = root.join(relative);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    if let Some(cwd) = cwd {
        let candidate = cwd.join(relative);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// The checkout an executable runs out of (`target/<profile>/<bin>` under
/// a root with a `Cargo.toml` and a `local/` beside it), if any — the
/// same rule the window manager uses to decide it runs from a checkout.
fn repo_root_of(exe: &Path) -> Option<PathBuf> {
    exe.ancestors()
        .skip(1)
        .take(6)
        .find(|dir| dir.join("Cargo.toml").is_file() && dir.join("local").is_dir())
        .map(Path::to_path_buf)
}

/// How deep the weights directory is searched: the registry installs a
/// model as `<repo>/<file>`, so two levels reach every installed GGUF.
const WEIGHTS_SEARCH_DEPTH: usize = 2;

/// Folders of the weights directory that hold other domains' models (the
/// hub registry's `cache_as` roots): a GGUF in them is a text encoder,
/// projector or music/video part, never a chat model.
const NON_CHAT_DIRS: &[&str] = &[
    "video", "music", "stems", "stt", "tts", "depth", "loras", "checkpoints", "artifacts", "fleet",
    "triposplat", "idol", "trellis2", "paint21", "flux2-dev", "flux2-dev-q4-24g", "flux2-klein-4b",
];

/// The best chat GGUF under `dir`: a Qwen chat model over any other, the
/// larger file over the smaller. Projector and OCR files are not chat
/// models and are never picked.
fn chat_gguf_under(dir: &Path, depth: usize) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut best: Option<(bool, u64, PathBuf)> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let skip = depth == 0 && path.file_name().and_then(|n| n.to_str()).is_some_and(|n| NON_CHAT_DIRS.contains(&n));
            if depth < WEIGHTS_SEARCH_DEPTH && !skip {
                if let Some(found) = chat_gguf_under(&path, depth + 1) {
                    let size = std::fs::metadata(&found).map(|m| m.len()).unwrap_or(0);
                    consider(&mut best, found, size);
                }
            }
            continue;
        }
        if !is_chat_gguf(&path) {
            continue;
        }
        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
        consider(&mut best, path, size);
    }
    best.map(|(_, _, path)| path)
}

fn consider(best: &mut Option<(bool, u64, PathBuf)>, path: PathBuf, size: u64) {
    let qwen = path
        .file_name()
        .and_then(|n| n.to_str())
        .map(|n| n.to_ascii_lowercase().contains("qwen"))
        .unwrap_or(false);
    let better = match best {
        None => true,
        Some((best_qwen, best_size, _)) => (qwen, size) > (*best_qwen, *best_size),
    };
    if better {
        *best = Some((qwen, size, path));
    }
}

fn is_chat_gguf(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else { return false };
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".gguf") && !lower.contains("mmproj") && !lower.contains("ocr")
}

/// What discovery knows about the hubs' chat models.
#[derive(Clone, Debug, PartialEq, Eq)]
enum HubFind {
    Idle,
    Searching,
    /// Every chat model the hubs serve, each at its best-ranked hub.
    Found(Vec<HubOffer>),
    Missing { at: Instant },
}

static HUB_FIND: Mutex<HubFind> = Mutex::new(HubFind::Idle);
/// Bumped whenever the discovery answer changes, so a panel redraws its
/// menu only then.
static HUB_GENERATION: AtomicU64 = AtomicU64::new(0);
/// A miss is looked at again after this long, so a hub started later shows up.
const HUB_RESCAN: Duration = Duration::from_secs(15);

/// Moves when the hub row's answer does.
pub fn hub_generation() -> u64 {
    HUB_GENERATION.load(Ordering::Relaxed)
}

fn set_hub_find(find: HubFind) {
    let mut slot = HUB_FIND.lock().unwrap_or_else(|e| e.into_inner());
    if *slot != find {
        *slot = find;
        HUB_GENERATION.fetch_add(1, Ordering::Relaxed);
    }
}

/// The app is shutting down: a running hub probe ends at its next poll, none starts again, and
/// the fleet beacon listener ends (under `makepad run` the app's domain waits for its threads).
pub fn stop_hub_find() {
    makepad_ai_hub::hub_chat::stop_fleet_probes();
    makepad_ai_hub::discovery::stop_listener();
}

/// The current discovery answer. The first call (and one per [`HUB_RESCAN`]
/// while nothing is found) starts a probe on its own thread: the same
/// discovery the chat election runs, which loads no model and sends no
/// prompt. The caller is never blocked; the UI is signalled when the answer
/// lands.
fn hub_find() -> HubFind {
    let mut slot = HUB_FIND.lock().unwrap_or_else(|e| e.into_inner());
    let start = match &*slot {
        HubFind::Idle => {
            *slot = HubFind::Searching;
            HUB_GENERATION.fetch_add(1, Ordering::Relaxed);
            true
        }
        HubFind::Missing { at } if at.elapsed() >= HUB_RESCAN => {
            // Keep reporting the miss while it looks again; no flapping.
            *slot = HubFind::Missing { at: Instant::now() };
            true
        }
        _ => false,
    };
    let now = slot.clone();
    drop(slot);
    if start {
        let spawned = std::thread::Builder::new().name("ai-hub-find".into()).spawn(|| {
            // Each hub that answers shows at once; a beacon that lands later
            // adds its models.
            let found = makepad_ai_hub::hub_chat::probe_fleet_inventory(|offers| {
                set_hub_find(HubFind::Found(offers.to_vec()));
                SignalToUI::set_ui_signal();
            });
            if found.is_err() {
                set_hub_find(HubFind::Missing { at: Instant::now() });
            }
            SignalToUI::set_ui_signal();
        });
        if spawned.is_err() {
            set_hub_find(HubFind::Missing { at: Instant::now() });
        }
    }
    now
}

fn this_machine() -> &'static str {
    if cfg!(target_os = "macos") { "this Mac" } else { "this machine" }
}

/// `AI hub · 149 · Qwen3.8 27B` for an elected route.
fn route_label(route: &ChatRoute) -> String {
    match route {
        ChatRoute::Fleet { base, model } => format!("AI hub · {} · {}", hub_short_name(base), model_display(model)),
        ChatRoute::InProcess { model } => format!("AI hub · {} · {}", this_machine(), model_short_name(Path::new(model))),
        ChatRoute::MachineNode { .. } => format!("AI hub · {}", this_machine()),
    }
}

/// A hub model as the person knows it: the hub's Claude is "Claude Code",
/// a weights id reads as `Qwen3.5 4B`.
fn model_display(model: &str) -> String {
    match model {
        HUB_CLAUDE_MODEL => "Claude Code".to_string(),
        crate::state::HUB_CODEX_MODEL => "Codex".to_string(),
        other => model_short_name(Path::new(other)),
    }
}

/// One offer's menu label: `AI hub · 222 · Claude Code`.
fn offer_label(offer: &HubOffer) -> String {
    let name = if offer.backend == HUB_CLAUDE_MODEL { "Claude Code".to_string() } else { model_display(&offer.model) };
    format!("AI hub · {} · {name}", hub_short_name(&offer.base))
}

/// The provider menu's hub rows, listed in every build. Found hubs give one
/// row per chat model they serve: the first local model (in hub order, the
/// election's own ranking) is the election's row (`Local`, the default),
/// every other model its own row (`Hub`: exactly that model), the hub's
/// Claude among them — a cloud model, so "local AI only" refuses it.
/// Otherwise one row reads "searching…" while discovery runs and "no hub
/// found" after, unselectable, unless this build has the in-process runtime
/// (`weights` is then the machine's own model, which can always answer).
pub(super) fn hub_rows(weights: Option<&Path>, has_runtime: bool, local_only: bool) -> Vec<ProviderRow> {
    let offers = match hub_find() {
        HubFind::Found(offers) => offers,
        found => {
            let (label, unavailable) = match found {
                _ if has_runtime => (local_label(weights), None),
                HubFind::Missing { .. } => ("AI hub".to_string(), Some("no hub found".to_string())),
                _ => ("AI hub".to_string(), Some("searching…".to_string())),
            };
            return vec![ProviderRow { choice: ProviderChoice::Local, label, unavailable }];
        }
    };
    offer_rows(&offers, weights, has_runtime, local_only)
}

fn offer_rows(offers: &[HubOffer], weights: Option<&Path>, has_runtime: bool, local_only: bool) -> Vec<ProviderRow> {
    let elected = offers.iter().position(|o| !makepad_ai_hub::chat_wire::is_fleet_cli(&o.model) && !makepad_ai_hub::chat_wire::is_fleet_cli(&o.backend));
    let mut rows = vec![match elected {
        Some(at) => ProviderRow { choice: ProviderChoice::Local, label: offer_label(&offers[at]), unavailable: None },
        None if has_runtime => ProviderRow { choice: ProviderChoice::Local, label: local_label(weights), unavailable: None },
        None => ProviderRow { choice: ProviderChoice::Local, label: "AI hub".to_string(), unavailable: Some("no local model on the hubs".to_string()) },
    }];
    for (i, offer) in offers.iter().enumerate() {
        if Some(i) == elected {
            continue;
        }
        let choice = ProviderChoice::Hub(offer.model.clone());
        let unavailable = (local_only && choice.is_cloud()).then(|| "local AI only".to_string());
        let claude = hub_claude_pick(&offer.model).is_some();
        rows.push(ProviderRow { choice, label: offer_label(offer), unavailable: unavailable.clone() });
        // The hub's Claude runs the Claude model the turn names: one row per model, as the
        // CLI's rows (the bare row is the default, [`super::models::DEFAULT_CLAUDE_MODEL`]).
        if claude {
            for &(id, label) in super::models::CLAUDE_MODELS {
                rows.push(ProviderRow {
                    choice: ProviderChoice::Hub(format!("{HUB_CLAUDE_MODEL}:{id}")),
                    label: format!("{} · {label}", offer_label(offer)),
                    unavailable: unavailable.clone(),
                });
            }
        }
    }
    rows
}

/// The provider chip's base label: the local weights when there are any.
fn local_label(path: Option<&Path>) -> String {
    match path {
        Some(p) => format!("AI hub · {}", model_short_name(p)),
        None => "AI hub · auto".to_string(),
    }
}

fn model_short_name(path: &Path) -> String {
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("model");
    // A registry id such as "qwen3.8-27b" has a dot but no file extension.
    let stem = match name.rsplit_once('.') {
        Some((stem, extension)) if extension.eq_ignore_ascii_case("gguf") => stem,
        _ => name,
    };
    // "Qwen3.5-9B-UD-Q4_K_XL" → "Qwen3.5 9B"
    let mut parts = stem.split('-');
    let family = parts.next().unwrap_or(stem);
    let family = match family.strip_prefix("qwen") {
        Some(version) => format!("Qwen{version}"),
        None => family.to_string(),
    };
    match parts.next() {
        Some(size) => format!("{family} {}", size.to_ascii_uppercase()),
        None => family,
    }
}

/// A hub's short name: its LAN octet, this machine's own for a loopback hub
/// (one hub answers on both), else "this Mac".
fn hub_short_name(base: &str) -> String {
    if makepad_ai_hub::hub_order::host_of(base).starts_with("127.") || makepad_ai_hub::hub_order::host_of(base) == "localhost" {
        return match makepad_ai_hub::hub_order::own_lan_ip() {
            Some(std::net::IpAddr::V4(ip)) => ip.octets()[3].to_string(),
            _ => this_machine().to_string(),
        };
    }
    node_short_name(base)
}

fn node_short_name(base: &str) -> String {
    let authority = base.split_once("://").map_or(base, |(_, rest)| rest)
        .split('/').next().unwrap_or(base);
    let host = if let Some(rest) = authority.strip_prefix('[') {
        rest.split(']').next().unwrap_or(rest)
    } else {
        authority.split(':').next().unwrap_or(authority)
    };
    match host.parse::<std::net::Ipv4Addr>() {
        Ok(ip) => ip.octets()[3].to_string(),
        Err(_) => host.to_string(),
    }
}

/// The machine's own model through the hub chat session.
pub struct LocalModel {
    /// The weights on this machine, when it has any. `None` is fine: the
    /// election still reaches a node here or on the fleet.
    model_path: Option<PathBuf>,
    /// Exactly this hub model (`ProviderChoice::Hub`), never another;
    /// `None`: the election picks.
    hub_model: Option<String>,
    /// The Claude model a turn on the hub's Claude runs (`hub:claude-cli:<id>`).
    claude_model: Option<String>,
    session: Option<HubChatSession>,
    input_images: Vec<ModelImage>,
    system: String,
    tools: Vec<ToolDefinition>,
    /// Tools/system changed after the session started: rendered into the
    /// next user turn as an update block.
    pending_update: Option<String>,
    /// Results the engine still owes for the current round, in call order.
    round: ToolRound,
    next_call: u64,
    label: String,
    queued: Vec<ModelEvent>,
}

impl LocalModel {
    pub fn new(model_path: Option<PathBuf>) -> Self {
        let label = local_label(model_path.as_deref());
        LocalModel {
            model_path,
            hub_model: None,
            claude_model: None,
            session: None,
            input_images: Vec::new(),
            system: String::new(),
            tools: Vec::new(),
            pending_update: None,
            round: ToolRound::default(),
            next_call: 0,
            label,
            queued: Vec::new(),
        }
    }

    /// Exactly `model` as a hub serves it (`claude-cli`: the hub's Claude
    /// Code, `claude-cli:<id>`: it on that Claude model), at the best-ranked
    /// hub that does; no weights load here.
    pub fn for_hub_model(model: &str) -> Self {
        let mut this = LocalModel::new(None);
        match hub_claude_pick(model) {
            Some(pick) => {
                let claude = pick.unwrap_or(super::models::DEFAULT_CLAUDE_MODEL);
                this.hub_model = Some(HUB_CLAUDE_MODEL.to_string());
                this.claude_model = Some(claude.to_string());
                this.label = format!("AI hub · Claude Code · {}", super::models::claude_model_label(claude));
            }
            None => {
                this.hub_model = Some(model.to_string());
                this.label = format!("AI hub · {}", model_display(model));
            }
        }
        this
    }

    fn start_session(&mut self) {
        let mut llm = LocalLlmConfig::new(self.model_path.clone().unwrap_or_default());
        llm.max_new_tokens = MAX_NEW_TOKENS;
        let tools = self
            .tools
            .iter()
            .map(|t| ToolSpec::new(t.name.clone(), t.description.clone(), t.parameters.clone()))
            .collect();
        let wake: Option<makepad_ai_hub::local_llm::WakeHook> = Some(Arc::new(SignalToUI::set_ui_signal));
        // The chat's turns are tool-driven, with the person waiting: the model
        // goes by small steps instead of reasoning for minutes before the first.
        let thinking = (!self.hub_model.as_deref().is_some_and(makepad_ai_hub::chat_wire::is_fleet_cli)).then_some(false);
        self.session = Some(HubChatSession::start(HubChatConfig {
            reach: ChatReach::Lan,
            llm,
            // Exactly this model when one is named; else the machine's election.
            preferred_model: self.hub_model.clone().or_else(|| std::env::var(REQUIRED_MODEL_ENV).ok().map(|m| m.trim().to_string()).filter(|m| !m.is_empty())),
            max_tokens: Some(u32::MAX),
            thinking,
            claude_model: self.claude_model.clone(),
            system_prompt: self.system.clone(),
            tools,
            wake,
        }));
        self.round = ToolRound::default();
        self.pending_update = None;
    }

    /// Hand the session a tool round that is complete. A table that changed
    /// while the calls ran rides in with the first result (the same block a
    /// user turn would carry).
    fn send_round(&mut self) {
        let Some(results) = self.round.take_complete() else { return };
        let Some(session) = &self.session else { return };
        let mut results: Vec<_> = results.into_iter().map(|(mut text, is_error, images)| {
            if let Err(why) = attach_to_session(session, images) {
                text.push_str(&format!("\n[the pictures of this result did not reach you: {why}]"));
            }
            (text, is_error)
        }).collect();
        if let Some(first) = results.first_mut() {
            first.0 = with_update(self.pending_update.take(), &first.0);
        }
        session.send_tool_results(results);
    }

    /// The update block a running session reads when the table changed:
    /// the same one-JSON-line-per-tool shape its prefix used.
    fn render_update(system: &str, tools: &[ToolDefinition]) -> String {
        let mut out = String::from("[The application set changed. This replaces the earlier application list and tool table.]\n");
        out.push_str(system.trim());
        out.push_str("\n<tools>\n");
        for t in tools {
            out.push_str(&json::obj(vec![
                ("name", json::s(t.name.clone())),
                ("description", json::s(t.description.clone())),
                ("parameters", t.schema_value()),
            ])
            .to_json());
            out.push('\n');
        }
        out.push_str("</tools>\n");
        out
    }
}

/// The calls of one reply and their answers. The session takes the whole
/// round at once, one response per call in call order, and only when the
/// reply is over; a call runs as soon as it is read, so its answer may come
/// before that, and calls may finish in any order.
#[derive(Default)]
struct ToolRound {
    calls: Vec<(String, Option<RoundAnswer>)>,
    /// How many answers the session waits for; `None` while the model is still replying.
    owed: Option<usize>,
}

type RoundAnswer = (String, bool, Vec<ModelImage>);

impl ToolRound {
    fn called(&mut self, call_id: &str) {
        self.calls.push((call_id.to_string(), None));
    }

    fn owed(&mut self, tool_calls: usize) {
        self.owed = Some(tool_calls);
    }

    /// An answer to a call of another round (a stopped turn's) is dropped.
    fn answer(&mut self, call_id: &str, text: &str, is_error: bool, images: Vec<ModelImage>) {
        if let Some((_, slot)) = self.calls.iter_mut().find(|(id, _)| id == call_id) {
            *slot = Some((text.to_string(), is_error, images));
        }
    }

    /// The results in call order, once every call the reply made has one.
    fn take_complete(&mut self) -> Option<Vec<RoundAnswer>> {
        let owed = self.owed.filter(|owed| *owed > 0)?;
        if self.calls.len() < owed || self.calls.iter().any(|(_, answer)| answer.is_none()) {
            return None;
        }
        Some(std::mem::take(self).calls.into_iter().filter_map(|(_, answer)| answer).collect())
    }
}

/// A tool result with the pending tool-table update in front of it, so
/// the model reads the new table before the result it applies to.
fn with_update(update: Option<String>, text: &str) -> String {
    match update {
        Some(u) => format!("{}\n{}", u.trim_end(), text),
        None => text.to_string(),
    }
}

fn tool_image(image: ModelImage) -> ToolImage {
    ToolImage { label: image.label, png: image.png }
}

fn route_picture_room(route: Option<&ChatRoute>) -> PictureRoom {
    match route {
        Some(ChatRoute::InProcess { .. }) => PictureRoom::NoPictures,
        _ => PictureRoom::Fits(MAX_TOOL_IMAGES),
    }
}

fn attach_to_session(session: &HubChatSession, images: Vec<ModelImage>) -> Result<(), String> {
    if images.is_empty() { return Ok(()); }
    session.attach_images(images.into_iter().map(tool_image).collect())
}

impl Model for LocalModel {
    /// Name the elected node and its model, which may differ from the
    /// weights on this machine: `AI hub · 149 · Qwen3.8 27B`.
    fn label(&self) -> String {
        match self.session.as_ref().and_then(|s| s.route()) {
            Some(ChatRoute::MachineNode { .. }) => {
                let model = self.model_path.as_deref().map(model_short_name).unwrap_or_else(|| "auto".into());
                format!("AI hub · {} · {model}", this_machine())
            }
            Some(route) => route_label(&route),
            None => self.label.clone(),
        }
    }

    fn configure(&mut self, system: &str, tools: &[ToolDefinition]) -> Result<(), String> {
        let changed = system != self.system || tools != self.tools.as_slice();
        self.system = system.to_string();
        self.tools = tools.to_vec();
        // No session yet: nothing to do — the weights load on the first
        // user input (text or pictures), never on a registration. An app joining
        // the bus must not cost the machine a model load the person has
        // not asked for.
        match &self.session {
            None => {}
            Some(_) if changed => self.pending_update = Some(Self::render_update(system, tools)),
            Some(_) => {}
        }
        Ok(())
    }

    fn send_user(&mut self, text: &str, dynamic_context: &str) {
        if self.session.is_none() {
            self.start_session();
        }
        let Some(session) = &self.session else {
            self.queued.push(ModelEvent::Error("the local model is not loaded".into()));
            return;
        };
        let mut turn = String::new();
        if let Some(update) = self.pending_update.take() {
            turn.push_str(&update);
            turn.push('\n');
        }
        if !dynamic_context.trim().is_empty() {
            turn.push_str("[Current state of the applications]\n");
            turn.push_str(dynamic_context.trim());
            turn.push_str("\n\n");
        }
        turn.push_str(text);
        self.round = ToolRound::default();
        if let Err(why) = attach_to_session(session, std::mem::take(&mut self.input_images)) {
            self.queued.push(ModelEvent::Error(why));
            return;
        }
        session.send_user_turn(turn);
    }

    fn can_rebind_mid_turn(&self) -> bool {
        // The tool table travels as an update block in the next message,
        // so a rebind between a call and its result costs nothing.
        true
    }

    fn picture_room(&self) -> PictureRoom {
        route_picture_room(self.session.as_ref().and_then(HubChatSession::route).as_ref())
    }

    fn admit_images(&self, images: &[ModelImage]) -> Result<(), String> {
        if !images.is_empty() && self.picture_room() == PictureRoom::NoPictures {
            return Err("this model cannot look at pictures".into());
        }
        validate_tool_images(&images.iter().cloned().map(tool_image).collect::<Vec<_>>())
    }

    fn attach_images(&mut self, images: Vec<ModelImage>) -> Result<(), String> {
        self.admit_images(&images)?;
        self.input_images = images;
        Ok(())
    }

    fn send_tool_result(&mut self, call_id: &str, text: &str, is_error: bool) {
        self.round.answer(call_id, text, is_error, std::mem::take(&mut self.input_images));
        self.send_round();
    }

    fn cancel(&mut self) {
        self.input_images.clear();
        if let Some(session) = &self.session {
            session.cancel();
        }
        self.round = ToolRound::default();
    }

    fn reset(&mut self) {
        self.input_images.clear();
        // The context is append-only; a fresh conversation is a fresh
        // session (the hub election keeps the weights resident where it can).
        // A model never started stays unstarted: the next line starts it.
        if self.session.is_some() {
            self.start_session();
        }
    }

    fn poll(&mut self) -> Vec<ModelEvent> {
        let events = self.session.as_ref().map(HubChatSession::poll).unwrap_or_default();
        self.model_events(events)
    }
}

impl LocalModel {
    pub(super) fn model_events(&mut self, events: Vec<ChatEvent>) -> Vec<ModelEvent> {
        let mut out = std::mem::take(&mut self.queued);
        for event in events {
            match event {
                ChatEvent::Loading { phase, fraction } => out.push(ModelEvent::Loading { phase, fraction }),
                ChatEvent::Ready { .. } => out.push(ModelEvent::Ready),
                ChatEvent::Failed(e) => out.push(ModelEvent::Error(e)),
                ChatEvent::Delta(text) => out.push(ModelEvent::Delta(text)),
                ChatEvent::Working(note) => out.push(ModelEvent::Working(note)),
                ChatEvent::ToolCall { name, args } => {
                    self.next_call += 1;
                    let call_id = format!("l{}", self.next_call);
                    self.round.called(&call_id);
                    out.push(ModelEvent::ToolCall { call_id, name, args: tool_args_json(args) });
                }
                ChatEvent::TurnDone { tool_calls, tokens, secs, .. } => {
                    self.round.owed(tool_calls);
                    if secs > 0.0 && tokens > 0 {
                        out.push(ModelEvent::Rate(tokens as f32 / secs as f32));
                    }
                    out.push(ModelEvent::TurnDone { tool_calls });
                }
                ChatEvent::ContextFull => out.push(ModelEvent::Error("the local context window is full — Clear starts a new conversation".into())),
            }
        }
        // A fast tool may have answered before the reply ended.
        self.send_round();
        out
    }
}

/// The local engine hands back string key/value pairs; the core wants one
/// JSON object. Values that parse as JSON non-strings (numbers, bools,
/// objects) stay typed; everything else is a string.
fn tool_args_json(args: Vec<(String, String)>) -> String {
    let mut fields = Vec::with_capacity(args.len());
    for (key, value) in args {
        let v = match json::parse(value.as_bytes()) {
            Ok(json::Value::Str(_)) | Err(_) => json::Value::Str(value),
            Ok(parsed) => parsed,
        };
        fields.push((key, v));
    }
    json::Value::Obj(fields).to_json()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression: a fast tool answered before the reply's end was read, the
    /// answer was dropped, the session waited for it for good and the chat
    /// sat with no call running.
    #[test]
    fn a_tool_round_keeps_answers_that_come_before_the_reply_ends() {
        let mut round = ToolRound::default();
        round.called("l1");
        round.answer("l1", "one", false, Vec::new());
        round.called("l2");
        assert_eq!(round.take_complete(), None, "the reply is still going");
        round.owed(2);
        assert_eq!(round.take_complete(), None, "l2 has no answer");
        round.answer("l2", "two", true, Vec::new());
        assert_eq!(round.take_complete(), Some(vec![("one".to_string(), false, Vec::new()), ("two".to_string(), true, Vec::new())]));
        assert_eq!(round.take_complete(), None, "a round goes out once");
    }

    /// The session pairs responses with calls by position.
    #[test]
    fn a_tool_round_answers_in_call_order() {
        let mut round = ToolRound::default();
        round.called("l1");
        round.called("l2");
        round.owed(2);
        let image = |label: &str| ModelImage { label: label.into(), png: vec![1].into() };
        round.answer("l2", "second", false, vec![image("second picture")]);
        round.answer("old", "a stopped turn's", false, vec![image("old picture")]);
        assert_eq!(round.take_complete(), None);
        round.answer("l1", "first", false, Vec::new());
        assert_eq!(
            round.take_complete(),
            Some(vec![("first".into(), false, Vec::new()), ("second".into(), false, vec![image("second picture")])]),
            "an early result keeps its picture in call order and a stopped turn contributes none"
        );
    }

    #[test]
    fn local_tool_args_become_typed_json() {
        let args = vec![("to".into(), "utrecht".into()), ("zoom".into(), "14".into()), ("on".into(), "true".into())];
        assert_eq!(tool_args_json(args), r#"{"to":"utrecht","zoom":14,"on":true}"#);
    }

    #[test]
    fn the_update_block_lists_every_tool_once() {
        let tools = vec![ToolDefinition { name: "files.stat".into(), description: "Stat.".into(), parameters: r#"{"type":"object"}"#.into() }];
        let block = LocalModel::render_update("doctrine", &tools);
        assert!(block.contains("<tools>") && block.contains("files.stat") && block.contains("doctrine"));
    }

    #[test]
    fn model_names_read_well() {
        assert_eq!(model_short_name(Path::new("/x/Qwen3.5-9B-UD-Q4_K_XL.gguf")), "Qwen3.5 9B");
        assert_eq!(local_label(Some(Path::new("/x/Qwen3.5-9B-UD-Q4_K_XL.gguf"))), "AI hub · Qwen3.5 9B");
        assert_eq!(local_label(None), "AI hub · auto");
    }

    /// A scratch tree: a fake makepad home with weights, a fake checkout
    /// with `local/models`, and a working directory that is neither.
    struct Tree {
        root: PathBuf,
    }

    impl Tree {
        fn new(name: &str) -> Tree {
            let root = std::env::temp_dir().join(format!("aichat-models-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).unwrap();
            Tree { root }
        }
        fn file(&self, rel: &str, bytes: usize) -> PathBuf {
            let path = self.root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, vec![0u8; bytes]).unwrap();
            path
        }
        fn dir(&self, rel: &str) -> PathBuf {
            let path = self.root.join(rel);
            std::fs::create_dir_all(&path).unwrap();
            path
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn the_weights_are_found_without_the_working_directory() {
        let t = Tree::new("lookup");
        let weights = t.dir("home/weights");
        let elsewhere = t.dir("elsewhere");
        // Nothing anywhere: none, whatever the cwd.
        assert_eq!(local_model_path_in(None, &weights, None, Some(&elsewhere)), None);
        // The registry's layout under the home: found from any cwd; the
        // projector beside it is never the answer, a Qwen beats a larger
        // other model, the larger Qwen beats the smaller.
        // A bigger Qwen-named text encoder under another domain's folder is no chat model.
        t.file("home/weights/video/MiniMax-H3-tiers/qwen3vl_32b_minimax_h3-Q4_K_M.gguf", 9000);
        t.file("home/weights/some/Other-13B.gguf", 3000);
        t.file("home/weights/unsloth/Qwen3.5-9B-mmproj-F16.gguf", 4000);
        let small = t.file("home/weights/unsloth/Qwen3.5-4B-Q5.gguf", 1000);
        assert_eq!(local_model_path_in(None, &weights, None, Some(&elsewhere)), Some(small.clone()));
        let big = t.file("home/weights/unsloth/Qwen3.5-9B-UD-Q4_K_XL.gguf", 2000);
        assert_eq!(local_model_path_in(None, &weights, None, Some(&elsewhere)), Some(big));
        // A checkout found from the executable's place, no home weights.
        let t2 = Tree::new("checkout");
        let empty_weights = t2.dir("home/weights");
        t2.file("repo/Cargo.toml", 1);
        t2.dir("repo/local");
        let checkout_model = t2.file(&format!("repo/{DEFAULT_LOCAL_MODEL}"), 10);
        let exe = t2.file("repo/target/release/aichat", 1);
        assert_eq!(local_model_path_in(None, &empty_weights, Some(&exe), Some(&elsewhere)), Some(checkout_model.clone()));
        // A copied binary outside any checkout: the cwd is the last resort.
        let copied = t2.file("bin/aichat", 1);
        assert_eq!(local_model_path_in(None, &empty_weights, Some(&copied), Some(&elsewhere)), None);
        let repo = t2.root.join("repo");
        assert_eq!(local_model_path_in(None, &empty_weights, Some(&copied), Some(&repo)), Some(checkout_model));
        // The override wins when it points at a file, and answers none
        // (never a fallback) when it does not.
        let pinned = t2.file("pinned/m.gguf", 5);
        assert_eq!(local_model_path_in(Some(pinned.clone()), &weights, None, Some(&repo)), Some(pinned));
        assert_eq!(local_model_path_in(Some(t2.root.join("missing.gguf")), &weights, None, Some(&repo)), None);
    }

    #[test]
    fn route_labels_name_node_and_model() {
        let route = ChatRoute::Fleet { base: "http://192.0.2.73:8785".into(), model: "qwen3.8-27b".into() };
        assert_eq!(route_label(&route), "AI hub · 73 · Qwen3.8 27B");
        let claude = ChatRoute::Fleet { base: "https://192.0.2.91:8124".into(), model: HUB_CLAUDE_MODEL.into() };
        assert_eq!(route_label(&claude), "AI hub · 91 · Claude Code");
        assert_eq!(makepad_ai_hub::claude_cli::MODEL_ID, HUB_CLAUDE_MODEL);
        assert_eq!(makepad_ai_hub::codex_hub::MODEL_ID, crate::state::HUB_CODEX_MODEL);
        assert_eq!(route_picture_room(Some(&route)), PictureRoom::Fits(MAX_TOOL_IMAGES), "the elected fleet node keeps its current picture room");
        assert_eq!(route_picture_room(Some(&ChatRoute::MachineNode { port: 8123 })), PictureRoom::Fits(MAX_TOOL_IMAGES), "a loopback node also takes pictures");
        assert_eq!(route_picture_room(Some(&ChatRoute::InProcess { model: "chat.gguf".into() })), PictureRoom::NoPictures, "the text-only in-process worker must leave pictures attached");
    }

    fn offer(base: &str, model: &str, backend: &str) -> HubOffer {
        HubOffer { base: base.into(), model: model.into(), backend: backend.into() }
    }

    #[test]
    fn every_hub_model_is_its_own_row() {
        let offers = vec![
            offer("https://192.0.2.91:8124", "claude-cli", "claude-cli"),
            offer("https://192.0.2.91:8124", "qwen3.5-4b", "llm"),
            offer("https://192.0.2.73:8123", "qwen3.8-27b", "llm"),
        ];
        let rows = offer_rows(&offers, None, false, false);
        let shown: Vec<(String, String, Option<String>)> = rows.iter().map(|r| (r.choice.slug(), r.label.clone(), r.unavailable.clone())).collect();
        assert_eq!(shown, vec![
            ("local".into(), "AI hub · 91 · Qwen3.5 4B".into(), None),
            ("hub:claude-cli".into(), "AI hub · 91 · Claude Code".into(), None),
            ("hub:claude-cli:claude-fable-5-2".into(), "AI hub · 91 · Claude Code · Fable 5.2".into(), None),
            ("hub:claude-cli:claude-opus-5-6".into(), "AI hub · 91 · Claude Code · Opus 5.6".into(), None),
            ("hub:claude-cli:claude-opus-5-5".into(), "AI hub · 91 · Claude Code · Opus 5.5".into(), None),
            ("hub:claude-cli:claude-sonnet-5-5".into(), "AI hub · 91 · Claude Code · Sonnet 5.5".into(), None),
            ("hub:qwen3.8-27b".into(), "AI hub · 73 · Qwen3.8 27B".into(), None),
        ]);
        // Each Claude row runs its own model on the hub's Claude; the bare row runs the default.
        for (slug, claude) in [("claude-cli:claude-fable-5-2", "claude-fable-5-2"), ("claude-cli", super::super::models::DEFAULT_CLAUDE_MODEL)] {
            let model = LocalModel::for_hub_model(slug);
            assert_eq!((model.hub_model.as_deref(), model.claude_model.as_deref()), (Some(HUB_CLAUDE_MODEL), Some(claude)), "{slug}");
        }
        let qwen = LocalModel::for_hub_model("qwen3.8-27b");
        assert_eq!((qwen.hub_model.as_deref(), qwen.claude_model), (Some("qwen3.8-27b"), None));
        // Local AI only: the hub's Claude is a cloud model, on every Claude model.
        let locked = offer_rows(&offers, None, false, true);
        assert!(locked[1..6].iter().all(|row| row.unavailable.as_deref() == Some("local AI only")), "{locked:?}");
        assert_eq!(locked[6].unavailable, None);
        // A hub with only its Claude: the election has nothing local to pick.
        let only = offer_rows(&offers[..1], None, false, false);
        assert_eq!(only[0].unavailable.as_deref(), Some("no local model on the hubs"));
        assert_eq!(only[1].choice, ProviderChoice::Hub("claude-cli".into()));
    }

    #[test]
    fn hub_row_without_runtime_is_unselectable_until_found() {
        set_hub_find(HubFind::Searching);
        let row = hub_rows(None, false, false).remove(0);
        assert_eq!((row.label.as_str(), row.unavailable.as_deref()), ("AI hub", Some("searching…")));
        set_hub_find(HubFind::Missing { at: Instant::now() });
        assert_eq!(hub_rows(None, false, false)[0].unavailable.as_deref(), Some("no hub found"));
        assert_eq!(hub_rows(None, true, false)[0].unavailable, None);
        set_hub_find(HubFind::Found(vec![offer("http://192.0.2.73:8785", "qwen3.8-27b", "llm")]));
        let rows = hub_rows(None, false, false);
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].label.as_str(), rows[0].unavailable.clone()), ("AI hub · 73 · Qwen3.8 27B", None));
    }
}
