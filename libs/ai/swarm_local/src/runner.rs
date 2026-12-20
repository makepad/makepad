//! 2-cycle reasoning escalation loop (`Low -> High -> HAND BACK`) and
//! multi-worker [`SwarmDispatcher`].

use crate::backend::{BackendError, SwarmBackend, TurnRequest};
use crate::leash::FileLeash;
use crate::task::{
    CheckOutput, FileEdit, RouteInfo, SwarmSummary, SwarmTask, TaskOutcome, TaskReport,
};
use crate::tools::{
    parse_model_action, CheckRunner, ModelAction, ProcessCheckRunner, ToolExecutor,
    DEFAULT_CHECK_DIAG_CHARS,
};
use makepad_ai_hub::protocol::{ChatMessageJson, ReasoningEffort};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Static shared system prompt kept byte-identical across all swarm workers
/// sharing a `prefix_id` so cross-slot KV / DeltaNet prefix snapshots hit.
pub const SWARM_SYSTEM_PROMPT: &str = "\
You are a focused local coding worker executing one bounded task inside a worktree.
You have exactly 5 tools. Invoke tools using fenced JSON (`{\"tool\":\"...\",\"arguments\":{...}}`) or `<tool_call>{...}</tool_call>`:
1. `read_file`: `{\"path\": \"rel/path\", \"start_line\": 1, \"end_line\": 200}`
2. `edit_file`: `{\"path\": \"rel/path\", \"target\": \"exact unique snippet\", \"replacement\": \"new text\"}`
3. `search_text`: `{\"query\": \"substring\", \"path\": \"optional/dir\"}`
4. `list_files`: `{\"path\": \"optional/dir\", \"recursive\": false}`
5. `run_check`: `{}` (runs the task's configured verification command)

Rules:
- Only edit files inside your allowed file leash. Never attempt path traversal.
- Match existing formatting; never reformat unrelated lines.
- When edits are complete and verified, reply with `DONE: <concise summary>`.
- If the task is impossible within your file leash or blocked by missing context, immediately reply with `HAND BACK: <concise reason>`.";

/// Runtime configuration for [`SwarmDispatcher`].
#[derive(Clone, Debug)]
pub struct DispatcherConfig {
    /// Maximum worker threads running in parallel. `None` sizes automatically
    /// to the fleet's available slot capacity.
    pub concurrency: Option<usize>,
    /// Maximum wait when all fleet slots are saturated by external load.
    pub saturation_timeout: Duration,
    /// Interval between wakeup checks while waiting for a slot.
    pub slot_wait_step: Duration,
    /// Optional token cap forwarded on each turn (`None` lets the node choose).
    pub max_tokens: Option<u32>,
    /// Sampling temperature for deterministic coding turns.
    pub temperature: f64,
    /// Base RNG seed mixed with task/turn indices.
    pub base_seed: u64,
}

impl Default for DispatcherConfig {
    fn default() -> Self {
        Self {
            concurrency: None,
            saturation_timeout: Duration::from_secs(30),
            slot_wait_step: Duration::from_millis(50),
            max_tokens: Some(4096),
            temperature: 0.2,
            base_seed: 1,
        }
    }
}

/// Multi-worker task dispatcher coordinating parallel bounded coding loops
/// across a [`SwarmBackend`].
pub struct SwarmDispatcher<'a> {
    backend: &'a dyn SwarmBackend,
    check_runner: &'a dyn CheckRunner,
    config: DispatcherConfig,
}

impl<'a> SwarmDispatcher<'a> {
    pub fn new(backend: &'a dyn SwarmBackend, config: DispatcherConfig) -> Self {
        static DEFAULT_RUNNER: ProcessCheckRunner = ProcessCheckRunner;
        Self {
            backend,
            check_runner: &DEFAULT_RUNNER,
            config,
        }
    }

    pub fn with_check_runner(
        backend: &'a dyn SwarmBackend,
        check_runner: &'a dyn CheckRunner,
        config: DispatcherConfig,
    ) -> Self {
        Self {
            backend,
            check_runner,
            config,
        }
    }

    /// Executes a batch of tasks across a bounded scoped worker pool and
    /// returns deterministic, input-ordered reports plus fleet telemetry.
    pub fn run_batch(&self, tasks: &[SwarmTask]) -> SwarmSummary {
        let started = Instant::now();
        if tasks.is_empty() {
            return SwarmSummary::from_reports(Vec::new(), 0);
        }

        let default_family = tasks[0].model_family.as_str();
        let fleet_slots = self.backend.total_slot_capacity(default_family);
        let worker_count = self
            .config
            .concurrency
            .unwrap_or_else(|| fleet_slots.max(1))
            .clamp(1, tasks.len());

        let next_idx = AtomicUsize::new(0);
        let worker_outputs: Vec<Vec<(usize, TaskReport)>> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(worker_count);
            for _ in 0..worker_count {
                handles.push(scope.spawn(|| {
                    let mut local = Vec::new();
                    loop {
                        let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                        if idx >= tasks.len() {
                            break;
                        }
                        let report = self.run_task(&tasks[idx]);
                        local.push((idx, report));
                    }
                    local
                }));
            }
            handles
                .into_iter()
                .map(|h| h.join().expect("swarm worker thread panicked"))
                .collect()
        });

        let mut ordered: Vec<Option<TaskReport>> = vec![None; tasks.len()];
        for batch in worker_outputs {
            for (idx, report) in batch {
                ordered[idx] = Some(report);
            }
        }
        let reports: Vec<TaskReport> = ordered
            .into_iter()
            .map(|r| r.expect("every task index produces one report"))
            .collect();

        SwarmSummary::from_reports(reports, started.elapsed().as_millis() as u64)
    }

    /// Executes a single task through the 2-cycle (`Low -> High -> HAND BACK`)
    /// bounded coding loop.
    pub fn run_task(&self, task: &SwarmTask) -> TaskReport {
        let started = Instant::now();
        let session_id = task.session_id();
        let _session_guard = SessionReleaseGuard {
            backend: self.backend,
            session_id: session_id.clone(),
        };

        let leash = match FileLeash::new(&task.worktree_root, &task.allowed_paths) {
            Ok(leash) => leash,
            Err(err) => {
                return TaskReport {
                    task_id: task.id.clone(),
                    title: task.title.clone(),
                    session_id,
                    prefix_id: task.prefix_id.clone(),
                    duration_ms: started.elapsed().as_millis() as u64,
                    turns: 0,
                    cycles: 0,
                    routed_nodes: Vec::new(),
                    final_node_url: None,
                    model_id: None,
                    sticky_hits: 0,
                    failovers: 0,
                    outcome: TaskOutcome::Blocked {
                        reason: err.to_string(),
                    },
                };
            }
        };

        let executor = ToolExecutor::new(&leash, task.check_command.as_deref(), self.check_runner);
        let mut messages = vec![ChatMessageJson {
            role: "user".to_string(),
            text: format_task_user_prompt(task, &leash),
            images: None,
        }];

        let mut edits: Vec<FileEdit> = Vec::new();
        let mut touched_files: Vec<PathBuf> = Vec::new();
        let mut routed_nodes: Vec<String> = Vec::new();
        let mut final_node_url: Option<String> = None;
        let mut model_id: Option<String> = None;
        let mut sticky_hits = 0usize;
        let mut failovers = 0usize;
        let mut total_turns = 0usize;
        let mut last_error: Option<String> = None;
        let mut last_check: Option<CheckOutput> = None;
        let max_turns = task.max_turns_per_cycle.max(1);

        for cycle in 1..=2usize {
            let effort = if cycle == 1 {
                ReasoningEffort::Low
            } else {
                ReasoningEffort::High
            };
            let mut cycle_turns = 0usize;
            let mut model_signaled_done = false;

            while cycle_turns < max_turns {
                cycle_turns += 1;
                total_turns += 1;

                let req = TurnRequest {
                    task_id: task.id.clone(),
                    session_id: session_id.clone(),
                    prefix_id: task.prefix_id.clone(),
                    model_family: task.model_family.clone(),
                    reasoning_effort: effort,
                    system_prompt: SWARM_SYSTEM_PROMPT.to_string(),
                    messages: messages.clone(),
                    turn_index: total_turns,
                    cycle,
                    max_tokens: self.config.max_tokens,
                    temperature: self.config.temperature,
                    seed: self
                        .config
                        .base_seed
                        .wrapping_add((total_turns as u64).wrapping_mul(31)),
                };

                let resp = match self.execute_turn_with_backpressure(&req) {
                    Ok(resp) => resp,
                    Err(err) => {
                        let outcome = if touched_files.is_empty()
                            && matches!(
                                err,
                                BackendError::NoEligibleNode(_) | BackendError::FleetSaturated(_)
                            ) {
                            TaskOutcome::Blocked {
                                reason: err.to_string(),
                            }
                        } else {
                            TaskOutcome::HandBack {
                                reason: format!("backend error during cycle {cycle}: {err}"),
                                cycles: cycle,
                                last_error: Some(err.to_string()),
                                touched_files,
                            }
                        };
                        return TaskReport {
                            task_id: task.id.clone(),
                            title: task.title.clone(),
                            session_id,
                            prefix_id: task.prefix_id.clone(),
                            duration_ms: started.elapsed().as_millis() as u64,
                            turns: total_turns,
                            cycles: cycle,
                            routed_nodes,
                            final_node_url,
                            model_id,
                            sticky_hits,
                            failovers,
                            outcome,
                        };
                    }
                };

                let node_switched = final_node_url
                    .as_deref()
                    .is_some_and(|prev| prev != resp.node_url);
                if !routed_nodes.contains(&resp.node_url) {
                    routed_nodes.push(resp.node_url.clone());
                }
                final_node_url = Some(resp.node_url.clone());
                model_id = Some(resp.model_id.clone());
                if resp.sticky_hit {
                    sticky_hits += 1;
                }
                if resp.failover_occurred || node_switched {
                    failovers += 1;
                }

                let assistant_text = if !resp.raw_text.is_empty() {
                    resp.raw_text.clone()
                } else {
                    format!("[structured tool call(s): {}]", resp.structured_tool_calls.len())
                };
                messages.push(ChatMessageJson {
                    role: "assistant".to_string(),
                    text: assistant_text,
                    images: None,
                });

                match parse_model_action(&resp.raw_text, &resp.structured_tool_calls) {
                    ModelAction::HandBack { reason } => {
                        return TaskReport {
                            task_id: task.id.clone(),
                            title: task.title.clone(),
                            session_id,
                            prefix_id: task.prefix_id.clone(),
                            duration_ms: started.elapsed().as_millis() as u64,
                            turns: total_turns,
                            cycles: cycle,
                            routed_nodes,
                            final_node_url,
                            model_id,
                            sticky_hits,
                            failovers,
                            outcome: TaskOutcome::HandBack {
                                reason,
                                cycles: cycle,
                                last_error,
                                touched_files,
                            },
                        };
                    }
                    ModelAction::Done { .. } => {
                        model_signaled_done = true;
                        break;
                    }
                    ModelAction::ToolCalls(calls) => {
                        let mut response_parts = Vec::with_capacity(calls.len());
                        for call in &calls {
                            let result = executor.dispatch(call);
                            if let Some(edit) = result.edit {
                                if !touched_files.contains(&edit.path) {
                                    touched_files.push(edit.path.clone());
                                }
                                edits.push(edit);
                                // Any new edit invalidates cached verification results.
                                last_check = None;
                            }
                            if let Some(check) = result.check_output {
                                if !check.passed {
                                    last_error =
                                        Some(check.concise_diagnostics(DEFAULT_CHECK_DIAG_CHARS));
                                }
                                last_check = Some(check);
                            } else if !result.ok {
                                last_error = Some(result.output.clone());
                            }
                            let status = if result.ok { "ok" } else { "error" };
                            response_parts.push(format!(
                                "<tool_response name=\"{}\" status=\"{status}\">\n{}\n</tool_response>",
                                result.tool, result.output
                            ));
                        }
                        messages.push(ChatMessageJson {
                            role: "user".to_string(),
                            text: response_parts.join("\n"),
                            images: None,
                        });
                    }
                    ModelAction::Message(_) => {
                        messages.push(ChatMessageJson {
                            role: "user".to_string(),
                            text: "Invoke one of the 5 tools using JSON, or finish with `DONE: <summary>` or `HAND BACK: <reason>`.".to_string(),
                            images: None,
                        });
                    }
                }
            }

            // End-of-cycle verification gate. `last_check` is cleared on every edit,
            // so a cached check always reflects the exact current on-disk state.
            if let Some(check_cmd) = task.check_command.as_deref() {
                let check_res = if let Some(cached) = last_check.as_ref() {
                    Ok(cached.clone())
                } else {
                    self.check_runner.run(leash.worktree_root(), check_cmd)
                };

                match check_res {
                    Ok(output) if output.passed => {
                        let route = RouteInfo {
                            node_url: final_node_url.clone().unwrap_or_default(),
                            model_id: model_id.clone().unwrap_or_default(),
                            sticky_hits,
                            failovers,
                        };
                        return TaskReport {
                            task_id: task.id.clone(),
                            title: task.title.clone(),
                            session_id,
                            prefix_id: task.prefix_id.clone(),
                            duration_ms: started.elapsed().as_millis() as u64,
                            turns: total_turns,
                            cycles: cycle,
                            routed_nodes,
                            final_node_url,
                            model_id,
                            sticky_hits,
                            failovers,
                            outcome: TaskOutcome::Completed {
                                edits,
                                turns: total_turns,
                                cycles: cycle,
                                route,
                                check_output: Some(output),
                            },
                        };
                    }
                    Ok(output) => {
                        let diag = output.concise_diagnostics(DEFAULT_CHECK_DIAG_CHARS);
                        last_error = Some(diag.clone());
                        last_check = Some(output);
                        if cycle == 1 {
                            messages.push(ChatMessageJson {
                                role: "user".to_string(),
                                text: format!(
                                    "Cycle 1 verification failed. Escalating to Cycle 2 (reasoning_effort=high) on the same session.\n\
                                     Diagnostics:\n{diag}\n\n\
                                     Fix the issue within your file leash and verify, or emit `HAND BACK: <reason>` if blocked."
                                ),
                                images: None,
                            });
                            continue;
                        }
                        return TaskReport {
                            task_id: task.id.clone(),
                            title: task.title.clone(),
                            session_id,
                            prefix_id: task.prefix_id.clone(),
                            duration_ms: started.elapsed().as_millis() as u64,
                            turns: total_turns,
                            cycles: 2,
                            routed_nodes,
                            final_node_url,
                            model_id,
                            sticky_hits,
                            failovers,
                            outcome: TaskOutcome::HandBack {
                                reason: format!(
                                    "verification failed after 2 cycles: {}",
                                    first_line(&diag)
                                ),
                                cycles: 2,
                                last_error,
                                touched_files,
                            },
                        };
                    }
                    Err(err) => {
                        last_error = Some(err.clone());
                        if cycle == 1 {
                            messages.push(ChatMessageJson {
                                role: "user".to_string(),
                                text: format!(
                                    "Cycle 1 check command errored: {err}. Escalating to Cycle 2 (reasoning_effort=high)."
                                ),
                                images: None,
                            });
                            continue;
                        }
                        return TaskReport {
                            task_id: task.id.clone(),
                            title: task.title.clone(),
                            session_id,
                            prefix_id: task.prefix_id.clone(),
                            duration_ms: started.elapsed().as_millis() as u64,
                            turns: total_turns,
                            cycles: 2,
                            routed_nodes,
                            final_node_url,
                            model_id,
                            sticky_hits,
                            failovers,
                            outcome: TaskOutcome::HandBack {
                                reason: format!("check runner error after 2 cycles: {err}"),
                                cycles: 2,
                                last_error,
                                touched_files,
                            },
                        };
                    }
                }
            } else if model_signaled_done {
                let route = RouteInfo {
                    node_url: final_node_url.clone().unwrap_or_default(),
                    model_id: model_id.clone().unwrap_or_default(),
                    sticky_hits,
                    failovers,
                };
                return TaskReport {
                    task_id: task.id.clone(),
                    title: task.title.clone(),
                    session_id,
                    prefix_id: task.prefix_id.clone(),
                    duration_ms: started.elapsed().as_millis() as u64,
                    turns: total_turns,
                    cycles: cycle,
                    routed_nodes,
                    final_node_url,
                    model_id,
                    sticky_hits,
                    failovers,
                    outcome: TaskOutcome::Completed {
                        edits,
                        turns: total_turns,
                        cycles: cycle,
                        route,
                        check_output: None,
                    },
                };
            } else {
                let reason = format!(
                    "cycle {cycle} reached max_turns_per_cycle ({max_turns}) without DONE"
                );
                last_error = Some(reason.clone());
                if cycle == 1 {
                    messages.push(ChatMessageJson {
                        role: "user".to_string(),
                        text: format!(
                            "Cycle 1 reached its turn limit ({max_turns}) without finishing. \
                             Escalating to Cycle 2 (reasoning_effort=high). Complete the edit and reply `DONE: <summary>`, or reply `HAND BACK: <reason>`."
                        ),
                        images: None,
                    });
                    continue;
                }
                return TaskReport {
                    task_id: task.id.clone(),
                    title: task.title.clone(),
                    session_id,
                    prefix_id: task.prefix_id.clone(),
                    duration_ms: started.elapsed().as_millis() as u64,
                    turns: total_turns,
                    cycles: 2,
                    routed_nodes,
                    final_node_url,
                    model_id,
                    sticky_hits,
                    failovers,
                    outcome: TaskOutcome::HandBack {
                        reason,
                        cycles: 2,
                        last_error,
                        touched_files,
                    },
                };
            }
        }

        // Unreachable because loop covers 1..=2 and returns on cycle 2.
        TaskReport {
            task_id: task.id.clone(),
            title: task.title.clone(),
            session_id,
            prefix_id: task.prefix_id.clone(),
            duration_ms: started.elapsed().as_millis() as u64,
            turns: total_turns,
            cycles: 2,
            routed_nodes,
            final_node_url,
            model_id,
            sticky_hits,
            failovers,
            outcome: TaskOutcome::HandBack {
                reason: "exhausted 2 cycles".to_string(),
                cycles: 2,
                last_error,
                touched_files,
            },
        }
    }

    fn execute_turn_with_backpressure(
        &self,
        req: &TurnRequest,
    ) -> Result<crate::backend::TurnResponse, BackendError> {
        let mut external_wait_started: Option<Instant> = None;
        loop {
            match self.backend.execute_turn(req) {
                Ok(resp) => return Ok(resp),
                Err(BackendError::FleetSaturated(msg)) => {
                    // If our own swarm holds active slots, wait cleanly on the condition variable
                    // until a sibling task finishes and releases its slot. Only time out when
                    // saturation is purely external (0 locally claimed slots).
                    if self.backend.local_claimed_total() == 0 {
                        let since = external_wait_started.get_or_insert_with(Instant::now);
                        if since.elapsed() >= self.config.saturation_timeout {
                            return Err(BackendError::FleetSaturated(msg));
                        }
                        let _ = self.backend.refresh_fleet();
                    } else {
                        external_wait_started = None;
                    }
                    if !self.backend.wait_for_slot(self.config.slot_wait_step) {
                        return Err(BackendError::FleetSaturated(msg));
                    }
                }
                Err(other) => return Err(other),
            }
        }
    }
}

struct SessionReleaseGuard<'a> {
    backend: &'a dyn SwarmBackend,
    session_id: String,
}

impl Drop for SessionReleaseGuard<'_> {
    fn drop(&mut self) {
        self.backend.release_session(&self.session_id);
    }
}

fn format_task_user_prompt(task: &SwarmTask, leash: &FileLeash) -> String {
    let allowed = if leash.allowed_paths().is_empty() {
        "(read-only; no writes allowed)".to_string()
    } else {
        leash
            .allowed_paths()
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let check_desc = task
        .check_command
        .as_ref()
        .map(|cmd| cmd.join(" "))
        .unwrap_or_else(|| "(none)".to_string());
    format!(
        "Task ID: {}\nTitle: {}\nAllowed write paths: {}\nVerification command: {}\n\nInstructions:\n{}",
        task.id, task.title, allowed, check_desc, task.prompt
    )
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or(text).trim()
}
