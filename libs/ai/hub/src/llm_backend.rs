//! The `llm` backend: local LLM prompt expansion (text domain).
//!
//! Role in the pipeline: the controlling AI (or a user) sends a TERSE asset
//! intent ("rusty pirate cannon"), and this backend expands it into a rich,
//! generation-ready prompt for a downstream domain — what a good Flux image
//! prompt, video shot prompt, or Trellis mesh prompt looks like lives in
//! per-domain system prompts that are plain editable text:
//!
//! - Defaults are embedded from `prompts/expand_{image,video,mesh,generic}.txt`.
//! - A file at `<cache_dir>/prompts/expand_<domain>.txt` overrides the
//!   embedded default at request time, so boxes can tune prompt style without
//!   a rebuild.
//!
//! Model: a dense Qwen3.5/3.6-family instruct GGUF on the in-repo
//! `makepad-llama` runtime (feature `llm`). The session lives on a dedicated
//! worker thread (`LlamaSession` is `!Send`) that stays alive across jobs —
//! together with the server worker keeping backend instances, that is the
//! warm-residency path: weights load once and stay resident.
//!
//! Everything except the actual token generation — prompt assembly, variant
//! fan-out, artifact shaping — compiles and tests WITHOUT the feature via a
//! stubbed generation fn, which is what CI runs.

#[path = "chat_measure.rs"]
pub(crate) mod chat_measure;
#[cfg(feature = "llm")]
#[path = "gemma4_chat.rs"]
pub(crate) mod gemma4_chat;

use crate::backend::{CancelToken, ArtifactData, BackendCtx, ContentBackend, GenerateParams, ProgressSink};
use crate::error::AssetAiError;
use crate::protocol::ChatFormat;
use makepad_micro_serde::*;
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------------------
// System prompts (editable data)
// ---------------------------------------------------------------------------

const PROMPT_IMAGE: &str = include_str!("../prompts/expand_image.txt");
const PROMPT_VIDEO: &str = include_str!("../prompts/expand_video.txt");
const PROMPT_MESH: &str = include_str!("../prompts/expand_mesh.txt");
const PROMPT_RIG: &str = include_str!("../prompts/expand_rig.txt");
const PROMPT_AUDIO: &str = include_str!("../prompts/expand_audio.txt");
const PROMPT_MUSIC: &str = include_str!("../prompts/expand_music.txt");
/// The same composer, narrowed to the VJ's case: a seamless instrumental
/// loop, where "no intro, no outro, no final cadence" is the whole request
/// and lyrics are always `[Instrumental]`.
const PROMPT_MUSIC_LOOP: &str = include_str!("../prompts/expand_music_loop.txt");
const PROMPT_GENERIC: &str = include_str!("../prompts/expand_generic.txt");

/// The next publishable streaming snapshot, or None to hold this round.
/// Streaming receivers (partial_text pollers, the chat broker's delta
/// slicer) rely on snapshots being PREFIX-STABLE: each publish only
/// appends. A chunk edge can split one character across byte-level BPE
/// tokens, so a full-sequence re-decode may end in U+FFFD this round and
/// re-decode as the real character next round — the unfinished tail is
/// trimmed BEFORE publishing (never published, so it can never wedge the
/// prefix check), and a decode that still diverges from what was already
/// published is held back until it heals.
// This whole "KV prefix cache" section is worker plumbing for the real
// `llama_worker` module below (`#[cfg(feature = "llm")]`); a build without
// that feature never constructs it, so mark it accordingly rather than
// deleting production code that the crate's own default build (`llm` is a
// default feature) exercises fully.
#[cfg_attr(not(feature = "llm"), allow(dead_code))]
fn next_stream_snapshot(prev: &str, decoded: &str) -> Option<String> {
    let trimmed = decoded.trim_end_matches('\u{fffd}');
    (trimmed.len() > prev.len() && trimmed.starts_with(prev)).then(|| trimmed.to_string())
}

// ---------------------------------------------------------------------------
// KV prefix cache (pure bookkeeping; the worker owns the session)
// ---------------------------------------------------------------------------

/// Which conversation the resident KV belongs to.
///
/// Its kind and the client's `chat_session` separate it from others: a prefix
/// is never reused across either. Older clients name no session, so the opening
/// of the prompt tells their conversations apart: a ChatML transcript for one conversation always opens with
/// the same system turn and the same FIRST user turn, and every later turn of
/// that conversation repeats them verbatim. Hashing the prompt through the end
/// of the first user turn therefore groups the turns of one conversation and
/// separates different ones.
///
/// It is a heuristic in exactly one direction: two genuinely different
/// conversations that open identically hash the same. That can only mislabel a
/// statistic — the reuse decision itself is still the [`PromptKey`] test.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(not(feature = "llm"), allow(dead_code))]
pub(crate) struct PrefixOwner {
    kind: String,
    /// The wire's `chat_session`; empty when the client named none.
    session: String,
    opening: u64,
}

#[cfg_attr(not(feature = "llm"), allow(dead_code))]
impl PrefixOwner {
    fn new(kind: &str, session: &str, prompt_text: &str) -> Self {
        Self {
            kind: kind.to_string(),
            session: session.to_string(),
            opening: fnv1a(conversation_opening(prompt_text).as_bytes()),
        }
    }

    fn short(&self) -> String {
        format!("{}/{:04x}", self.kind, self.opening & 0xffff)
    }

    /// Whether the two may share KV. Different kinds have different systems,
    /// and a stale hit is the expand->chat contamination path.
    fn shares_with(&self, other: &Self) -> bool {
        self.kind == other.kind && self.session == other.session
    }
}

/// What a KV holds, exactly: its tokens, and which picture stands where. Text
/// would not do: the same text can be cut into tokens in different ways.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(not(feature = "llm"), allow(dead_code))]
pub(crate) struct PromptKey {
    /// One [`Self::PICTURE`] for each picture, whatever its size.
    ids: Vec<i32>,
    /// The pictures' content keys, in order.
    pictures: Vec<String>,
}

#[cfg_attr(not(feature = "llm"), allow(dead_code))]
impl PromptKey {
    /// No token has this id.
    const PICTURE: i32 = -1;

    /// Whether this continues `held` with at least one more token or picture.
    fn extends(&self, held: &Self) -> bool {
        // Equal ids put the pictures in the same places.
        self.ids.len() > held.ids.len()
            && self.ids.starts_with(&held.ids)
            && self.pictures.starts_with(&held.pictures)
    }

    /// How many tokens and pictures the two have in common from the start.
    fn common(&self, other: &Self) -> usize {
        let mut pictures = self.pictures.iter().zip(&other.pictures);
        self.ids
            .iter()
            .zip(&other.ids)
            .take_while(|(a, b)| a == b && (**a != Self::PICTURE || pictures.next().is_some_and(|(a, b)| a == b)))
            .count()
    }
}

#[cfg_attr(not(feature = "llm"), allow(dead_code))]
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in bytes {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x1000_0000_01b3);
    }
    hash
}

fn mistral_history(prompt: &str) -> Option<(&str, &str)> {
    if !prompt.starts_with('[') {
        return None;
    }
    let start = prompt.find("[/MODEL_SETTINGS][INST]")? + "[/MODEL_SETTINGS]".len();
    Some(prompt.split_at(start))
}

/// The prompt through the end of its first `user` turn — the part every turn
/// of one conversation repeats. Falls back to the whole prompt when the
/// transcript has no complete user turn yet (single-shot expander jobs).
#[cfg_attr(not(feature = "llm"), allow(dead_code))]
fn conversation_opening(prompt_text: &str) -> &str {
    if let Some((opening, history)) = mistral_history(prompt_text) {
        if let Some(end) = history.find("[/INST]") {
            return &prompt_text[..opening.len() + end + "[/INST]".len()];
        }
    }
    #[cfg(feature = "llm")]
    if let Some(opening) = gemma4_chat::opening(prompt_text) {
        return opening;
    }
    const USER_OPEN: &str = "<|im_start|>user\n";
    const TURN_END: &str = "<|im_end|>";
    let Some(user_at) = prompt_text.find(USER_OPEN) else {
        return prompt_text;
    };
    let after = user_at + USER_OPEN.len();
    match prompt_text[after..].find(TURN_END) {
        Some(end) => &prompt_text[..after + end + TURN_END.len()],
        None => prompt_text,
    }
}

/// Why a job could not reuse the resident KV.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(feature = "llm"), allow(dead_code))]
pub(crate) enum PrefixOutcome {
    /// The prompt extends the resident prefix: prefill only the delta.
    Hit,
    /// This conversation has been served before, and something else has taken
    /// the KV since. The whole re-prefill is waste that a second resident
    /// sequence would have avoided.
    Interleaved,
    /// First turn of this conversation (or a context-full restart). The
    /// prefill is real work, not waste.
    Cold,
    /// The prompt extends a state kept while another conversation held the
    /// KV ([`KeptPrefixes`]): restored, and only the delta prefilled.
    Restored,
}

/// The worker's KV prefix cache. **One entry, by construction** — the session
/// holds exactly one KV cache and one recurrent state, so exactly one
/// conversation's prefix can be resident.
///
/// N-way prefix caching is not reachable from here. Two conversations would
/// need two resident sequences (`LlamaSessionConfig::max_sequences > 1` plus a
/// slot table), and a partial rewind is not an escape hatch either: the 48
/// GatedDeltaNet layers carry a recurrent state that is only defined at the
/// position the session is standing on, so "rewind to the common prefix" has
/// no state to rewind to. Running two `LlamaSession`s instead is worse — each
/// owns its own device copy of the 16 GB arena. That is why this stayed a
/// one-entry cache and why the continuous-batching lane subsumes it.
///
/// More conversations are kept beside it by copying the live state out of
/// the session before another conversation resets it ([`KeptPrefixes`]),
/// which the single-stream state allows; the live entry stays this one.
///
/// So what this type adds is not more cache: it is knowing, and saying, what
/// the single entry costs. Every miss is classified and the interleave share
/// is accumulated, which turns "two chats re-prefill each other" from a
/// modelled ~2.6 s/turn into a measured number from production traffic.
#[derive(Default)]
#[cfg_attr(not(feature = "llm"), allow(dead_code))]
pub(crate) struct PrefixCache {
    /// The prefilled prompt and generated reply held in the resident KV.
    committed: PromptKey,
    /// Whose it is. `None` when the KV holds nothing usable.
    live: Option<PrefixOwner>,
    /// Conversations served since the worker started, most recent first, so a
    /// miss can be told apart from a cold start. Bounded: this is a classifier,
    /// not a cache.
    seen: std::collections::VecDeque<PrefixOwner>,
    stats: PrefixStats,
}

#[derive(Default, Debug, Clone, Copy)]
#[cfg_attr(not(feature = "llm"), allow(dead_code))]
pub(crate) struct PrefixStats {
    pub hits: u64,
    /// Turns that resumed a kept state ([`PrefixOutcome::Restored`]).
    pub restored: u64,
    pub cold: u64,
    pub interleaved: u64,
    /// Tokens re-prefilled purely because another conversation took the KV.
    pub interleaved_tokens: u64,
    pub interleaved_millis: u64,
}

#[cfg_attr(not(feature = "llm"), allow(dead_code))]
impl PrefixCache {
    /// How many conversations to remember for miss classification. Larger than
    /// any plausible number of chats sharing one box, small enough to stay a
    /// linear scan.
    const SEEN_MAX: usize = 32;

    /// Classify this job against the resident prefix. A hit is "the new
    /// prompt strictly extends the committed one, for the same owner": the
    /// resident KV is then the prompt's own prefix, and prefilling the
    /// non-empty delta gives the first token the logits of the prompt's own
    /// last token. A resend of exactly the committed prompt is no hit: the
    /// logits a decode leaves behind need not be the last token's (a
    /// speculative round leaves a synthetic row).
    pub(crate) fn classify(&self, owner: &PrefixOwner, prompt: &PromptKey) -> PrefixOutcome {
        if self.live().is_some_and(|(live, held)| live.shares_with(owner) && prompt.extends(held)) {
            PrefixOutcome::Hit
        } else if self.seen.contains(owner) {
            PrefixOutcome::Interleaved
        } else {
            PrefixOutcome::Cold
        }
    }

    /// Record what the job actually cost. `tokens`/`elapsed` are the re-prefill
    /// the miss forced; on a hit they are the delta, which is real work.
    pub(crate) fn record(
        &mut self,
        outcome: PrefixOutcome,
        owner: &PrefixOwner,
        tokens: usize,
        elapsed: std::time::Duration,
    ) {
        match outcome {
            PrefixOutcome::Hit => self.stats.hits += 1,
            PrefixOutcome::Restored => self.stats.restored += 1,
            PrefixOutcome::Cold => self.stats.cold += 1,
            PrefixOutcome::Interleaved => {
                self.stats.interleaved += 1;
                self.stats.interleaved_tokens += tokens as u64;
                self.stats.interleaved_millis += elapsed.as_millis() as u64;
            }
        }
        self.seen.retain(|seen| seen != owner);
        self.seen.push_front(owner.clone());
        self.seen.truncate(Self::SEEN_MAX);
    }

    /// The KV is about to change, or holds nothing usable. A turn calls this
    /// before it touches the session and commits only when it is complete, so
    /// one that fails or is cancelled leaves nothing to continue.
    pub(crate) fn invalidate(&mut self) {
        self.committed = PromptKey::default();
        self.live = None;
    }

    /// The KV now corresponds exactly to `held`, for `owner`.
    pub(crate) fn commit(&mut self, owner: &PrefixOwner, held: PromptKey) {
        self.committed = held;
        self.live = Some(owner.clone());
    }

    pub(crate) fn committed(&self) -> &PromptKey {
        &self.committed
    }

    /// Whose the live KV is and what it holds, when it holds something.
    pub(crate) fn live(&self) -> Option<(&PrefixOwner, &PromptKey)> {
        self.live.as_ref().filter(|_| !self.committed.ids.is_empty()).map(|owner| (owner, &self.committed))
    }

    pub(crate) fn stats(&self) -> PrefixStats {
        self.stats
    }

    /// One honest line about what the single-entry cache is costing. Empty
    /// until an interleave has actually happened.
    pub(crate) fn waste_report(&self) -> String {
        let s = self.stats;
        if s.interleaved == 0 {
            return String::new();
        }
        format!(
            "interleave waste so far: {} turns, {} tok, {:.1}s re-prefilled because another \
             conversation held the only resident KV",
            s.interleaved,
            s.interleaved_tokens,
            s.interleaved_millis as f64 / 1000.0,
        )
    }
}

/// Conversations' KV states kept beside the live one, so a conversation that
/// another job interrupted resumes where it was instead of prefilling again.
///
/// The session holds one live KV, and a job of another conversation used to
/// throw it out: the spoken-input gate's job between two turns of a chat, say,
/// made every chat turn re-prefill its whole history. Before such a job resets
/// the session, the live state is copied out (`LlamaSession::save_state`: the
/// attention KV rows of its tokens, the recurrent rows and the draft head's
/// carry, into host memory), and a later job whose prompt extends a kept one
/// gets that state back (`restore_state`) and prefills only its delta.
///
/// Only a conversation that comes back is kept: its job named one
/// (`chat_session`). A job that names none (the gate, a prompt expansion) is
/// asked once, and keeping it would only push a conversation out.
///
/// Kept by [`PromptKey`], least recently used dropped beyond [`Self::SLOTS`].
/// A slot costs its state's bytes in host memory, logged as it is kept: the
/// recurrent rows are a fixed part, the attention rows grow with the tokens.
/// Generic over the state so the bookkeeping is tested without a model.
pub(crate) struct KeptPrefixes<S> {
    /// Most recently kept or used first.
    slots: std::collections::VecDeque<Kept<S>>,
    /// The live state's job named a conversation, so it is worth keeping.
    live_returns: bool,
}

#[cfg_attr(not(feature = "llm"), allow(dead_code))]
pub(crate) struct Kept<S> {
    pub(crate) owner: PrefixOwner,
    /// What the state holds, as [`PrefixCache`] committed it.
    pub(crate) held: PromptKey,
    pub(crate) state: S,
    /// Host bytes the state holds.
    pub(crate) bytes: usize,
}

impl<S> Default for KeptPrefixes<S> {
    fn default() -> Self {
        Self { slots: std::collections::VecDeque::new(), live_returns: false }
    }
}

#[cfg_attr(not(feature = "llm"), allow(dead_code))]
impl<S> KeptPrefixes<S> {
    /// States kept beside the live one: a chat's while a gate or another job
    /// runs, and one more conversation's. Dropping one only costs its
    /// conversation a prefill.
    pub(crate) const SLOTS: usize = 2;

    /// Takes out the kept state this prompt strictly extends: the same owner's,
    /// and the longest such one. As for a live hit, a resend of exactly the
    /// kept prompt resumes nothing.
    pub(crate) fn take(&mut self, owner: &PrefixOwner, prompt: &PromptKey) -> Option<Kept<S>> {
        let at = self
            .slots
            .iter()
            .enumerate()
            .filter(|(_, kept)| kept.owner.shares_with(owner) && prompt.extends(&kept.held))
            .max_by_key(|(_, kept)| kept.held.ids.len())
            .map(|(at, _)| at)?;
        self.slots.remove(at)
    }

    /// Keeps a state as the most recent one; returns those dropped beyond
    /// [`Self::SLOTS`], least recently used first. A kept prompt the new one
    /// extends is stale (its conversation has moved on) and goes too.
    pub(crate) fn keep(&mut self, kept: Kept<S>) -> Vec<Kept<S>> {
        let mut dropped = Vec::new();
        let mut at = 0;
        while at < self.slots.len() {
            let old = &self.slots[at];
            if old.owner.shares_with(&kept.owner) && (kept.held == old.held || kept.held.extends(&old.held)) {
                dropped.extend(self.slots.remove(at));
            } else {
                at += 1;
            }
        }
        self.slots.push_front(kept);
        while self.slots.len() > Self::SLOTS {
            dropped.extend(self.slots.pop_back());
        }
        dropped
    }

    pub(crate) fn len(&self) -> usize {
        self.slots.len()
    }

    /// Whether the job that leaves the live state named a conversation.
    pub(crate) fn set_live_returns(&mut self, returns: bool) {
        self.live_returns = returns;
    }

    pub(crate) fn live_returns(&self) -> bool {
        self.live_returns
    }

    pub(crate) fn bytes(&self) -> usize {
        self.slots.iter().map(|kept| kept.bytes).sum()
    }

    /// For a prompt that extends none of them: how far it agrees with a kept
    /// one of its own conversation (tokens in common, the kept length).
    /// A conversation whose prompt keeps differing from its kept one loses
    /// every resume, and this says where.
    pub(crate) fn diverged(&self, owner: &PrefixOwner, prompt: &PromptKey) -> Option<(usize, usize)> {
        self.slots
            .iter()
            .filter(|kept| kept.owner == *owner)
            .map(|kept| (kept.held.common(prompt), kept.held.ids.len()))
            .max()
    }
}

fn parse_prefill_counts(stage: &str) -> Option<(f64, f64)> {
    // "prefill 32/256 tok" or "kv reuse 8/8 tok"
    let mut nums = stage
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|p| p.parse::<f64>().ok());
    let done = nums.next()?;
    let total = nums.next()?;
    Some((done, total))
}

/// The embedded default system prompt for a target domain.
pub fn default_system_prompt(target_domain: &str) -> &'static str {
    match target_domain {
        "image" => PROMPT_IMAGE,
        "video" => PROMPT_VIDEO,
        "mesh" => PROMPT_MESH,
        // The character chain: the mesh will be auto-rigged + animated, so
        // the expansion must ask for a full-body A-pose humanoid, not the
        // mesh template's product-shot object.
        "rig" => PROMPT_RIG,
        "audio" => PROMPT_AUDIO,
        "music" => PROMPT_MUSIC,
        "music_loop" => PROMPT_MUSIC_LOOP,
        _ => PROMPT_GENERIC,
    }
}

/// The system prompt for a target domain, preferring an override file at
/// `<prompts_dir>/expand_<domain>.txt` when one exists.
pub fn system_prompt_for(target_domain: &str, prompts_dir: Option<&Path>) -> String {
    if let Some(dir) = prompts_dir {
        // Domain names come from the request; only look up sane ones.
        if target_domain
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            let path = dir.join(format!("expand_{target_domain}.txt"));
            if let Ok(text) = std::fs::read_to_string(&path) {
                if !text.trim().is_empty() {
                    return text;
                }
            }
        }
    }
    default_system_prompt(target_domain).to_string()
}

// ---------------------------------------------------------------------------
// Prompt assembly (pure, unit-tested)
// ---------------------------------------------------------------------------

/// Apply model defaults before the generic request parser renders chat.
/// Mistral carries effort in its settings. For Qwen, absent and
/// `thinking: Some(true)` (without an explicit `reasoning_effort`) leave every
/// existing prompt byte unchanged; `thinking: Some(false)` or
/// `reasoning_effort: Some(Off)` adds Qwen's `/no_think` convention, while
/// `Low`/`High`/`XHigh` append the corresponding reasoning-effort instruction.
pub(crate) fn apply_chat_thinking_control(
    request: &mut crate::protocol::GenerateRequestJson,
) {
    if ChatFormat::for_model(&request.model) == ChatFormat::MistralV15 {
        request.temperature.get_or_insert(1.0);
        return;
    }
    if ChatFormat::for_model(&request.model) == ChatFormat::Gemma4 {
        // Its thinking is part of the turn format, not a line of instructions.
        return;
    }
    if !(request.domain.as_deref() == Some("chat")
        || request
            .chat_messages
            .as_ref()
            .is_some_and(|messages| !messages.is_empty()))
    {
        return;
    }
    apply_reasoning_control(
        &mut request.chat_system,
        request.thinking,
        request.reasoning_effort,
    );
}

pub(crate) fn apply_reasoning_control(
    system: &mut Option<String>,
    thinking: Option<bool>,
    reasoning_effort: Option<crate::protocol::ReasoningEffort>,
) {
    match reasoning_effort {
        Some(crate::protocol::ReasoningEffort::Off) => disable_thinking(system),
        Some(effort) => {
            if let Some(line) = effort.system_instruction() {
                append_system_line(system, line);
            }
        }
        None if thinking == Some(false) => disable_thinking(system),
        None => {}
    }
}

fn disable_thinking(system: &mut Option<String>) {
    let system = system.get_or_insert_with(String::new);
    if system.trim_end().ends_with("/no_think") {
        return;
    }
    if !system.is_empty() && !system.ends_with('\n') {
        system.push('\n');
    }
    system.push_str("/no_think");
}

fn append_system_line(system: &mut Option<String>, line: &str) {
    let system = system.get_or_insert_with(String::new);
    if system.contains(line) {
        return;
    }
    if !system.is_empty() && !system.ends_with('\n') {
        system.push('\n');
    }
    system.push_str(line);
}

pub(crate) use crate::protocol::requested_tokens;

fn generation_budget(model: &str, requested: u32, chat: bool) -> u32 {
    if crate::protocol::model_uses_open_think(model) {
        requested.max(if chat { 128 } else { 512 })
    } else {
        requested
    }
}

pub(crate) const DECODE_RESERVE: usize = 512;

/// Marks a refusal that leaves the session as it was (a request error).
#[cfg_attr(not(any(feature = "llm", test)), allow(dead_code))]
pub(crate) const TOO_LONG: &str = "context overflow:";

/// `Some(message)` when `prompt` tokens plus `reserve` for the answer do
/// not fit `max_context`.
#[cfg_attr(not(any(feature = "llm", test)), allow(dead_code))]
pub(crate) fn overflow_message(prompt: usize, reserve: usize, max_context: usize) -> Option<String> {
    (!fits_window(prompt, reserve, max_context)).then(|| {
        format!(
            "{TOO_LONG} the prompt is {prompt} tokens and the answer needs {reserve} more, \
             but this node's context is {max_context} tokens (shorten the conversation, or \
             POST /llm/context to raise it)"
        )
    })
}

#[cfg_attr(not(any(feature = "llm", test)), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ReplyBudget {
    pub(crate) max_new: usize,
    pub(crate) capped_by_context: bool,
}

#[cfg_attr(not(any(feature = "llm", test)), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DecodeStop {
    StopToken,
    MaxNew,
    Exhausted,
}

#[cfg_attr(not(any(feature = "llm", test)), allow(dead_code))]
pub(crate) fn plan_reply_budget(prompt_tokens: usize, requested_max_tokens: u32, window: usize) -> Result<ReplyBudget, String> {
    let requested = requested_max_tokens.max(1);
    if let Some(error) = overflow_message(prompt_tokens, answer_reserve(requested), window) {
        return Err(error);
    }
    let room = window - prompt_tokens;
    Ok(ReplyBudget { max_new: room.min(requested as usize), capped_by_context: room < requested as usize })
}

#[cfg_attr(not(any(feature = "llm", test)), allow(dead_code))]
pub(crate) fn finish_reply(prompt_tokens: usize, generated: usize, budget: ReplyBudget, window: usize, stop: DecodeStop) -> Result<(), String> {
    if stop == DecodeStop::Exhausted || (stop == DecodeStop::MaxNew && budget.capped_by_context) {
        let used = prompt_tokens.saturating_add(generated);
        let more = window.saturating_sub(used).saturating_add(1).max(DECODE_RESERVE);
        return Err(overflow_message(used, more, window).expect("exhaustion always exceeds the window"));
    }
    Ok(())
}

#[cfg(test)]
mod reply_tests {
    use super::*;
    use crate::talk::overflow_counts;

    #[test]
    fn explicit_context_override_returns_none_when_unset_and_prefers_runtime_over_env() {
        assert_eq!(context_override(None, None), None);
        assert_eq!(context_override(Some(65_536), Some("32768")), Some(65_536));
        assert_eq!(context_override(None, Some("32768")), Some(32_768));
    }

    #[test]
    fn overflow_message_reports_fitted_window_and_does_not_name_32k() {
        let msg = overflow_message(120_000, DECODE_RESERVE, 114_688).unwrap();
        assert!(msg.contains("120000") && msg.contains("512") && msg.contains("114688"));
        assert_eq!(overflow_counts(&msg), Some((120_512, 114_688)));
    }

    #[test]
    fn long_session_never_silently_starves_the_reply() {
        let window = 4096;
        let full = ReplyBudget { max_new: 512, capped_by_context: false };
        for prompt in (512..=3584).step_by(512) {
            assert_eq!(plan_reply_budget(prompt, 512, window), Ok(full));
        }
        let capped = plan_reply_budget(3584, u32::MAX, window).unwrap();
        assert_eq!(capped, ReplyBudget { capped_by_context: true, ..full });
        for request in [512, u32::MAX] {
            let msg = plan_reply_budget(3585, request, window).unwrap_err();
            assert!(msg.starts_with(TOO_LONG));
            assert_eq!(overflow_counts(&msg), Some((4097, window)));
        }
        for request in [1, 512] {
            assert!(plan_reply_budget(window, request, window).unwrap_err().starts_with(TOO_LONG));
        }
        let budget = plan_reply_budget(3000, u32::MAX, window).unwrap();
        assert_eq!(budget, ReplyBudget { max_new: 1096, capped_by_context: true });
        assert_eq!(finish_reply(3000, 400, budget, window, DecodeStop::StopToken), Ok(()));
        let msg = finish_reply(3000, 1096, budget, window, DecodeStop::MaxNew).unwrap_err();
        assert_eq!(overflow_counts(&msg), Some((4608, window)));
        let bounded = plan_reply_budget(3000, 512, window).unwrap();
        assert_eq!(finish_reply(3000, 512, bounded, window, DecodeStop::MaxNew), Ok(()));
        for b in [bounded, budget] {
            let msg = finish_reply(3000, 200, b, window, DecodeStop::Exhausted).unwrap_err();
            assert!(msg.starts_with(TOO_LONG));
            assert!(overflow_counts(&msg).is_some_and(|(need, max)| max == window && need > max));
        }
    }
}

fn fits_window(prompt: usize, reserve: usize, window: usize) -> bool {
    prompt.checked_add(reserve).is_some_and(|n| n <= window)
}

fn answer_reserve(budget: u32) -> usize {
    (budget as usize).min(DECODE_RESERVE)
}

#[cfg(feature = "llm")]
fn tokenize_run(
    vocab: &makepad_ai_llm::LlamaVocab,
    text: &str,
    add_special: bool,
    last: bool,
) -> Result<Vec<i32>, String> {
    let mut tokens = vocab.tokenize(text, add_special, true).map_err(|e| format!("tokenize: {e:?}"))?;
    if last && tokens.last().copied() == vocab.eos_token_id() {
        tokens.pop();
    }
    Ok(tokens)
}

/// One expansion request handed to the generator. The seed differs per variant.
#[derive(Clone, Debug)]
pub struct ExpandJob {
    /// Full rendered prompt. After generation the KV holds this and the raw reply.
    pub prompt_text: String,
    pub tail_text: String,
    pub max_tokens: u32,
    pub temperature: f32,
    pub seed: u64,
    /// KV-reuse domain: `"chat"` or `"expand:<target_domain>"`. Jobs of
    /// different kinds never continue each other's committed prefix — the
    /// ChatML systems differ, so a prefix match would be meaningless and a
    /// stale one is the expand→chat contamination path.
    pub kind: String,
    /// Conversation identity for lane stickiness (wire `chat_session`).
    /// Empty = legacy client; the lane identity then falls back to `kind`,
    /// which serializes every conversation onto one lane identity.
    pub session: String,
    /// Pictures the prompt's image markers name (chat turns only).
    pub images: Vec<crate::backend::ChatImage>,
}

/// The full Qwen ChatML prompt for one expansion. `think_prefill` is the
/// assistant-turn opener: Qwen3/3.6 close an empty think block so the
/// answer starts immediately; Qwen3.8 must leave `<think>` open.
pub fn build_prompt(system: &str, params: &GenerateParams) -> String {
    build_prompt_with_think(system, params, crate::protocol::CHAT_THINK_PREFILL)
}

pub fn build_prompt_with_think(
    system: &str,
    params: &GenerateParams,
    think_prefill: &str,
) -> String {
    let mut out = String::with_capacity(system.len() + params.prompt.len() + 256);
    out.push_str("<|im_start|>system\n");
    out.push_str(system.trim_end());
    out.push_str("<|im_end|>\n<|im_start|>user\n");
    out.push_str("Target domain: ");
    out.push_str(&params.target_domain);
    out.push('\n');
    if !params.identity_anchor.trim().is_empty() {
        out.push_str("Identity anchor (repeat this exact text verbatim in the answer): ");
        out.push_str(params.identity_anchor.trim());
        out.push('\n');
    }
    if !params.style.trim().is_empty() {
        out.push_str("Style direction: ");
        out.push_str(params.style.trim());
        out.push('\n');
    }
    out.push_str("Intent: ");
    out.push_str(params.prompt.trim());
    out.push_str("<|im_end|>\n<|im_start|>assistant\n");
    out.push_str(think_prefill);
    out
}

/// Strips artifacts a chat model may add around the expansion: a thinking
/// block (the prefill disables it, but be tolerant), surrounding quotes, and
/// whitespace.
pub fn clean_expansion(text: &str) -> String {
    clean_expansion_for(ChatFormat::ChatMl, text)
}

fn clean_expansion_for(format: ChatFormat, text: &str) -> String {
    #[cfg(feature = "llm")]
    if format == ChatFormat::Gemma4 {
        // It reasons only when asked, in front of its answer. A tag anywhere
        // else is part of what it wrote.
        let thought = text.trim_start().strip_prefix("<think>").and_then(|text| text.split_once("</think>"));
        let answer = thought.map_or(text, |(_, answer)| answer).trim();
        return last_quoted_paragraph(answer).unwrap_or_else(|| strip_wrapping_quotes(answer));
    }
    let (_, close) = format.think_tags();
    let after_think = text.rsplit(close).next().unwrap_or(text).trim();
    if text.contains(close) && !after_think.is_empty() {
        return strip_wrapping_quotes(after_think);
    }
    // Qwen3.8 often spends the whole decode inside <think> and drafts the
    // prompt in quotes. Prefer the last long quoted paragraph over the
    // reasoning dump so Flux/H3/Trellis get an actual prompt.
    if let Some(quoted) = last_quoted_paragraph(text) {
        return quoted;
    }
    strip_wrapping_quotes(after_think)
}

fn strip_wrapping_quotes(text: &str) -> String {
    text.strip_prefix('"')
        .and_then(|t| t.strip_suffix('"'))
        .unwrap_or(text)
        .trim()
        .to_string()
}

fn last_quoted_paragraph(text: &str) -> Option<String> {
    let mut best: Option<String> = None;
    let mut rest = text;
    while let Some(start) = rest.find('"') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('"') else {
            break;
        };
        let chunk = after[..end].trim();
        if chunk.split_whitespace().count() >= 20 {
            best = Some(chunk.to_string());
        }
        rest = &after[end + 1..];
    }
    best
}

#[derive(SerJson)]
struct VariantsJson {
    model: String,
    target_domain: String,
    intent: String,
    variants: Vec<String>,
}

// ---------------------------------------------------------------------------
// The backend
// ---------------------------------------------------------------------------

/// Pluggable generation: the real path runs a `LlamaSession` on a worker
/// thread; tests plug in a closure.
pub type GenerateFn = Box<dyn FnMut(&ExpandJob) -> Result<String, AssetAiError> + Send>;

enum Generator {
    /// Test/CI path: canned generation, no model files.
    Stub(GenerateFn),
    /// Real path: worker spawned in `ensure_loaded` once the GGUF is cached.
    #[cfg(feature = "llm")]
    Llama(Option<llama_worker::LlamaWorker>),
}

pub struct LlmBackend {
    model_id: String,
    generator: Generator,
    /// `<cache_dir>/prompts`, once `ensure_loaded` has seen the cache dir.
    prompts_dir: Option<PathBuf>,
    /// GGUF path resolved by `ensure_loaded` (real path only).
    #[cfg_attr(not(feature = "llm"), allow(dead_code))]
    gguf_path: Option<PathBuf>,
    #[cfg_attr(not(feature = "llm"), allow(dead_code))]
    loaded_generation: u64,
}

impl LlmBackend {
    /// Test/CI constructor: generation is the given closure, no files needed.
    pub fn with_stub(model_id: &str, generate: GenerateFn) -> Self {
        Self {
            model_id: model_id.to_string(),
            generator: Generator::Stub(generate),
            prompts_dir: None,
            gguf_path: None,
            loaded_generation: 0,
        }
    }

    /// Real constructor used by `create_backend`; the session spawns on the
    /// first `ensure_loaded` (which may download the GGUF).
    #[cfg(feature = "llm")]
    pub fn new_llama(model_id: &str) -> Self {
        Self {
            model_id: model_id.to_string(),
            generator: Generator::Llama(None),
            prompts_dir: None,
            gguf_path: None,
            loaded_generation: 0,
        }
    }

}

/// Runs one expansion; `on_token(k, max)` fires per decode chunk, `on_text`
/// receives prefix-stable full-text snapshots (real path only) and `cancel` is
/// checked between chunks.
///
/// Takes the generator rather than the backend so the caller can hold `&mut`
/// on one field instead of the whole struct.
fn expand_with(
    generator: &mut Generator,
    job: &ExpandJob,
    cancel: &CancelToken,
    on_token: &mut dyn FnMut(u32, u32),
    on_stage: &mut dyn FnMut(&str),
    on_text: &mut dyn FnMut(&str),
) -> Result<String, AssetAiError> {
    match generator {
        Generator::Stub(generate) => {
            cancel.check()?;
            let _ = (&on_token, &on_stage, &on_text);
            generate(job)
        }
        #[cfg(feature = "llm")]
        Generator::Llama(worker) => {
            let worker = worker.as_ref().ok_or_else(|| {
                AssetAiError::Backend("llm backend used before ensure_loaded".to_string())
            })?;
            expand_through(worker, job, cancel, on_token, on_stage, on_text, &mut |_| {})
        }
    }
}

/// The worker call itself, shared by the `&mut self` path and the concurrent
/// handle. `&LlamaWorker` is all it needs: the session lives on its own thread
/// and this only posts to it.
#[cfg(feature = "llm")]
fn expand_through(
    worker: &llama_worker::LlamaWorker,
    job: &ExpandJob,
    cancel: &CancelToken,
    on_token: &mut dyn FnMut(u32, u32),
    on_stage: &mut dyn FnMut(&str),
    on_text: &mut dyn FnMut(&str),
    on_serving: crate::backend::ServingSink,
) -> Result<String, AssetAiError> {
    worker
        .expand(job.clone(), cancel.clone(), on_token, on_stage, on_text, on_serving)
        .map_err(|e| {
            if e == "cancelled" {
                AssetAiError::Cancelled
            } else if e.starts_with(TOO_LONG)
                || e.contains("session context overflow")
            {
                // The session refuses a token past its context before it
                // writes it; the next job resets it. A request error.
                AssetAiError::Params(e)
            } else if e.starts_with(gemma4_chat::UNPAIRED) || e.starts_with(gemma4_chat::UNREADABLE_TOOLS) {
                AssetAiError::Params(e)
            } else {
                AssetAiError::Backend(format!("llm: {e}"))
            }
        })
}

/// Drops the chat session and waits until its device memory is free.
#[cfg(feature = "llm")]
fn close_worker(worker: &mut Option<llama_worker::LlamaWorker>) {
    if let Some(w) = worker.take() {
        w.close();
    }
}

impl ContentBackend for LlmBackend {
    fn model_id(&self) -> &str {
        &self.model_id
    }

    fn ensure_loaded(&mut self, ctx: &mut BackendCtx) -> Result<(), AssetAiError> {
        self.prompts_dir = Some(ctx.cache_dir.join("prompts"));
        match &mut self.generator {
            Generator::Stub(_) => Ok(()),
            #[cfg(feature = "llm")]
            Generator::Llama(worker) => {
                ctx.ensure_files()?;
                let gguf = ctx.path_by_role("llm-gguf")?;
                // The model's own vision tower, when the registry pairs one
                // with it: chat turns may then carry pictures.
                let mmproj = match ctx.spec.file_by_role("mmproj") {
                    // Fetched when a turn first carries a picture: the session looks for it then.
                    Some(file) if ctx.spec.fetched_on_demand(file) => Some(file.dest_path(ctx.cache_dir)),
                    Some(_) => Some(ctx.path_by_role("mmproj")?),
                    None => None,
                };
                use crate::gpu_yield::{self, LlmMemory};
                if worker.is_some() && (self.loaded_generation != crate::llm_context::generation() || self.gguf_path.as_deref() != Some(gguf.as_path())) {
                    (ctx.progress)("rebuilding the session", 0.05);
                    close_worker(worker);
                    crate::control::set_model_mb(&self.model_id, None);
                    crate::llm_context::set_loaded(0);
                    crate::llm_context::set_kv_loaded(None);
                }
                if worker.is_none() {
                    let generation = crate::llm_context::generation();
                    let model = makepad_ai_llm::LlamaModel::load(&gguf)
                        .map_err(|e| AssetAiError::Backend(format!("load llm header: {e}")))?;
                    let load_cfg = llama_worker::LoadPlanConfig::snapshot()
                        .for_format(ChatFormat::for_architecture(&model.architecture));
                    let kv_wanted = load_cfg.kv;
                    let lanes = load_cfg.lanes;
                    let plan = model.plan_session_memory(load_cfg.session)
                        .map_err(|e| AssetAiError::Backend(format!("plan llm memory: {e}")))?;
                    let cold = LlmMemory::from_plan(self.model_id.clone(), kv_wanted.slug().into(), &plan);
                    gpu_yield::note_llm_plan(cold.clone());
                    let memory = gpu_yield::llm_memory_for(&self.model_id, kv_wanted.slug(), lanes)
                        .filter(|m| m.measured).unwrap_or(cold);
                    let gpu = crate::gpu::query_gpu();
                    let free_before = gpu.vram_free_mb;
                    let explicit = explicit_context_override();
                    let mut decision = gpu_yield::fit_context_detailed(&memory, free_before,
                        gpu_yield::effective_reserve_mb(gpu.unified), gpu.unified, explicit, crate::llm_context::MIN_CONTEXT)
                        .map_err(AssetAiError::Unavailable)?;
                    let upper = explicit.unwrap_or(decision.model_max).min(decision.model_max);
                    let settled = gpu_yield::settle_ceiling_detailed(decision.chosen, upper);
                    let wanted = settled.window;
                    decision.chosen = wanted;
                    if let Some(source) = settled.source {
                        decision.source = source;
                    }
                    gpu_yield::emit_log(&decision.log_line());
                    let gb = std::fs::metadata(&gguf)
                        .map(|m| m.len() as f64 / 1e9)
                        .unwrap_or(0.0);
                    (ctx.progress)(&format!("load llm gguf ({gb:.1}GB, context {wanted})"), 0.1);
                    // Loads weights on the worker thread; blocks until the
                    // session reports in so load errors surface here.
                    let spawned = llama_worker::LlamaWorker::spawn(
                        model, load_cfg.for_context(wanted), mmproj, self.model_id.clone(),
                        ctx.progress,
                    )
                    .map_err(|e| AssetAiError::Backend(format!("llm load: {e}")))?;
                    let actual = spawned.max_context();
                    if let Some(m) = spawned.memory() {
                        let mb = |b: usize| (b as u64).div_ceil(1 << 20);
                        let after = crate::residency::fresh_free_mb();
                        let load_cost_mb = free_before.zip(after).map(|(b, a)| b.saturating_sub(a));
                        let recorded = gpu_yield::note_llm_memory(LlmMemory {
                            model: self.model_id.clone(),
                            context: actual, model_max_context: m.model_max_context, lanes, measured: true,
                            mask_bytes_per_token: m.mask_bytes_per_token as u64,
                            kv: kv_wanted.slug().to_string(),
                            weights_mb: mb(m.weights),
                            kv_mb: mb(m.attention_kv),
                            kv_bytes_per_token: m.attention_kv_per_token as u64,
                            state_mb: mb(m.state),
                            activations_mb: mb(m.activations),
                            runtime_scratch_mb: mb(m.runtime_scratch),
                            load_cost_mb,
                        });
                        crate::control::set_model_mb(&self.model_id, recorded.load_cost_mb.or_else(|| Some(recorded.accounted_mb())));
                    }
                    *worker = Some(spawned);
                    self.gguf_path = Some(gguf);
                    self.loaded_generation = generation;
                    crate::llm_context::set_loaded(actual);
                    crate::llm_context::set_kv_loaded(Some(kv_wanted));
                    (ctx.progress)("llm session ready", 0.9);
                }
                Ok(())
            }
        }
    }

    fn is_resident(&self) -> bool {
        match &self.generator {
            #[cfg(feature = "llm")]
            Generator::Llama(worker) => worker.is_some(),
            _ => false,
        }
    }

    fn unload(&mut self) -> Result<(), AssetAiError> {
        match &mut self.generator {
            #[cfg(feature = "llm")]
            Generator::Llama(worker) => {
                // Closing the worker ends the session thread; weights unmap
                // there, and this returns once they have. Next ensure_loaded
                // respawns.
                close_worker(worker);
                crate::control::set_model_mb(&self.model_id, None);
                self.gguf_path = None;
                crate::llm_context::set_loaded(0);
                crate::llm_context::set_kv_loaded(None);
            }
            _ => {}
        }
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
        let model_id = self.model_id.clone();
        let prompts_dir = self.prompts_dir.clone();
        let generator = &mut self.generator;
        let format = match generator {
            #[cfg(feature = "llm")]
            Generator::Llama(Some(worker)) => worker.format,
            _ => ChatFormat::for_model(&model_id),
        };
        llm_generate_streamed(
            &model_id,
            format,
            prompts_dir.as_deref(),
            &mut |job, cancel, on_token, on_stage, on_text| {
                expand_with(generator, job, cancel, on_token, on_stage, on_text)
            },
            params,
            progress,
            on_text,
            cancel,
        )
    }

    /// A resident LLM can serve several turns at once — that is the whole
    /// point of the lane session — so it hands out a handle and lets the
    /// caller drop the backend registry lock before generating.
    ///
    /// Only when the worker is actually up. Before `ensure_loaded` there is
    /// nothing to talk to, and a handle that answers "used before
    /// ensure_loaded" to every turn would be worse than admitting there is no
    /// concurrent path yet.
    ///
    /// The stub generator deliberately gets none: it is an `FnMut` owned by
    /// one backend object, and pretending otherwise would make a test path
    /// claim a concurrency the real one has to honour.
    #[cfg(feature = "llm")]
    fn concurrent(&self) -> Option<Box<dyn crate::backend::ConcurrentBackend>> {
        match &self.generator {
            Generator::Llama(Some(worker)) => Some(Box::new(LlmConcurrent {
                model_id: self.model_id.clone(),
                prompts_dir: self.prompts_dir.clone(),
                worker: worker.clone(),
            })),
            _ => None,
        }
    }
}

/// One turn's view of a resident LLM: everything `llm_generate_streamed` needs
/// and nothing that has to be locked.
///
/// Cloned per caller rather than shared, because the channel to the session
/// thread is `Send` but not `Sync`.
#[cfg(feature = "llm")]
struct LlmConcurrent {
    model_id: String,
    prompts_dir: Option<PathBuf>,
    worker: llama_worker::LlamaWorker,
}

#[cfg(feature = "llm")]
impl crate::backend::ConcurrentBackend for LlmConcurrent {
    fn generate_streamed(
        &self,
        params: &GenerateParams,
        progress: ProgressSink,
        on_text: &mut dyn FnMut(&str),
        serving: crate::backend::ServingSink,
        cancel: &CancelToken,
    ) -> Result<Vec<ArtifactData>, AssetAiError> {
        let serving = std::cell::RefCell::new(serving);
        llm_generate_streamed(
            &self.model_id,
            self.worker.format,
            self.prompts_dir.as_deref(),
            &mut |job, cancel, on_token, on_stage, on_text| {
                expand_through(
                    &self.worker,
                    job,
                    cancel,
                    on_token,
                    on_stage,
                    on_text,
                    &mut |update| (serving.borrow_mut())(update),
                )
            },
            params,
            progress,
            on_text,
            cancel,
        )
    }
}

/// The LLM generation body, free of `self`.
///
/// Extracted so the two entry points cannot drift: `LlmBackend` runs it
/// through `&mut self` (the stub generator needs that), and the concurrent
/// handle runs it through a cloned worker channel with no lock held. Both
/// build the same prompt, honour the same think-budget floors, apply the same
/// identity-anchor checks and emit the same artifacts, because it is the same
/// code — a second copy would be one refusal or one floor out of date within a
/// release.
#[allow(clippy::too_many_arguments)]
fn llm_generate_streamed(
    model_id: &str,
    format: ChatFormat,
    prompts_dir: Option<&Path>,
    expand: &mut dyn FnMut(
        &ExpandJob,
        &CancelToken,
        &mut dyn FnMut(u32, u32),
        &mut dyn FnMut(&str),
        &mut dyn FnMut(&str),
    ) -> Result<String, AssetAiError>,
    params: &GenerateParams,
    progress: ProgressSink,
    on_text: &mut dyn FnMut(&str),
    cancel: &CancelToken,
) -> Result<Vec<ArtifactData>, AssetAiError> {
        let is_chat = params.target_domain == "chat";
        if params.prompt.trim().is_empty() {
            return Err(AssetAiError::Backend(if is_chat {
                "llm chat needs a non-empty prompt or chat_messages".to_string()
            } else {
                "llm expander needs a non-empty prompt (the terse asset intent)".to_string()
            }));
        }
        if !is_chat
            && !params.identity_anchor.trim().is_empty()
            && !params
                .prompt
                .to_lowercase()
                .contains(&params.identity_anchor.trim().to_lowercase())
        {
            return Err(AssetAiError::Params(
                "identity_anchor must occur in the terse prompt".to_string(),
            ));
        }
        let prompt_text = if is_chat && !params.chat_messages.is_empty()
            && ChatFormat::for_model(&params.model) != format
        {
            // A custom registry alias can hide the architecture at admission.
            crate::protocol::assemble_chat_prompt_with_think(
                &params.chat_system,
                &params.chat_messages,
                format.generation_control(model_id, params.reasoning_effort),
            )
        } else if is_chat {
            params.prompt.clone()
        } else {
            let system = format!(
                "Target domain: {}.\n\n{}",
                params.target_domain,
                system_prompt_for(&params.target_domain, prompts_dir)
            );
            let mut user = String::new();
            if !params.identity_anchor.trim().is_empty() {
                user.push_str("Identity anchor (repeat this exact text verbatim in the answer): ");
                user.push_str(params.identity_anchor.trim());
                user.push('\n');
            }
            if !params.style.trim().is_empty() {
                user.push_str("Style direction: ");
                user.push_str(params.style.trim());
                user.push('\n');
            }
            user.push_str("Intent: ");
            user.push_str(params.prompt.trim());
            // Expansion needs its answer within the small generation budget.
            // Use the seeded, closed thought; an open chat thought can spend
            // every token reasoning and then fail the identity-anchor check.
            crate::protocol::assemble_chat_prompt_with_think(
                &system,
                &[crate::protocol::ChatMessageJson { images: None,
                    role: "user".to_string(),
                    text: user,
                }],
                match format {
                    ChatFormat::MistralV15 => format.generation_control(model_id, Some(crate::protocol::ReasoningEffort::Low)),
                    ChatFormat::Gemma4 => format.generation_control(model_id, None),
                    ChatFormat::ChatMl => crate::protocol::think_prefill_for_expand(model_id),
                },
            )
        };

        let variants = params.variants.max(1);
        let mut expansions = Vec::with_capacity(variants as usize);
        for index in 0..variants {
            cancel.check()?;
            // Per-variant progress band; token events subdivide it. The
            // prefill (batched, ~1-2s) is the gap before the first token.
            let base = index as f64 / variants as f64;
            let span = 0.93 / variants as f64;
            progress(
                &if variants > 1 {
                    format!("starting (variant {}/{variants})", index + 1)
                } else {
                    "starting".to_string()
                },
                0.02 + base * 0.93,
            );
            let job = ExpandJob {
                prompt_text: prompt_text.clone(),
                // Qwen3.8 leaves <think> open. A 220-token fleet request
                // can spend the whole budget inside the think block; after
                // clean_expansion strips it the expansion is empty and the
                // image/video/mesh pipeline has nothing to feed forward.
                // Chat gets the same treatment at a lower floor: a 32-token
                // chat budget is spent inside the open think and the reply
                // truncates to nothing.
                max_tokens: generation_budget(model_id, params.max_tokens, is_chat),
                tail_text: if is_chat {
                    params.chat_messages.last().map(|m| m.text.clone()).unwrap_or_else(|| params.prompt.clone())
                } else { String::new() },
                // Greedy decode would make every variant identical; sampled
                // variants past the first get a floor temperature.
                temperature: if index == 0 {
                    params.temperature
                } else {
                    params.temperature.max(0.7)
                },
                seed: params.seed.wrapping_add(index as u64),
                kind: if is_chat {
                    "chat".to_string()
                } else {
                    format!("expand:{}", params.target_domain)
                },
                session: params.chat_session.clone(),
                images: if is_chat { params.chat_images.clone() } else { Vec::new() },
            };
            let sink = std::cell::RefCell::new(&mut *progress);
            let mut on_token = |k: u32, max: u32| {
                let u = k as f64 / max.max(1) as f64;
                (sink.borrow_mut())(
                    &format!("decode {k}/{max}"),
                    0.08 + base * 0.93 + span * 0.88 * u,
                );
            };
            let mut on_stage = |stage: &str| {
                let frac = if let Some((done, total)) = parse_prefill_counts(stage) {
                    0.02 + base * 0.93 + span * 0.06 * (done / total.max(1.0))
                } else if stage.starts_with("prefill") {
                    0.03 + base * 0.93
                } else {
                    0.02 + base * 0.93
                };
                (sink.borrow_mut())(stage, frac);
            };
            // Text snapshots stream only for single-variant runs (the chat
            // lane is always one) — interleaved variants would fight over
            // one partial_text slot.
            let mut on_text_variant = |text: &str| {
                if variants == 1 {
                    on_text(text.strip_suffix(format.stop_marker()).unwrap_or(text));
                }
            };
            let mut raw =
                expand(&job, cancel, &mut on_token, &mut on_stage, &mut on_text_variant)?;
            if raw.ends_with(format.stop_marker()) {
                raw.truncate(raw.len() - format.stop_marker().len());
            }
            let text = if is_chat {
                raw
            } else {
                clean_expansion_for(format, &raw)
            };
            if text.is_empty() {
                return Err(AssetAiError::Backend(format!(
                    "llm produced an empty expansion (variant {index})"
                )));
            }
            if !params.identity_anchor.trim().is_empty()
                && !text
                    .to_lowercase()
                    .contains(&params.identity_anchor.trim().to_lowercase())
            {
                return Err(AssetAiError::Backend(format!(
                    "llm expansion dropped identity anchor {:?} (variant {index})",
                    params.identity_anchor.trim()
                )));
            }
            expansions.push(text);
        }
        progress("encode", 0.95);

        let mut artifacts = vec![ArtifactData {
            content_type: "text/plain; charset=utf-8",
            ext: "txt",
            bytes: expansions[0].clone().into_bytes(),
        }];
        if expansions.len() > 1 {
            let json = VariantsJson {
                model: model_id.to_string(),
                target_domain: params.target_domain.clone(),
                intent: params.prompt.clone(),
                variants: expansions,
            };
            artifacts.push(ArtifactData {
                content_type: "application/json",
                ext: "json",
                bytes: json.serialize_json().into_bytes(),
            });
        }
        progress("done", 1.0);
        Ok(artifacts)
}

/// Per-lane context from `MAKEPAD_ASSET_AI_LLM_CONTEXT`, in tokens.
///
/// `None` when unset, so the caller keeps its own default rather than this
/// function inventing one.
pub fn explicit_context_override() -> Option<u32> {
    context_override(crate::llm_context::requested(), std::env::var("MAKEPAD_ASSET_AI_LLM_CONTEXT").ok().as_deref())
}

fn context_override(runtime: Option<u32>, configured: Option<&str>) -> Option<u32> {
    runtime.or_else(|| configured?.trim().parse::<u32>().ok()
        .filter(|n| *n > 0).map(|n| crate::llm_context::clamp(n, None)))
}

/// The KV precision a model of `format` loads with when `wanted` is asked for.
pub(crate) fn kv_for(format: ChatFormat, wanted: crate::llm_context::KvPrecision) -> crate::llm_context::KvPrecision {
    match format {
        ChatFormat::ChatMl => wanted,
        ChatFormat::MistralV15 | ChatFormat::Gemma4 => crate::llm_context::KvPrecision::F16,
    }
}

/// The KV precision and lanes a model loads with: with its id, the key its
/// memory is accounted under.
#[cfg_attr(not(feature = "server"), allow(dead_code))]
pub(crate) fn load_key(model_id: &str) -> (crate::llm_context::KvPrecision, u32) {
    (kv_for(ChatFormat::for_model(model_id), crate::llm_context::kv_wanted()), configured_lane_count().max(1) as u32)
}

#[cfg(feature = "llm")]
pub(crate) fn current_fit_window(model_id: &str) -> Option<u32> {
    let explicit = explicit_context_override();
    let (kv, lanes) = load_key(model_id);
    let Some(memory) = crate::gpu_yield::llm_memory_for(model_id, kv.slug(), lanes) else { return explicit };
    let gpu = crate::gpu::query_gpu();
    crate::gpu_yield::fit_context_detailed(&memory, gpu.vram_free_mb,
        crate::gpu_yield::effective_reserve_mb(gpu.unified), gpu.unified, explicit, crate::llm_context::MIN_CONTEXT)
        .ok().map(|d| d.chosen)
}

/// Tokens held back from a prompt so there is room to answer it.
///
/// A prompt that exactly fills the context leaves nowhere for the reply, and
/// the failure lands at the first decode rather than at admission.
#[cfg_attr(not(feature = "llm"), allow(dead_code))]
pub(crate) const DECODE_HEADROOM: usize = DECODE_RESERVE;

/// Drop the oldest non-system turn from a rendered chat prompt.
///
/// Returns `None` when there is nothing left to drop — the system block and
/// the trailing assistant opener are never candidates. The taught context IS
/// the assistant's instructions, so dropping it would change who the model is
/// rather than what it remembers.
///
/// Works on the rendered text because that is what the worker has. The format
/// is `<|im_start|>role\n...<|im_end|>\n` repeated, ending with an
/// `<|im_start|>assistant\n` opener with no terminator — so the blocks are
/// found by their delimiters and the opener is whatever follows the last one.
#[cfg_attr(not(feature = "llm"), allow(dead_code))]
pub(crate) fn drop_oldest_turn(prompt: &str) -> Option<String> {
    if let Some((header, history)) = mistral_history(prompt) {
        // Drop a complete exchange, including any tool calls and results.
        let next = history.find("</s>[INST]")? + "</s>".len();
        return Some([header, &history[next..]].concat());
    }
    #[cfg(feature = "llm")]
    if prompt.starts_with("<|turn>") {
        return gemma4_chat::drop_oldest_exchange(prompt);
    }
    const START: &str = "<|im_start|>";
    const END: &str = "<|im_end|>\n";
    // The system block is the first, and it stays.
    let first = prompt.find(START)?;
    let after_system = prompt[first..].find(END).map(|at| first + at + END.len())?;
    // The oldest droppable turn starts here.
    let rest = &prompt[after_system..];
    if !rest.starts_with(START) {
        return None;
    }
    let end = rest.find(END)? + END.len();
    // Never drop the trailing opener: it has no terminator, so if this block
    // ran to the end of the prompt there was no complete turn to remove.
    if after_system + end >= prompt.len() {
        return None;
    }
    let mut out = String::with_capacity(prompt.len() - end);
    out.push_str(&prompt[..after_system]);
    out.push_str(&rest[end..]);
    Some(out)
}

/// Chat lanes this box is configured for.
///
/// The service reads it to size the chat admission class and the number of
/// chat workers, so the store, the workers and the session all agree on one
/// number instead of three places computing it. Available without the `llm`
/// feature — a build with no LLM simply has one lane and no chat jobs.
pub fn configured_lane_count() -> usize {
    std::env::var("MAKEPAD_ASSET_AI_LLM_LANES")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(1)
        .clamp(1, 8)
}

/// Repetition mitigation for every turn this box serves, read once per
/// request from `MAKEPAD_ASSET_AI_LLM_{PRESENCE_PENALTY,FREQUENCY_PENALTY,
/// PENALTY_WINDOW}`.
///
/// The serving sampler had none at all, and a Q4 27B at long context on
/// numeric or tabular history enters a self-reinforcing loop that neither
/// temperature nor top-p can end — it runs to `max_tokens` emitting
/// `66.67.68|66|660 / 67.68.69|67|670 ...`, reproduced on .76 over two turns
/// at speculative acceptance 0.91-0.96 against 0.41-0.53 for ordinary prose.
/// Acceptance that high IS the loop: the draft head predicts a repeating
/// sequence almost perfectly.
///
/// The shape is frequency-dominant on purpose. A loop uses the same token ten
/// to thirty times inside a 64-token window and gets crushed; ordinary prose
/// reuses a common word two or three times and is barely touched. Presence
/// hits a word used once exactly as hard as one used twenty times, which is a
/// tax on normal English, so it defaults to 0 and stays a knob.
///
/// One helper rather than two literals, because the lane path and the solo
/// path must sample identically: a box whose answers change depending on
/// whether anyone else was talking is a bug nobody can reproduce.
#[cfg_attr(not(feature = "llm"), allow(dead_code))]
fn sampling_penalties() -> (f32, f32, usize) {
    fn env_f32(key: &str, default: f32) -> f32 {
        // Garbage reads as the default rather than as zero: a typo must not
        // silently switch the mitigation off, which is the failure this whole
        // helper exists to prevent.
        std::env::var(key)
            .ok()
            .and_then(|v| v.trim().parse::<f32>().ok())
            .filter(|value| value.is_finite() && *value >= 0.0)
            .unwrap_or(default)
    }
    (
        env_f32("MAKEPAD_ASSET_AI_LLM_PRESENCE_PENALTY", 0.0),
        env_f32("MAKEPAD_ASSET_AI_LLM_FREQUENCY_PENALTY", 0.25),
        std::env::var("MAKEPAD_ASSET_AI_LLM_PENALTY_WINDOW")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(64),
    )
}

#[cfg(test)]
mod penalty_tests {
    use super::sampling_penalties;

    #[test]
    fn the_penalty_knobs_default_frequency_dominant() {
        // The defaults ARE the mitigation: a box that sets nothing must still
        // be protected from the loop, and it must be protected by the
        // frequency term rather than the presence one.
        //
        // Isolate the defaults from deployment overrides without changing
        // the environment of other tests running in this process.
        const CHILD: &str = "MAKEPAD_TEST_SAMPLING_DEFAULTS_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "llm_backend::penalty_tests::the_penalty_knobs_default_frequency_dominant", "--nocapture"])
                .env(CHILD, "1")
                .env_remove("MAKEPAD_ASSET_AI_LLM_PRESENCE_PENALTY")
                .env_remove("MAKEPAD_ASSET_AI_LLM_FREQUENCY_PENALTY")
                .env_remove("MAKEPAD_ASSET_AI_LLM_PENALTY_WINDOW")
                .output()
                .expect("run sampling defaults with a clean environment");
            assert!(output.status.success(), "sampling defaults child failed: {:?}", output);
            assert!(String::from_utf8_lossy(&output.stdout).contains("sampling defaults checked"),
                "sampling defaults child did not run the test: {:?}", output);
            return;
        }
        let (presence, frequency, window) = sampling_penalties();
        assert_eq!(presence, 0.0, "presence taxes ordinary prose; off by default");
        assert!(frequency > 0.0, "a box that sets nothing is still protected");
        assert!(frequency < 1.0, "and not so hard it rewrites normal English");
        assert!(window >= 32, "a window too short cannot see a loop at all");
        println!("sampling defaults checked");
    }
}

// ---------------------------------------------------------------------------
// Stall reporting: silence is visible and only the client cancels
// ---------------------------------------------------------------------------

/// What a turn is waiting on.
///
/// Which one it is decides what "progress" even means for it, and it is the
/// first thing a person reading a stall line has to know: a turn stuck in
/// prefill and a turn stuck in decode are two different faults on two
/// different code paths.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(feature = "llm"), allow(dead_code))]
pub(crate) enum TurnPhase {
    /// Submitted, with no lane of its own yet — queued behind other turns, or
    /// on a lane the worker could not attribute. It holds a queue slot and
    /// nothing else, and what it is waiting for is the turns ahead of it
    /// moving, so the clock it is judged on is the BOX's rather than its own.
    Waiting,
    /// Ingesting its prompt on a known lane. Progress is tokens ingested.
    Prefill,
    /// Generating. Progress is tokens produced.
    Decode,
}

#[cfg_attr(not(feature = "llm"), allow(dead_code))]
impl TurnPhase {
    /// How the phase reads in a log line and in the client's error.
    pub(crate) fn name(self) -> &'static str {
        match self {
            TurnPhase::Waiting => "waiting for a lane",
            TurnPhase::Prefill => "prefill",
            TurnPhase::Decode => "decode",
        }
    }
}

/// Seconds without real prefill/decode activity before reporting "not responding".
/// This is a detector, never a cancellation budget. The client can Stop the turn.
/// `MAKEPAD_ASSET_AI_LLM_STALL_SECS=0` disables the detector. The generous
/// five-minute default allows slow batches; every completed batch renews it,
/// including prefill whose lane cannot be attributed to an individual turn.
#[cfg_attr(not(feature = "llm"), allow(dead_code))]
pub(crate) const DEFAULT_STALL_SECS: u64 = 300;

/// The silence threshold, shared by the receiver and its clock tests.
#[derive(Clone, Copy, Debug)]
#[cfg_attr(not(feature = "llm"), allow(dead_code))]
pub(crate) struct StallPolicy {
    budget: std::time::Duration,
}

#[cfg_attr(not(feature = "llm"), allow(dead_code))]
impl StallPolicy {
    pub(crate) fn seconds(secs: u64) -> Self {
        Self {
            budget: std::time::Duration::from_secs(secs),
        }
    }

    /// The configured budget. An unparseable value reads as the default
    /// rather than as "off": a typo must not quietly disarm the watchdog.
    pub(crate) fn from_env() -> Self {
        Self::seconds(
            std::env::var("MAKEPAD_ASSET_AI_LLM_STALL_SECS")
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .unwrap_or(DEFAULT_STALL_SECS),
        )
    }

    #[cfg(test)]
    pub(crate) fn budget(&self) -> std::time::Duration {
        self.budget
    }

    pub(crate) fn is_off(&self) -> bool {
        self.budget.is_zero()
    }
}

/// A turn that has stopped moving, and the two facts every report of it needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(feature = "llm"), allow(dead_code))]
pub(crate) struct Stalled {
    pub(crate) phase: TurnPhase,
    pub(crate) idle: std::time::Duration,
}

/// The watchdog's whole decision, over facts a test can hand it.
///
/// Separated from the worker loop on purpose: the loop it guards runs on a
/// GPU, and a rule that can only be exercised there is a rule nobody checks.
/// Everything the decision needs is here — which phase the turn is in, when it
/// last moved, what time it is now, and the budget.
#[cfg_attr(not(feature = "llm"), allow(dead_code))]
pub(crate) fn stall_verdict(
    phase: TurnPhase,
    last_progress: std::time::Instant,
    now: std::time::Instant,
    policy: &StallPolicy,
) -> Option<Stalled> {
    if policy.is_off() {
        return None;
    }
    // `saturating_duration_since` rather than subtraction: a clock that
    // appears to run backwards must read as "no idle time", not panic inside
    // the loop that serves every conversation on the box.
    let idle = now.saturating_duration_since(last_progress);
    (idle >= policy.budget).then_some(Stalled { phase, idle })
}

#[cfg(any(feature = "llm", test))]
struct TurnActivity {
    phase: TurnPhase,
    last_progress: std::time::Instant,
    not_responding: bool,
}

#[cfg(any(feature = "llm", test))]
impl TurnActivity {
    fn new(now: std::time::Instant) -> Self {
        Self { phase: TurnPhase::Waiting, last_progress: now, not_responding: false }
    }

    fn progress(&mut self, now: std::time::Instant) -> bool {
        self.last_progress = now;
        std::mem::replace(&mut self.not_responding, false)
    }

    fn poll(&mut self, now: std::time::Instant, policy: &StallPolicy) -> Option<Stalled> {
        if self.not_responding { return None; }
        let verdict = stall_verdict(self.phase, self.last_progress, now, policy)?;
        self.not_responding = true;
        Some(verdict)
    }
}

#[cfg(test)]
mod stall_tests {
    use super::{stall_verdict, StallPolicy, TurnPhase, DEFAULT_STALL_SECS};
    use std::time::{Duration, Instant};

    #[test]
    fn chunks_renew_attributed_and_unattributed_turns_without_a_total_cap() {
        let policy = StallPolicy::seconds(30);
        let start = Instant::now();
        for phase in [TurnPhase::Waiting, TurnPhase::Prefill, TurnPhase::Decode] {
            let mut clock = super::TurnActivity::new(start);
            clock.phase = phase;
            for secs in (20..10_000).step_by(20) {
                let now = start + Duration::from_secs(secs);
                assert!(!clock.progress(now));
                assert!(clock.poll(now + Duration::from_secs(19), &policy).is_none());
            }
            let silent = start + Duration::from_secs(20_000);
            assert_eq!(clock.poll(silent, &policy).unwrap().phase, phase);
            assert!(clock.poll(silent + Duration::from_secs(100), &policy).is_none());
            assert!(clock.progress(silent + Duration::from_secs(101)));
            assert!(clock.poll(silent + Duration::from_secs(120), &policy).is_none());
        }
    }

    /// The incident this watchdog was written after: a 34,074-token cold
    /// prefill that held its lane for 75 seconds, finished normally, and was
    /// escalated as a wedge because nothing about it moved. A watchdog that
    /// reaps THAT turn has replaced a confusing wait with a broken one.
    #[test]
    fn a_seventy_five_second_cold_prefill_is_not_a_stall() {
        let policy = StallPolicy::seconds(DEFAULT_STALL_SECS);
        let started = Instant::now();
        for phase in [TurnPhase::Waiting, TurnPhase::Prefill, TurnPhase::Decode] {
            assert_eq!(
                stall_verdict(phase, started, started + Duration::from_secs(75), &policy),
                None,
                "{phase:?}: the 34k-token prefill from the incident must survive"
            );
        }
        // And the worst legitimate case the budget was sized for: a full
        // 131,072-token lane at the same measured 454 tok/s, seen by a turn
        // whose only signal is the prefill finishing.
        let worst = Duration::from_secs_f64(131_072.0 / 454.0);
        assert!(
            worst < policy.budget(),
            "a full-lane cold prefill ({worst:?}) must fit inside the budget"
        );
        assert_eq!(
            stall_verdict(TurnPhase::Prefill, started, started + worst, &policy),
            None
        );
    }

    #[test]
    fn silence_past_the_budget_is_a_stall_and_names_its_phase() {
        let policy = StallPolicy::seconds(30);
        let started = Instant::now();
        // One tick under is still hope; the budget itself is not.
        assert_eq!(
            stall_verdict(
                TurnPhase::Decode,
                started,
                started + Duration::from_secs(29),
                &policy
            ),
            None
        );
        let verdict = stall_verdict(
            TurnPhase::Decode,
            started,
            started + Duration::from_secs(31),
            &policy,
        )
        .expect("31 s of silence on a 30 s budget is a stall");
        // The phase rides along because the log line and the client's error
        // both have to say which half of the turn stopped.
        assert_eq!(verdict.phase, TurnPhase::Decode);
        assert_eq!(verdict.phase.name(), "decode");
        assert!(verdict.idle >= Duration::from_secs(31));
        // A queued turn is judged the same way, on the box's clock: if
        // NOTHING anywhere has moved for the budget, the box is wedged and a
        // client waiting on it deserves an answer rather than a hang.
        assert!(stall_verdict(
            TurnPhase::Waiting,
            started,
            started + Duration::from_secs(31),
            &policy
        )
        .is_some());
    }

    #[test]
    fn a_zero_budget_disarms_the_watchdog_entirely() {
        // The escape hatch for a box doing something this file cannot predict
        // — a 300k-token ingest, a deliberately paused session. Off means off,
        // at any idle time, in any phase.
        let off = StallPolicy::seconds(0);
        let started = Instant::now();
        for phase in [TurnPhase::Waiting, TurnPhase::Prefill, TurnPhase::Decode] {
            assert_eq!(
                stall_verdict(phase, started, started + Duration::from_secs(86_400), &off),
                None
            );
        }
    }

    #[test]
    fn a_clock_that_appears_to_run_backwards_is_not_a_stall() {
        // `now` before `last_progress` is unreachable in the loop, but the
        // arithmetic that assumes it cannot happen is a panic on the thread
        // that serves every conversation on the box.
        let policy = StallPolicy::seconds(30);
        let now = Instant::now();
        assert_eq!(
            stall_verdict(TurnPhase::Prefill, now + Duration::from_secs(10), now, &policy),
            None
        );
    }

    #[test]
    fn the_default_budget_clears_the_measured_worst_case() {
        // Guards the constant itself: the numbers in its doc comment are the
        // reason it is 300 and not 30, and a later edit that trims it has to
        // fail here rather than on the box.
        let policy = StallPolicy::seconds(DEFAULT_STALL_SECS);
        assert!(policy.budget() >= Duration::from_secs(289));
        assert!(!policy.is_off());
    }
}

// ---------------------------------------------------------------------------
// Real generation: LlamaSession on a keep-alive worker thread (feature llm)
// ---------------------------------------------------------------------------

#[cfg(feature = "llm")]
pub(crate) mod llama_worker {
    use super::{DecodeStop, ExpandJob, ReplyBudget, finish_reply, overflow_message, plan_reply_budget};
    use crate::protocol::ChatFormat;
    use super::chat_measure::resident::{self, Geometry};
    use std::sync::Arc;
    use crate::backend::CancelToken;
    use makepad_ai_llm::{
        LlamaSamplerState, LlamaSamplingParams, LlamaSession, LlamaSessionConfig, LlamaStopReason,
    };
    use std::path::PathBuf;
    use std::sync::mpsc;

    fn sampling(
        format: ChatFormat,
        job: &ExpandJob,
        (presence_penalty, frequency_penalty, penalty_last_n): (f32, f32, usize),
    ) -> LlamaSamplingParams {
        LlamaSamplingParams {
            temperature: job.temperature.max(0.0),
            // The session applies NemoChonk's relative probability floor.
            top_p: match format {
                ChatFormat::ChatMl | ChatFormat::Gemma4 => 0.95,
                ChatFormat::MistralV15 => 1.0,
            },
            top_k: if format == ChatFormat::Gemma4 { 64 } else { 0 },
            seed: job.seed,
            presence_penalty,
            frequency_penalty,
            penalty_last_n,
        }
    }

    /// Count new pieces as they arrive, including the final chunk. Control
    /// tags are ASCII, and may span several pieces in older vocabularies.
    struct ThinkCounter {
        tags: (&'static str, &'static str),
        inside: bool,
        matched: usize,
        start: usize,
        total: usize,
        think: usize,
    }

    impl ThinkCounter {
        fn new(format: ChatFormat, prompt: &str) -> Self {
            let tags = format.think_tags();
            let prompt = prompt.trim_end();
            let prompt = if format == ChatFormat::Gemma4 { prompt.strip_suffix("thought").unwrap_or(prompt) } else { prompt };
            let inside = prompt.ends_with(tags.0);
            Self { tags, inside, matched: 0, start: 0, total: 0, think: 0 }
        }

        fn observe(&mut self, piece: &str) {
            let mut counted = self.inside;
            for byte in piece.bytes() {
                let tag = if self.inside { self.tags.1 } else { self.tags.0 }.as_bytes();
                if byte != tag[self.matched] {
                    self.matched = 0;
                }
                if byte == tag[self.matched] {
                    if self.matched == 0 {
                        self.start = self.total + usize::from(counted);
                    }
                    self.matched += 1;
                    if self.matched == tag.len() {
                        self.inside = !self.inside;
                        if self.inside {
                            self.think += self.total.saturating_sub(self.start);
                            counted = true;
                        }
                        self.matched = 0;
                    }
                }
            }
            self.think += counted as usize;
            self.total += 1;
        }

        fn update(&self) -> crate::backend::ServingUpdate {
            crate::backend::ServingUpdate::Think {
                think: self.think,
                visible: (!self.inside).then_some(self.total - self.think),
            }
        }
    }

    /// Batched prefill: measured 350-600 tok/s vs ~28 tok/s at batch 1 on
    /// the 9B (see libs/converse qwen_filter.rs).
    ///
    /// 512, not 64. A chunk's cost is dominated by terms that do not scale
    /// with the tokens in it — the attention kernel's pass over the key span,
    /// and a 27B FFN that is latency-bound below a few hundred columns — so 64
    /// was costing a factor of four and a half on a real prompt. Measured on
    /// a Linux node, 4096 tokens into one lane: 786 tok/s at 64, 3575 at 512, 3800 at
    /// 1024. The last step is not worth twice the graph activations.
    ///
    /// A player feels this as the wait before the FIRST token of a fresh
    /// conversation: a 7,900-token taught context is 10 s at 786 tok/s and
    /// 2.2 s at 3575.
    const PREFILL_BATCH_DEFAULT: usize = 512;

    /// Tokens per prefill chunk; `MAKEPAD_ASSET_AI_LLM_PREFILL` lowers it on a
    /// card too small for the default's compute buffers.
    fn prefill_batch() -> usize {
        std::env::var("MAKEPAD_ASSET_AI_LLM_PREFILL")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|n| *n >= 64)
            .unwrap_or(PREFILL_BATCH_DEFAULT)
    }

    const SPEC_DRAFT_MAX: usize = 3;

    fn session_config_with_prefill(
        kv: crate::llm_context::KvPrecision,
        lanes: u32,
        prefill_batch_size: usize,
    ) -> LlamaSessionConfig {
        let dtype = match kv {
            crate::llm_context::KvPrecision::Q8 => makepad_ai_llm::TensorType::Q8_0,
            crate::llm_context::KvPrecision::F16 => makepad_ai_llm::TensorType::F16,
        };
        LlamaSessionConfig {
            max_sequences: lanes.max(1),
            spec_draft_max: SPEC_DRAFT_MAX,
            prefill_batch_size,
            attention_k_type: dtype,
            attention_v_type: dtype,
            ..Default::default()
        }
    }

    /// Settings shared by planning, allocation, lane scheduling and accounting for one load.
    #[derive(Clone, Copy, Debug)]
    pub(crate) struct LoadPlanConfig {
        pub(crate) kv: crate::llm_context::KvPrecision,
        pub(crate) lanes: u32,
        pub(crate) session: LlamaSessionConfig,
    }

    impl LoadPlanConfig {
        pub(crate) fn new(kv: crate::llm_context::KvPrecision, lanes: u32, prefill_batch_size: usize) -> Self {
            let lanes = lanes.max(1);
            Self { kv, lanes, session: session_config_with_prefill(kv, lanes, prefill_batch_size) }
        }

        pub(crate) fn snapshot() -> Self {
            Self::new(
                crate::llm_context::kv_wanted(),
                super::configured_lane_count() as u32,
                prefill_batch(),
            )
        }

        /// The configuration `model_id` loads with, before its file is open.
        #[cfg_attr(not(feature = "server"), allow(dead_code))]
        pub(crate) fn for_model(model_id: &str) -> Self {
            Self::snapshot().for_format(ChatFormat::for_model(model_id))
        }

        pub(super) fn for_format(self, format: ChatFormat) -> Self {
            let batch = self.session.prefill_batch_size;
            let batch = match format {
                ChatFormat::ChatMl | ChatFormat::MistralV15 => batch,
                // The mixture model takes a whole picture in one batch, and
                // memory is planned from the batch size.
                ChatFormat::Gemma4 => batch.max(PREFILL_BATCH_DEFAULT),
            };
            Self::new(super::kv_for(format, self.kv), self.lanes, batch)
        }

        pub(crate) fn for_context(self, max_context: u32) -> LlamaSessionConfig {
            LlamaSessionConfig { max_context: Some(max_context), ..self.session }
        }
    }

    #[test]
    fn load_plan_config_keeps_plan_allocation_and_accounting_identical_across_kv_change() {
        use crate::llm_context::{self, KvPrecision};
        use makepad_ai_llm::TensorType;

        struct RestoreSettings {
            kv: Option<KvPrecision>,
            dir: PathBuf,
        }

        impl Drop for RestoreSettings {
            fn drop(&mut self) {
                llm_context::restore_kv_for_test(self.kv);
                let _ = std::fs::remove_file(self.dir.join("llm-context.json"));
                let _ = std::fs::remove_dir(&self.dir);
            }
        }

        let _guard = llm_context::test_settings();
        let restore = RestoreSettings {
            kv: llm_context::kv_requested(),
            dir: std::env::temp_dir().join(format!("llm-load-plan-config-{}", std::process::id())),
        };
        std::fs::create_dir_all(&restore.dir).unwrap();
        llm_context::set_kv(&restore.dir, KvPrecision::Q8);
        let rev = llm_context::generation();
        let load_cfg = LoadPlanConfig::snapshot();
        let plan_cfg = load_cfg.session;

        llm_context::set_kv(&restore.dir, KvPrecision::F16);
        assert_eq!(llm_context::kv_wanted(), KvPrecision::F16);
        assert!(llm_context::generation() > rev);
        let spawn_cfg = load_cfg.for_context(114_688);
        assert_eq!(load_cfg.kv, KvPrecision::Q8);
        assert_eq!(plan_cfg.max_context, None);
        assert_eq!(spawn_cfg.max_context, Some(114_688));
        assert_eq!(spawn_cfg.attention_k_type, TensorType::Q8_0);
        assert_eq!(spawn_cfg.attention_v_type, TensorType::Q8_0);
        assert_eq!(spawn_cfg.attention_k_type, plan_cfg.attention_k_type);
        assert_eq!(spawn_cfg.attention_v_type, plan_cfg.attention_v_type);
        assert_eq!(spawn_cfg.max_sequences, plan_cfg.max_sequences);
        assert_eq!(spawn_cfg.max_sequences, load_cfg.lanes);
        assert_eq!(spawn_cfg.prefill_batch_size, plan_cfg.prefill_batch_size);
        assert_eq!(spawn_cfg.spec_draft_max, plan_cfg.spec_draft_max);
        assert_eq!(spawn_cfg.recurrent_r_type, plan_cfg.recurrent_r_type);
        assert_eq!(spawn_cfg.recurrent_s_type, plan_cfg.recurrent_s_type);
        assert_eq!(spawn_cfg.extra_activation_bytes, plan_cfg.extra_activation_bytes);
        assert_eq!(spawn_cfg.skip_logits_readback, plan_cfg.skip_logits_readback);
        assert_eq!(spawn_cfg.weigh_on_host, plan_cfg.weigh_on_host);

        let multi = LoadPlanConfig::new(KvPrecision::F16, 4, 256).for_context(32_768);
        assert_eq!(multi.max_context, Some(32_768));
        assert_eq!(multi.attention_k_type, TensorType::F16);
        assert_eq!(multi.attention_v_type, TensorType::F16);
        assert_eq!(multi.max_sequences, 4);
        assert_eq!(multi.prefill_batch_size, 256);
        assert_eq!(multi.spec_draft_max, SPEC_DRAFT_MAX);
        let single = LoadPlanConfig::new(KvPrecision::Q8, 0, 512);
        assert_eq!(single.lanes, 1);
        assert_eq!(single.session.max_sequences, 1);
        let nemo = single.for_format(ChatFormat::MistralV15);
        assert_eq!(nemo.kv, KvPrecision::F16);
        assert_eq!(nemo.session.attention_k_type, TensorType::F16);

        // Planning before the load, and the load by architecture, agree.
        llm_context::set_kv(&restore.dir, KvPrecision::Q8);
        for (id, format, kv) in [
            ("gemma-4-26b-a4b", ChatFormat::Gemma4, KvPrecision::F16),
            ("nemochonk-nano-mxfp4", ChatFormat::MistralV15, KvPrecision::F16),
            ("qwen3.8-27b", ChatFormat::ChatMl, KvPrecision::Q8),
        ] {
            let planned = LoadPlanConfig::for_model(id);
            let loaded = LoadPlanConfig::snapshot().for_format(format);
            assert_eq!(super::load_key(id), (kv, planned.lanes));
            assert_eq!((planned.kv, loaded.kv), (kv, kv));
            assert_eq!(format!("{:?}", planned.session), format!("{:?}", loaded.session));
        }
        let small = LoadPlanConfig::new(KvPrecision::Q8, 1, 64).for_format(ChatFormat::Gemma4);
        assert_eq!(small.session.prefill_batch_size, PREFILL_BATCH_DEFAULT, "a picture fits one batch");
    }

    /// Say ONCE why a long conversation keeps prefilling cold.
    ///
    /// Once per process, not per turn: it is a property of how the box is
    /// configured, so repeating it every message would bury the turn lines that
    /// are actually per-turn facts.
    fn warn_open_think_is_never_warm() {
        use std::sync::Once;
        static SAID: Once = Once::new();
        if crate::protocol::chat_think_mode() == "brief" {
            return;
        }
        SAID.call_once(|| {
            eprintln!(
                "[llm-worker] NOTE: a returning conversation cannot be warm while thinking is \
                 open. The lane's cache holds <think> + the reasoning + the answer; a client \
                 stores the answer alone, so its next prompt stops extending the cache at the \
                 last token of the previous prompt and the whole history is re-ingested. \
                 MAKEPAD_ASSET_AI_CHAT_THINK=brief makes the rendered history match what was \
                 generated, and turns after the first become a delta."
            );
        });
    }

    /// Turns a job's conversation into the model's own turns, where only its
    /// vocabulary can write them.
    fn write_turns(format: ChatFormat, vocab: &makepad_ai_llm::LlamaVocab, job: &mut ExpandJob) -> Result<(), String> {
        if format == ChatFormat::Gemma4 {
            job.prompt_text = super::gemma4_chat::prompt_text(vocab, &job.prompt_text)?;
        }
        Ok(())
    }

    /// Whether a job brings pictures, or its prompt has a place for one: without
    /// its picture that would be read as text.
    fn shows_pictures(format: ChatFormat, job: &ExpandJob) -> bool {
        use crate::protocol::{split_chat_images, PromptPiece};
        !job.images.is_empty()
            || split_chat_images(format, &job.prompt_text).iter().any(|piece| matches!(piece, PromptPiece::Image(_)))
    }

    /// A reply so far, as the client reads it.
    fn reply_text(
        format: ChatFormat, vocab: &makepad_ai_llm::LlamaVocab, prompt: &str, ids: &[i32], done: bool,
    ) -> Result<String, String> {
        if format == ChatFormat::Gemma4 {
            return super::gemma4_chat::reply_text(vocab, prompt, ids, done);
        }
        vocab.decode_tokens(ids).map_err(|e| format!("detokenize: {e:?}"))
    }

    /// One session, N conversations, jobs joining and leaving at chunk
    /// boundaries.
    ///
    /// The scheduler decides, the executor performs, and this only moves work
    /// in and events out. Solo turns route to the speculative path inside the
    /// executor, so a lone client keeps today's speed.
    fn run_lane_worker(
        session: makepad_ai_llm::LlamaSession,
        config: LlamaSessionConfig,
        model_id: String,
        geometry: &Geometry,
        rx: mpsc::Receiver<WorkerMsg>,
    ) {
        use super::TurnPhase;
        use makepad_ai_llm::{
            LaneEvent, LaneExecutor, LaneOutcome, LaneRequest, LaneScheduler, SlotPhase,
        };

        struct JobLane {
            events: mpsc::Sender<WorkerEvent>,
            cancel: CancelToken,
            token_ids: Vec<i32>,
            streamed: String,
            budget: ReplyBudget,
            /// Prompt tokens this turn handed the scheduler. The denominator
            /// of its prefill meter, and the only place that number exists —
            /// the scheduler reports an ingest ONCE, when the whole prompt is
            /// in, which on a cold 34k-token prompt is 75 seconds after the
            /// question was asked.
            prompt_tokens: usize,
            prompt: String,
            /// The slot this turn landed on, when the worker could tell.
            ///
            /// The scheduler picks the slot and there is no event for
            /// "admitted", so the only way to learn it from outside is to
            /// submit one request and admit it on its own: the lane that
            /// lights up is that request's. When a backlog makes that
            /// ambiguous this stays `None`, the turn reports its phase without
            /// a token count, and the watchdog judges it on the box's clock —
            /// an honest gap rather than a guessed lane. Box activity is
            /// forwarded to the waiting receiver even without attribution.
            lane: Option<usize>,
            phase: TurnPhase,
            /// Tokens of this turn's prompt already ingested, as last seen.
            ingested: usize,
            /// The last stage string published for this turn. The sink takes
            /// the job-store mutex and wakes everything waiting on it, so a
            /// number that has not changed must not be republished.
            stage: String,
            /// How the lane's prompt was ingested: (tokens, resumed). The
            /// scheduler's verdict, not a guess — this is what tells a client
            /// its conversation stayed warm.
            warm: Option<(usize, bool)>,
            counter: ThinkCounter,
        }

        let format = ChatFormat::for_architecture(&session.model().architecture);
        let lanes = config.max_sequences.max(1) as usize;
        let table = match session.new_slot_table() {
            Ok(table) => table,
            Err(err) => {
                eprintln!("[llm-worker] lane table: {err:?}");
                return;
            }
        };
        // The scheduler chunks prefill with the same batch the session uses,
        // so the two cannot drift into a graph neither of them sized for.
        let scheduler = LaneScheduler::new(table).with_prefill_chunk(config.prefill_batch_size);
        let advert_model = model_id.clone();
        let mut exec = LaneExecutor::new(session, scheduler, LlamaSamplingParams::default())
            .on_counts(move |counts| {
                let _ = &advert_model;
                crate::lane_advert::set_live(
                    counts.slots_claimed as u64,
                    counts.lanes_active as u64,
                );
            });

        let mut jobs: std::collections::HashMap<u64, JobLane> = std::collections::HashMap::new();
        let mut next_job: u64 = 1;
        // Read once for the life of the worker, so every turn on this box
        // samples the same way and a mid-session env change cannot make two
        // conversations disagree about what the model is.
        let penalties = super::sampling_penalties();
        // Per-slot ingest position at the last boundary. The one signal that
        // separates a prefill that is working from one that has stopped, and
        // the scheduler emits no event for it.
        let mut ingested_at: Vec<usize> = vec![0; lanes];
        // Speculation counters at the last turn boundary, so each turn can
        // report its OWN acceptance rather than a running average since boot.
        //
        // Worth a line because acceptance is the whole economics of
        // speculation and it is invisible from outside: at the measured
        // 4-column verify cost, acceptance 0.9 is the difference between ~120
        // tok/s and ~70, and nothing above the session can tell which one the
        // box is getting. A rate that looks "a bit slow" and a draft head
        // feeding on the wrong hidden state look identical from the client.
        let mut spec_mark = exec.session().speculative_stats();
        // The geometry this box actually allocated, in the units a sizing
        // decision is made in. Reported rather than derived, because per-token
        // KV cost is a property of the MODEL's attention shape — how many
        // layers actually have attention, their head dims, the cache types —
        // and a hybrid model's is nothing like a full-attention model's.
        // Sizing a card from a guess is how a context knob becomes an
        // out-of-memory at load, on the box, after a swap.
        // Reported as "unknown" rather than 0 when the session cannot answer.
        // A zero-byte KV report reads as a fact, and sizing a card from it is
        // exactly the mistake this line exists to prevent.
        let cache_geometry = match (
            exec.session().attention_cache_bytes(),
            exec.session().attention_cache_bytes_per_token(),
        ) {
            (Ok(bytes), Ok(per_token)) if bytes > 0 => format!(
                "attention KV {:.2} GiB ({per_token} B/token/lane)",
                bytes as f64 / (1024.0 * 1024.0 * 1024.0)
            ),
            _ => "attention KV unknown".to_string(),
        };
        eprintln!(
            "[llm-worker] batched worker: {lanes} lanes x {} tok, \
             speculation depth {}, {cache_geometry}",
            exec.session().max_context(),
            exec.session().speculation_depth(),
        );
        // The batched ladder this box will actually run, priced on its own
        // card. Printed once so the log proves which calibration the allocator
        // took and what it decides at each width.
        let ladder: Vec<String> = makepad_ai_llm::BATCH_WIDTHS
            .iter()
            .map(|&width| format!("w{width}:d{}", exec.modelled_depth(width)))
            .collect();
        eprintln!(
            "[llm-worker] batched depth ladder: {} (cost model {} on '{}')",
            ladder.join(" "),
            exec.cost_calibration(),
            exec.session().device_name(),
        );

        loop {
            // Take new work. Block only when there is genuinely nothing to do,
            // so an idle box costs no CPU and a busy one never stalls.
            //
            // DRAIN FIRST, SUBMIT AFTER. The prefix hit below is only valid
            // for a turn that will decode ALONE, and a second message arriving
            // later in the same drain would take that away from a turn already
            // submitted with only its delta — which would then prefill the
            // delta at position 0 of a slot holding none of the history, and
            // answer a question it never saw. Knowing the whole drain before
            // deciding makes that unrepresentable.
            let was_idle = exec.is_idle();
            let mut arrivals: Vec<(ExpandJob, CancelToken, mpsc::Sender<WorkerEvent>)> = Vec::new();
            loop {
                let msg = if exec.is_idle() && arrivals.is_empty() {
                    match rx.recv() {
                        Ok(msg) => Some(msg),
                        Err(_) => return,
                    }
                } else {
                    match rx.try_recv() {
                        Ok(msg) => Some(msg),
                        Err(mpsc::TryRecvError::Empty) => None,
                        Err(mpsc::TryRecvError::Disconnected) => return,
                    }
                };
                let Some(WorkerMsg::Expand(job, cancel, events)) = msg else {
                    break;
                };
                arrivals.push((job, cancel, events));
            }
            // A turn is alone only if the box had nothing and this drain
            // brought exactly one thing. Then `next_step` admits that one job
            // into slot 0 with an empty queue, which is precisely the
            // condition the executor tests for the session-native path.
            let _alone = was_idle && arrivals.len() == 1;
            'arrival: for (mut job, cancel, events) in arrivals {
                {
                if let Err(err) = write_turns(format, exec.session().vocab(), &mut job) {
                    let _ = events.send(WorkerEvent::Done(Err(err)));
                    continue;
                }
                if shows_pictures(format, &job) {
                    publish_room(&events, job_room(&job, format, &model_id, geometry, exec.session().vocab(), exec.session().max_context()));
                    let _ = events.send(WorkerEvent::Done(Err(
                        "pictures in chat need the single-lane worker on this node \
                         (MAKEPAD_ASSET_AI_LLM_LANES=1)"
                            .to_string(),
                    )));
                    continue;
                }
                let window = exec.session().max_context();
                let mut room = job_room(&job, format, &model_id, geometry, exec.session().vocab(), window);
                let tokenize = |text: &str| super::tokenize_run(exec.session().vocab(), text, true, true);
                let mut tokens = match tokenize(&job.prompt_text) {
                    Ok(tokens) => tokens,
                    Err(err) => {
                        publish_room(&events, room);
                        let _ = events.send(WorkerEvent::Done(Err(err)));
                        continue;
                    }
                };
                let id = next_job;
                next_job += 1;
                // COMPACT rather than overflow. A conversation that outgrows its
                // lane used to reach the first decode and come back as
                // "gguf format error: session context overflow" — a message
                // from four layers down, in a game chat, about a number the
                // player never chose. Dropping the oldest turns is what a chat
                // client would do, and the taught context is never a
                // candidate: it is who the assistant IS, not what it recalls.
                let budget = window.saturating_sub(super::answer_reserve(job.max_tokens.max(1)).max(super::DECODE_HEADROOM));
                let mut prompt_text = job.prompt_text.clone();
                let mut dropped = 0usize;
                while tokens.len() > budget {
                    let Some(shorter) = super::drop_oldest_turn(&prompt_text) else {
                        break;
                    };
                    prompt_text = shorter;
                    dropped += 1;
                    tokens = match tokenize(&prompt_text) {
                        Ok(tokens) => tokens,
                        Err(err) => {
                            publish_room(&events, room);
                            let _ = events.send(WorkerEvent::Done(Err(err)));
                            continue 'arrival;
                        }
                    };
                }
                record_count(&mut room, tokens.len());
                publish_room(&events, room);
                // Compaction still targets its established headroom. The final
                // chat refusal is decided by the generation budget on this session.
                if job.kind != "chat" {
                    if let Some(err) = overflow_message(tokens.len(), super::DECODE_HEADROOM, window) {
                        let _ = events.send(WorkerEvent::Done(Err(err)));
                        continue;
                    }
                }
                let reply_budget = match plan_reply_budget(tokens.len(), job.max_tokens, window) {
                    Ok(budget) => budget,
                    Err(err) => {
                        let _ = events.send(WorkerEvent::Done(Err(err)));
                        continue;
                    }
                };
                if dropped > 0 {
                    eprintln!(
                        "[llm-worker] turn {id}: compacted {dropped} oldest turn(s) to fit \
                         {} tokens in a {budget}-token budget",
                        tokens.len()
                    );
                }
                // The SCHEDULER owns prefix reuse now: it holds each lane's own
                // token history and matches against it. The worker's job is to
                // hand over the FULL prompt and get out of the way — sending a
                // delta here would be a second opinion about a lane's contents,
                // and the two disagreeing means ingesting a delta at position 0
                // of a lane that holds none of the history.
                let prompt_tokens = tokens.len();
                let request = LaneRequest {
                    job: id,
                    // The CONVERSATION is the identity (lanes.rs: never a
                    // prompt hash, and never a shared class name — under
                    // sticky affinity a shared name hands two players one
                    // lane and each other's KV). Legacy clients that sent
                    // no chat_session keep the old kind-keyed behavior.
                    session: if job.session.is_empty() {
                        job.kind.clone()
                    } else {
                        format!("{}:{}", job.kind, job.session)
                    },
                    prompt_tokens: tokens,
                    // Never a veto from here: the scheduler decides whether a
                    // lane can be resumed, and it is the only thing that knows.
                    reset_first: false,
                    max_new: reply_budget.max_new,
                    sampling: sampling(format, &job, penalties),
                };
                exec.scheduler().submit(request);
                jobs.insert(
                    id,
                    JobLane {
                        events,
                        cancel,
                        token_ids: Vec::new(),
                        streamed: String::new(),
                        budget: reply_budget,
                        prompt_tokens,
                        // As it was asked: the client does not know which turns were dropped,
                        // and both sides decide from the prompt whether the reply is markup.
                        prompt: job.prompt_text.clone(),
                        lane: None,
                        phase: TurnPhase::Waiting,
                        ingested: 0,
                        stage: String::new(),
                        warm: None,
                        counter: ThinkCounter::new(format, &prompt_text),
                    },
                );
                }
            }

            // One scheduler step is one prefill chunk or a decode batch.
            // Keep every lane's KV and sampling state intact across a pause.
            let cancelled: Vec<u64> = jobs
                .iter()
                .filter(|(_, lane)| lane.cancel.yield_if_preempted().is_err())
                .map(|(id, _)| *id)
                .collect();
            for id in cancelled {
                exec.scheduler().cancel(id);
            }

            // Which lanes were taken before this step, so the ones the step
            // admits can be told apart from the ones it did not.
            let claimed_before: Vec<bool> = (0..lanes)
                .map(|index| exec.scheduler().is_lane_claimed(index))
                .collect();

            let events = match exec.step_with_model_sampling() {
                Ok(events) => events,
                Err(err) => {
                    // A step failure is not one job's problem: the batch is
                    // shared, so every lane in flight hears about it rather
                    // than hanging on a reply that will never come.
                    eprintln!("[llm-worker] step: {err}");
                    for (_, lane) in jobs.drain() {
                        let _ = lane.events.send(WorkerEvent::Done(Err(err.clone())));
                    }
                    continue;
                }
            };

            // Learn which lane each turn landed on.
            //
            // The scheduler picks the slot and emits no "admitted" event — only
            // `Prefilled`, which on a cold 34k-token prompt arrives 75 seconds
            // after the turn started, long after the meter needed to move. So
            // the mapping is read off the step instead: admission happens at
            // the start of a step and retirement at its end, so a lane cannot
            // be freed and re-taken inside one, and a lane that lit up across
            // this step took the work the step admitted.
            //
            // One lane lighting up while one turn is waiting is one fact. Two
            // of either is a guess, so leave attribution unknown in that case.
            // Read before the events below are applied, because
            // a prompt short enough to fit one chunk is admitted and prefilled
            // in the same step, and would otherwise have left the candidate set
            // before anyone looked at it.
            {
                let lit: Vec<usize> = (0..lanes)
                    .filter(|index| {
                        !claimed_before[*index] && exec.scheduler().is_lane_claimed(*index)
                    })
                    .collect();
                // Candidates are turns that have not been admitted yet, which
                // is what `Waiting` means — a turn that was admitted without
                // being attributed leaves the set the moment its prompt is in,
                // so one unattributable turn does not poison the mapping for
                // every turn after it.
                let waiting: Vec<u64> = jobs
                    .iter()
                    .filter(|(_, lane)| lane.phase == TurnPhase::Waiting)
                    .map(|(id, _)| *id)
                    .collect();
                if let ([index], [id]) = (lit.as_slice(), waiting.as_slice()) {
                    if let Some(lane) = jobs.get_mut(id) {
                        lane.lane = Some(*index);
                        lane.phase = TurnPhase::Prefill;
                    }
                }
            }

            // Collect first, publish once. A step on the solo speculative path
            // returns a whole 24-token CHUNK at once, and a text snapshot is
            // the entire reply so far: publishing per token detokenises the
            // whole sequence 24 times per chunk, allocates 24 growing strings,
            // and takes the job-store mutex 24 times — each of which
            // `notify_all`s every worker waiting on it. One waiter today; one
            // per chat lane once the dispatcher lands, which is a thundering
            // herd per token. The single-lane worker has always published once
            // per chunk; this is the lane worker catching up to it.
            let mut touched: Vec<u64> = Vec::new();
            let step_moved = !events.is_empty();
            let prefill_finished = events.iter().any(|event| matches!(event, LaneEvent::Prefilled { .. }));
            for event in events {
                match event {
                    LaneEvent::Prefilled { job, ingested, resumed } => {
                        eprintln!(
                            "[llm-worker] turn {job}: prefill {} {ingested} tok",
                            if resumed { "RESUMED, ingested only" } else { "cold, ingested" }
                        );
                        // A big COLD ingest on a box that thinks out loud is
                        // not a bug in the matcher, and the next person to read
                        // this log should not have to derive that again. The
                        // KV holds the reasoning; the client stores the reply
                        // without it; so the prompt cannot extend what the lane
                        // holds, and the divergence sits at the last token of
                        // the previous prompt — which is why the whole
                        // conversation is re-ingested rather than a tail of it.
                        if format == ChatFormat::ChatMl && !resumed && ingested > 1024 {
                            warn_open_think_is_never_warm();
                        }
                        if let Some(lane) = jobs.get_mut(&job) {
                            lane.warm = Some((ingested, resumed));
                            // The prompt is in, so this turn is judged on the
                            // tokens it produces from here on.
                            lane.phase = TurnPhase::Decode;
                            lane.ingested = ingested;
                            let _ = lane.events.send(WorkerEvent::Serving(
                                crate::backend::ServingUpdate::Prefill {
                                    tokens: ingested,
                                    resumed,
                                },
                            ));
                        }
                    }
                    LaneEvent::Token { job, token, produced } => {
                        let Some(lane) = jobs.get_mut(&job) else { continue };
                        lane.counter.observe(exec.session().vocab().piece(token).unwrap_or_default());
                        lane.token_ids.push(token);
                        let _ =
                            lane.events
                                .send(WorkerEvent::Token(produced as u32, lane.budget.max_new as u32));
                        if !touched.contains(&job) {
                            touched.push(job);
                        }
                    }
                    LaneEvent::Finished { job, outcome, .. } => {
                        touched.retain(|id| *id != job);
                        let Some(lane) = jobs.remove(&job) else { continue };
                        let stop = match outcome {
                            LaneOutcome::Cancelled => Err("cancelled".to_string()),
                            LaneOutcome::Complete => Ok(DecodeStop::StopToken),
                            LaneOutcome::LengthLimit => Ok(DecodeStop::MaxNew),
                            LaneOutcome::Exhausted => Ok(DecodeStop::Exhausted),
                        };
                        let result = stop.and_then(|reason| finish_reply(
                            lane.prompt_tokens, lane.token_ids.len(), lane.budget, exec.session().max_context(), reason,
                        )).and_then(|()| reply_text(format, exec.session().vocab(), &lane.prompt, &lane.token_ids, true));
                        // The final counts, once. The per-step updates stop at
                        // the last step, and a reply that ends in the same
                        // chunk its think block closed in would leave a client
                        // showing "0 visible" for a turn that had several.
                        // Sent before Done, which the receiver returns on, so
                        // channel order is what makes this arrive at all.
                        {
                            let total = lane.token_ids.len();
                            let _ = lane.events.send(WorkerEvent::Serving(lane.counter.update()));
                            let _ = lane.events.send(WorkerEvent::Serving(
                                crate::backend::ServingUpdate::Decode { generated: total },
                            ));
                        }
                        let total = lane.token_ids.len();
                        if total == 0 {
                            // A turn that produced NOTHING is the one thing this
                            // log absolutely has to carry, and until now it was
                            // the one thing it dropped: the line below only
                            // printed when a think block had closed, so an empty
                            // reply left no trace at all and the client's
                            // "llm produced an empty expansion" had nothing on
                            // the box to match it against.
                            //
                            // It means the model sampled its end-of-turn token as
                            // the FIRST token after the prompt — it read the turn
                            // as already finished. A closed think block in the
                            // generation prefill is the known way to provoke
                            // that, so the mode is named here rather than left to
                            // be guessed.
                            eprintln!(
                                "[llm-worker] turn {job}: EMPTY REPLY - the model ended the turn \
                                 on its first token (think mode: {}). The client will report this \
                                 as an empty expansion.",
                                crate::protocol::chat_think_mode(),
                            );
                        } else if lane.counter.think > 0 {
                            let think = lane.counter.think;
                            eprintln!(
                                "[llm-worker] turn {job}: {total} tokens generated, {think} of \
                                 them inside a reasoning block ({:.0}% never shown to the user), \
                                 {} visible",
                                think as f64 / total.max(1) as f64 * 100.0,
                                total.saturating_sub(think),
                            );
                        } else {
                            // No think block at all (brief mode, or a model that
                            // does not reason). Still say what came out: a turn
                            // with no line at all is indistinguishable from a
                            // turn that never happened.
                            eprintln!(
                                "[llm-worker] turn {job}: {total} tokens generated, all visible"
                            );
                        }
                        {
                            let now = exec.session().speculative_stats();
                            if let (Some(now), Some(then)) = (now, spec_mark) {
                                let rounds = now.rounds.saturating_sub(then.rounds);
                                let drafted = now.drafted.saturating_sub(then.drafted);
                                let accepted = now.accepted.saturating_sub(then.accepted);
                                if rounds > 0 {
                                    let ms = |a: u64, b: u64| {
                                        a.saturating_sub(b) as f64 / rounds as f64 / 1e6
                                    };
                                    eprintln!(
                                        "[llm-worker] turn {job}: {rounds} rounds, {:.2} \
                                         tok/round, acceptance {:.2}, per round draft {:.1} ms \
                                         + verify {:.1} ms + catch-up {:.1} ms",
                                        (accepted + rounds) as f64 / rounds as f64,
                                        if drafted > 0 {
                                            accepted as f64 / drafted as f64
                                        } else {
                                            0.0
                                        },
                                        ms(now.draft_nanos, then.draft_nanos),
                                        ms(now.verify_nanos, then.verify_nanos),
                                        ms(now.catchup_nanos, then.catchup_nanos),
                                    );
                                }
                            }
                            spec_mark = now;
                        }
                        let _ = lane.events.send(WorkerEvent::Done(result));
                    }
                }
            }
            for job in touched {
                let Some(lane) = jobs.get_mut(&job) else { continue };
                // Decode the WHOLE sequence: byte-level BPE can split a
                // character across a chunk edge, so per-chunk decodes do not
                // concatenate cleanly.
                let Ok(decoded) = reply_text(format, exec.session().vocab(), &lane.prompt, &lane.token_ids, false) else {
                    continue;
                };
                let _ = lane.events.send(WorkerEvent::Serving(lane.counter.update()));
                // The generated count as a COUNT. It used to reach a client
                // only through the `decode k/n` progress label, so any poll
                // that landed while the label said something else handed the
                // client a turn with zero tokens generated and its tok/s
                // meter read an exact-looking 0.
                let _ = lane.events.send(WorkerEvent::Serving(
                    crate::backend::ServingUpdate::Decode {
                        generated: lane.token_ids.len(),
                    },
                ));
                if let Some(snapshot) = super::next_stream_snapshot(&lane.streamed, &decoded) {
                    lane.streamed = snapshot.clone();
                    let _ = lane.events.send(WorkerEvent::Text(snapshot));
                }
            }

            // What a turn ingesting its prompt looks like from outside.
            //
            // Read off the slot table, because that is the only thing that
            // moves during a prefill: the scheduler ingests in chunks and
            // reports ONCE, at the end, so a 34,074-token cold prompt used to
            // leave its job sitting on `starting`, at 2%, for 75 seconds. That
            // is indistinguishable from a hang, it was escalated as one, and
            // it was not one. `fill - cursor` is this TURN's ingest — the
            // cursor is where the slot stood when the turn took it, so a
            // resumed lane counts its delta and a cold one counts everything.
            let queued = exec.scheduler().queue_depth();
            // Box-wide first, and attribution-independent: whether a chunk
            // landed ANYWHERE is a different question from which turn it
            // belonged to, and the watchdog below needs the first answer even
            // when the second one is unknown.
            let mut ingest_moved = false;
            for index in 0..lanes {
                let fill = match exec.scheduler().slot(index).map(|s| (s.phase(), s.fill())) {
                    Some((SlotPhase::Prefilling { .. }, fill)) => fill,
                    _ => 0,
                };
                if fill > ingested_at[index] {
                    ingest_moved = true;
                }
                ingested_at[index] = fill;
            }
            for (_, lane) in jobs.iter_mut() {
                let ingesting = lane.lane.and_then(|index| {
                    exec.scheduler().slot(index).and_then(|slot| match slot.phase() {
                        SlotPhase::Prefilling { cursor } => {
                            Some((slot.fill().saturating_sub(cursor), cursor))
                        }
                        _ => None,
                    })
                });
                let stage = match ingesting {
                    Some((done, cursor)) => {
                        if done > lane.ingested {
                            lane.ingested = done;
                        }
                        // NOT "decode k/n", and it must never be mistaken for
                        // it: `libs/asset/chat/src/qwen.rs::parse_decode_tokens`
                        // reads a generated-token count off any stage that
                        // starts with `decode`, and a client meter is wired to
                        // it. This starts with `prefill`, so that parser sees
                        // `None` and the meter stays a decode meter.
                        format!(
                            "prefill {done}/{} tok",
                            lane.prompt_tokens.saturating_sub(cursor).max(done)
                        )
                    }
                    // No lane of its own to read. Say what is true anyway: with
                    // an empty scheduler queue every submitted turn is on a
                    // lane, so this one is ingesting and only its numerator is
                    // missing; with turns queued, name the queue. "Queued, not
                    // stuck" is the first thing anyone asks about a slow turn.
                    None if lane.phase == TurnPhase::Waiting => {
                        if queued == 0 {
                            "prefill".to_string()
                        } else {
                            format!("queued behind {queued} turn(s)")
                        }
                    }
                    None => continue,
                };
                if stage != lane.stage {
                    lane.stage = stage.clone();
                    let _ = lane.events.send(WorkerEvent::Stage(stage));
                }
            }
            // Prefill occupies the shared worker. Every completed chunk feeds
            // every waiting receiver, even with no attributable lane. The last
            // chunk has already left Prefilling, so count its event as well.
            // A queued turn also waits on other lanes' decode/retirement.
            for lane in jobs.values() {
                if ingest_moved || prefill_finished || (step_moved && lane.phase == TurnPhase::Waiting) {
                    let _ = lane.events.send(WorkerEvent::Activity);
                }
            }
        }
    }

    /// Streamed back to the blocked caller while a job runs on the session
    /// thread: per-token progress, then exactly one Done.
    enum WorkerEvent {
        /// Actual work on the shared worker that this turn is waiting on.
        Activity,
        Stage(String),
        Token(u32, u32),
        /// Chat serving facts as they become known — warmth at prefill, the
        /// think split as the reply grows.
        Serving(crate::backend::ServingUpdate),
        /// Full assistant text so far — a monotonically growing,
        /// prefix-stable snapshot (never a delta), emitted once per decode
        /// chunk. Receivers replace, not append.
        Text(String),
        Done(Result<String, String>),
    }

    enum WorkerMsg {
        Expand(ExpandJob, CancelToken, mpsc::Sender<WorkerEvent>),
    }

    /// Owns the dedicated session thread. `LlamaSession` is `!Send`, so the
    /// session is built and used only on that thread; this handle is Send.
    /// The thread — and the resident weights — live for as long as the
    /// backend instance, which the server worker keeps across jobs.
    /// Clone is a second handle to the SAME resident session, not a second
    /// session: the struct is one channel to the thread that owns the weights.
    /// That is what lets several turns be in flight at once.
    #[derive(Clone)]
    pub struct LlamaWorker {
        pub(super) format: ChatFormat,
        tx: mpsc::Sender<WorkerMsg>,
        gone: std::sync::Arc<std::sync::Mutex<Option<mpsc::Receiver<()>>>>,
        memory: Option<makepad_ai_llm::SessionMemory>,
        max_context: u32,
    }

    impl LlamaWorker {
        pub fn spawn(
            model: makepad_ai_llm::LlamaModel,
            config: LlamaSessionConfig,
            mmproj: Option<PathBuf>,
            model_id: String,
            progress: crate::backend::ProgressSink,
        ) -> Result<Self, String> {
            use std::time::{Duration, Instant};
            let format = ChatFormat::for_architecture(&model.architecture);
            enum BootEvt {
                Progress(String, f64),
                Ready(Result<(Option<makepad_ai_llm::SessionMemory>, u32), String>),
            }
            let (tx, rx) = mpsc::channel::<WorkerMsg>();
            let (boot_tx, boot_rx) = mpsc::channel::<BootEvt>();
            // Dropped with the thread's state (after the session): the
            // receiver sees the device memory is back.
            let (gone_tx, gone_rx) = mpsc::channel::<()>();
            std::thread::Builder::new()
                .name("llm-expander".to_string())
                .spawn(move || {
                    let _gone = gone_tx;
                    let session = match LlamaSession::from_owned_model_with_progress(
                        model,
                        config,
                        &mut |stage, frac| {
                            let _ = boot_tx.send(BootEvt::Progress(stage.to_string(), frac));
                        },
                    ) {
                        Ok(session) => session,
                        Err(err) => {
                            let _ = boot_tx.send(BootEvt::Ready(Err(format!("{err:?}"))));
                            return;
                        }
                    };
                    let lanes = config.max_sequences.max(1) as usize;
                    let mmproj = mmproj.filter(|_| vision_mode() != "off");
                    let geometry = Arc::new(Geometry::new(mmproj.clone(), image_px(), lanes));
                    if let Err(err) = geometry.read() {
                        eprintln!("[llm-worker] vision geometry: {err}");
                    }
                    let _facts = resident::publish(model_id.clone(), session.shared_vocab(), geometry.clone());
                    crate::lane_advert::publish(crate::lane_advert::LaneFacts::idle(
                        model_id.clone(),
                        lanes as u64,
                        session.max_context() as u64,
                    ));
                    let _ = boot_tx.send(BootEvt::Ready(Ok((session.memory().ok(), session.max_context() as u32))));
                    if lanes > 1 {
                        run_lane_worker(session, config, model_id.clone(), &geometry, rx);
                    } else {
                        let reader = crate::vision_backend::PictureReader::of(&session);
                        let ready = super::gemma4_chat::EmptySession::of(&session).and_then(|empty| Ok((empty, reader?)));
                        let (empty, reader) = match ready {
                            Ok(ready) => ready,
                            Err(err) => return eprintln!("[llm-worker] {err}"),
                        };
                        let mut session = LiveSession { session, empty };
                        let mut prefix = super::PrefixCache::default();
                        let mut kept = super::KeptPrefixes::default();
                        let mut vision = ChatVision::new(mmproj, model_id.clone(), geometry, reader);
                        if vision.load_at_start() {
                            if let Err(err) = vision.warm() {
                                eprintln!("[llm-worker] vision tower at start: {err}");
                            }
                        }
                        while let Ok(WorkerMsg::Expand(mut job, cancel, events)) = rx.recv() {
                            if let Err(err) = write_turns(format, session.vocab(), &mut job) {
                                let _ = events.send(WorkerEvent::Done(Err(err)));
                                continue;
                            }
                            // A turn occupies its lane for its duration.
                            // Claimed survives the turn — the conversation's KV
                            // stays resident and its next turn comes back here.
                            crate::lane_advert::lane_entered();
                            let mut room = job_room(&job, format, &model_id, &vision.geometry, session.vocab(), session.max_context());
                            let result = run_expand(
                                &mut session,
                                &mut prefix,
                                &mut kept,
                                &mut vision,
                                &job,
                                &cancel,
                                &events,
                                &mut room,
                            );
                            publish_room(&events, room);
                            crate::lane_advert::lane_left();
                            let _ = events.send(WorkerEvent::Done(result));
                        }
                    }
                    crate::lane_advert::clear();
                    // Sender dropped -> backend dropped: session unloads here.
                })
                .map_err(|e| format!("spawn llm worker: {e}"))?;
            // A load reports named phases (parse, vocab, plan, mmap, device,
            // cache, reserve k/n, gguf upload, compile k/n), but a phase is
            // still ONE tick and some of them are long: building and planning a
            // 62-layer decode graph takes tens of seconds and has nothing to
            // say while it does. A bar frozen at 85% is indistinguishable from
            // a hung box, so the wait itself is reported: between phases the
            // last stage is re-emitted with the seconds it has been running and
            // a fraction that creeps, asymptotically, toward a small headroom
            // above the phase's own mark.
            //
            // The creep can never overtake the next real phase because the
            // reported fraction is held MONOTONE — a real mark below what the
            // creep already showed keeps the bar still and updates the label,
            // which is what a reader wants anyway. It is a liveness signal, not
            // a measurement, and the elapsed seconds are the honest part.
            const HEARTBEAT: Duration = Duration::from_millis(250);
            /// How far above a phase's own mark the creep may reach.
            const CREEP_HEADROOM: f64 = 0.03;
            /// Time constant of the approach: ~63% of the headroom at 12s.
            const CREEP_TAU: f64 = 12.0;
            /// Below this the wait is not worth narrating.
            const CREEP_ANNOUNCE_AFTER: f64 = 3.0;
            let mut stage = String::from("load llm");
            let mut mark = 0.10_f64;
            let mut shown = 0.0_f64;
            let mut phase_started = Instant::now();
            let (memory, max_context) = loop {
                match boot_rx.recv_timeout(HEARTBEAT) {
                    Ok(BootEvt::Progress(next_stage, next_mark)) => {
                        stage = next_stage;
                        mark = next_mark;
                        phase_started = Instant::now();
                        shown = shown.max(mark);
                        progress(&stage, shown);
                    }
                    Ok(BootEvt::Ready(result)) => break result?,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        let elapsed = phase_started.elapsed().as_secs_f64();
                        let crept =
                            mark + CREEP_HEADROOM * (1.0 - (-elapsed / CREEP_TAU).exp());
                        shown = shown.max(crept);
                        if elapsed >= CREEP_ANNOUNCE_AFTER {
                            progress(&format!("{stage} ({elapsed:.0}s)"), shown);
                        } else {
                            progress(&stage, shown);
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        return Err("llm worker died during load".to_string())
                    }
                }
            };
            Ok(Self { format, tx, gone: std::sync::Arc::new(std::sync::Mutex::new(Some(gone_rx))), memory, max_context })
        }

        pub fn max_context(&self) -> u32 {
            self.max_context
        }

        /// The session's own accounting of its device bytes, from its load.
        pub fn memory(&self) -> Option<makepad_ai_llm::SessionMemory> {
            self.memory
        }

        /// Drops this handle and waits until the session thread has dropped
        /// the session, so its device memory is free before anything else
        /// loads (a rebuilt session would otherwise briefly need twice the
        /// weights). Other clones of the handle keep the thread alive; the
        /// wait then ends when the last one goes.
        pub fn close(self) {
            let gone = self.gone.lock().unwrap().take();
            drop(self.tx);
            if let Some(gone) = gone {
                let _ = gone.recv();
            }
        }

        /// Blocks until the expansion finishes, forwarding per-token events
        /// into `on_token`. Cancellation: the shared token is checked on the
        /// session thread between generated tokens; the run then reports
        /// Err("cancelled").
        #[allow(clippy::too_many_arguments)]
        pub fn expand(
            &self,
            job: ExpandJob,
            cancel: CancelToken,
            on_token: &mut dyn FnMut(u32, u32),
            on_stage: &mut dyn FnMut(&str),
            on_text: &mut dyn FnMut(&str),
            on_serving: crate::backend::ServingSink,
        ) -> Result<String, String> {
            use std::time::{Duration, Instant};
            let (event_tx, event_rx) = mpsc::channel();
            self.tx
                .send(WorkerMsg::Expand(job, cancel.clone(), event_tx))
                .map_err(|_| "llm worker thread is gone".to_string())?;
            let policy = super::StallPolicy::from_env();
            let mut clock = super::TurnActivity::new(Instant::now());
            let mut stage = "waiting for a lane".to_string();
            loop {
                if cancel.is_cancelled() {
                    return Err("cancelled".to_string());
                }
                match event_rx.recv_timeout(Duration::from_millis(200)) {
                    Ok(event) => {
                        let resumed = clock.progress(Instant::now());
                        if resumed { on_stage(&stage); }
                        match event {
                            WorkerEvent::Activity => {}
                            WorkerEvent::Stage(name) => {
                                if name.starts_with("prefill") || name.starts_with("kv reuse") {
                                    clock.phase = super::TurnPhase::Prefill;
                                }
                                stage = name;
                                on_stage(&stage);
                            }
                            WorkerEvent::Token(k, max) => {
                                clock.phase = super::TurnPhase::Decode;
                                stage = format!("decode {k}/{max}");
                                on_token(k, max);
                            }
                            WorkerEvent::Text(text) => on_text(&text),
                            WorkerEvent::Serving(update) => on_serving(update),
                            WorkerEvent::Done(result) => return result,
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if let Some(verdict) = clock.poll(Instant::now(), &policy) {
                            let note = format!("not responding: no progress for {:.0}s during {}; Stop to cancel",
                                verdict.idle.as_secs_f64(), verdict.phase.name());
                            eprintln!("[llm-worker] {note}");
                            on_stage(&note);
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => return Err("llm worker dropped the reply".to_string()),
                }
            }
        }
    }

    /// The chat model's own vision tower (the registry's `mmproj` file),
    /// on the session thread, and the pictures it has encoded.
    ///
    /// Loaded on the first picture by default (`MAKEPAD_ASSET_AI_LLM_VISION=
    /// start` loads it with the session instead, `off` refuses pictures).
    /// Encoded pictures are kept by key (host memory, a few MB each) so a
    /// conversation re-prefilled after a miss does not encode them again.
    pub(super) struct ChatVision {
        mmproj: Option<PathBuf>,
        reader: crate::vision_backend::PictureReader,
        geometry: Arc<Geometry>,
        grid_mismatch_reported: bool,
        /// The chat model, whose resident size the tower adds to.
        model_id: String,
        tower: Option<crate::vision_backend::PictureTower>,
        encoded: Vec<(String, std::rc::Rc<EncodedImage>)>,
        /// The tower's device memory has been added to the model's figure.
        measured: bool,
    }

    pub(super) struct EncodedImage {
        embeddings: Vec<f32>,
        tokens_w: usize,
        tokens_h: usize,
    }

    /// Encoded pictures kept per worker.
    const ENCODED_KEEP: usize = 8;
    /// Longest picture edge fed to the tower (`MAKEPAD_ASSET_AI_LLM_IMAGE_PX`):
    /// 768 px is a 48x48 patch grid = 576 image tokens.
    const IMAGE_PX_DEFAULT: usize = 768;

    fn vision_mode() -> String {
        std::env::var("MAKEPAD_ASSET_AI_LLM_VISION")
            .map(|v| v.trim().to_ascii_lowercase())
            .unwrap_or_default()
    }

    fn image_px() -> usize {
        std::env::var("MAKEPAD_ASSET_AI_LLM_IMAGE_PX")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|px| *px >= 64)
            .unwrap_or(IMAGE_PX_DEFAULT)
    }

    impl ChatVision {
        pub(super) fn new(
            mmproj: Option<PathBuf>, model_id: String, geometry: Arc<Geometry>, reader: crate::vision_backend::PictureReader,
        ) -> Self {
            crate::control::set_vision(mmproj.is_some(), false);
            Self {
                geometry,
                mmproj, reader, model_id, grid_mismatch_reported: false,
                tower: None, encoded: Vec::new(), measured: false,
            }
        }

        pub(super) fn load_at_start(&self) -> bool {
            self.mmproj.as_ref().is_some_and(|path| path.is_file()) && vision_mode() == "start"
        }

        pub(super) fn tower(&mut self) -> Result<&mut crate::vision_backend::PictureTower, String> {
            if self.tower.is_none() {
                let path = self
                    .mmproj
                    .as_ref()
                    .ok_or_else(|| crate::protocol::NO_PICTURES.to_string())?;
                // A tower fetched on demand: the job that first needed it started the fetch.
                if !path.is_file() {
                    return Err(format!("{} yet: it is being fetched for the first picture", crate::protocol::NO_PICTURES));
                }
                let started = std::time::Instant::now();
                let mut tower = crate::vision_backend::PictureTower::load(path, Some(self.reader))?;
                tower.keep_one_graph();
                eprintln!(
                    "[llm-worker] vision tower resident on {} in {:.2}s ({}), pictures up to {} px",
                    tower.device_description(),
                    started.elapsed().as_secs_f64(),
                    path.display(),
                    self.geometry.image_px,
                );
                self.geometry.set(tower.config());
                self.tower = Some(tower);
                crate::control::set_vision(true, true);
            }
            Ok(self.tower.as_mut().unwrap())
        }

        /// Load the tower and compile its graph for a square picture of the
        /// configured size, so the first picture costs no load.
        pub(super) fn warm(&mut self) -> Result<(), String> {
            {
                // Flat grey, encoded through the same path a request takes.
                let started = std::time::Instant::now();
                let free_before = crate::residency::fresh_free_mb();
                let px = self.geometry.image_px;
                let tower = self.tower()?;
                let (width, height) = tower.config().warm_size(px);
                tower.encode(&vec![128u8; width * height * 3], width, height)?;
                if let (Some(before), Some(after)) = (free_before, crate::residency::fresh_free_mb()) {
                    self.measured = true;
                    let base = crate::control::model_mb(&self.model_id).unwrap_or(0);
                    crate::control::set_model_mb(&self.model_id, Some(base + before.saturating_sub(after)));
                }
                eprintln!(
                    "[llm-worker] vision tower warmed at {width}x{height} in {:.2}s",
                    started.elapsed().as_secs_f64()
                );
            }
            Ok(())
        }

        fn encode(
            &mut self,
            image: &crate::backend::ChatImage,
            events: &mpsc::Sender<WorkerEvent>,
        ) -> Result<std::rc::Rc<EncodedImage>, String> {
            if let Some(at) = self.encoded.iter().position(|(key, _)| *key == image.key) {
                let hit = self.encoded.remove(at);
                let encoded = hit.1.clone();
                self.encoded.push(hit);
                return Ok(encoded);
            }
            let _ = events.send(WorkerEvent::Stage("looking at the picture".to_string()));
            let started = std::time::Instant::now();
            let (rgb, width, height) = crate::vision_backend::decode_image_rgb8(&image.bytes)
                .map_err(|e| format!("{e}"))?;
            // The tower's device copy is made at its first encode (the
            // compiled graph holds it): that is where its memory shows.
            let free_before = if self.measured { None } else { crate::residency::fresh_free_mb() };
            let px = self.geometry.image_px;
            let tower = self.tower()?;
            let (fit_w, fit_h) = tower.config().fitted_size(width, height, px);
            let (rgb, width, height) =
                crate::vision_backend::downscale_to_fit(&rgb, width, height, fit_w.max(fit_h));
            let (embeddings, tokens_w, tokens_h) = tower.encode(&rgb, width, height)?;
            if let (Some(before), Some(after)) = (free_before, crate::residency::fresh_free_mb()) {
                self.measured = true;
                let base = crate::control::model_mb(&self.model_id).unwrap_or(0);
                crate::control::set_model_mb(&self.model_id, Some(base + before.saturating_sub(after)));
            }
            let encoded = std::rc::Rc::new(EncodedImage {
                embeddings,
                tokens_w,
                tokens_h,
            });
            eprintln!(
                "[llm-worker] picture {}: {width}x{height} -> {} tokens in {:.2}s",
                image.key,
                encoded.tokens_w * encoded.tokens_h,
                started.elapsed().as_secs_f64(),
            );
            self.encoded.push((image.key.clone(), encoded.clone()));
            if self.encoded.len() > ENCODED_KEEP {
                self.encoded.remove(0);
            }
            Ok(encoded)
        }
    }

    impl Drop for ChatVision {
        fn drop(&mut self) {
            crate::control::set_vision(self.mmproj.is_some(), false);
        }
    }

    /// A prompt ready to prefill: token runs and pictures, in order.
    enum PromptSeg {
        Tokens(Vec<i32>),
        Image(std::rc::Rc<EncodedImage>),
    }

    impl PromptSeg {
        fn len(&self) -> usize {
            match self {
                PromptSeg::Tokens(tokens) => tokens.len(),
                PromptSeg::Image(image) => image.tokens_w * image.tokens_h,
            }
        }
    }

    fn prompt_len(segs: &[PromptSeg]) -> usize {
        segs.iter().map(PromptSeg::len).sum()
    }

    enum MeasuredSeg<'a> {
        Tokens(Vec<i32>),
        /// A picture and its grid, when the tower's geometry is known.
        Picture(&'a crate::backend::ChatImage, (usize, usize)),
        Encoded(&'a crate::backend::ChatImage, std::rc::Rc<EncodedImage>),
    }

    impl MeasuredSeg<'_> {
        fn len(&self) -> usize {
            match self {
                Self::Tokens(tokens) => tokens.len(),
                Self::Picture(_, (w, h)) => w * h,
                Self::Encoded(_, image) => image.tokens_w * image.tokens_h,
            }
        }
    }

    fn prompt_key(segs: &[MeasuredSeg]) -> super::PromptKey {
        let mut key = super::PromptKey::default();
        for seg in segs {
            match seg {
                MeasuredSeg::Tokens(tokens) => key.ids.extend_from_slice(tokens),
                MeasuredSeg::Picture(image, _) | MeasuredSeg::Encoded(image, _) => {
                    key.ids.push(super::PromptKey::PICTURE);
                    key.pictures.push(image.key.clone());
                }
            }
        }
        key
    }

    /// Drops the first `held` tokens and pictures, which the KV has.
    fn skip_held(segs: &mut Vec<MeasuredSeg>, mut held: usize) {
        segs.retain_mut(|seg| match seg {
            MeasuredSeg::Tokens(tokens) => {
                let known = held.min(tokens.len());
                tokens.drain(..known);
                held -= known;
                !tokens.is_empty()
            }
            MeasuredSeg::Picture(..) | MeasuredSeg::Encoded(..) => {
                let known = held > 0;
                held -= usize::from(known);
                !known
            }
        });
    }

    /// Keep the tokenized runs for prefill. A picture with known geometry
    /// needs only its header here, even if its marker appears several times.
    fn measure_prompt<'a>(
        vision: &mut ChatVision,
        format: ChatFormat,
        text: &str,
        images: &'a [crate::backend::ChatImage],
        events: &mpsc::Sender<WorkerEvent>,
        mut tokenize: impl FnMut(&str, bool, bool) -> Result<Vec<i32>, String>,
    ) -> Result<Vec<MeasuredSeg<'a>>, String> {
        use crate::protocol::PromptPiece;
        let pieces = crate::protocol::split_chat_images(format, text);
        let last = pieces.len().saturating_sub(1);
        let mut segs = Vec::with_capacity(pieces.len());
        for (index, piece) in pieces.into_iter().enumerate() {
            match piece {
                PromptPiece::Text(text) => {
                    let tokens = tokenize(text, index == 0, index == last)?;
                    segs.push(MeasuredSeg::Tokens(tokens));
                }
                PromptPiece::Image(key) => {
                    let image = images.iter().find(|image| image.key == key).ok_or_else(|| {
                        format!(
                            "the conversation shows picture {key} but this request does not \
                             carry it (resend each turn's images with it)"
                        )
                    })?;
                    segs.push(if let Some(config) = vision.geometry.read()? {
                        let (w, h) = crate::vision_backend::image_dimensions(&image.bytes)
                            .map_err(|e| e.to_string())?;
                        MeasuredSeg::Picture(image, vision.geometry.fitted_grid(config, w, h)?)
                    } else {
                        // No header yet. Keep the original encode path and its refusal.
                        MeasuredSeg::Encoded(image, vision.encode(image, events)?)
                    });
                }
            }
        }
        Ok(segs)
    }

    // Build the receipt from the request's actual image headers. A missing
    // tower or undeliverable picture leaves its count unknown, even on error.
    fn job_room(
        job: &ExpandJob,
        format: ChatFormat,
        model: &str,
        geometry: &Geometry,
        vocab: &makepad_ai_llm::LlamaVocab,
        window: usize,
    ) -> Option<crate::protocol::ChatMeasure> {
        if job.kind != "chat" {
            return None;
        }
        let pictures = crate::protocol::split_chat_images(format, &job.prompt_text)
            .into_iter()
            .filter_map(|piece| {
                let crate::protocol::PromptPiece::Image(key) = piece else {
                    return None;
                };
                let tokens = job.images.iter().find(|pic| pic.key == key).and_then(|pic| {
                    let (w, h) = crate::vision_backend::image_dimensions(&pic.bytes).ok()?;
                    let (w, h) = geometry.grid(w, h).ok()??;
                    Some((w * h) as u64)
                });
                Some(crate::protocol::PictureTokens { key: key.into(), tokens })
            })
            .collect();
        let tail = super::tokenize_run(vocab, &job.tail_text, false, false).ok().map(|ids| ids.len());
        Some(super::chat_measure::measurement(model, window, job.max_tokens, None, tail, pictures, geometry.sees()))
    }

    fn record_count(room: &mut Option<crate::protocol::ChatMeasure>, prompt: usize) {
        if let Some(room) = room {
            room.prompt_tokens = Some(prompt as u64);
            room.fits = Some(super::fits_window(prompt, room.reserve as usize, room.window as usize));
        }
    }

    fn publish_room(events: &mpsc::Sender<WorkerEvent>, room: Option<crate::protocol::ChatMeasure>) {
        if let Some(room) = room {
            let _ = events.send(WorkerEvent::Serving(crate::backend::ServingUpdate::Measure(room)));
        }
    }

    fn encode_if_fits(
        measured: Vec<MeasuredSeg<'_>>,
        vision: &mut ChatVision,
        events: &mpsc::Sender<WorkerEvent>,
        window: usize,
        occupied: usize,
        budget: u32,
        room: &mut Option<crate::protocol::ChatMeasure>,
    ) -> Result<Vec<PromptSeg>, String> {
        let count: usize = measured.iter().map(MeasuredSeg::len).sum();
        record_count(room, occupied + count);
        check_fits(occupied + count, budget, window)?;

        let mut ready = Vec::with_capacity(measured.len());
        for seg in measured {
            ready.push(match seg {
                MeasuredSeg::Tokens(tokens) => PromptSeg::Tokens(tokens),
                MeasuredSeg::Encoded(_, encoded) => PromptSeg::Image(encoded),
                MeasuredSeg::Picture(image, grid) => {
                    let encoded = vision.encode(image, events)?;
                    if grid != (encoded.tokens_w, encoded.tokens_h) {
                        if !vision.grid_mismatch_reported {
                            eprintln!(
                                "[llm-worker] picture {}: header grid {}x{}, encoded {}x{}; using encoded grid",
                                image.key, grid.0, grid.1, encoded.tokens_w, encoded.tokens_h,
                            );
                            vision.grid_mismatch_reported = true;
                        }
                        if let Some(room) = room {
                            for pic in room.pictures.iter_mut().filter(|p| p.key == image.key) {
                                pic.tokens = Some((encoded.tokens_w * encoded.tokens_h) as u64);
                            }
                        }
                    }
                    PromptSeg::Image(encoded)
                }
            });
        }
        let actual = prompt_len(&ready);
        if actual != count {
            record_count(room, occupied + actual);
            check_fits(occupied + actual, budget, window)?;
        }
        Ok(ready)
    }

    /// What a turn needs of the session. Tests run turns on one without a model.
    trait TurnSession {
        type State;
        fn vocab(&self) -> &makepad_ai_llm::LlamaVocab;
        fn format(&self) -> ChatFormat;
        fn max_context(&self) -> usize;
        fn prefill_batch(&self) -> usize;
        /// Every position the session holds; a picture takes one per soft token.
        fn token_ids(&self) -> &[i32];
        fn clear(&mut self) -> makepad_ai_llm::Result<()>;
        fn save(&self) -> makepad_ai_llm::Result<Self::State>;
        fn restore(&mut self, state: &Self::State) -> makepad_ai_llm::Result<()>;
        /// The tokens and the host bytes a saved state holds.
        fn state_size(state: &Self::State) -> (usize, usize);
        fn append_tokens(&mut self, tokens: &[i32]) -> makepad_ai_llm::Result<()>;
        fn append_picture(&mut self, image: &EncodedImage) -> makepad_ai_llm::Result<()>;
        fn generate(
            &mut self, max_new: usize, sampling: LlamaSamplingParams, sampler: &mut LlamaSamplerState,
        ) -> makepad_ai_llm::Result<(Vec<i32>, LlamaStopReason)>;
    }

    struct LiveSession {
        session: LlamaSession,
        empty: super::gemma4_chat::EmptySession,
    }

    impl TurnSession for LiveSession {
        type State = makepad_ai_llm::LlamaSessionState;

        fn vocab(&self) -> &makepad_ai_llm::LlamaVocab {
            self.session.vocab()
        }

        fn format(&self) -> ChatFormat {
            ChatFormat::for_architecture(&self.session.model().architecture)
        }

        fn max_context(&self) -> usize {
            self.session.max_context()
        }

        fn prefill_batch(&self) -> usize {
            self.session.config().prefill_batch_size.max(1)
        }

        fn token_ids(&self) -> &[i32] {
            self.session.token_ids()
        }

        fn clear(&mut self) -> makepad_ai_llm::Result<()> {
            self.empty.restore(&mut self.session)
        }

        fn save(&self) -> makepad_ai_llm::Result<Self::State> {
            self.session.save_state()
        }

        fn restore(&mut self, state: &Self::State) -> makepad_ai_llm::Result<()> {
            self.session.restore_state(state)
        }

        fn state_size(state: &Self::State) -> (usize, usize) {
            (state.token_count(), state.state_bytes())
        }

        fn append_tokens(&mut self, tokens: &[i32]) -> makepad_ai_llm::Result<()> {
            self.session.append_tokens(tokens)
        }

        fn append_picture(&mut self, image: &EncodedImage) -> makepad_ai_llm::Result<()> {
            self.session.append_image_embeddings(&image.embeddings, image.tokens_w, image.tokens_h)
        }

        fn generate(
            &mut self, max_new: usize, sampling: LlamaSamplingParams, sampler: &mut LlamaSamplerState,
        ) -> makepad_ai_llm::Result<(Vec<i32>, LlamaStopReason)> {
            let generated = self.session.continue_sampled_with(max_new, sampling, sampler)?;
            Ok((generated.token_ids, generated.stop_reason))
        }
    }

    fn append_prompt(
        session: &mut impl TurnSession,
        segs: &[PromptSeg],
        cancel: &CancelToken,
        progress: &mut dyn FnMut(usize, usize),
    ) -> Result<(), String> {
        let total = prompt_len(segs);
        let mut done = 0usize;
        for seg in segs {
            match seg {
                PromptSeg::Tokens(tokens) => {
                    // The session's progress callback cannot return an error.
                    // Submit its normal batch size so a paused cancellation
                    // can stop before the next chunk enters the session.
                    let batch = session.prefill_batch();
                    progress(done, total);
                    for chunk in tokens.chunks(batch) {
                        cancel.yield_if_preempted().map_err(|e| e.to_string())?;
                        session.append_tokens(chunk).map_err(|e| format!("{e:?}"))?;
                        done += chunk.len();
                        progress(done, total);
                    }
                }
                PromptSeg::Image(image) => {
                    cancel.yield_if_preempted().map_err(|e| e.to_string())?;
                    session
                        .append_picture(image)
                        .map_err(|e| format!("picture: {e:?}"))?;
                    done += image.tokens_w * image.tokens_h;
                    progress(done, total);
                }
            }
        }
        Ok(())
    }

    #[cfg(test)]
    use super::DECODE_RESERVE;

    #[cfg(test)]
    mod overflow_tests {
        use super::*;

        const QWEN: crate::vision_backend::PictureReader =
            crate::vision_backend::PictureReader { gemma4: false, width: 16 };

        #[test]
        fn nemochonk_uses_mistral_sampling_and_think_counts_across_chunk_edges() {
            use crate::backend::ServingUpdate;
            use makepad_ai_llm::LlamaArchitecture;
            let format = ChatFormat::for_architecture(&LlamaArchitecture::NemoChonk);
            assert_eq!(format, ChatFormat::MistralV15);
            let job = ExpandJob {
                prompt_text: "[INST]Question[/INST]".into(), tail_text: "Question".into(),
                max_tokens: 32, temperature: 1.0, seed: 1, kind: "chat".into(),
                session: String::new(), images: Vec::new(),
            };
            assert_eq!(sampling(format, &job, (0.0, 0.0, 0)).top_p, 1.0);
            let mut counter = ThinkCounter::new(format, &job.prompt_text);
            for piece in ["[THINK]", "think", "[/TH"] {
                counter.observe(piece);
            }
            assert!(matches!(counter.update(), ServingUpdate::Think { think: 3, visible: None }));
            for piece in ["INK]", "answer", "here"] {
                counter.observe(piece);
            }
            assert!(matches!(counter.update(), ServingUpdate::Think { think: 4, visible: Some(2) }));
            for arch in [LlamaArchitecture::Qwen4, LlamaArchitecture::DeepSeekV41, LlamaArchitecture::MiniMaxM3] {
                let format = ChatFormat::for_architecture(&arch);
                assert_eq!(format, ChatFormat::ChatMl);
                assert_eq!(sampling(format, &job, (0.0, 0.0, 0)).top_p, 0.95);
                let mut counter = ThinkCounter::new(format, "<think>\n");
                for piece in ["a", "b", "</think>", "c"] {
                    counter.observe(piece);
                }
                assert!(matches!(counter.update(), ServingUpdate::Think { think: 3, visible: Some(1) }));
            }
        }

        #[test]
        fn picture_headers_count_the_tower_grid_before_encoding() {
            use crate::backend::ChatImage;
            use crate::protocol::chat_image_marker;
            use crate::vision_backend::{decode_image_rgb8, downscale_to_fit};
            use makepad_ai_llm::{preprocess_rgb8, VisionConfig};

            let config = VisionConfig {
                image_size: 768, patch_size: 16, n_merge: 2, min_pixels: 8 * 32 * 32,
                max_pixels: 64 * 32 * 32, image_mean: [0.0; 3], image_std: [1.0; 3],
                n_embd: 16, n_ffn: 16, n_layers: 1, n_heads: 1, proj_dim: 16, eps: 1e-6,
            };
            let px = IMAGE_PX_DEFAULT;
            let shapes = [
                (96, 96, (3, 3)), (151, 53, (5, 2)), (53, 151, (2, 5)),
                (5, 5, (3, 3)), (px, 64, (px / 32, 2)),
                (2 * px + 1, 96, (px / 32, 1)), (320, 320, (8, 8)),
            ];
            let mut prompt = String::from("Compare the pictures ");
            let mut images = Vec::new();
            let mut grids = Vec::new();
            for (i, (w, h, expected)) in shapes.into_iter().enumerate() {
                let bytes = match i {
                    1 => crate::testpattern::encode_png_rgba(&vec![0; w * h * 4], w, h)
                        .expect("the wide RGBA fixture must encode"),
                    2 => {
                        let mut jpeg = Vec::new();
                        jpeg_encoder::Encoder::new(&mut jpeg, 85)
                            .encode(&vec![0; w * h * 3], w as u16, h as u16, jpeg_encoder::ColorType::Rgb)
                            .expect("the tall JPEG fixture must encode");
                        jpeg
                    }
                    _ => crate::testpattern::encode_png_rgb8(&vec![0; w * h * 3], w, h)
                        .expect("the RGB fixture must encode"),
                };
                let (rgb, width, height) = decode_image_rgb8(&bytes).expect("the reference image must decode");
                let (rgb, width, height) = downscale_to_fit(&rgb, width, height, px);
                let prepared = preprocess_rgb8(&rgb, width, height, &config)
                    .expect("the reference pixels must reach the tower's preprocessing");
                let grid = (prepared.tokens_w(), prepared.tokens_h());
                assert_eq!(grid, expected, "the tower's grid changed for {w}x{h}");
                grids.push(grid);
                let key = format!("{i:016x}");
                prompt.push_str(&chat_image_marker(&key));
                images.push(ChatImage { key, bytes: std::sync::Arc::new(bytes) });
            }
            prompt.push_str(&chat_image_marker(&images[0].key));
            grids.push(grids[0]);
            let (events, stages) = mpsc::channel();
            let mut vision = ChatVision::new(None, String::new(), Arc::new(Geometry::new(None, px, 1)), QWEN);
            vision.geometry.set(crate::vision_backend::PictureConfig::Qwen(config));
            // One token per text run in this fixture. The real request uses its session vocab.
            let measure = |vision: &mut ChatVision| {
                measure_prompt(vision, ChatFormat::ChatMl, &prompt, &images, &events, |_, _, _| Ok(vec![1]))
                    .expect("measuring all markers must work without weights")
            };
            let plan = measure(&mut vision);
            let counted: Vec<_> = plan.iter().filter_map(|seg| match seg {
                MeasuredSeg::Picture(_, grid) => Some(*grid),
                _ => None,
            }).collect();
            assert_eq!(counted, grids, "header grids must match the tower in order, including the repeated picture");
            let tokens = grids.len() + 1 + grids.iter().map(|(w, h)| w * h).sum::<usize>();
            let room = tokens + DECODE_RESERVE;
            let refusal = encode_if_fits(plan, &mut vision, &events, room - 1, 0, 512, &mut None).err()
                .expect("one token over must refuse before touching the tower");
            assert_eq!(Some(refusal), overflow_message(tokens, DECODE_RESERVE, room - 1),
                "the refusal must name the full prompt count and the actual window");
            assert!(stages.try_recv().is_err(), "a refused request must never start looking at a picture");

            // Supply cache hits with the actual CPU-preprocessed grids. No GPU or weights.
            for (image, &(tokens_w, tokens_h)) in images.iter().zip(&grids) {
                vision.encoded.push((image.key.clone(), std::rc::Rc::new(EncodedImage {
                    embeddings: Vec::new(), tokens_w, tokens_h,
                })));
            }
            let ready = encode_if_fits(measure(&mut vision), &mut vision, &events, room, 0, 512, &mut None)
                .expect("an exact fit including the answer reserve must be admitted");
            assert_eq!(prompt_len(&ready), tokens, "the prefill must carry every text run and both occurrences of the repeated grid");
        }

        // A header-only BPE vocabulary. ChatML boundaries are real control
        // tokens and ordinary bytes fall back to '?' (no model or weights).
        fn test_vocab(model: &str) -> Arc<makepad_ai_llm::LlamaVocab> {
            fn string(bytes: &mut Vec<u8>, s: &str) {
                bytes.extend_from_slice(&(s.len() as u64).to_le_bytes());
                bytes.extend_from_slice(s.as_bytes());
            }
            let mut bytes = b"GGUF".to_vec();
            bytes.extend_from_slice(&3u32.to_le_bytes());
            bytes.extend_from_slice(&0u64.to_le_bytes());
            bytes.extend_from_slice(&4u64.to_le_bytes());
            string(&mut bytes, "tokenizer.ggml.model");
            bytes.extend_from_slice(&8u32.to_le_bytes());
            string(&mut bytes, "gpt2");
            string(&mut bytes, "tokenizer.ggml.tokens");
            bytes.extend_from_slice(&9u32.to_le_bytes());
            bytes.extend_from_slice(&8u32.to_le_bytes());
            let pieces = ["?", "<|im_start|>", "<|im_end|>", "<|vision_start|>", "<|vision_end|>"];
            bytes.extend_from_slice(&(pieces.len() as u64).to_le_bytes());
            for piece in pieces {
                string(&mut bytes, piece);
            }
            string(&mut bytes, "tokenizer.ggml.token_type");
            bytes.extend_from_slice(&9u32.to_le_bytes());
            bytes.extend_from_slice(&5u32.to_le_bytes());
            bytes.extend_from_slice(&(pieces.len() as u64).to_le_bytes());
            for kind in [1i32, 3, 3, 3, 3] {
                bytes.extend_from_slice(&kind.to_le_bytes());
            }
            string(&mut bytes, "tokenizer.ggml.unknown_token_id");
            bytes.extend_from_slice(&4u32.to_le_bytes());
            bytes.extend_from_slice(&0u32.to_le_bytes());
            let path = std::env::temp_dir().join(format!("{model}-{}.gguf", std::process::id()));
            std::fs::write(&path, bytes).expect("the fixture vocabulary must be writable");
            let header = makepad_ai_llm::GgufFile::open(&path).expect("the fixture header must parse");
            std::fs::remove_file(path).expect("the fixture must be removed after reading its header");
            Arc::new(
                makepad_ai_llm::LlamaVocab::from_gguf(&header)
                    .expect("the fixture must use the real BPE tokenizer"),
            )
        }

        #[test]
        fn a_warm_chat_prefills_every_token_in_the_resident_measure() {
            use super::super::{tokenize_run, PrefixCache, PrefixOutcome, PrefixOwner, PromptKey};
            use crate::protocol::{ChatRoomRequest, ChatRoomRow, CHAT_COMMIT_SUFFIX};

            let model = "warm-prefix-test";
            let vocab = test_vocab(model);
            let _resident = resident::publish(
                model.into(),
                vocab.clone(),
                Arc::new(Geometry::new(None, 768, 1)),
            );
            let row = |role: &str, text: &str| ChatRoomRow {
                role: role.into(),
                text: text.into(),
                images: None,
            };
            let mut request = ChatRoomRequest {
                model: model.into(),
                chat_system: Some("Help".into()),
                chat_messages: Some(vec![row("user", "Japan?")]),
                ..Default::default()
            };
            let first = resident::render_request(&mut request.clone(), |_| {});
            let reply = "Tokyo.";
            request
                .chat_messages
                .as_mut()
                .unwrap()
                .extend([row("assistant", reply), row("user", "Italy?")]);
            let second = resident::render_request(&mut request.clone(), |_| {});
            let measured = super::super::chat_measure::measure(request)
                .expect("the resident model must measure turn two");

            let tokens = |text: &str| tokenize_run(&vocab, text, true, true).unwrap();
            let key = |ids: Vec<i32>| PromptKey { ids, pictures: Vec::new() };
            let mut held = tokens(&first);
            held.extend(tokenize_run(&vocab, reply, false, false).unwrap());
            let owner = PrefixOwner::new("chat", "", &first);
            let mut cache = PrefixCache::default();
            cache.commit(&owner, key(held.clone()));
            let whole = tokens(&second);
            assert_eq!(
                cache.classify(&owner, &key(whole.clone())),
                PrefixOutcome::Hit,
                "an echoed reply must reuse the first turn"
            );
            assert_eq!(
                Some(whole.len() as u64),
                measured.prompt_tokens,
                "the warm KV must contain every token charged by the resident measure"
            );
            let mut delta = vec![MeasuredSeg::Tokens(whole.clone())];
            skip_held(&mut delta, held.len());
            let [MeasuredSeg::Tokens(delta)] = &delta[..] else { panic!("one run of text is left") };
            assert_eq!([held, delta.clone()].concat(), whole, "warm and cold prefills must put the same tokens in the KV");
            assert!(
                vocab.decode_tokens(delta).unwrap().starts_with(CHAT_COMMIT_SUFFIX.trim_end()),
                "the next prefill must supply the assistant's end-of-turn marker"
            );
        }

        /// A session that remembers what it was fed, and answers from a script.
        struct FakeSession {
            vocab: Arc<makepad_ai_llm::LlamaVocab>,
            ids: Vec<i32>,
            /// What each position stands for: a token, or a picture's embedding.
            fed: Vec<i64>,
            replies: std::collections::VecDeque<Vec<i32>>,
            /// Raised once the session holds this many positions.
            cancel_at: Option<(usize, CancelToken)>,
            appended: usize,
        }

        impl FakeSession {
            fn new() -> Self {
                Self {
                    vocab: super::super::gemma4_chat::tests::vocab(true),
                    ids: Vec::new(), fed: Vec::new(), replies: Default::default(), cancel_at: None, appended: 0,
                }
            }

            fn fed(&mut self, ids: &[i32], fed: impl Iterator<Item = i64>) {
                self.ids.extend_from_slice(ids);
                self.fed.extend(fed.take(ids.len()));
                self.appended += ids.len();
                if let Some((_, cancel)) = self.cancel_at.as_ref().filter(|(at, _)| self.ids.len() >= *at) {
                    cancel.cancel();
                }
            }
        }

        impl TurnSession for FakeSession {
            type State = (Vec<i32>, Vec<i64>);
            fn vocab(&self) -> &makepad_ai_llm::LlamaVocab { &self.vocab }
            fn format(&self) -> ChatFormat { ChatFormat::Gemma4 }
            fn max_context(&self) -> usize { 4096 }
            fn prefill_batch(&self) -> usize { 64 }
            fn token_ids(&self) -> &[i32] { &self.ids }
            fn clear(&mut self) -> makepad_ai_llm::Result<()> { self.restore(&Default::default()) }
            fn save(&self) -> makepad_ai_llm::Result<Self::State> { Ok((self.ids.clone(), self.fed.clone())) }
            fn restore(&mut self, state: &Self::State) -> makepad_ai_llm::Result<()> {
                (self.ids, self.fed) = state.clone();
                Ok(())
            }
            fn state_size(state: &Self::State) -> (usize, usize) { (state.0.len(), state.0.len()) }
            fn append_tokens(&mut self, tokens: &[i32]) -> makepad_ai_llm::Result<()> {
                self.fed(tokens, tokens.iter().map(|&id| id as i64));
                Ok(())
            }
            fn append_picture(&mut self, image: &EncodedImage) -> makepad_ai_llm::Result<()> {
                let picture = -1 - image.embeddings[0] as i64;
                self.fed(&vec![0; image.tokens_w * image.tokens_h], std::iter::repeat(picture));
                Ok(())
            }
            fn generate(
                &mut self, _: usize, _: LlamaSamplingParams, _: &mut LlamaSamplerState,
            ) -> makepad_ai_llm::Result<(Vec<i32>, LlamaStopReason)> {
                let reply = self.replies.pop_front().unwrap_or_default();
                self.append_tokens(&reply)?;
                Ok((reply, LlamaStopReason::EndOfSequence))
            }
        }

        /// One worker's state, with pictures 0.. already encoded on one grid.
        struct Turns {
            session: FakeSession,
            prefix: super::super::PrefixCache,
            kept: super::super::KeptPrefixes<(Vec<i32>, Vec<i64>)>,
            vision: ChatVision,
        }

        fn picture(n: usize) -> crate::backend::ChatImage {
            crate::backend::ChatImage { key: format!("{n:016x}"), bytes: Arc::new(Vec::new()) }
        }

        impl Turns {
            fn new() -> Self {
                let reader = crate::vision_backend::PictureReader { gemma4: true, width: 1 };
                let mut vision = ChatVision::new(None, String::new(), Arc::new(Geometry::new(None, 768, 1)), reader);
                for n in 0..3 {
                    let encoded = EncodedImage { embeddings: vec![n as f32], tokens_w: 2, tokens_h: 2 };
                    vision.encoded.push((picture(n).key, std::rc::Rc::new(encoded)));
                }
                Self { session: FakeSession::new(), prefix: Default::default(), kept: Default::default(), vision }
            }

            fn turn(&mut self, session: &str, prompt: &str, pictures: &[usize], reply: &[i32]) -> Result<String, String> {
                let cancel = self.session.cancel_at.as_ref().map_or_else(CancelToken::new, |(_, cancel)| cancel.clone());
                self.session.replies = [reply.to_vec()].into();
                self.session.appended = 0;
                let job = ExpandJob {
                    prompt_text: prompt.into(), tail_text: String::new(), max_tokens: 64, temperature: 0.0, seed: 1,
                    kind: "chat".into(), session: session.into(), images: pictures.iter().map(|&n| picture(n)).collect(),
                };
                let (events, _updates) = mpsc::channel();
                run_expand(
                    &mut self.session, &mut self.prefix, &mut self.kept, &mut self.vision, &job, &cancel, &events, &mut None,
                )
            }

            /// Runs a turn and checks that the session then holds what a new
            /// one would. Returns how many positions the turn put in.
            fn same_as_cold(&mut self, session: &str, prompt: &str, pictures: &[usize], reply: &[i32]) -> usize {
                let answer = self.turn(session, prompt, pictures, reply).unwrap();
                let mut cold = Turns::new();
                assert_eq!(cold.turn(session, prompt, pictures, reply).unwrap(), answer);
                assert_eq!(self.session.fed, cold.session.fed, "stale KV after {prompt:?}");
                self.session.appended
            }

            fn text(&self, text: &str) -> Vec<i32> {
                self.session.vocab.tokenize(text, false, false).unwrap()
            }
        }

        const SHOWN: [&str; 2] =
            ["<|turn>user\n<|image><|image|>0000000000000000<image|>?", "<|turn>user\n<|image><|image|>0000000000000001<image|>?"];

        #[test]
        fn a_cancelled_turn_of_equal_length_leaves_nothing_to_continue() {
            let mut turns = Turns::new();
            let ok = turns.text("ok");
            turns.turn("a", "<|turn>user\nfirst", &[], &ok).unwrap();
            let a = turns.session.ids.len();
            // B leaves as many tokens as A's cancelled turn will.
            let abandoned = "<|turn>user\nfirstok<turn|>\nabandoned";
            let whole = turns.session.vocab.tokenize(abandoned, true, true).unwrap().len();
            let b = turns.session.vocab.tokenize("<|turn>user\n", true, true).unwrap().len() + ok.len();
            turns.turn("b", &format!("<|turn>user\n{}", "z".repeat(whole - b)), &[], &ok).unwrap();
            assert_eq!(turns.session.ids.len(), whole);

            turns.session.cancel_at = Some((whole, CancelToken::new()));
            assert_eq!(turns.turn("a", abandoned, &[], &ok).unwrap_err(), "cancelled");
            assert_eq!(turns.session.appended, whole - a, "A continued its kept state");
            assert_eq!(turns.session.ids.len(), whole, "the token count does not tell");
            turns.session.cancel_at = None;
            assert!(turns.prefix.live().is_none());
            turns.same_as_cold("a", "<|turn>user\nfirstok<turn|>\nwanted, and longer", &[], &ok);

            // The same for a live state, and for a turn that fails while it answers.
            turns.session.cancel_at = Some((0, CancelToken::new()));
            let next = "<|turn>user\nfirstok<turn|>\nwanted, and longerok<turn|>\n";
            assert!(turns.turn("a", &format!("{next}no"), &[], &ok).is_err());
            turns.session.cancel_at = None;
            turns.same_as_cold("a", &format!("{next}yes"), &[], &ok);
        }

        #[test]
        fn a_turn_stopped_in_its_last_tokens_is_not_kept() {
            let mut turns = Turns::new();
            let ok = turns.text("ok");
            let (first, second) = ("<|turn>user\nfirst", "<|turn>user\nfirstok<turn|>\nmore");
            let asked = turns.session.vocab.tokenize(first, true, true).unwrap().len();
            // The stop comes while the session writes the reply that ends the turn.
            turns.session.cancel_at = Some((asked + 1, CancelToken::new()));
            assert_eq!(turns.turn("a", first, &[], &ok).unwrap_err(), "cancelled");
            assert_eq!(turns.session.ids.len(), asked + ok.len(), "the reply was complete");
            turns.session.cancel_at = None;
            assert!(turns.prefix.live().is_none());
            assert_eq!(turns.same_as_cold("a", second, &[], &ok), turns.session.ids.len(), "the stopped turn was continued");
        }

        #[test]
        fn more_than_one_lane_refuses_a_picture_in_the_prompt_alone() {
            let job = |prompt: &str, images| ExpandJob {
                prompt_text: prompt.into(), tail_text: String::new(), max_tokens: 64, temperature: 0.0, seed: 1,
                kind: "chat".into(), session: String::new(), images,
            };
            let qwen = crate::protocol::chat_image_marker(&picture(0).key);
            assert!(shows_pictures(ChatFormat::Gemma4, &job(SHOWN[0], Vec::new())));
            assert!(shows_pictures(ChatFormat::ChatMl, &job(&qwen, Vec::new())));
            assert!(shows_pictures(ChatFormat::ChatMl, &job("look", vec![picture(0)])));
            // Another model's marker is text.
            assert!(!shows_pictures(ChatFormat::ChatMl, &job(SHOWN[0], Vec::new())));
            assert!(!shows_pictures(ChatFormat::Gemma4, &job(&qwen, Vec::new())));
        }

        #[test]
        fn only_the_same_tokens_and_the_same_chat_continue_a_kv() {
            let mut turns = Turns::new();
            let [a, b, ab] = ["a", "b", "ab"].map(|piece| turns.session.vocab.token_id(piece).unwrap());
            let (first, second) = ("<|turn>user\ngo", "<|turn>user\ngoab<turn|>\nmore");
            // The reply reads "ab" either way; only one is how the prompt is cut.
            turns.turn("s", first, &[], &[a, b]).unwrap();
            let whole = turns.same_as_cold("s", second, &[], &[]);
            assert_eq!(whole, turns.session.ids.len(), "another cut of the same text was reused");
            let mut turns = Turns::new();
            turns.turn("s", first, &[], &[ab]).unwrap();
            assert!(turns.same_as_cold("s", second, &[], &[]) < whole, "the same tokens were read again");

            // Two chats that open alike never share a state, live or kept.
            let mut turns = Turns::new();
            turns.turn("s", first, &[], &[ab]).unwrap();
            assert_eq!(turns.same_as_cold("t", second, &[], &[]), whole);
            assert_eq!(turns.kept.len(), 1);
            assert_eq!(turns.same_as_cold("u", second, &[], &[]), whole, "a kept state crossed chats");
            assert!(turns.same_as_cold("s", second, &[], &[]) < whole, "its own chat resumes it");

            // Long to short: nothing of the longer conversation stays.
            turns.same_as_cold("s", &format!("{second}{}", "z".repeat(200)), &[], &[ab]);
            turns.same_as_cold("s", first, &[], &[ab]);
        }

        #[test]
        fn pictures_are_part_of_what_a_kv_holds() {
            let mut turns = Turns::new();
            let ok = turns.text("ok");
            // Two pictures of one size leave the same token ids.
            for shown in [0, 1, 0, 1] {
                let next = |picture: usize| format!("{}ok<turn|>\nand now?", SHOWN[picture]);
                turns.same_as_cold("s", SHOWN[shown], &[shown], &ok);
                let appended = turns.same_as_cold("s", &next(1 - shown), &[1 - shown], &ok);
                assert_eq!(appended, turns.session.ids.len(), "the other picture's KV was reused");
                turns.same_as_cold("s", SHOWN[shown], &[shown], &ok);
                let appended = turns.same_as_cold("s", &next(shown), &[shown], &ok);
                assert!(appended < turns.session.ids.len(), "the picture's own chat stays warm");
            }

            // A warm prompt must carry its earlier pictures, and one that does
            // not leaves the state as it was.
            turns.turn("s", SHOWN[0], &[0], &ok).unwrap();
            let next = format!("{}ok<turn|>\nand now?", SHOWN[0]);
            let before = turns.session.fed.clone();
            let refused = turns.turn("s", &next, &[], &ok).unwrap_err();
            assert!(refused.contains("does not") && refused.contains("0000000000000000"), "{refused}");
            assert_eq!(turns.session.fed, before);
            assert!(turns.same_as_cold("s", &next, &[0], &ok) < turns.session.ids.len());
        }

        #[test]
        fn room_matches_admission_while_generation_is_busy() {
            use super::super::{
                apply_chat_thinking_control, llm_generate_streamed, tokenize_run,
            };
            use crate::protocol::*;
            use makepad_micro_serde::DeJson;

            let model = "room-test-qwen3.8";
            let vocab = test_vocab(model);
            let geometry = Arc::new(Geometry::new(None, 768, 1));
            geometry.set(crate::vision_backend::PictureConfig::Qwen(makepad_ai_llm::VisionConfig {
                image_size: 768,
                patch_size: 16,
                n_merge: 2,
                min_pixels: 32 * 32,
                max_pixels: 768 * 768,
                image_mean: [0.; 3],
                image_std: [1.; 3],
                n_embd: 16,
                n_ffn: 16,
                n_layers: 1,
                n_heads: 1,
                proj_dim: 16,
                eps: 1e-6,
            }));
            let registration = resident::publish(model.into(), vocab.clone(), geometry.clone());
            let bytes = crate::testpattern::encode_png_rgb8(&[0; 3], 1, 1).expect("one pixel must encode");
            let b64 = makepad_network::digest::base64_encode(&bytes);
            let key = chat_image_key(&b64);
            let body = |picture: &str| format!(r#"{{
                "model":"{model}", "chat_system":"Help", "thinking":false, "max_tokens":64, "prompt":"unused",
                "chat_messages":[
                    {{"role":"user","text":"Compare","images":[{picture},{picture}]}},
                    {{"role":"assistant","text":"I see them."}},
                    {{"role":"user","text":"Which fits?"}}
                ]
            }}"#);
            use makepad_micro_serde::SerJson;
            let descriptor = ChatPictureSize { key: key.clone(), w: 1, h: 1 }.serialize_json();
            let mut request = ChatRoomRequest::deserialize_json(&body(&descriptor)).unwrap();
            let mut generate = GenerateRequestJson::deserialize_json(&body(&b64.serialize_json())).unwrap();
            apply_chat_thinking_control(&mut generate);
            let params = crate::backend::GenerateParams::from_request(&generate)
                .expect("the same pictures must enter the generate path");
            assert_eq!(resident::render_request(&mut request.clone(), |_| {}), params.prompt, "the descriptors and real job must render identical bytes, including thinking controls and picture order");
            let (entered, busy) = mpsc::channel();
            let (release, gate) = mpsc::channel();
            let (receipt, admitted) = mpsc::channel();
            let worker = std::thread::spawn(move || {
                llm_generate_streamed(
                    model,
                    crate::protocol::ChatFormat::ChatMl,
                    None,
                    &mut |job, _, _, _, _| {
                        entered.send(()).unwrap();
                        let exact_window: usize =
                            gate.recv().expect("the room thread must complete while generation waits");
                        let mut vision = ChatVision::new(None, model.into(), geometry.clone(), QWEN);
                        vision.encoded.push((
                            key.clone(),
                            std::rc::Rc::new(EncodedImage { embeddings: Vec::new(), tokens_w: 1, tokens_h: 1 }),
                        ));
                        let (events, updates) = mpsc::channel();
                        for window in [exact_window, exact_window - 1] {
                            let mut room = job_room(job, ChatFormat::ChatMl, model, &geometry, &vocab, window);
                            let plan = measure_prompt(
                                &mut vision,
                                ChatFormat::ChatMl,
                                &job.prompt_text,
                                &job.images,
                                &events,
                                |s, first, last| tokenize_run(&vocab, s, first, last),
                            )
                            .unwrap();
                            let result =
                                encode_if_fits(plan, &mut vision, &events, window, 0, job.max_tokens, &mut room);
                            publish_room(&events, room);
                            let event = updates
                                .try_iter()
                                .find_map(|event| match event {
                                    WorkerEvent::Serving(update) => Some(update),
                                    _ => None,
                                })
                                .expect("the generation worker must publish its receipt on both exits");
                            let mut store = crate::jobs::JobStore::new();
                            let id = store
                                .submit_as(
                                    crate::jobs::JobParams::Generate(params.clone()),
                                    crate::jobs::QueuePolicy::Queue,
                                    crate::jobs::JobClass::Chat,
                                )
                                .unwrap();
                            store.update_serving(&id, |status| event.apply(status));
                            match &result {
                                Ok(_) => store.finish(&id, vec![]),
                                Err(message) => store.fail(&id, message.clone()),
                            }
                            let wire = store.status_json(&id).unwrap().serialize_json();
                            let status = JobStatusJson::deserialize_json(&wire)
                                .expect("the job receipt must round trip through the wire");
                            assert_eq!(
                                status.error.as_ref(),
                                result.as_ref().err(),
                                "existing clients must still receive the original refusal text"
                            );
                            receipt
                                .send((
                                    status.serving.unwrap().measure.unwrap(),
                                    result.map(|pieces| prompt_len(&pieces)),
                                ))
                                .unwrap();
                        }
                        Ok("done".into())
                    },
                    &params,
                    &mut |_, _| {},
                    &mut |_| {},
                    &CancelToken::new(),
                )
                .unwrap();
            });
            busy.recv().expect("the generator must enter its gate first");
            let thread = crate::server::RouteWorker::new("chat-room", "chat room worker unavailable", 1);
            let ask = |request: ChatRoomRequest| {
                let (send, receive) = mpsc::channel();
                thread.dispatch(crate::server::room_job(request), send);
                let response = receive.recv().expect("a busy generator must leave the room thread responsive");
                ChatMeasure::deserialize_json(std::str::from_utf8(&response.body).unwrap())
                    .expect("the HTTP reply must contain a chat measure")
            };
            let cold = ask(request.clone());
            assert_eq!(
                cold.pictures.iter().map(|p| p.tokens).collect::<Vec<_>>(),
                [Some(1), Some(1)],
                "a repeated picture occupies room at each occurrence"
            );
            assert_eq!(cold.sees, "yes", "the header alone must advertise picture capability");
            assert_eq!(cold.reserve, 128, "the open-think generation floor must contribute its actual reserve");
            let calls = resident::tokenizer_calls(model);
            request.chat_messages.as_mut().unwrap()[1].text.push('?');
            let warm = ask(request.clone());
            assert_eq!(
                resident::tokenizer_calls(model) - calls,
                1,
                "only the changed row may enter the tokenizer again"
            );
            assert_eq!(
                warm.prompt_tokens,
                cold.prompt_tokens.map(|n| n + 1),
                "the changed text must reach the count"
            );
            let exact = (cold.prompt_tokens.unwrap() + cold.reserve) as usize;
            release.send(exact).unwrap();
            let (fit, result) = admitted.recv().unwrap();
            assert_eq!(
                result.unwrap() as u64,
                cold.prompt_tokens.unwrap(),
                "the sum of measured rows and grids must equal actual whole-run prefill tokens"
            );
            assert_eq!(
                fit,
                ChatMeasure { window: exact as u64, fits: Some(true), ..cold.clone() },
                "admission must publish the same counts and admit an exact fit"
            );
            let (short, result) = admitted.recv().unwrap();
            assert_eq!(
                short,
                ChatMeasure { window: exact as u64 - 1, fits: Some(false), ..cold.clone() },
                "a smaller worker window must be on the refusal"
            );
            assert_eq!(
                result.err(),
                overflow_message(cold.prompt_tokens.unwrap() as usize, cold.reserve as usize, exact - 1),
                "the existing refusal text must give the actual prompt, reserve and window"
            );
            worker.join().expect("the gated generation must finish");
            for (id, requested, reserve) in [
                ("room-test", Some(u32::MAX), 512),
                ("room-test", None, 512),
                ("room-test", Some(64), 64),
                (model, Some(64), 128),
            ] {
                let room = ask(ChatRoomRequest {
                    model: id.into(),
                    max_tokens: requested,
                    prompt: Some("raw text".into()),
                    ..Default::default()
                });
                assert_eq!(
                    room.reserve, reserve,
                    "request {requested:?} on {id} must publish its effective reserve"
                );
                assert!(
                    check_fits(
                        10,
                        super::super::generation_budget(id, super::super::requested_tokens(requested), true),
                        10 + reserve as usize
                    )
                    .is_ok(),
                    "the worker must admit exactly that reserve for {requested:?} on {id}"
                );
                assert!(
                    check_fits(
                        11,
                        super::super::generation_budget(id, super::super::requested_tokens(requested), true),
                        10 + reserve as usize
                    )
                    .is_err(),
                    "the worker must refuse one extra token for {requested:?} on {id}"
                );
                if id == model {
                    assert_eq!(
                        room.prompt_tokens, room.tail_tokens,
                        "the raw prompt must reach the measure without ChatML wrapping"
                    );
                }
            }
            drop(registration);
            let unloaded = ask(request);
            assert_eq!(
                (unloaded.sees.as_str(), unloaded.prompt_tokens, unloaded.fits),
                ("unknown", None, None),
                "unloading must retire the vocab, counts and capability together"
            );
            thread.close();
        }

        #[test]
        fn the_refusal_names_the_counts_and_marks_itself() {
            assert_eq!(super::overflow_message(1000, 128, 2048), None);
            let message = super::overflow_message(85827, 128, 65536).unwrap();
            assert!(message.starts_with(super::super::TOO_LONG));
            assert!(message.contains("85827") && message.contains("65536"), "{message}");
        }
    }

    /// Refuses a prompt the session cannot hold (with room to answer),
    /// naming the counts. Called before a turn changes the session.
    fn check_fits(prompt: usize, budget: u32, available: usize) -> Result<(), String> {
        overflow_message(prompt, super::answer_reserve(budget), available)
            .map_or(Ok(()), Err)
    }

    fn run_expand<S: TurnSession>(
        session: &mut S,
        prefix: &mut super::PrefixCache,
        kept: &mut super::KeptPrefixes<S::State>,
        vision: &mut ChatVision,
        job: &ExpandJob,
        cancel: &CancelToken,
        events: &mpsc::Sender<WorkerEvent>,
        room: &mut Option<crate::protocol::ChatMeasure>,
    ) -> Result<String, String> {
        use super::PrefixOutcome;
        let cancelled = || "cancelled".to_string();
        let format = session.format();
        // The whole prompt, whatever the KV holds: a warm turn must carry the
        // pictures of its history too, and what is reused is decided on tokens.
        let mut measured = measure_prompt(vision, format, &job.prompt_text, &job.images, events, |text, first, last| {
            super::tokenize_run(session.vocab(), text, first, last)
        })?;
        let mut held = prompt_key(&measured);
        // Chat turns send a prompt that extends the previous prompt+reply.
        // Reuse the live KV (weights already resident) and prefill only the
        // suffix. Independent expand jobs with a different prompt reset.
        let owner = super::PrefixOwner::new(&job.kind, &job.session, &job.prompt_text);
        let mut outcome = prefix.classify(&owner, &held);
        if outcome != PrefixOutcome::Hit {
            outcome = switch_kept(session, prefix, kept, &owner, &held).unwrap_or(outcome);
        }
        let warm = matches!(outcome, PrefixOutcome::Hit | PrefixOutcome::Restored);
        eprintln!(
            "[llm-worker] job start: session={} prefix={outcome:?} committed={} of {} \
             prompt={}B max_tokens={} temp={}",
            owner.short(),
            prefix.committed().ids.len(),
            held.ids.len(),
            job.prompt_text.len(),
            job.max_tokens,
            job.temperature,
        );
        // Everything below charges its prefill to `outcome`: on a hit only the
        // delta is prefilled (real work), on an interleaved miss the entire
        // history is re-prefilled purely because another conversation took the
        // one resident KV (waste).
        let started = std::time::Instant::now();
        let occupied = if warm { session.token_ids().len() } else { 0 };
        if warm {
            skip_held(&mut measured, prefix.committed().ids.len());
        }
        // A refusal here leaves the session and its committed prefix as they are.
        let segs = encode_if_fits(measured, vision, events, session.max_context(), occupied, job.max_tokens, room)?;
        let prefilled = prompt_len(&segs);
        prefix.invalidate();
        if !warm {
            session.clear().map_err(|e| format!("reset: {e:?}"))?;
        }
        append_prompt(session, &segs, cancel, &mut |done, total| {
            let _ = events.send(WorkerEvent::Stage(match outcome {
                PrefixOutcome::Hit | PrefixOutcome::Restored => format!("kv reuse {done}/{total} tok"),
                PrefixOutcome::Interleaved => format!("prefill {done}/{total} tok (session switch)"),
                PrefixOutcome::Cold => format!("prefill {done}/{total} tok"),
            }));
        })
        .map_err(|e| match (cancel.is_cancelled(), warm) {
            (true, _) => cancelled(),
            (false, true) => format!("prefill-continue: {e}"),
            (false, false) => format!("prefill: {e}"),
        })?;
        prefix.record(outcome, &owner, prefilled, started.elapsed());
        if outcome == PrefixOutcome::Interleaved {
            eprintln!(
                "[llm-worker] prefix MISS (interleave): {} re-prefilled {prefilled} tok in \
                 {:.2}s because another conversation held the resident KV; {}",
                owner.short(),
                started.elapsed().as_secs_f64(),
                prefix.waste_report(),
            );
        }
        if cancel.is_cancelled() {
            return Err(cancelled());
        }

        // Chunked decode through the session's OWN generation loop.
        // `continue_sampled` dispatches to greedy at temperature 0 and runs
        // MTP speculative decoding (exact Leviathan/Chen rejection sampling)
        // whenever the model carries a draft head. The per-token
        // sample-from-raw-logits loop that used to live here silently
        // BYPASSED speculation: spec_draft_max was configured, the draft
        // head loaded, and the chat lane still decoded one token at a time
        // (measured 52.5 tok/s on the 27B — the non-speculative rate).
        // Chunks give the job protocol its three boundaries — cancel check,
        // progress event, partial-text snapshot — every ~4 speculative
        // rounds.
        let prompt_tokens = session.token_ids().len();
        let window = session.max_context();
        let budget = plan_reply_budget(prompt_tokens, job.max_tokens, window)?;
        let max = budget.max_new;
        let mut stop = DecodeStop::MaxNew;
        // The SAME penalties the lane worker applies. A box whose answers
        // depend on whether it happened to be configured for lanes is a
        // difference nobody can reproduce from the outside.
        let penalties = super::sampling_penalties();
        let sampling = sampling(format, job, penalties);
        let mut counter = ThinkCounter::new(format, &job.prompt_text);
        const CHUNK: usize = 24;
        // ONE RNG stream for the whole reply. `continue_sampled` seeds from
        // `params.seed` per call, so the chunk loop below used to restart the
        // sampler every 24 tokens: token 24 drew the same uniform as token 0,
        // token 25 the same as token 1, and so on for the whole generation. On
        // a repetitive tail (where consecutive logit rows are near-identical)
        // that is a 24-token loop the sampler cannot escape. Seeding once and
        // carrying the state makes a chunked decode produce exactly what one
        // unchunked call would.
        let mut sampler = LlamaSamplerState::new(job.seed);
        let mut token_ids: Vec<i32> = Vec::new();
        let mut streamed = String::new();
        loop {
            cancel.yield_if_preempted().map_err(|_| cancelled())?;
            let want = (max - token_ids.len()).min(CHUNK);
            if want == 0 {
                break;
            }
            let (generated, stop_reason) =
                session.generate(want, sampling, &mut sampler).map_err(|e| format!("decode: {e:?}"))?;
            for &token in &generated {
                counter.observe(session.vocab().piece(token).unwrap_or_default());
            }
            let _ = events.send(WorkerEvent::Serving(counter.update()));
            token_ids.extend_from_slice(&generated);
            let _ = events.send(WorkerEvent::Token(token_ids.len() as u32, max as u32));
            // The same count as a serving FACT, not only as a progress label
            // (see the lane worker's Decode update for why that matters).
            let _ = events.send(WorkerEvent::Serving(
                crate::backend::ServingUpdate::Decode {
                    generated: token_ids.len(),
                },
            ));
            // Partial-text snapshots: decode the FULL sequence each chunk —
            // byte-level BPE can split one character across a chunk edge,
            // so per-chunk decodes do not concatenate cleanly — and only
            // publish while the previous snapshot is still a prefix; a
            // trailing incomplete character heals on the next chunk.
            if let Ok(decoded) = reply_text(format, session.vocab(), &job.prompt_text, &token_ids, false) {
                if let Some(snapshot) = super::next_stream_snapshot(&streamed, &decoded) {
                    streamed = snapshot.clone();
                    let _ = events.send(WorkerEvent::Text(snapshot));
                }
            }
            if stop_reason != LlamaStopReason::MaxNewTokens {
                stop = DecodeStop::StopToken;
                break;
            }
            if generated.len() < want {
                stop = DecodeStop::Exhausted;
                break;
            }
        }
        finish_reply(prompt_tokens, token_ids.len(), budget, window, stop)?;
        let text = reply_text(format, session.vocab(), &job.prompt_text, &token_ids, true)?;
        let stats = prefix.stats();
        eprintln!(
            "[llm-worker] job end: decoded={} tok first={:?} eos={:?} session_tokens={} \
             prefix={}hit/{}restored/{}cold/{}interleave",
            token_ids.len(),
            token_ids.first(),
            session.vocab().eos_token_id(),
            session.token_ids().len(),
            stats.hits,
            stats.restored,
            stats.cold,
            stats.interleaved,
        );
        // A stop during the last tokens: nothing of the turn may be continued.
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        kept.set_live_returns(!job.session.is_empty());
        held.ids.extend_from_slice(&session.token_ids()[prompt_tokens..]);
        prefix.commit(&owner, held);
        Ok(text)
    }

    /// A job that can't extend the live KV: the live state is kept for its
    /// conversation's next turn ([`super::KeptPrefixes`]), and a kept state this
    /// job's prompt extends is restored. `Restored` when the job resumes one;
    /// `None` leaves the job to prefill from a reset as before.
    fn switch_kept<S: TurnSession>(
        session: &mut S,
        prefix: &mut super::PrefixCache,
        kept: &mut super::KeptPrefixes<S::State>,
        owner: &super::PrefixOwner,
        prompt: &super::PromptKey,
    ) -> Option<super::PrefixOutcome> {
        let found = kept.take(owner, prompt);
        if found.is_none() {
            if let Some((common, len)) = kept.diverged(owner, prompt) {
                eprintln!(
                    "[llm-worker] {}: its prompt differs from its kept one at token {common} of {len}: \
                     prefilled again",
                    owner.short()
                );
            }
        }
        if let Some((_, held)) = prefix.live().filter(|(live, _)| *live == owner) {
            eprintln!(
                "[llm-worker] {}: its prompt differs from its live one at token {} of {}: prefilled again",
                owner.short(),
                held.common(prompt),
                held.ids.len()
            );
        }
        // A conversation that moved on from its own live prompt has nothing to come back to, and
        // a job that named no conversation won't come back.
        if let Some((live, held)) = prefix.live().filter(|(live, _)| *live != owner && kept.live_returns()) {
            let (live, held) = (live.clone(), held.clone());
            let started = std::time::Instant::now();
            match session.save() {
                Ok(state) => {
                    let (tokens, bytes) = S::state_size(&state);
                    for gone in kept.keep(super::Kept { owner: live.clone(), held, state, bytes }) {
                        eprintln!(
                            "[llm-worker] dropped the kept KV of {} ({:.1} MB)",
                            gone.owner.short(),
                            gone.bytes as f64 / 1e6
                        );
                    }
                    eprintln!(
                        "[llm-worker] kept {}'s KV ({tokens} tok, {:.1} MB host memory, {:.0} ms) while {} runs; \
                         {} kept, {:.1} MB",
                        live.short(),
                        bytes as f64 / 1e6,
                        started.elapsed().as_secs_f64() * 1000.0,
                        owner.short(),
                        kept.len(),
                        kept.bytes() as f64 / 1e6,
                    );
                }
                Err(err) => eprintln!("[llm-worker] {}'s KV not kept: {err:?}", live.short()),
            }
        }
        let found = found?;
        let started = std::time::Instant::now();
        prefix.invalidate();
        match session.restore(&found.state) {
            Ok(()) => {
                eprintln!(
                    "[llm-worker] {} resumed its kept KV ({} tok) in {:.0} ms",
                    found.owner.short(),
                    S::state_size(&found.state).0,
                    started.elapsed().as_secs_f64() * 1000.0
                );
                prefix.commit(&found.owner, found.held);
                Some(super::PrefixOutcome::Restored)
            }
            Err(err) => {
                // Partly written: only a reset makes the session trustworthy again.
                eprintln!("[llm-worker] {}'s kept KV not restored: {err:?}", found.owner.short());
                None
            }
        }
    }

}

// ---------------------------------------------------------------------------
// Tests (stubbed generation — this is what CI exercises)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod compaction_tests {
    use super::{drop_oldest_turn, DECODE_HEADROOM};

    fn prompt(turns: &[(&str, &str)]) -> String {
        let mut out = String::from("<|im_start|>system\nTAUGHT<|im_end|>\n");
        for (role, text) in turns {
            out.push_str("<|im_start|>");
            out.push_str(role);
            out.push('\n');
            out.push_str(text);
            out.push_str("<|im_end|>\n");
        }
        out.push_str("<|im_start|>assistant\n<think>\n");
        out
    }

    #[test]
    fn compaction_drops_the_oldest_turn_and_keeps_the_taught_context() {
        // The system block is who the assistant IS, not what it remembers.
        // Dropping it to save room would change the character rather than its
        // memory, which is the one thing compaction must never do.
        let full = prompt(&[("user", "one"), ("assistant", "two"), ("user", "three")]);
        let once = drop_oldest_turn(&full).expect("a turn to drop");
        assert!(once.starts_with("<|im_start|>system\nTAUGHT<|im_end|>\n"));
        assert!(!once.contains("one"), "the oldest turn is gone");
        assert!(once.contains("two") && once.contains("three"));
        assert!(once.ends_with("<|im_start|>assistant\n<think>\n"));

        let twice = drop_oldest_turn(&once).expect("another turn to drop");
        assert!(!twice.contains("two"));
        assert!(twice.contains("three"));
    }

    #[test]
    fn compaction_stops_rather_than_eating_the_system_block() {
        // Nothing left but the taught context and the opener: there is no
        // turn to drop, and saying so lets the caller report a configuration
        // problem instead of looping.
        let bare = prompt(&[]);
        assert!(drop_oldest_turn(&bare).is_none());
        // One turn left, then none.
        let one = prompt(&[("user", "only")]);
        let dropped = drop_oldest_turn(&one).expect("one to drop");
        assert!(!dropped.contains("only"));
        assert!(drop_oldest_turn(&dropped).is_none());
    }

    #[test]
    fn compaction_never_eats_the_trailing_assistant_opener() {
        // The opener has no `<|im_end|>`, so a naive block walk would treat it
        // as the next droppable turn and hand the model a prompt with nothing
        // to continue.
        for turns in 0..4 {
            let built: Vec<(&str, &str)> = (0..turns).map(|_| ("user", "x")).collect();
            let mut text = prompt(&built);
            while let Some(next) = drop_oldest_turn(&text) {
                text = next;
            }
            assert!(
                text.ends_with("<|im_start|>assistant\n<think>\n"),
                "the opener must survive every drop"
            );
        }
    }

    #[test]
    fn the_decode_headroom_is_not_zero() {
        // A prompt that exactly fills the context leaves nowhere for the
        // reply, and the failure then lands at the first decode rather than at
        // admission where it can be handled.
        assert!(DECODE_HEADROOM >= 128);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::GenerateParams;
    use crate::protocol::GenerateRequestJson;

    fn params(prompt: &str, target_domain: &str) -> GenerateParams {
        let request = GenerateRequestJson {
            model: "qwen-test".to_string(),
            prompt: Some(prompt.to_string()),
            target_domain: Some(target_domain.to_string()),
            seed: Some(7),
            ..GenerateRequestJson::default()
        };
        GenerateParams::from_request(&request).unwrap()
    }

    #[cfg(all(feature = "server", not(target_arch = "wasm32")))]
    #[test]
    fn gemma4_rows_are_pinned_and_available() {
        let registry = crate::registry::Registry::embedded().unwrap();
        let cache = std::env::temp_dir().join(format!("gemma4-catalogue-{}", std::process::id()));
        let gpu = crate::gpu::GpuInfo {
            vram_free_mb: Some(90 * 1024),
            vram_total_mb: Some(96 * 1024),
            unified: true,
            ..Default::default()
        };
        let catalogue = crate::catalogue::scan(&registry, &cache, &gpu, false);
        for (id, repo, sizes) in [
            ("gemma-4-e4b", "unsloth/gemma-4-E4B-it-GGUF", [5_126_306_944, 991_552_320]),
            ("gemma-4-26b-a4b", "unsloth/gemma-4-26B-A4B-it-GGUF", [17_010_980_576, 1_194_828_256]),
        ] {
            let text = registry.find(id).unwrap();
            let vision = registry.find(&format!("{id}-vision")).unwrap();
            assert_eq!((text.backend.as_str(), vision.backend.as_str()), ("llm", "vision"));
            crate::vision_backend::spec_is_servable(vision).unwrap();
            for (role, size) in ["llm-gguf", "mmproj"].into_iter().zip(sizes) {
                let [file, shared] = [text, vision].map(|model| model.file_by_role(role).unwrap());
                assert_eq!((file.repo.as_str(), file.size), (repo, Some(size)));
                assert_eq!(file.revision.as_ref().map(|r| r.len()), Some(40));
                assert_eq!(file.sha256.as_ref().map(|h| h.len()), Some(64));
                assert_eq!((&file.cache_as, &file.sha256), (&shared.cache_as, &shared.sha256));
            }
            for model in [text, vision] {
                let refused = catalogue.elsewhere.iter().find(|(listed, _)| *listed == model.id);
                // Only Metal runs them, and pictures need a GPU for the tower.
                let runs_here = cfg!(target_os = "macos") && crate::backend::backend_provisioned(&model.backend);
                assert!(model.available && refused.is_none() == runs_here, "{refused:?}");
                if cfg!(not(target_os = "macos")) {
                    assert!(refused.is_some_and(|(_, why)| why.contains("requires Metal")), "{refused:?}");
                }
                assert_eq!(catalogue.find(&model.id).is_some(), runs_here);
            }
        }
    }

    #[test]
    fn nemochonk_admission_measurement_and_generation_share_a_template() {
        let body = r#"{"model":"nemochonk-nano-mxfp4","chat_system":"Help.","reasoning_effort":"max",
            "chat_messages":[{"role":"user","text":"One?"}]}"#;
        let mut request = crate::protocol::deserialize_generate_request_lenient(body).unwrap();
        apply_chat_thinking_control(&mut request);
        let params = GenerateParams::from_request(&request).unwrap();
        assert_eq!(params.temperature, 1.0);
        assert_eq!(params.prompt, r#"[SYSTEM_PROMPT]Help.[/SYSTEM_PROMPT][MODEL_SETTINGS]{"reasoning_effort":"max"}[/MODEL_SETTINGS][INST]One?[/INST]"#);
        #[cfg(feature = "llm")]
        {
            let mut room = crate::protocol::deserialize_chat_room_request_lenient(body).unwrap();
            let measured = chat_measure::resident::render_request(&mut room, |_| {});
            assert_eq!(measured, params.prompt);
        }
        request.temperature = Some(0.0);
        apply_chat_thinking_control(&mut request);
        assert_eq!(GenerateParams::from_request(&request).unwrap().temperature, 0.0);

        let mut backend = LlmBackend::with_stub(&params.model, Box::new(|job| {
            assert_eq!(job.temperature, 1.0);
            assert!(job.prompt_text.ends_with("[INST]One?[/INST]"));
            Ok("[THINK]count[/THINK]1</s>".into())
        }));
        let artifacts = backend.generate(&params, &mut |_, _| {}, &CancelToken::new()).unwrap();
        assert_eq!(artifacts[0].bytes, b"[THINK]count[/THINK]1");
        let next = format!("{}[THINK]count[/THINK]1</s>[INST]Two?[/INST]", params.prompt);
        assert_eq!(conversation_opening(&next), params.prompt);
        assert_eq!(drop_oldest_turn(&next), Some(params.prompt.replace("One?", "Two?")));
        assert_eq!(drop_oldest_turn(&params.prompt), None);
        assert_eq!(clean_expansion_for(ChatFormat::MistralV15, "[THINK]count[/THINK]1"), "1");
        #[cfg(feature = "llm")]
        for (text, clean) in [("<think>\nhm\n</think>\n\n\"a duck\"", "a duck"), ("a </think> sign", "a </think> sign")] {
            assert_eq!(clean_expansion_for(ChatFormat::Gemma4, text), clean);
        }
    }

    #[test]
    fn system_prompts_pick_domain() {
        assert!(default_system_prompt("image").contains("Flux"));
        assert!(default_system_prompt("video").contains("shot"));
        assert!(default_system_prompt("mesh").contains("3D"));
        let rig = default_system_prompt("rig").to_lowercase();
        assert!(rig.contains("identity fidelity"));
        // The rig pose is allowed to separate these forms, never erase them.
        // This is deliberately character-agnostic, but covers the identity
        // regression found with a literal `yoshi` prompt.
        for defining_form in ["tails", "saddles", "shoes or boots", "gloves"] {
            assert!(rig.contains(defining_form), "missing {defining_form:?}");
        }
        // A narrow A-pose led to hand/hip fusion, while an extreme T-pose
        // repeatedly produced shoulder stretch under locomotion. Keep the
        // presentation in the generalized, reconstruction-safe middle.
        for pose_rule in [
            "relaxed wide a-pose",
            "35-45 degrees below shoulder height",
            "not a horizontal t-pose",
            "hands touching hips",
        ] {
            assert!(rig.contains(pose_rule), "missing {pose_rule:?}");
        }
        assert!(default_system_prompt("audio").contains("sound"));
        // MUSIC IS A BODY, NOT A PARAGRAPH. The old prompt asked for a
        // caption then lyrics after a `Lyrics:` marker and claimed the
        // pipeline split on it — nothing did, so `lyrics` was always empty
        // and every expanded song came back instrumental. The writer now
        // answers with the request body itself, which is the only shape the
        // lyric field can ever be filled from.
        let music = default_system_prompt("music");
        assert!(music.contains("exactly one valid JSON object"));
        for key in ["\"model\"", "\"prompt\"", "\"lyrics\"", "\"seconds\""] {
            assert!(music.contains(key), "missing {key}");
        }
        assert!(music.contains("[Verse]"));
        assert!(music.contains("[Chorus]"));
        assert!(music.contains("[Instrumental]"));
        // YuE2: style tags, score_mode, and the score is never written by the LLM.
        assert!(music.contains("yue2-3b"));
        assert!(music.contains("\"score_mode\""));
        assert!(music.contains("Never emit \"score\""));
        // Lyric text never goes in the caption, and structure talk never
        // goes in the lyrics (a run once literally sang "8 bars").
        assert!(music.contains("Never place lyric text in \"prompt\""));
        assert!(music.contains("bar counts"));
        // Fields this checkout does not have must never be invented.
        for forbidden in ["\"bpm\"", "\"negative_prompt\"", "\"tags\""] {
            assert!(music.contains(forbidden), "the ban on {forbidden} is missing");
        }
        // The loop writer is the same contract, narrowed.
        let loops = default_system_prompt("music_loop");
        assert!(loops.contains("[Instrumental]"));
        assert!(loops.contains("no intro, outro, fade, final cadence"));
        // Unknown domains fall back to the generic expander.
        assert_eq!(default_system_prompt("weird"), PROMPT_GENERIC);
    }

    #[test]
    fn prompt_override_file_wins() {
        let dir = std::env::temp_dir().join(format!(
            "ai-content-prompt-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("expand_image.txt"), "OVERRIDDEN IMAGE PROMPT").unwrap();
        assert_eq!(
            system_prompt_for("image", Some(&dir)),
            "OVERRIDDEN IMAGE PROMPT"
        );
        // No override file for video -> embedded default.
        assert_eq!(system_prompt_for("video", Some(&dir)), PROMPT_VIDEO);
        // Path-traversal-looking domains never touch the filesystem.
        assert_eq!(system_prompt_for("../evil", Some(&dir)), PROMPT_GENERIC);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn qwen38_leaves_think_open() {
        assert!(crate::protocol::model_uses_open_think("qwen3.8-27b"));
        assert!(!crate::protocol::model_uses_open_think("qwen3.6-27b"));
        assert_eq!(
            crate::protocol::think_prefill_for_model("qwen3.8-27b"),
            crate::protocol::CHAT_THINK_PREFILL_OPEN
        );
        let prompt = build_prompt_with_think(
            "SYS",
            &params("a pretty elf", "video"),
            crate::protocol::think_prefill_for_model("qwen3.8-27b"),
        );
        assert!(prompt.ends_with("<|im_start|>assistant\n<think>\n"));
        assert!(!prompt.contains("</think>"));
        let expand = crate::protocol::assemble_chat_prompt_with_think(
            "Target domain: video.\n\nSYS",
            &[crate::protocol::ChatMessageJson { images: None,
                role: "user".to_string(),
                text: "Intent: a pretty elf".to_string(),
            }],
            crate::protocol::think_prefill_for_model("qwen3.8-27b"),
        );
        assert!(expand.ends_with("<|im_start|>assistant\n<think>\n"));
        assert!(expand.contains("Intent: a pretty elf"));
    }

    #[test]
    fn chat_thinking_false_reaches_qwens_template_and_none_is_unchanged() {
        let request = GenerateRequestJson {
            model: "qwen3.8-27b".to_string(),
            domain: Some("chat".to_string()),
            chat_system: Some("Answer directly.".to_string()),
            chat_messages: Some(vec![crate::protocol::ChatMessageJson { images: None,
                role: "user".to_string(),
                text: "hello".to_string(),
            }]),
            ..GenerateRequestJson::default()
        };
        let original = GenerateParams::from_request(&request).unwrap().prompt;

        let mut defaulted = request.clone();
        apply_chat_thinking_control(&mut defaulted);
        assert_eq!(GenerateParams::from_request(&defaulted).unwrap().prompt, original);

        let mut no_think = request;
        no_think.thinking = Some(false);
        apply_chat_thinking_control(&mut no_think);
        let prompt = GenerateParams::from_request(&no_think).unwrap().prompt;
        assert!(
            prompt.contains("<|im_start|>system\nAnswer directly.\n/no_think<|im_end|>"),
            "{prompt:?}"
        );
    }

    #[test]
    fn thinking_false_closes_the_think_block_per_request_only() {
        let mut request = GenerateRequestJson {
            model: "qwen3.8-27b".to_string(),
            domain: Some("chat".to_string()),
            chat_messages: Some(vec![crate::protocol::ChatMessageJson { images: None, role: "user".to_string(), text: "hi".to_string() }]),
            ..GenerateRequestJson::default()
        };
        let default = GenerateParams::from_request(&request).unwrap().prompt;
        assert!(default.ends_with("<|im_start|>assistant\n<think>\n"), "{default:?}");
        request.thinking = Some(false);
        let quiet = GenerateParams::from_request(&request).unwrap().prompt;
        assert!(quiet.ends_with("</think>\n\n"), "{quiet:?}");
        request.thinking = Some(true);
        assert_eq!(GenerateParams::from_request(&request).unwrap().prompt, default);
        // A model without an open think block is untouched.
        request.model = "qwen3.5-9b".to_string();
        request.thinking = Some(false);
        assert!(GenerateParams::from_request(&request).unwrap().prompt.ends_with("<think>\n\n</think>\n\n"));
    }

    #[test]
    fn reasoning_effort_controls_qwen4_system_prompt_and_prefill_with_backwards_compat() {
        use crate::protocol::{
            ChatMessageJson, GenerateRequestJson, ReasoningEffort,
            QWEN38_LOW_EFFORT, QWEN4_HIGH_EFFORT, QWEN4_XHIGH_EFFORT,
        };

        let base = GenerateRequestJson {
            model: "qwen4-35b-a3b-q8".to_string(),
            domain: Some("chat".to_string()),
            chat_system: Some("You are a concise Rust engineer.".to_string()),
            chat_messages: Some(vec![ChatMessageJson {
                images: None,
                role: "user".to_string(),
                text: "Explain borrowing.".to_string(),
            }]),
            ..GenerateRequestJson::default()
        };

        // Off closes the think block and adds /no_think.
        let mut off = base.clone();
        off.reasoning_effort = Some(ReasoningEffort::Off);
        apply_chat_thinking_control(&mut off);
        let off_prompt = GenerateParams::from_request(&off).unwrap().prompt;
        assert!(off_prompt.contains("/no_think<|im_end|>"), "{off_prompt:?}");
        assert!(off_prompt.ends_with("</think>\n\n"), "{off_prompt:?}");

        // Low, High, and XHigh open <think>\n and inject their exact effort line idempotently.
        for (effort, line) in [
            (ReasoningEffort::Low, QWEN38_LOW_EFFORT),
            (ReasoningEffort::High, QWEN4_HIGH_EFFORT),
            (ReasoningEffort::XHigh, QWEN4_XHIGH_EFFORT),
        ] {
            let mut req = base.clone();
            req.thinking = Some(false); // overridden by explicit reasoning_effort
            req.reasoning_effort = Some(effort);
            apply_chat_thinking_control(&mut req);
            apply_chat_thinking_control(&mut req); // idempotent
            let params = GenerateParams::from_request(&req).unwrap();
            assert_eq!(params.reasoning_effort, Some(effort));
            assert_eq!(params.prompt.matches(line).count(), 1, "{effort:?}: {:?}", params.prompt);
            assert!(params.prompt.ends_with("<|im_start|>assistant\n<think>\n"), "{effort:?}");
            assert!(!params.prompt.contains("/no_think"), "{effort:?}");

            // Chat room measurement renders the exact same bytes when `llm` feature is active.
            #[cfg(feature = "llm")]
            {
                use crate::protocol::{ChatRoomRequest, ChatRoomRow};
                let mut room = ChatRoomRequest {
                    model: base.model.clone(),
                    chat_system: base.chat_system.clone(),
                    chat_messages: Some(vec![ChatRoomRow {
                        role: "user".into(),
                        text: "Explain borrowing.".into(),
                        images: None,
                    }]),
                    thinking: Some(false),
                    reasoning_effort: Some(effort),
                    max_tokens: None,
                    prompt: None,
                };
                let measured = crate::llm_backend::chat_measure::resident::render_request(&mut room, |_| {});
                assert_eq!(measured, params.prompt, "room measure must match generate prompt for {effort:?}");
            }
        }
    }

    #[test]
    fn chatml_prompt_shape() {
        let mut p = params("rusty pirate cannon", "mesh");
        p.style = "low-poly stylized".to_string();
        let prompt = build_prompt(default_system_prompt("mesh"), &p);
        assert!(prompt.starts_with("<|im_start|>system\n"));
        assert!(prompt.contains("<|im_end|>\n<|im_start|>user\nTarget domain: mesh\n"));
        assert!(prompt.contains("Style direction: low-poly stylized\n"));
        assert!(prompt.contains("Intent: rusty pirate cannon"));
        // Non-thinking assistant prefill closes the prompt on Qwen3/3.6.
        assert!(prompt.ends_with("<|im_start|>assistant\n<think>\n\n</think>\n\n"));
        let qwen38 = {
            let mut backend = LlmBackend::with_stub("qwen3.8-27b", Box::new(|_| Ok("x".into())));
            let mut sink = |_: &str, _: f64| {};
            let _ = backend.generate(&params("x", "video"), &mut sink, &CancelToken::new());
            crate::protocol::assemble_chat_prompt_with_think(
                &format!("Target domain: video.\n\n{}", default_system_prompt("video")),
                &[crate::protocol::ChatMessageJson { images: None,
                    role: "user".to_string(),
                    text: "Intent: x".to_string(),
                }],
                crate::protocol::think_prefill_for_model("qwen3.8-27b"),
            )
        };
        assert!(
            qwen38.ends_with("<|im_start|>assistant\n<think>\n"),
            "Qwen3.8 expander must leave <think> open, got {qwen38:?}"
        );
        // No style line when style is empty.
        let plain = build_prompt(default_system_prompt("mesh"), &params("x", "mesh"));
        assert!(!plain.contains("Style direction"));

        let mut anchored = params("yoshi", "rig");
        anchored.identity_anchor = "yoshi".to_string();
        let prompt = build_prompt(default_system_prompt("rig"), &anchored);
        assert!(prompt.contains(
            "Identity anchor (repeat this exact text verbatim in the answer): yoshi\n"
        ));
    }

    #[test]
    fn clean_expansion_strips_wrappers() {
        assert_eq!(clean_expansion("  a fine prompt \n"), "a fine prompt");
        assert_eq!(
            clean_expansion("<think>\nhmm\n</think>\n\nthe prompt"),
            "the prompt"
        );
        assert_eq!(clean_expansion("\"quoted prompt\""), "quoted prompt");
        let think_draft = "Let me draft:\n\n\"A red fox stands alert on moss, russet coat catching late afternoon light through the canopy, white-tipped tail curled, amber eyes watching the treeline.\"\n\nToo short, retry:\n\n\"A red fox stands alert on a mossy forest floor, its russet coat catching late afternoon light filtering through the canopy, white-tipped tail curling behind it, amber eyes fixed just beyond the frame.\"";
        assert!(clean_expansion(think_draft).starts_with("A red fox stands alert on a mossy forest floor"));
    }

    #[test]
    fn qwen38_expander_floors_token_budget() {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(0u32));
        let seen_job = seen.clone();
        let mut backend = LlmBackend::with_stub(
            "qwen3.8-27b",
            Box::new(move |job: &ExpandJob| {
                assert!(job.prompt_text.ends_with(crate::protocol::CHAT_THINK_PREFILL_EXPAND_38));
                *seen_job.lock().unwrap() = job.max_tokens;
                Ok("<think>\nplan\n</think>\n\na red fox in morning light".into())
            }),
        );
        let mut p = params("a red fox", "image");
        p.max_tokens = 64;
        let mut sink = |_: &str, _: f64| {};
        let artifacts = backend
            .generate(&p, &mut sink, &CancelToken::new())
            .unwrap();
        assert_eq!(*seen.lock().unwrap(), 512);
        assert_eq!(
            String::from_utf8(artifacts[0].bytes.clone()).unwrap(),
            "a red fox in morning light"
        );
    }

    #[test]
    fn stub_generation_single_variant() {
        let mut backend = LlmBackend::with_stub(
            "qwen-test",
            Box::new(|job: &ExpandJob| {
                // The stub sees the assembled ChatML prompt.
                assert!(job.prompt_text.contains("Intent: a red fox"));
                Ok(format!("expanded[a red fox seed={}]", job.seed))
            }),
        );
        let mut sink = |_: &str, _: f64| {};
        let artifacts = backend
            .generate(&params("a red fox", "image"), &mut sink, &CancelToken::new())
            .unwrap();
        assert_eq!(artifacts.len(), 1);
        assert_eq!(artifacts[0].content_type, "text/plain; charset=utf-8");
        assert_eq!(artifacts[0].ext, "txt");
        assert_eq!(
            String::from_utf8(artifacts[0].bytes.clone()).unwrap(),
            "expanded[a red fox seed=7]"
        );
    }

    #[test]
    fn stub_generation_variants_json() {
        let mut backend = LlmBackend::with_stub(
            "qwen-test",
            Box::new(|job: &ExpandJob| Ok(format!("variant-{}", job.seed))),
        );
        let mut p = params("castle", "image");
        p.variants = 3;
        p.temperature = 0.0;
        let mut sink = |_: &str, _: f64| {};
        let artifacts = backend.generate(&p, &mut sink, &CancelToken::new()).unwrap();
        assert_eq!(artifacts.len(), 2);
        assert_eq!(artifacts[1].content_type, "application/json");
        let json = String::from_utf8(artifacts[1].bytes.clone()).unwrap();
        assert!(json.contains("variant-7"));
        assert!(json.contains("variant-8"));
        assert!(json.contains("variant-9"));
        assert!(json.contains("\"target_domain\":\"image\""));
    }

    #[test]
    fn chat_request_skips_expander_and_is_prefix_stable() {
        use crate::protocol::{assemble_chat_prompt, ChatMessageJson, CHAT_COMMIT_SUFFIX};

        let turn1 = vec![ChatMessageJson { images: None,
            role: "user".into(),
            text: "hi".into(),
        }];
        let p1 = assemble_chat_prompt("SYS", &turn1);
        assert!(p1.contains("<|im_start|>user\nhi<|im_end|>"));
        assert!(!p1.contains("Intent:"));
        assert!(p1.ends_with("<|im_start|>assistant\n<think>\n\n</think>\n\n"));

        let turn2 = vec![
            ChatMessageJson { images: None, role: "user".into(), text: "hi".into() },
            ChatMessageJson { images: None, role: "assistant".into(), text: "hello".into() },
            ChatMessageJson { images: None, role: "user".into(), text: "second message".into() },
        ];
        let p2 = assemble_chat_prompt("SYS", &turn2);
        let committed = format!("{p1}hello");
        assert!(
            p2.strip_prefix(&committed).is_some_and(|delta| delta.starts_with(CHAT_COMMIT_SUFFIX)),
            "turn two must close the assistant reply immediately after the committed KV prefix"
        );

        let request = GenerateRequestJson {
            model: "qwen-test".to_string(),
            prompt: Some("hi".into()),
            domain: Some("chat".into()),
            chat_system: Some("SYS".into()),
            chat_messages: Some(turn1),
            seed: Some(7),
            ..GenerateRequestJson::default()
        };
        let parsed = GenerateParams::from_request(&request).unwrap();
        assert_eq!(parsed.target_domain, "chat");
        assert!(parsed.prompt.starts_with("<|im_start|>system\nSYS"));

        let mut backend = LlmBackend::with_stub(
            "qwen-test",
            Box::new(|job: &ExpandJob| {
                assert!(!job.prompt_text.contains("Intent:"));
                assert!(job.prompt_text.contains("<|im_start|>user\nhi"));
                Ok("hello".into())
            }),
        );
        let mut sink = |_: &str, _: f64| {};
        let artifacts = backend
            .generate(&parsed, &mut sink, &CancelToken::new())
            .unwrap();
        assert_eq!(
            String::from_utf8(artifacts[0].bytes.clone()).unwrap(),
            "hello"
        );
    }

    #[test]
    fn variant_temperatures_floor_after_first() {
        // Greedy first variant, sampled (>= 0.7) after — otherwise all
        // variants would be identical.
        let mut seen: Vec<f32> = Vec::new();
        let seen_ptr = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let inner = seen_ptr.clone();
        let mut backend = LlmBackend::with_stub(
            "qwen-test",
            Box::new(move |job: &ExpandJob| {
                inner.lock().unwrap().push(job.temperature);
                Ok(format!("v{}", job.seed))
            }),
        );
        let mut p = params("castle", "image");
        p.variants = 2;
        p.temperature = 0.0;
        let mut sink = |_: &str, _: f64| {};
        backend.generate(&p, &mut sink, &CancelToken::new()).unwrap();
        seen.extend(seen_ptr.lock().unwrap().iter().copied());
        assert_eq!(seen, vec![0.0, 0.7]);
    }

    #[test]
    fn pre_raised_cancel_unwinds_before_expansion() {
        let mut backend = LlmBackend::with_stub(
            "qwen-test",
            Box::new(|_: &ExpandJob| panic!("expansion must not run for a cancelled job")),
        );
        let cancel = CancelToken::new();
        cancel.cancel();
        let mut sink = |_: &str, _: f64| {};
        assert!(matches!(
            backend.generate(&params("a red fox", "image"), &mut sink, &cancel),
            Err(AssetAiError::Cancelled)
        ));
    }

    #[test]
    fn empty_intent_rejected() {
        let mut backend =
            LlmBackend::with_stub("qwen-test", Box::new(|_: &ExpandJob| Ok("x".to_string())));
        let mut sink = |_: &str, _: f64| {};
        assert!(backend.generate(&params("  ", "image"), &mut sink, &CancelToken::new()).is_err());
    }

    #[test]
    fn identity_anchor_is_checked_before_and_after_real_model_stage() {
        let mut called = false;
        let mut backend = LlmBackend::with_stub(
            "qwen-test",
            Box::new(|_: &ExpandJob| Ok("A generic green dinosaur in an A-pose".to_string())),
        );
        let mut p = params("yoshi", "rig");
        p.identity_anchor = "yoshi".to_string();
        let mut sink = |_: &str, _: f64| {
            called = true;
        };
        let error = match backend.generate(&p, &mut sink, &CancelToken::new()) {
            Ok(_) => panic!("identity-dropping expansion must fail"),
            Err(error) => error,
        };
        assert!(format!("{error}").contains("dropped identity anchor"));
        assert!(called, "the request reached the model stage; this is not a template check");

        let mut backend = LlmBackend::with_stub(
            "qwen-test",
            Box::new(|_: &ExpandJob| Ok("Yoshi, a green dinosaur, in an A-pose".to_string())),
        );
        assert!(backend
            .generate(&p, &mut |_, _| {}, &CancelToken::new())
            .is_ok());

        let mut mismatched = params("mario", "rig");
        mismatched.identity_anchor = "yoshi".to_string();
        let error = match backend.generate(&mismatched, &mut |_, _| {}, &CancelToken::new()) {
            Ok(_) => panic!("mismatched identity anchor must fail"),
            Err(error) => error,
        };
        assert!(format!("{error}").contains("must occur in the terse prompt"));
    }

    #[test]
    fn stream_snapshots_are_prefix_stable() {
        // Plain growth publishes the whole decode.
        assert_eq!(next_stream_snapshot("", "Hel").as_deref(), Some("Hel"));
        assert_eq!(
            next_stream_snapshot("Hel", "Hello wor").as_deref(),
            Some("Hello wor")
        );
        // No growth: hold.
        assert_eq!(next_stream_snapshot("Hello", "Hello"), None);
        // A chunk edge split a character: the decode ends in U+FFFD this
        // round. The unfinished tail is trimmed off the publish, so the
        // bad character can never enter the published stream...
        assert_eq!(
            next_stream_snapshot("", "caf\u{fffd}").as_deref(),
            Some("caf")
        );
        // ...trimming down to no growth holds the round entirely...
        assert_eq!(next_stream_snapshot("caf", "caf\u{fffd}"), None);
        // ...and the healed re-decode appends cleanly next round.
        assert_eq!(
            next_stream_snapshot("caf", "caf\u{e9} au lait").as_deref(),
            Some("caf\u{e9} au lait")
        );
        // A decode whose tail rewrote what was already published is held
        // back rather than corrupting receivers' byte offsets.
        assert_eq!(next_stream_snapshot("cafX", "caf\u{e9} au lait"), None);
    }

    #[test]
    fn generate_streamed_defaults_to_generate_without_text() {
        // The stub generator produces no incremental text; the streamed
        // entry point must still generate and must not touch the sink.
        let mut backend = LlmBackend::with_stub(
            "qwen-test",
            Box::new(|_: &ExpandJob| Ok("a quiet reply".to_string())),
        );
        let mut streamed: Vec<String> = Vec::new();
        let artifacts = backend
            .generate_streamed(
                &params("hello", "chat"),
                &mut |_, _| {},
                &mut |text| streamed.push(text.to_string()),
                &CancelToken::new(),
            )
            .expect("stub chat generates");
        assert_eq!(artifacts.len(), 1);
        assert_eq!(
            String::from_utf8(artifacts[0].bytes.clone()).unwrap(),
            "a quiet reply"
        );
        assert!(
            streamed.is_empty(),
            "stub path streams nothing; only the llama worker emits snapshots"
        );
    }

    // -----------------------------------------------------------------------
    // KV prefix cache
    // -----------------------------------------------------------------------

    fn chat_turns(system: &str, turns: &[(&str, &str)]) -> Vec<String> {
        // The lane holds prompt_n + reply. The next prompt closes that reply.
        let mut out = Vec::new();
        let mut base = format!("<|im_start|>system\n{system}<|im_end|>\n");
        for (user, reply) in turns {
            base.push_str(&format!("<|im_start|>user\n{user}<|im_end|>\n"));
            out.push(format!("{base}<|im_start|>assistant\n"));
            base.push_str(&format!("<|im_start|>assistant\n{reply}<|im_end|>\n"));
        }
        out
    }

    /// A fixture's prompt, one token a byte.
    fn key(text: &str) -> PromptKey {
        PromptKey { ids: text.bytes().map(i32::from).collect(), pictures: Vec::new() }
    }

    #[test]
    fn a_conversation_keeps_one_identity_across_its_turns() {
        let turns = chat_turns("SYS", &[("hello", "hi"), ("more", "sure"), ("again", "ok")]);
        let first = PrefixOwner::new("chat", "", &turns[0]);
        for turn in &turns[1..] {
            assert_eq!(PrefixOwner::new("chat", "", turn), first, "{turn:?}");
        }
        // A different opening user turn is a different conversation...
        let other = chat_turns("SYS", &[("goodbye", "bye")]);
        assert_ne!(PrefixOwner::new("chat", "", &other[0]), first);
        // ...and so is the same text in another chat session...
        assert_ne!(PrefixOwner::new("chat", "s", &turns[0]), first);
        // ...or under a different ChatML family.
        assert_ne!(PrefixOwner::new("expand:image", "", &turns[0]), first);
    }

    /// Turns of ONE conversation hit; that is the case the cache was built for
    /// and it must not regress.
    #[test]
    fn consecutive_turns_of_one_conversation_reuse_the_kv() {
        let turns = chat_turns("SYS", &[("hello", "hi"), ("more", "sure")]);
        let mut cache = PrefixCache::default();

        let owner = PrefixOwner::new("chat", "", &turns[0]);
        let outcome = cache.classify(&owner, &key(&turns[0]));
        assert_eq!(outcome, PrefixOutcome::Cold);
        cache.record(outcome, &owner, 40, std::time::Duration::ZERO);
        cache.commit(&owner, key(&format!("{}hi", turns[0])));

        assert_eq!(cache.classify(&owner, &key(&turns[1])), PrefixOutcome::Hit);
        assert_eq!(cache.stats().interleaved, 0);
    }

    /// A resend of exactly what the KV holds is not warm, live or kept: no
    /// delta's prefill would give the next token the logits of the prompt's
    /// own last token, and a warm path would skip the context check.
    #[test]
    fn only_a_strictly_longer_prompt_continues_the_held_text() {
        let turns = chat_turns("SYS", &[("hello", "hi"), ("more", "sure")]);
        let held = key(&format!("{}hi", turns[0]));
        let next = key(&turns[1]);
        let owner = PrefixOwner::new("chat", "", &turns[0]);
        let mut cache = PrefixCache::default();
        cache.commit(&owner, held.clone());
        assert_ne!(cache.classify(&owner, &held), PrefixOutcome::Hit, "a resend of the held prompt must prefill cold");
        assert_eq!(cache.classify(&owner, &next), PrefixOutcome::Hit, "the next turn must stay warm");

        let mut kept = KeptPrefixes::default();
        kept.keep(Kept { owner: owner.clone(), held: held.clone(), state: (), bytes: 0 });
        assert!(kept.take(&owner, &held).is_none(), "a kept state must not resume a resend of its own prompt");
        assert!(kept.take(&owner, &next).is_some(), "a kept state must resume the next turn");

        // Where two prompts part, counting a picture by what it shows.
        let shows = |picture: &str| PromptKey { ids: vec![1, PromptKey::PICTURE, 2], pictures: vec![picture.into()] };
        assert_eq!((shows("a").common(&shows("a")), shows("a").common(&shows("b"))), (3, 1));
        assert_eq!(held.common(&next), held.ids.len());
    }

    /// The §2 finding, as a test: two chats alternating on one worker miss on
    /// every alternation, and the miss is attributed to the interleave rather
    /// than counted as an ordinary cold prefill.
    #[test]
    fn two_interleaved_conversations_miss_on_every_alternation() {
        let a = chat_turns("SYS", &[("a1", "ra1"), ("a2", "ra2"), ("a3", "ra3")]);
        let b = chat_turns("SYS", &[("b1", "rb1"), ("b2", "rb2"), ("b3", "rb3")]);
        let mut cache = PrefixCache::default();

        let serve = |cache: &mut PrefixCache, prompt: &str, reply: &str| {
            let owner = PrefixOwner::new("chat", "", prompt);
            let outcome = cache.classify(&owner, &key(prompt));
            cache.record(outcome, &owner, 4000, std::time::Duration::from_millis(1300));
            cache.commit(&owner, key(&[prompt, reply].concat()));
            outcome
        };

        // a1, b1: both cold — nothing was evicted, these are first turns.
        assert_eq!(serve(&mut cache, &a[0], "ra1"), PrefixOutcome::Cold);
        assert_eq!(serve(&mut cache, &b[0], "rb1"), PrefixOutcome::Cold);
        // From here every turn re-prefills a history that WAS resident.
        for (prompt, reply) in [
            (&a[1], "ra2"),
            (&b[1], "rb2"),
            (&a[2], "ra3"),
            (&b[2], "rb3"),
        ] {
            assert_eq!(serve(&mut cache, prompt, reply), PrefixOutcome::Interleaved);
        }
        let stats = cache.stats();
        assert_eq!(stats.hits, 0, "alternation never hits");
        assert_eq!(stats.cold, 2);
        assert_eq!(stats.interleaved, 4);
        assert_eq!(stats.interleaved_tokens, 16_000);
        assert_eq!(stats.interleaved_millis, 5_200);
        assert!(cache.waste_report().contains("4 turns"), "{}", cache.waste_report());

        // The SAME six turns served one conversation at a time: 2 cold
        // prefills and 4 hits. Identical work, different order.
        let mut serial = PrefixCache::default();
        for (turns, replies) in [(&a, ["ra1", "ra2", "ra3"]), (&b, ["rb1", "rb2", "rb3"])] {
            for (prompt, reply) in turns.iter().zip(replies) {
                assert_eq!(serve(&mut serial, prompt, reply) == PrefixOutcome::Hit, prompt != &turns[0]);
            }
        }
        assert_eq!(serial.stats().hits, 4);
        assert_eq!(serial.stats().interleaved, 0);
        assert_eq!(serial.stats().cold, 2);
    }

    /// A different ChatML family must never extend the resident prefix, even
    /// when the bytes happen to line up (the expand->chat contamination path).
    #[test]
    fn a_different_chatml_family_never_extends_the_prefix() {
        let mut cache = PrefixCache::default();
        let owner = PrefixOwner::new("expand:image", "", "<|im_start|>user\nx<|im_end|>\n");
        cache.commit(&owner, key("<|im_start|>user\nx<|im_end|>\n"));
        let more = "<|im_start|>user\nx<|im_end|>\nmore";
        assert_eq!(cache.classify(&PrefixOwner::new("chat", "", more), &key(more)), PrefixOutcome::Cold);
    }

    #[test]
    fn a_prompt_without_a_complete_user_turn_still_has_an_identity() {
        // Single-shot expander prompts may not carry a closed user turn.
        let owner = PrefixOwner::new("expand:mesh", "", "Intent: a rusty cannon");
        assert_eq!(owner, PrefixOwner::new("expand:mesh", "", "Intent: a rusty cannon"));
        assert_ne!(owner, PrefixOwner::new("expand:mesh", "", "Intent: a shiny cannon"));
    }
}
