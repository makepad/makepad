//! Priority queues and independent worker slots. `JobStore` owns the
//! admission state and `SharedJobs` wakes the service workers.

use crate::backend::{CancelToken, GenerateParams, LiveParams};
use crate::error::AssetAiError;
use crate::protocol::{
    ArtifactRefJson, JobStatusJson, LiveStatusJson, JOB_STATE_CANCELLED, JOB_STATE_DONE,
    JOB_STATE_ERROR, JOB_STATE_LIVE, JOB_STATE_QUEUED, JOB_STATE_RUNNING,
};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// Finished (done/error/cancelled) job records retained for late pollers.
/// Beyond this the oldest-finished records are evicted together with their
/// artifact files, bounding a long-lived node's memory and disk.
pub const FINISHED_RETAIN: usize = 512;
/// Bounded per-job stage log: enough to reconstruct what a job did without
/// letting a 10-minute denoise grow an unbounded line list.
const LOG_CAP: usize = 64;
/// Same-phase ticks are logged at most this often; phase CHANGES always log.
const LOG_MIN_INTERVAL_MS: u64 = 5000;

pub use crate::protocol::now_ms;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum QueuePolicy {
    /// Wait for a worker (default).
    #[default]
    Queue,
    /// Fail with `AssetAiError::Busy` when any job is queued or running.
    Reject,
}

impl QueuePolicy {
    pub fn parse(text: Option<&str>) -> Result<Self, AssetAiError> {
        match text {
            None | Some("queue") => Ok(QueuePolicy::Queue),
            Some("reject") => Ok(QueuePolicy::Reject),
            Some(other) => Err(AssetAiError::Backend(format!(
                "unknown queue_policy {other:?} (expected \"queue\" or \"reject\")"
            ))),
        }
    }
}

#[derive(Clone, Debug)]
pub enum JobState {
    Queued,
    Running { stage: String, progress: f64 },
    /// A live/realtime session running (see `JOB_STATE_LIVE`). `stage` is
    /// informational ("live"); `frames_in`/`frames_out`/`fps` are the same
    /// counters `crate::realtime::RealtimeSession` tracks, mirrored here at
    /// up to 10 Hz so a poller that never opens the websocket still sees
    /// the session is alive.
    Live {
        stage: String,
        frames_in: u64,
        frames_out: u64,
        fps: f64,
    },
    Done { artifacts: Vec<ArtifactRefJson> },
    Error { message: String },
    /// Cancelled — either dropped from the queue, or the running worker
    /// noticed the raised cancel flag and unwound.
    Cancelled,
}

/// What a job carries into the worker: an ordinary one-shot generation, or a
/// live session's initial config. `JobStore` only needs to tell the two
/// apart (`take_next` picks the right initial `JobState`; `is_live` lets
/// `server::worker_loop` dispatch to `execute_job` vs `execute_live_job`) —
/// everything else is opaque to it.
pub enum JobParams {
    Generate(GenerateParams),
    Live(LiveParams),
    /// One `stt_stream` utterance; its audio arrives on the job's socket.
    #[cfg(feature = "stt")]
    Stt { model: String },
}

impl JobParams {
    pub fn model(&self) -> &str {
        match self {
            JobParams::Generate(params) => &params.model,
            JobParams::Live(params) => &params.model,
            #[cfg(feature = "stt")]
            JobParams::Stt { model } => model,
        }
    }

    pub fn is_live(&self) -> bool {
        matches!(self, JobParams::Live(_))
    }
}

/// Result of a cancel request (`POST /job/<id>/cancel`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelOutcome {
    /// Was queued: dropped immediately, state is now `cancelled`.
    Cancelled,
    /// Was running: the cancel flag is raised; the worker unwinds at the
    /// next step/tile boundary and the job then reports `cancelled`.
    Cancelling,
    /// Already finished (done/error/cancelled) — nothing to cancel.
    NotCancellable,
    Unknown,
}

pub struct JobRecord {
    pub id: String,
    /// Kept separately because finished status needs only the model id. The
    /// full request can contain a large binary input and bearer tickets, so
    /// the worker takes it out exactly once instead of cloning and retaining
    /// it for the finished-job lifetime.
    pub model: String,
    pub params: Option<JobParams>,
    pub state: JobState,
    /// Shared cancel flag: raised by POST /job/<id>/cancel, checked by the
    /// backend between steps/tiles/load components.
    pub cancel: CancelToken,
    /// The cancel asked for the model's memory back too (a person stopping
    /// the job, not a reroute): once the job unwinds, its model is unloaded
    /// unless a queued job wants it.
    pub free_on_cancel: bool,
    interruption: Option<String>,
    /// Lifecycle timestamps (unix ms) surfaced on `/job/<id>`.
    pub queued_ms: u64,
    pub started_ms: Option<u64>,
    pub finished_ms: Option<u64>,
    /// Assistant text for chat/LLM jobs; surfaced as `JobStatusJson.partial_text`.
    pub partial_text: Option<String>,
    /// Streaming jobs: the chunks published so far.
    pub partial_artifacts: Vec<ArtifactRefJson>,
    /// The completed text answer, set once when the job's text artifact is
    /// persisted; surfaced as `JobStatusJson.text`.
    pub text: Option<String>,
    /// Chat serving facts (warmth, think/visible split), surfaced as
    /// `JobStatusJson.serving`. Set by the backend as the turn runs.
    pub serving: Option<crate::protocol::ServingStatusJson>,
    /// Another hub runs this job for this hub's client ([`JobStore::insert_routed`]).
    routed: bool,
    /// Bounded stage-transition log, oldest first (see [`LOG_CAP`]).
    log: Vec<String>,
    /// Non-numeric prefix of the last logged stage (throttling key).
    log_phase: String,
    log_at_ms: u64,
}

impl JobRecord {
    /// Appends a log line when the stage's phase changed (its text up to the
    /// first digit — "denoise 3/50" and "denoise 4/50" are one phase) or the
    /// same phase has been ticking for [`LOG_MIN_INTERVAL_MS`].
    fn log_stage(&mut self, stage: &str, progress: f64) {
        let phase: String = stage.chars().take_while(|c| !c.is_ascii_digit()).collect();
        let now = now_ms();
        if phase == self.log_phase && now.saturating_sub(self.log_at_ms) < LOG_MIN_INTERVAL_MS {
            return;
        }
        self.log_phase = phase;
        self.log_at_ms = now;
        let since = now.saturating_sub(self.started_ms.unwrap_or(self.queued_ms));
        self.log.push(format!(
            "t+{:.1}s {stage} {:.0}%",
            since as f64 / 1000.0,
            progress * 100.0
        ));
        if self.log.len() > LOG_CAP {
            self.log.remove(0);
        }
    }
}

/// A finished job evicted by retention, with the artifact ids the server
/// must drop from its map (and delete from disk).
#[derive(Debug, PartialEq, Eq)]
pub struct EvictedJob {
    pub job_id: String,
    pub artifact_ids: Vec<String>,
}

/// The worker that can execute a job.
///
/// Admission slots are independent. GPU sharing during execution is
/// coordinated separately at the model's safe pause points.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobClass {
    /// Speech recognition and streaming synthesis.
    SpeechRealtime,
    /// Served by the lane worker: many turns share one resident model.
    Chat,
    /// Independent, ephemeral Codex app-server processes.
    Codex,
    /// One heavy generation or live session at a time.
    Heavy,
}

/// FIFO within each priority, highest priority dispatched first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum QueueClass {
    Batch,
    Interactive,
    Realtime,
}

pub struct JobStore {
    activity: Option<Arc<crate::activity::ActivityGate>>,
    next_id: u64,
    jobs: HashMap<String, JobRecord>,
    queue: VecDeque<String>,
    /// Lengths of the two priority bands at the front of the queue.
    realtime_queued: usize,
    interactive_queued: usize,
    class: HashMap<String, JobClass>,
    pub(crate) preempt_gate: Arc<crate::gpu_qos::PreemptGate>,
    running_speech: Vec<String>,
    speech_slots: usize,
    running_heavy: Option<String>,
    /// Chat turns in flight, bounded by [`Self::chat_slots`].
    running_chat: Vec<String>,
    /// Chat turns admitted at once. **1 is exactly today's behaviour** for the
    /// chat class itself; the lane count is what makes it worth raising.
    chat_slots: usize,
    running_codex: Vec<String>,
    codex_slots: usize,
    /// Finished job ids in finish order (retention ring).
    finished: VecDeque<String>,
}

impl Default for JobStore {
    fn default() -> Self {
        Self {
            activity: None,
            next_id: 0,
            jobs: HashMap::new(),
            queue: VecDeque::new(),
            realtime_queued: 0,
            interactive_queued: 0,
            class: HashMap::new(),
            preempt_gate: Arc::default(),
            running_speech: Vec::new(),
            speech_slots: 1,
            running_heavy: None,
            running_chat: Vec::new(),
            chat_slots: 1,
            running_codex: Vec::new(),
            codex_slots: 1,
            finished: VecDeque::new(),
        }
    }
}

impl JobStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn set_activity(&mut self, gate: Arc<crate::activity::ActivityGate>) { self.activity = Some(gate); }

    /// No backend lock: publish cancellation to every executing lane, but
    /// preserve accepted queued jobs and their original IDs/parameters.
    pub(crate) fn interrupt_for_activity(&mut self) {
        for job in self.jobs.values_mut() {
            if matches!(job.state, JobState::Running {..} | JobState::Live {..}) && job.cancel.activity_interrupted() {
                job.cancel.cancel();
                if job.interruption.is_none() {
                    let why = self.activity.as_ref().and_then(|g|g.refusal()).unwrap_or_else(|| "local-use: interrupted by machine activity".into());
                    job.log_stage(&why, 0.0);
                    job.interruption = Some(why);
                }
            }
        }
    }

    /// Chat turns that may run at once. Set from the box's lane count, so the
    /// store admits exactly as many conversations as the session can decode in
    /// one batch — no more, because a turn with no lane to sit in would queue
    /// inside the worker where the job protocol cannot see it.
    ///
    /// A zero is refused into 1: a class that can admit nothing would strand
    /// every chat turn forever.
    pub fn set_chat_slots(&mut self, slots: usize) {
        self.chat_slots = slots.max(1);
    }

    pub fn chat_slots(&self) -> usize {
        self.chat_slots
    }

    pub fn speech_slots(&self) -> usize {
        self.speech_slots
    }

    pub(crate) fn set_codex_slots(&mut self, slots: usize) {
        self.codex_slots = slots.max(1);
    }

    fn running_ids(&self) -> impl Iterator<Item = &String> {
        self.running_heavy.iter().chain(&self.running_chat).chain(&self.running_codex).chain(&self.running_speech)
    }

    pub fn is_busy(&self) -> bool {
        self.running_ids().next().is_some() || !self.queue.is_empty()
    }

    /// Jobs queued plus the running ones — the `/health` `jobs_pending` value
    /// fleet schedulers use as an affinity tiebreak.
    pub fn pending_count(&self) -> u64 {
        let (running, queued) = self.counts();
        (running + queued) as u64
    }

    pub fn submit(
        &mut self,
        params: JobParams,
        policy: QueuePolicy,
    ) -> Result<String, AssetAiError> {
        self.submit_as(params, policy, JobClass::Heavy)
    }

    /// Submit into a named admission class.
    ///
    /// `QueuePolicy::Reject` still means "refuse if the box is doing anything
    /// at all". It is a caller's explicit request not to wait, and softening
    /// it per class would change what an existing caller asked for.
    pub fn submit_as(
        &mut self,
        params: JobParams,
        policy: QueuePolicy,
        class: JobClass,
    ) -> Result<String, AssetAiError> {
        self.enqueue(params, policy, class, QueueClass::Batch)
    }

    /// Keep the queue in dispatch order so status reports count the jobs ahead.
    pub(crate) fn enqueue(
        &mut self,
        params: JobParams,
        policy: QueuePolicy,
        class: JobClass,
        queue_class: QueueClass,
    ) -> Result<String, AssetAiError> {
        if let Some(reason) = self.activity.as_ref().and_then(|gate|gate.refusal()) {
            return Err(AssetAiError::Unavailable(reason));
        }
        if policy == QueuePolicy::Reject && self.is_busy() {
            return Err(AssetAiError::Busy);
        }
        let model = params.model().to_string();
        let cancel = match class {
            JobClass::Heavy | JobClass::Chat => CancelToken::with_preempt_gate(self.preempt_gate.clone()),
            JobClass::SpeechRealtime | JobClass::Codex => CancelToken::new(),
        };
        let id = self.insert_record(model, Some(params), JobState::Queued, false, cancel);
        self.class.insert(id.clone(), class);
        let priority = if class == JobClass::SpeechRealtime { QueueClass::Realtime } else { queue_class };
        match priority {
            QueueClass::Realtime => {
                self.queue.insert(self.realtime_queued, id.clone());
                self.realtime_queued += 1;
            }
            QueueClass::Interactive => {
                self.queue.insert(self.realtime_queued + self.interactive_queued, id.clone());
                self.interactive_queued += 1;
            }
            QueueClass::Batch => self.queue.push_back(id.clone()),
        }
        Ok(id)
    }

    fn insert_record(&mut self, model: String, params: Option<JobParams>, state: JobState, routed: bool, cancel: CancelToken) -> String {
        self.next_id += 1;
        let id = format!("job-{}", self.next_id);
        let now = now_ms();
        self.jobs.insert(
            id.clone(),
            JobRecord {
                id: id.clone(),
                model,
                params,
                state,
                cancel,
                free_on_cancel: false,
                interruption: None,
                queued_ms: now,
                started_ms: routed.then_some(now),
                finished_ms: None,
                partial_text: None,
                partial_artifacts: Vec::new(),
                text: None,
                serving: None,
                log: Vec::new(),
                log_phase: String::new(),
                log_at_ms: 0,
                routed,
            },
        );
        id
    }

    /// The record of a job another hub runs for this hub's client (a routed `/generate`), its
    /// forwarder mirroring that job into it. It is running from the start (stage `routing`) and
    /// takes no queue place and no class slot: it does no work here, so it is not counted in
    /// `jobs_pending` or [`Self::is_busy`], is not refused or interrupted by local use (its
    /// cancel token is not bound to the activity gate), and never holds a model here.
    pub fn insert_routed(&mut self, model: &str) -> String {
        let state = JobState::Running { stage: "routing".to_string(), progress: 0.0 };
        self.insert_record(model.to_string(), None, state, true, CancelToken::new())
    }

    fn remove_queued(&mut self, at: usize) -> Option<String> {
        let id = self.queue.remove(at)?;
        if at < self.realtime_queued {
            self.realtime_queued -= 1;
        } else if at < self.realtime_queued + self.interactive_queued {
            self.interactive_queued -= 1;
        }
        Some(id)
    }

    /// Eviction must leave every model serving a running job intact.
    pub fn running_models(&self) -> Vec<String> {
        self.running_models_except(None)
    }

    /// A control job borrows a model's ID without using its weights.
    pub(crate) fn running_models_except(&self, except: Option<&str>) -> Vec<String> {
        self.running_ids()
            .filter(|id| Some(id.as_str()) != except)
            .filter_map(|id| self.jobs.get(id).map(|job| job.model.clone()))
            .collect()
    }

    /// The admission class a job was submitted into.
    pub fn class_of(&self, id: &str) -> JobClass {
        self.class.get(id).copied().unwrap_or(JobClass::Heavy)
    }

    /// Pops the next queued HEAVY job and marks it running. Returns `None`
    /// while a heavy job is already running (one GPU, one heavy job) or no
    /// heavy job is queued.
    pub fn take_next(&mut self) -> Option<String> {
        self.take_next_of(JobClass::Heavy)
    }

    /// Pops the next queued job of `class` and marks it running.
    ///
    /// Each class takes its highest-priority ready job. Streaming and
    /// offline synthesis may share one mutable model, so serialize just that
    /// model across the speech and heavy workers.
    pub fn take_next_of(&mut self, class: JobClass) -> Option<String> {
        // Progress updates also wake the speech worker. With no realtime
        // requests it has no reason to scan the queue or finished records.
        if class == JobClass::SpeechRealtime && self.realtime_queued == 0 { return None; }
        self.interrupt_for_activity();
        if self.activity.as_ref().is_some_and(|gate| !gate.allows_work()) { return None; }
        match class {
            JobClass::Heavy => {
                if self.running_heavy.is_some() {
                    return None;
                }
            }
            JobClass::SpeechRealtime if self.running_speech.len() >= self.speech_slots => return None,
            JobClass::Chat if self.running_chat.len() >= self.chat_slots => return None,
            JobClass::Codex if self.running_codex.len() >= self.codex_slots => return None,
            JobClass::Chat | JobClass::Codex | JobClass::SpeechRealtime => {}
        }
        let end = if class == JobClass::SpeechRealtime { self.realtime_queued } else { self.queue.len() };
        let at = self.queue.iter().take(end).position(|id| {
            if self.class_of(id) != class { return false; }
            let same_model = |running: &String| self.jobs[running].model == self.jobs[id].model;
            match class {
                JobClass::SpeechRealtime => !self.running_heavy.iter().chain(&self.running_speech).any(same_model),
                JobClass::Heavy => !self.running_speech.iter().any(same_model),
                JobClass::Chat | JobClass::Codex => true,
            }
        })?;
        let id = self.remove_queued(at)?;
        if let Some(job) = self.jobs.get_mut(&id) {
            if let Some(gate) = &self.activity { job.cancel.bind_activity(gate.clone()); }
            let is_live = job.params.as_ref().map(JobParams::is_live).unwrap_or(false);
            job.state = if is_live {
                JobState::Live {
                    stage: "starting".to_string(),
                    frames_in: 0,
                    frames_out: 0,
                    fps: 0.0,
                }
            } else {
                JobState::Running {
                    stage: "starting".to_string(),
                    progress: 0.0,
                }
            };
            job.started_ms = Some(now_ms());
        }
        match class {
            JobClass::SpeechRealtime => self.running_speech.push(id.clone()),
            JobClass::Heavy => self.running_heavy = Some(id.clone()),
            JobClass::Chat => self.running_chat.push(id.clone()),
            JobClass::Codex => self.running_codex.push(id.clone()),
        }
        Some(id)
    }

    /// Release whichever class slot `id` occupies. Called from every terminal
    /// transition, so a job cannot finish and keep its slot.
    fn release(&mut self, id: &str) {
        if self.running_heavy.as_deref() == Some(id) {
            self.running_heavy = None;
        }
        self.running_speech.retain(|running| running != id);
        self.running_chat.retain(|running| running != id);
        self.running_codex.retain(|running| running != id);
    }

    /// Moves the potentially large/sensitive request into the worker. A job
    /// has one execution attempt; retaining or cloning these bytes after it
    /// starts only wastes memory and keeps expired transfer tickets alive.
    pub fn take_params(&mut self, id: &str) -> Option<JobParams> {
        self.jobs.get_mut(id)?.params.take()
    }

    /// Peeks whether a (still-queued-or-just-taken) job is a live session —
    /// `server::worker_loop` uses this right after `wait_take_next` to pick
    /// `execute_job` vs `execute_live_job`, before `take_params` moves the
    /// params out.
    pub fn is_live(&self, id: &str) -> bool {
        self.jobs
            .get(id)
            .and_then(|job| job.params.as_ref())
            .map(JobParams::is_live)
            .unwrap_or(false)
    }

    /// Whether job `id` is over (done, error or cancelled). False for an unknown id.
    pub fn is_finished(&self, id: &str) -> bool {
        self.jobs.get(id).is_some_and(|job| {
            matches!(job.state, JobState::Done { .. } | JobState::Error { .. } | JobState::Cancelled)
        })
    }

    /// The model ONE job runs on. `running_models` answers for the whole box
    /// and so mixes the admission classes together; a worker that needs to
    /// know what IT is about to run — to remember whose device caches it will
    /// be filling — must ask about its own job and nothing else.
    pub fn model_of(&self, id: &str) -> Option<String> {
        self.jobs.get(id).map(|job| job.model.clone())
    }

    /// How long a started job waited in its queue, in ms.
    pub fn waited_ms(&self, id: &str) -> Option<u64> {
        let job = self.jobs.get(id)?;
        Some(job.started_ms?.saturating_sub(job.queued_ms))
    }

    /// Cancels a job. Queued: dropped from the FIFO immediately. Running:
    /// raises the job's shared cancel flag — the backend checks it between
    /// steps/tiles/load components and unwinds within seconds; the worker
    /// then marks the job `cancelled` and discards partial artifacts.
    /// Finished jobs keep their result (NotCancellable).
    pub fn cancel(&mut self, id: &str) -> CancelOutcome {
        if let Some(at) = self.queue.iter().position(|q| q == id) {
            let _ = self.remove_queued(at);
            if let Some(job) = self.jobs.get_mut(id) {
                job.state = JobState::Cancelled;
                job.finished_ms = Some(now_ms());
                job.params = None;
            }
            self.finished.push_back(id.to_string());
            return CancelOutcome::Cancelled;
        }
        match self.jobs.get(id) {
            None => CancelOutcome::Unknown,
            Some(job) => match job.state {
                JobState::Running { .. } | JobState::Live { .. } => {
                    job.cancel.cancel();
                    CancelOutcome::Cancelling
                }
                _ => CancelOutcome::NotCancellable,
            },
        }
    }

    /// Mark a job's cancel as one that wants the model's memory back.
    pub fn set_free_on_cancel(&mut self, id: &str) {
        if let Some(job) = self.jobs.get_mut(id) {
            job.free_on_cancel = true;
        }
    }

    /// The model to unload now that job `id` unwound from a cancel that
    /// asked for its memory back: none when the cancel did not ask, or a
    /// queued or running job still wants that model.
    pub fn model_to_free_after_cancel(&self, id: &str) -> Option<String> {
        let job = self.jobs.get(id).filter(|job| job.free_on_cancel)?;
        let model = job.model.clone();
        let wanted = self.queue.iter().any(|q| self.jobs.get(q).is_some_and(|j| j.model == model))
            || self.jobs.iter().any(|(other, j)| other != id && !j.routed && j.model == model && matches!(j.state, JobState::Running { .. } | JobState::Live { .. }));
        (!wanted).then_some(model)
    }

    /// Whether job `id`'s cancel asked for the model's memory back.
    pub fn frees_on_cancel(&self, id: &str) -> bool {
        self.jobs.get(id).is_some_and(|job| job.free_on_cancel)
    }

    /// The running job's shared cancel flag (for the worker to pass into the
    /// backend).
    pub fn cancel_token(&self, id: &str) -> Option<CancelToken> {
        self.jobs.get(id).map(|job| job.cancel.clone())
    }

    /// Worker saw AssetAiError::Cancelled: the job unwound mid-run.
    pub fn cancelled(&mut self, id: &str) {
        self.interrupt_for_activity();
        if let Some(job) = self.jobs.get_mut(id) {
            job.state = JobState::Cancelled;
            job.finished_ms = Some(now_ms());
        }
        self.finished.push_back(id.to_string());
        self.release(id);
    }

    pub fn push_partial_artifact(&mut self, id: &str, artifact: ArtifactRefJson) {
        if let Some(job) = self.jobs.get_mut(id) {
            job.partial_artifacts.push(artifact);
        }
    }

    pub fn set_partial_text(&mut self, id: &str, text: String) {
        if let Some(job) = self.jobs.get_mut(id) {
            job.partial_text = Some(text);
        }
    }

    /// The model the job runs on, when the hub ran another than it asked for (its
    /// quantised variant): status `model` and eviction's busy list follow it.
    pub fn set_model(&mut self, id: &str, model: &str) {
        if let Some(job) = self.jobs.get_mut(id) {
            job.model = model.to_string();
        }
    }

    /// The finished answer (see `JobStatusJson::text`). Called once, when the
    /// worker persists a text artifact — never from the streaming path, so a
    /// reader that only trusts `text` never sees a half-written reply.
    pub fn set_text(&mut self, id: &str, text: String) {
        if let Some(job) = self.jobs.get_mut(id) {
            job.text = Some(text);
        }
    }

    /// Merge chat serving facts. Fields arrive at different moments — warmth
    /// at prefill, the think split as the reply grows — so each update fills
    /// only what it knows and leaves the rest alone. Overwriting wholesale
    /// would blank the warmth the moment the first token lands.
    pub fn update_serving(
        &mut self,
        id: &str,
        update: impl FnOnce(&mut crate::protocol::ServingStatusJson),
    ) {
        if let Some(job) = self.jobs.get_mut(id) {
            let mut serving = job.serving.take().unwrap_or(
                crate::protocol::ServingStatusJson {
                    prefix_ingested: None,
                    prefix_resumed: None,
                    think_tokens: None,
                    visible_tokens: None,
                    gen_tokens: None,
                    measure: None,
                },
            );
            update(&mut serving);
            if let Some(generated) = serving.gen_tokens {
                crate::control::note_tokens(id, generated);
            }
            job.serving = Some(serving);
        }
    }

    pub fn set_progress(&mut self, id: &str, stage: &str, progress: f64) {
        if let Some(job) = self.jobs.get_mut(id) {
            if matches!(job.state, JobState::Running { .. }) {
                job.state = JobState::Running {
                    stage: stage.to_string(),
                    progress: progress.clamp(0.0, 1.0),
                };
                job.log_stage(stage, progress.clamp(0.0, 1.0));
            }
        }
    }

    /// Live-session counters, updated by `crate::realtime::run_live` through
    /// `server::execute_live_job`'s progress closure (throttled to ~10 Hz
    /// there — this only writes when the job is still `Live`, so a stray
    /// late update after cancel/finish is silently ignored, same convention
    /// as `set_progress`).
    pub fn set_live_progress(&mut self, id: &str, stage: &str, frames_in: u64, frames_out: u64, fps: f64) {
        if let Some(job) = self.jobs.get_mut(id) {
            if matches!(job.state, JobState::Live { .. }) {
                job.state = JobState::Live {
                    stage: stage.to_string(),
                    frames_in,
                    frames_out,
                    fps,
                };
                job.log_stage(stage, 0.0);
            }
        }
    }

    pub fn finish(&mut self, id: &str, artifacts: Vec<ArtifactRefJson>) {
        self.interrupt_for_activity();
        if self.jobs.get(id).is_some_and(|job|job.cancel.is_cancelled()) { self.cancelled(id); return; }
        if let Some(job) = self.jobs.get_mut(id) {
            job.state = JobState::Done { artifacts };
            job.finished_ms = Some(now_ms());
        }
        self.finished.push_back(id.to_string());
        self.release(id);
    }

    pub fn fail(&mut self, id: &str, message: String) {
        self.interrupt_for_activity();
        if self.jobs.get(id).is_some_and(|job|job.cancel.is_cancelled()) { self.cancelled(id); return; }
        if let Some(job) = self.jobs.get_mut(id) {
            job.state = JobState::Error { message };
            job.finished_ms = Some(now_ms());
        }
        self.finished.push_back(id.to_string());
        self.release(id);
    }

    /// Forget a finished job now, the caller having what it made: its record goes and the
    /// server deletes its artifacts. None: no such job, or it has not finished.
    pub fn discard_finished(&mut self, id: &str) -> Option<EvictedJob> {
        let done = self.jobs.get(id).is_some_and(|job| matches!(job.state, JobState::Done { .. } | JobState::Error { .. }));
        if !done {
            return None;
        }
        self.finished.retain(|f| f != id);
        let job = self.jobs.remove(id)?;
        let artifact_ids = match job.state {
            JobState::Done { artifacts } => artifacts.into_iter().map(|artifact| artifact.id).collect(),
            _ => Vec::new(),
        };
        Some(EvictedJob { job_id: id.to_string(), artifact_ids })
    }

    /// Retention: keeps the newest [`FINISHED_RETAIN`] finished records and
    /// evicts the rest oldest-first, returning what was dropped so the
    /// server can also delete the artifacts from its map and disk. Late
    /// polls of an evicted id get an honest 404, never a stale answer.
    pub fn evict_expired_finished(&mut self) -> Vec<EvictedJob> {
        let mut evicted = Vec::new();
        while self.finished.len() > FINISHED_RETAIN {
            let Some(id) = self.finished.pop_front() else {
                break;
            };
            let Some(job) = self.jobs.remove(&id) else {
                continue;
            };
            let artifact_ids = match job.state {
                JobState::Done { artifacts } => {
                    artifacts.into_iter().map(|artifact| artifact.id).collect()
                }
                _ => Vec::new(),
            };
            evicted.push(EvictedJob {
                job_id: id,
                artifact_ids,
            });
        }
        evicted
    }

    /// What the box is busy with while a queued job waits: queue position
    /// plus the running job's live stage, so a queued client can tell a
    /// working box from a hung one ("2 ahead; box: denoise 32/100").
    ///
    /// "Ahead" counts only jobs of the SAME class, because those are the only
    /// ones this job is actually waiting for. Counting a chat turn as being
    /// ahead of a video generation would be a number that never goes down for
    /// the reason it claims.
    fn queued_detail(&self, id: &str) -> String {
        if let Some(reason) = self.activity.as_ref().and_then(|gate|gate.refusal()) { return format!("waiting for {reason}"); }
        let class = self.class_of(id);
        let ahead = self
            .queue
            .iter()
            .take_while(|q| *q != id)
            .filter(|q| self.class_of(q) == class)
            .count();
        let busy = self.running_ids()
            .find_map(|r| {
                self.jobs.get(r).and_then(|job| match &job.state {
                    JobState::Running { stage, progress } => {
                        Some(format!("{stage} {:.0}%", progress * 100.0))
                    }
                    JobState::Live { stage, frames_out, .. } => {
                        Some(format!("{stage} (live session, {frames_out} frames out)"))
                    }
                    _ => None,
                })
            });
        match busy {
            Some(busy) => format!("{ahead} ahead; box: {busy}"),
            None => format!("{ahead} ahead"),
        }
    }

    /// The newest `n` finished jobs, newest first (the control panel's
    /// `recent`).
    pub fn recent_finished(&self, n: usize) -> Vec<JobStatusJson> {
        self.finished.iter().rev().take(n).filter_map(|id| self.status_json(id)).collect()
    }

    /// (running, queued) job counts.
    pub fn counts(&self) -> (usize, usize) {
        (self.running_ids().count(), self.queue.len())
    }

    /// Running jobs first, then the queue in dispatch order — the live picture
    /// `GET /jobs` serves (finished jobs stay reachable by id only).
    pub fn active_status_json(&self) -> Vec<JobStatusJson> {
        self.running_ids()
            .chain(self.queue.iter())
            .filter_map(|id| self.status_json(id))
            .collect()
    }

    pub fn status_json(&self, id: &str) -> Option<JobStatusJson> {
        let job = self.jobs.get(id)?;
        let mut status = JobStatusJson {
            job_id: job.id.clone(),
            state: String::new(),
            stage: None,
            progress: None,
            artifacts: Vec::new(),
            error: None,
            model: Some(job.model.clone()),
            queued_ms: Some(job.queued_ms),
            started_ms: job.started_ms,
            finished_ms: job.finished_ms,
            log: if job.log.is_empty() {
                None
            } else {
                Some(job.log.clone())
            },
            partial_text: job.partial_text.clone(),
            partial_artifacts: (!job.partial_artifacts.is_empty()).then(|| job.partial_artifacts.clone()),
            live: None,
            serving: job.serving.clone(),
            text: job.text.clone(),
        };
        match &job.state {
            JobState::Queued => {
                status.state = JOB_STATE_QUEUED.to_string();
                status.stage = Some(self.queued_detail(id));
            }
            JobState::Running { stage, progress } => {
                status.state = JOB_STATE_RUNNING.to_string();
                status.stage = Some(stage.clone());
                status.progress = Some(*progress);
            }
            JobState::Live { stage, frames_in, frames_out, fps } => {
                status.state = JOB_STATE_LIVE.to_string();
                status.stage = Some(stage.clone());
                status.live = Some(LiveStatusJson {
                    frames_in: *frames_in,
                    frames_out: *frames_out,
                    fps: *fps,
                });
            }
            JobState::Done { artifacts } => {
                status.state = JOB_STATE_DONE.to_string();
                status.progress = Some(1.0);
                status.artifacts = artifacts.clone();
            }
            JobState::Error { message } => {
                status.state = JOB_STATE_ERROR.to_string();
                status.error = Some(message.clone());
            }
            JobState::Cancelled => {
                status.state = JOB_STATE_CANCELLED.to_string();
                status.error = job.interruption.clone();
            }
        }
        if let Some(reason) = &job.interruption { status.stage = Some(reason.clone()); }
        Some(status)
    }
}

/// Mutex+Condvar wrapper shared between the HTTP request loop (submit,
/// status) and the worker thread (take, progress, finish).
#[derive(Clone, Default)]
pub struct SharedJobs {
    inner: Arc<(Mutex<JobStore>, Condvar)>,
}

impl SharedJobs {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with<R>(&self, f: impl FnOnce(&mut JobStore) -> R) -> R {
        let mut store = self.inner.0.lock().unwrap();
        let result = f(&mut store);
        self.inner.1.notify_all();
        drop(store);
        crate::control::changed();
        result
    }

    pub fn submit(
        &self,
        params: JobParams,
        policy: QueuePolicy,
    ) -> Result<String, AssetAiError> {
        self.submit_as(params, policy, JobClass::Heavy)
    }

    pub fn submit_as(
        &self,
        params: JobParams,
        policy: QueuePolicy,
        class: JobClass,
    ) -> Result<String, AssetAiError> {
        self.with(|store| store.submit_as(params, policy, class))
    }

    /// Blocks (with a timeout so the worker stays responsive to process
    /// shutdown) until a HEAVY job can start.
    pub fn wait_take_next(&self, timeout: Duration) -> Option<String> {
        self.wait_take_next_of(JobClass::Heavy, timeout)
    }

    /// Blocks (with a timeout) until a job of `class` can start.
    ///
    /// One waiter per class, so a worker never wakes for work it cannot take.
    /// `notify_all` in `with` is what makes that safe: every terminal
    /// transition wakes every class, and each re-checks its own budget.
    pub fn wait_take_next_of(&self, class: JobClass, timeout: Duration) -> Option<String> {
        let mut store = self.inner.0.lock().unwrap();
        if let Some(id) = store.take_next_of(class) {
            return Some(id);
        }
        let (mut store, _timed_out) = self.inner.1.wait_timeout(store, timeout).unwrap();
        store.take_next_of(class)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn activity_store() -> (JobStore, Arc<crate::activity::ActivityGate>) {
        let gate = crate::activity::ActivityGate::new(crate::activity::Config {
            enabled: true,
            supported: true,
            ..Default::default()
        });
        gate.test_publish(true);
        gate.retirement_finished();
        let mut store = JobStore::new();
        store.set_activity(gate.clone());
        (store, gate)
    }

    #[test]
    fn activity_preserves_accepted_queue_and_ids_across_busy_retirement() {
        let (mut store, gate) = activity_store();
        let heavy = store.submit(params("image"), QueuePolicy::Queue).unwrap();
        let chat = store.submit_as(params("qwen"), QueuePolicy::Queue, JobClass::Chat).unwrap();
        gate.test_publish(false);
        for _ in 0..3 {
            assert!(store.take_next_of(JobClass::Heavy).is_none());
            assert!(store.take_next_of(JobClass::Chat).is_none());
            assert!(matches!(store.submit(params("refused"), QueuePolicy::Queue), Err(AssetAiError::Unavailable(_))));
            assert!(matches!(store.submit_as(params("refused"), QueuePolicy::Queue, JobClass::Chat), Err(AssetAiError::Unavailable(_))));
        }
        assert_eq!(store.pending_count(), 2);
        assert_eq!(store.jobs.len(), 2);
        for id in [&heavy, &chat] {
            let queued = store.status_json(id).unwrap();
            assert_eq!(queued.state, "queued");
            assert!(queued.stage.unwrap().contains("local-use:"));
            assert!(queued.started_ms.is_none());
        }
        gate.test_publish(true);
        assert!(store.take_next().is_none(), "quiet does not bypass pending retirement");
        gate.retirement_finished();
        assert_eq!(store.take_next(), Some(heavy.clone()));
        assert_eq!(store.take_next_of(JobClass::Chat), Some(chat.clone()));
        assert!(store.take_next().is_none());
        assert!(store.take_next_of(JobClass::Chat).is_none());
        let next = store.submit(params("next"), QueuePolicy::Queue).unwrap();
        assert_eq!(next, "job-3", "refusals must neither accept nor consume job ids");
        assert_eq!(store.jobs.len(), 3);
        assert!(matches!(store.take_params(&heavy), Some(JobParams::Generate(_))));
        assert!(store.take_params(&heavy).is_none(), "accepted params are consumed exactly once");
    }

    #[test]
    fn activity_epoch_cancels_all_lanes_and_live_after_quiet_returns() {
        let (mut store, gate) = activity_store();
        store.set_chat_slots(2);
        let live = store.submit(live_params("video"), QueuePolicy::Queue).unwrap();
        assert_eq!(store.take_next(), Some(live.clone()));
        let mut ids = vec![live];
        for _ in 0..2 {
            let chat = store.submit_as(params("qwen"), QueuePolicy::Queue, JobClass::Chat).unwrap();
            assert_eq!(store.take_next_of(JobClass::Chat), Some(chat.clone()));
            ids.push(chat);
        }
        let tokens: Vec<_> = ids.iter().map(|id| store.cancel_token(id).unwrap()).collect();
        assert!(tokens.iter().all(|token| !token.is_cancelled()));
        // No monitor/store callback observes busy: each token must retain
        // the interruption through the epoch even after the gate reopens.
        gate.test_publish(false);
        gate.test_publish(true);
        gate.retirement_finished();
        assert!(tokens.iter().all(|token| token.is_cancelled()));
        assert_eq!(store.running_models().len(), 3, "cancellation does not release executing slots");
        store.interrupt_for_activity();
        for id in &ids {
            store.finish(id, vec![]);
            let status = store.status_json(id).unwrap();
            assert_eq!(status.state, "cancelled");
            assert!(status.error.unwrap().contains("local-use:"));
        }
        assert!(store.running_models().is_empty());
    }

    #[test]
    fn activity_finish_and_fail_after_busy_preserve_interruption_reason() {
        for fail in [false, true] {
            let (mut store, gate) = activity_store();
            let id = store.submit(params("image"), QueuePolicy::Queue).unwrap();
            assert_eq!(store.take_next(), Some(id.clone()));
            gate.test_publish(false);
            if fail { store.fail(&id, "backend error while unwinding".into()); }
            else { store.finish(&id, vec![]); }
            let status = store.status_json(&id).unwrap();
            assert_eq!(status.state, "cancelled");
            assert!(status.error.as_deref().unwrap().contains("local-use:"));
            assert!(status.log.unwrap().iter().any(|line| line.contains("local-use:")));
            assert_eq!(store.pending_count(), 0);
            assert!(store.running_models().is_empty());
        }
    }

    #[test]
    fn activity_stale_monitor_refuses_admission_and_wakeup() {
        let gate = crate::activity::ActivityGate::new(crate::activity::Config {
            enabled: true,
            supported: true,
            stale_ms: 0,
            ..Default::default()
        });
        // Queue before installing the injected gate to avoid timing the
        // submission against a deliberately zero-length sample lifetime.
        let mut store = JobStore::new();
        let id = store.submit(params("image"), QueuePolicy::Queue).unwrap();
        gate.test_publish(true);
        gate.retirement_finished();
        store.set_activity(gate.clone());
        std::thread::sleep(Duration::from_millis(2));
        assert_eq!(gate.snapshot().reason, "monitor-stale");
        assert!(store.take_next().is_none());
        assert!(store.take_next_of(JobClass::Chat).is_none());
        assert!(matches!(store.submit(params("refused"), QueuePolicy::Queue), Err(AssetAiError::Unavailable(_))));
        assert_eq!(store.status_json(&id).unwrap().state, "queued");
        assert_eq!(store.jobs.len(), 1);
    }

    fn params(model: &str) -> JobParams {
        JobParams::Generate(generate_params(model))
    }

    fn live_params(model: &str) -> JobParams {
        JobParams::Live(LiveParams {
            model: model.to_string(),
            config: crate::backend::LiveConfig::default(),
            loop_mode: crate::backend::LoopMode::Feed,
            input_encoding: crate::backend::OutputEncoding::Raw,
            output_encoding: crate::backend::OutputEncoding::Raw,
            max_fps: 0.0,
            idle_timeout_s: 30,
            media_kind: crate::backend::LiveMediaKind::Video,
        })
    }

    pub(crate) fn generate_params(model: &str) -> GenerateParams {
        GenerateParams {
            model: model.to_string(),
            prompt: "p".to_string(),
            negative_prompt: String::new(),
            width: Some(64),
            height: Some(64),
            seed: 1,
            steps: Some(1),
            guidance: Some(1.0),
            delay_ms: 0,
            inputs: Vec::new(),
            strength: None,
            pull_only: false,
            control: None,
            input_bytes: Vec::new(),
            input_content_type: String::new(),
            frames: None,
            codec: String::new(),
            audio: None,
            interpolate: None,
            upscale: None,
            flow_map: false,
            target_domain: "image".to_string(),
            chat_session: String::new(),
            prefix_id: String::new(),
            reasoning_effort: None,
            chat_system: String::new(),
            chat_messages: Vec::new(),
            claude_model: String::new(),
            chat_images: Vec::new(),
            identity_anchor: String::new(),
            style: String::new(),
            max_tokens: 512,
            temperature: 0.7,
            variants: 1,
            text: String::new(),
            voice: String::new(),
            stream: false,
            memory_only: false,
            language: String::new(),
            request_domain: String::new(),
            speed: 1.0,
            emotion: None,
            seconds: None,
            requested_seconds: None,
            lyrics: String::new(),
            score: String::new(),
            score_mode: String::new(),
            score_only: false,
            accompaniment: None,
            remesh_resolution: None,
            texture: None,
            decimation_target: None,
            texture_size: None,
            pixal: None,
            gaussians: None,
            motion_mode: None,
            canny_low: None,
            canny_high: None,
            loras: Vec::new(),
            peer_sources: Vec::new(),
            peer_tickets: Vec::new(),
        }
    }

    /// The whole point of the split: a chat turn is not stuck behind a video.
    #[test]
    fn speech_realtime_admits_while_heavy_job_running() {
        let mut store = JobStore::new();
        let heavy = store.submit(params("flux"), QueuePolicy::Queue).unwrap();
        let chat = store.submit_as(params("chat"), QueuePolicy::Queue, JobClass::Chat).unwrap();
        assert_eq!(store.take_next(), Some(heavy.clone()));
        assert_eq!(store.take_next_of(JobClass::Chat), Some(chat.clone()));
        let speech = JobClass::SpeechRealtime;
        let stt = store.submit_as(params("whisper"), QueuePolicy::Queue, speech).unwrap();
        let tts = store.submit_as(params("kokoro"), QueuePolicy::Queue, speech).unwrap();
        assert_eq!(store.take_next_of(speech), Some(stt.clone()));
        assert_eq!(store.take_next_of(speech), None);
        assert_eq!(store.counts(), (3, 1));
        assert_eq!(store.pending_count(), 4);
        assert!(store.running_models().iter().any(|m| m == "whisper"));
        store.finish(&stt, vec![]);
        assert_eq!(store.take_next_of(speech), Some(tts.clone()));
        store.cancelled(&tts);
        store.finish(&heavy, vec![]);
        store.finish(&chat, vec![]);
        assert!(!store.is_busy());
    }

    #[test]
    fn realtime_precedes_interactive_then_batch_and_preserves_fifo() {
        use QueueClass::*;
        let mut store = JobStore::new();
        let mut enqueue = |priority| store.enqueue(params("image"), QueuePolicy::Queue, JobClass::Heavy, priority).unwrap();
        let batch = enqueue(Batch);
        let interactive = enqueue(Interactive);
        let removed = enqueue(Realtime);
        let first = enqueue(Realtime);
        let second = enqueue(Realtime);
        assert_eq!(store.cancel(&removed), CancelOutcome::Cancelled);
        let last = store.enqueue(params("image"), QueuePolicy::Queue, JobClass::Heavy, Interactive).unwrap();
        for id in [first, second, interactive, last, batch] {
            assert_eq!(store.take_next().as_ref(), Some(&id));
            store.finish(&id, vec![]);
        }
        assert!(!store.is_busy());
    }

    #[test]
    fn a_chat_turn_does_not_wait_for_a_running_heavy_job() {
        let mut store = JobStore::new();
        let heavy = store
            .submit_as(params("h3"), QueuePolicy::Queue, JobClass::Heavy)
            .unwrap();
        let chat = store
            .submit_as(params("qwen"), QueuePolicy::Queue, JobClass::Chat)
            .unwrap();

        assert_eq!(store.take_next_of(JobClass::Heavy).as_deref(), Some(&*heavy));
        assert_eq!(
            store.take_next_of(JobClass::Chat).as_deref(),
            Some(&*chat),
            "a chat turn must start while the heavy job is still running"
        );
        assert_eq!(store.status_json(&heavy).unwrap().state, "running");
        assert_eq!(store.status_json(&chat).unwrap().state, "running");
    }

    /// And the converse, which is just as important on a shared box: a queue
    /// full of chat must not starve the heavy class.
    #[test]
    fn a_heavy_job_does_not_wait_for_running_chat() {
        let mut store = JobStore::new();
        store.set_chat_slots(2);
        for _ in 0..2 {
            let id = store
                .submit_as(params("qwen"), QueuePolicy::Queue, JobClass::Chat)
                .unwrap();
            assert_eq!(store.take_next_of(JobClass::Chat).as_deref(), Some(&*id));
        }
        let heavy = store
            .submit_as(params("h3"), QueuePolicy::Queue, JobClass::Heavy)
            .unwrap();
        assert_eq!(store.take_next_of(JobClass::Heavy).as_deref(), Some(&*heavy));
    }

    #[test]
    fn chat_admits_up_to_its_slot_count_and_no_further() {
        let mut store = JobStore::new();
        store.set_chat_slots(3);
        let ids: Vec<String> = (0..5)
            .map(|_| {
                store
                    .submit_as(params("qwen"), QueuePolicy::Queue, JobClass::Chat)
                    .unwrap()
            })
            .collect();
        for expected in ids.iter().take(3) {
            assert_eq!(
                store.take_next_of(JobClass::Chat).as_deref(),
                Some(&**expected),
                "chat is FIFO within its own class"
            );
        }
        assert!(
            store.take_next_of(JobClass::Chat).is_none(),
            "the fourth turn waits: a turn with no lane to sit in would queue \
             inside the worker where the job protocol cannot see it"
        );
        store.finish(&ids[0], Vec::new());
        assert_eq!(
            store.take_next_of(JobClass::Chat).as_deref(),
            Some(&*ids[3]),
            "a finished turn frees its slot for the next one"
        );
    }

    #[test]
    fn a_slot_count_of_zero_would_strand_every_turn_so_it_is_refused() {
        let mut store = JobStore::new();
        store.set_chat_slots(0);
        assert_eq!(store.chat_slots(), 1);
    }

    #[test]
    fn every_terminal_transition_frees_the_slot_it_held() {
        for (label, terminate) in [
            ("finish", 0usize),
            ("fail", 1),
            ("cancelled", 2),
        ] {
            let mut store = JobStore::new();
            let chat = store
                .submit_as(params("qwen"), QueuePolicy::Queue, JobClass::Chat)
                .unwrap();
            store.take_next_of(JobClass::Chat).unwrap();
            let heavy = store
                .submit_as(params("h3"), QueuePolicy::Queue, JobClass::Heavy)
                .unwrap();
            store.take_next_of(JobClass::Heavy).unwrap();
            match terminate {
                0 => {
                    store.finish(&chat, Vec::new());
                    store.finish(&heavy, Vec::new());
                }
                1 => {
                    store.fail(&chat, "boom".to_string());
                    store.fail(&heavy, "boom".to_string());
                }
                _ => {
                    store.cancelled(&chat);
                    store.cancelled(&heavy);
                }
            }
            let next_chat = store
                .submit_as(params("qwen"), QueuePolicy::Queue, JobClass::Chat)
                .unwrap();
            let next_heavy = store
                .submit_as(params("h3"), QueuePolicy::Queue, JobClass::Heavy)
                .unwrap();
            assert_eq!(
                store.take_next_of(JobClass::Chat).as_deref(),
                Some(&*next_chat),
                "{label} must free the chat slot"
            );
            assert_eq!(
                store.take_next_of(JobClass::Heavy).as_deref(),
                Some(&*next_heavy),
                "{label} must free the heavy slot"
            );
        }
    }

    /// `pending_count` feeds `/health`'s affinity tiebreak. Missing a class
    /// would advertise a busy box as free.
    #[test]
    fn pending_counts_both_classes() {
        let mut store = JobStore::new();
        store.set_chat_slots(2);
        let heavy = store
            .submit_as(params("h3"), QueuePolicy::Queue, JobClass::Heavy)
            .unwrap();
        let chat = store
            .submit_as(params("qwen"), QueuePolicy::Queue, JobClass::Chat)
            .unwrap();
        assert_eq!(store.pending_count(), 2);
        store.take_next_of(JobClass::Heavy).unwrap();
        store.take_next_of(JobClass::Chat).unwrap();
        assert_eq!(store.pending_count(), 2, "running still counts as pending");
        assert!(store.is_busy());
        store.finish(&heavy, Vec::new());
        store.finish(&chat, Vec::new());
        assert_eq!(store.pending_count(), 0);
        assert!(!store.is_busy());
    }

    /// Default construction must behave exactly as it did before the split:
    /// one class, one job.
    #[test]
    fn the_default_store_is_still_one_job_at_a_time() {
        let mut store = JobStore::new();
        let a = store.submit(params("m"), QueuePolicy::Queue).unwrap();
        let b = store.submit(params("m"), QueuePolicy::Queue).unwrap();
        assert_eq!(store.take_next().as_deref(), Some(&*a));
        assert!(store.take_next().is_none());
        assert_eq!(store.class_of(&b), JobClass::Heavy);
    }

    #[test]
    fn fifo_lifecycle() {
        let mut store = JobStore::new();
        let a = store.submit(params("m"), QueuePolicy::Queue).unwrap();
        let b = store.submit(params("m"), QueuePolicy::Queue).unwrap();
        assert_ne!(a, b);
        assert_eq!(store.status_json(&a).unwrap().state, "queued");

        // FIFO: a runs first, and nothing else can start while it runs.
        let running = store.take_next().unwrap();
        assert_eq!(running, a);
        assert!(store.take_next().is_none());
        assert_eq!(store.status_json(&a).unwrap().state, "running");

        store.set_progress(&a, "render", 0.5);
        let status = store.status_json(&a).unwrap();
        assert_eq!(status.stage.as_deref(), Some("render"));
        assert_eq!(status.progress, Some(0.5));

        store.finish(&a, vec![]);
        assert_eq!(store.status_json(&a).unwrap().state, "done");

        // Now b can start.
        assert_eq!(store.take_next().unwrap(), b);
        store.fail(&b, "boom".to_string());
        let status = store.status_json(&b).unwrap();
        assert_eq!(status.state, "error");
        assert_eq!(status.error.as_deref(), Some("boom"));
        assert!(!store.is_busy());
    }

    #[test]
    fn reject_policy() {
        let mut store = JobStore::new();
        let a = store.submit(params("m"), QueuePolicy::Reject).unwrap();
        // Busy while queued.
        assert_eq!(
            store.submit(params("m"), QueuePolicy::Reject),
            Err(AssetAiError::Busy)
        );
        let running = store.take_next().unwrap();
        assert_eq!(running, a);
        // Busy while running.
        assert_eq!(
            store.submit(params("m"), QueuePolicy::Reject),
            Err(AssetAiError::Busy)
        );
        // Queue policy still allowed while busy.
        assert!(store.submit(params("m"), QueuePolicy::Queue).is_ok());
        store.finish(&a, vec![]);
        // Still busy: one queued.
        assert_eq!(
            store.submit(params("m"), QueuePolicy::Reject),
            Err(AssetAiError::Busy)
        );
    }

    #[test]
    fn progress_ignored_when_not_running() {
        let mut store = JobStore::new();
        let a = store.submit(params("m"), QueuePolicy::Queue).unwrap();
        store.set_progress(&a, "x", 0.5);
        assert_eq!(store.status_json(&a).unwrap().state, "queued");
        assert!(store.status_json("job-999").is_none());
    }

    #[test]
    fn cancel_queued_drops_running_flags() {
        let mut store = JobStore::new();
        let a = store.submit(params("m"), QueuePolicy::Queue).unwrap();
        let b = store.submit(params("m"), QueuePolicy::Queue).unwrap();
        // a starts running; b sits in the queue.
        assert_eq!(store.take_next(), Some(a.clone()));
        // Queued: dropped immediately, state "cancelled".
        assert_eq!(store.cancel(&b), CancelOutcome::Cancelled);
        assert_eq!(store.status_json(&b).unwrap().state, "cancelled");
        assert_eq!(store.status_json(&b).unwrap().error, None);
        // Running: the shared flag is raised; the worker unwinds later.
        let token = store.cancel_token(&a).unwrap();
        assert!(!token.is_cancelled());
        assert_eq!(store.cancel(&a), CancelOutcome::Cancelling);
        assert!(token.is_cancelled());
        assert!(token.check().is_err());
        // Unknown id.
        assert_eq!(store.cancel("job-999"), CancelOutcome::Unknown);
        // The cancelled queued job never reaches the worker.
        assert_eq!(store.pending_count(), 1); // just the running one
        // Worker notices the flag and reports the unwind.
        store.cancelled(&a);
        assert_eq!(store.status_json(&a).unwrap().state, "cancelled");
        // Finished jobs are not cancellable.
        assert_eq!(store.cancel(&a), CancelOutcome::NotCancellable);
        assert_eq!(store.take_next(), None);
    }

    #[test]
    fn queue_policy_parse() {
        assert_eq!(QueuePolicy::parse(None).unwrap(), QueuePolicy::Queue);
        assert_eq!(
            QueuePolicy::parse(Some("queue")).unwrap(),
            QueuePolicy::Queue
        );
        assert_eq!(
            QueuePolicy::parse(Some("reject")).unwrap(),
            QueuePolicy::Reject
        );
        assert!(QueuePolicy::parse(Some("nope")).is_err());
    }

    #[test]
    fn forty_jobs_wait_for_the_heavy_slot_and_run_in_order() {
        let mut store = JobStore::new();
        let running = store.submit(params("m"), QueuePolicy::Queue).unwrap();
        assert_eq!(store.take_next().as_ref(), Some(&running));
        let waiting: Vec<_> = (0..40)
            .map(|_| store.submit(params("m"), QueuePolicy::Queue).unwrap())
            .collect();
        assert_eq!(store.counts(), (1, 40));
        assert!(store.take_next().is_none());
        store.finish(&running, Vec::new());
        for id in waiting {
            assert_eq!(store.take_next().as_ref(), Some(&id));
            store.finish(&id, Vec::new());
        }
        assert_eq!(store.counts(), (0, 0));
    }

    #[test]
    fn a_discarded_job_is_forgotten_with_its_artifacts_at_once() {
        use crate::protocol::ArtifactRefJson;
        let mut store = JobStore::new();
        let running = store.submit(params("m"), QueuePolicy::Queue).unwrap();
        assert_eq!(store.take_next().as_ref(), Some(&running));
        // a job that has not finished is not discarded
        assert!(store.discard_finished(&running).is_none());
        let artifact = ArtifactRefJson { id: format!("{running}-0"), url: format!("/artifact/{running}-0"), content_type: "application/json".to_string(), sha256: None, byte_len: None };
        store.finish(&running, vec![artifact]);
        let gone = store.discard_finished(&running).expect("a finished job is discarded");
        assert_eq!((gone.job_id.as_str(), gone.artifact_ids.clone()), (running.as_str(), vec![format!("{running}-0")]));
        assert!(store.status_json(&running).is_none(), "gone is gone");
        assert!(store.discard_finished(&running).is_none());
        // and it no longer counts against the retention ring
        assert!(store.evict_expired_finished().is_empty());
    }

    #[test]
    fn finished_retention_evicts_oldest_with_artifact_ids() {
        use crate::protocol::ArtifactRefJson;
        let mut store = JobStore::new();
        let mut ids = Vec::new();
        for _ in 0..FINISHED_RETAIN + 3 {
            let id = store.submit(params("m"), QueuePolicy::Queue).unwrap();
            assert_eq!(store.take_next().as_ref(), Some(&id));
            let artifact = ArtifactRefJson {
                id: format!("{id}-0"),
                url: format!("/artifact/{id}-0"),
                content_type: "image/png".to_string(),
                sha256: None,
                byte_len: None,
            };
            store.finish(&id, vec![artifact]);
            ids.push(id);
        }
        let evicted = store.evict_expired_finished();
        assert_eq!(evicted.len(), 3);
        for (evicted, expected) in evicted.iter().zip(&ids[..3]) {
            assert_eq!(&evicted.job_id, expected);
            assert_eq!(evicted.artifact_ids, vec![format!("{expected}-0")]);
            // Evicted records answer honestly: gone is gone.
            assert!(store.status_json(expected).is_none());
        }
        // The newest jobs survive.
        assert!(store.status_json(ids.last().unwrap()).is_some());
        // Idempotent: nothing more to evict.
        assert!(store.evict_expired_finished().is_empty());
    }

    #[test]
    fn job_metadata_and_log_capture_lifecycle() {
        let mut store = JobStore::new();
        let id = store.submit(params("m"), QueuePolicy::Queue).unwrap();
        let queued = store.status_json(&id).unwrap();
        assert_eq!(queued.model.as_deref(), Some("m"));
        assert!(queued.queued_ms.is_some());
        assert!(queued.started_ms.is_none());
        assert!(queued.log.is_none());

        store.take_next().unwrap();
        // Phase changes always log; same-phase ticks are throttled.
        store.set_progress(&id, "load unet 1/23GB", 0.1);
        store.set_progress(&id, "load unet 2/23GB", 0.2);
        store.set_progress(&id, "denoise 1/50", 0.5);
        store.set_progress(&id, "denoise 2/50", 0.6);
        let running = store.status_json(&id).unwrap();
        let log = running.log.expect("log after progress");
        assert_eq!(log.len(), 2, "one line per phase, got: {log:?}");
        assert!(log[0].contains("load unet"));
        assert!(log[1].contains("denoise"));

        store.finish(&id, vec![]);
        let done = store.status_json(&id).unwrap();
        let started = done.started_ms.expect("started_ms");
        let finished = done.finished_ms.expect("finished_ms");
        assert!(done.queued_ms.unwrap() <= started && started <= finished);
    }

    #[test]
    fn live_session_queued_to_live_to_done() {
        let mut store = JobStore::new();
        let id = store.submit(live_params("testpattern"), QueuePolicy::Queue).unwrap();
        assert_eq!(store.status_json(&id).unwrap().state, "queued");

        assert_eq!(store.take_next().as_deref(), Some(id.as_str()));
        let live = store.status_json(&id).unwrap();
        assert_eq!(live.state, "live");
        let counters = live.live.expect("live counters present");
        assert_eq!((counters.frames_in, counters.frames_out), (0, 0));

        // A second job stays queued behind the live session — the box is
        // dedicated to the live feed until it stops.
        let queued = store.submit(params("testpattern"), QueuePolicy::Queue).unwrap();
        assert_eq!(store.status_json(&queued).unwrap().state, "queued");
        assert!(store.take_next().is_none());

        store.set_live_progress(&id, "live", 12, 11, 30.5);
        let live = store.status_json(&id).unwrap();
        let counters = live.live.expect("live counters present");
        assert_eq!((counters.frames_in, counters.frames_out), (12, 11));
        assert_eq!(counters.fps, 30.5);
        // Ordinary set_progress must not touch a Live job's state.
        store.set_progress(&id, "denoise", 0.5);
        assert_eq!(store.status_json(&id).unwrap().state, "live");

        // "stop"/idle-timeout ends a live session as an ordinary finish
        // (done, no artifacts) — the worker calls this exactly like any
        // other job, just with an empty artifact list.
        store.finish(&id, vec![]);
        assert_eq!(store.status_json(&id).unwrap().state, "done");
        // The worker slot is free again: the queued job can now start.
        assert_eq!(store.pending_count(), 1);
        assert_eq!(store.take_next().as_deref(), Some(queued.as_str()));
    }

    #[test]
    fn live_session_cancel_raises_flag_like_running() {
        let mut store = JobStore::new();
        let id = store.submit(live_params("testpattern"), QueuePolicy::Queue).unwrap();
        assert_eq!(store.take_next().as_deref(), Some(id.as_str()));
        assert!(matches!(store.status_json(&id).unwrap().state.as_str(), "live"));

        let token = store.cancel_token(&id).unwrap();
        assert!(!token.is_cancelled());
        assert_eq!(store.cancel(&id), CancelOutcome::Cancelling);
        assert!(token.is_cancelled());

        // The worker sees AssetAiError::Cancelled and reports it exactly
        // like an ordinary job's cancellation.
        store.cancelled(&id);
        assert_eq!(store.status_json(&id).unwrap().state, "cancelled");
        assert_eq!(store.cancel(&id), CancelOutcome::NotCancellable);
    }

    #[test]
    fn is_live_reports_before_and_after_take_next() {
        let mut store = JobStore::new();
        let live_id = store.submit(live_params("testpattern"), QueuePolicy::Queue).unwrap();
        let gen_id = store.submit(params("testpattern"), QueuePolicy::Queue).unwrap();
        assert!(store.is_live(&live_id));
        assert!(!store.is_live(&gen_id));
        assert!(!store.is_live("job-999"));

        assert_eq!(store.take_next().as_deref(), Some(live_id.as_str()));
        // Still live after take_next moved it to Running/Live state (params
        // still present — take_params has not been called yet).
        assert!(store.is_live(&live_id));
        let taken = store.take_params(&live_id).unwrap();
        assert!(taken.is_live());
        // Once taken, params is None: is_live reports false (nothing left
        // to peek), matching take_params's one-shot contract.
        assert!(!store.is_live(&live_id));
    }
}
