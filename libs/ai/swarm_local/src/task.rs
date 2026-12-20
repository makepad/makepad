//! Task specifications, outcomes, telemetry, and JSON serialization.

use makepad_strict_json::{self as json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const DEFAULT_MODEL_FAMILY: &str = "qwen4-35b-a3b";
pub const DEFAULT_MAX_TURNS_PER_CYCLE: usize = 8;

/// One bounded coding or testing task dispatched to the local mini-swarm.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SwarmTask {
    pub id: String,
    pub title: String,
    pub prompt: String,
    pub worktree_root: PathBuf,
    pub allowed_paths: Vec<PathBuf>,
    pub check_command: Option<Vec<String>>,
    pub prefix_id: Option<String>,
    pub model_family: String,
    pub max_turns_per_cycle: usize,
}

impl SwarmTask {
    pub fn new(
        id: impl Into<String>,
        title: impl Into<String>,
        prompt: impl Into<String>,
        worktree_root: impl Into<PathBuf>,
        allowed_paths: Vec<PathBuf>,
    ) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            prompt: prompt.into(),
            worktree_root: worktree_root.into(),
            allowed_paths,
            check_command: None,
            prefix_id: None,
            model_family: DEFAULT_MODEL_FAMILY.to_string(),
            max_turns_per_cycle: DEFAULT_MAX_TURNS_PER_CYCLE,
        }
    }

    pub fn with_check_command(mut self, command: Vec<String>) -> Self {
        self.check_command = (!command.is_empty()).then_some(command);
        self
    }

    pub fn with_prefix_id(mut self, prefix_id: impl Into<String>) -> Self {
        let p = prefix_id.into();
        self.prefix_id = (!p.trim().is_empty()).then_some(p);
        self
    }

    pub fn with_model_family(mut self, family: impl Into<String>) -> Self {
        let f = family.into();
        if !f.trim().is_empty() {
            self.model_family = f;
        }
        self
    }

    pub fn with_max_turns_per_cycle(mut self, max_turns: usize) -> Self {
        self.max_turns_per_cycle = max_turns.max(1);
        self
    }

    /// Stable sticky-session identifier used across turns and Cycle 1 -> Cycle 2.
    pub fn session_id(&self) -> String {
        format!("local-swarm-{}", self.id)
    }
}

/// One applied exact-match edit inside the task's file leash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileEdit {
    pub path: PathBuf,
    pub bytes_before: usize,
    pub bytes_after: usize,
}

/// Output captured from running the task's configured verification command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckOutput {
    pub passed: bool,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub command: Vec<String>,
}

impl CheckOutput {
    /// Concise failure diagnostics suitable for feeding into Cycle 2.
    pub fn concise_diagnostics(&self, max_chars: usize) -> String {
        let mut out = String::new();
        let cmd = self.command.join(" ");
        let code = self
            .exit_code
            .map_or_else(|| "signal".to_string(), |c| c.to_string());
        out.push_str(&format!("Command `{cmd}` failed (exit {code})."));
        let stderr = self.stderr.trim();
        let stdout = self.stdout.trim();
        if !stderr.is_empty() {
            out.push_str("\nstderr:\n");
            out.push_str(&truncate_middle(stderr, max_chars / 2));
        }
        if !stdout.is_empty() {
            out.push_str("\nstdout:\n");
            out.push_str(&truncate_middle(stdout, max_chars / 2));
        }
        out
    }

    pub fn to_json_value(&self) -> Value {
        json::obj(vec![
            ("passed", Value::Bool(self.passed)),
            (
                "exit_code",
                self.exit_code
                    .map_or(Value::Null, |c| Value::Int(i64::from(c))),
            ),
            (
                "command",
                Value::Arr(self.command.iter().map(|s| json::s(s.as_str())).collect()),
            ),
            ("stdout", json::s(&self.stdout)),
            ("stderr", json::s(&self.stderr)),
        ])
    }
}

/// Routing provenance attached to a completed task.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouteInfo {
    pub node_url: String,
    pub model_id: String,
    pub sticky_hits: usize,
    pub failovers: usize,
}

impl RouteInfo {
    pub fn to_json_value(&self) -> Value {
        json::obj(vec![
            ("node_url", json::s(&self.node_url)),
            ("model_id", json::s(&self.model_id)),
            ("sticky_hits", Value::Int(self.sticky_hits as i64)),
            ("failovers", Value::Int(self.failovers as i64)),
        ])
    }
}

/// Structured terminal outcome for one swarm task.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TaskOutcome {
    Completed {
        edits: Vec<FileEdit>,
        turns: usize,
        cycles: usize,
        route: RouteInfo,
        check_output: Option<CheckOutput>,
    },
    HandBack {
        reason: String,
        cycles: usize,
        last_error: Option<String>,
        touched_files: Vec<PathBuf>,
    },
    Blocked {
        reason: String,
    },
}

impl TaskOutcome {
    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::Completed { .. } => "completed",
            Self::HandBack { .. } => "hand_back",
            Self::Blocked { .. } => "blocked",
        }
    }

    pub fn to_json_value(&self) -> Value {
        match self {
            Self::Completed {
                edits,
                turns,
                cycles,
                route,
                check_output,
            } => json::obj(vec![
                ("status", json::s("completed")),
                (
                    "edits",
                    Value::Arr(
                        edits
                            .iter()
                            .map(|e| {
                                json::obj(vec![
                                    ("path", json::s(e.path.display().to_string())),
                                    ("bytes_before", Value::Int(e.bytes_before as i64)),
                                    ("bytes_after", Value::Int(e.bytes_after as i64)),
                                ])
                            })
                            .collect(),
                    ),
                ),
                ("turns", Value::Int(*turns as i64)),
                ("cycles", Value::Int(*cycles as i64)),
                ("route", route.to_json_value()),
                (
                    "check_output",
                    check_output
                        .as_ref()
                        .map_or(Value::Null, CheckOutput::to_json_value),
                ),
            ]),
            Self::HandBack {
                reason,
                cycles,
                last_error,
                touched_files,
            } => json::obj(vec![
                ("status", json::s("hand_back")),
                ("reason", json::s(reason)),
                ("cycles", Value::Int(*cycles as i64)),
                (
                    "last_error",
                    last_error.as_deref().map_or(Value::Null, json::s),
                ),
                (
                    "touched_files",
                    Value::Arr(
                        touched_files
                            .iter()
                            .map(|p| json::s(p.display().to_string()))
                            .collect(),
                    ),
                ),
            ]),
            Self::Blocked { reason } => json::obj(vec![
                ("status", json::s("blocked")),
                ("reason", json::s(reason)),
            ]),
        }
    }
}

/// Full per-task execution report and telemetry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskReport {
    pub task_id: String,
    pub title: String,
    pub session_id: String,
    pub prefix_id: Option<String>,
    pub duration_ms: u64,
    pub turns: usize,
    pub cycles: usize,
    pub routed_nodes: Vec<String>,
    pub final_node_url: Option<String>,
    pub model_id: Option<String>,
    pub sticky_hits: usize,
    pub failovers: usize,
    pub outcome: TaskOutcome,
}

impl TaskReport {
    pub fn to_json_value(&self) -> Value {
        json::obj(vec![
            ("task_id", json::s(&self.task_id)),
            ("title", json::s(&self.title)),
            ("session_id", json::s(&self.session_id)),
            (
                "prefix_id",
                self.prefix_id.as_deref().map_or(Value::Null, json::s),
            ),
            ("duration_ms", Value::Int(self.duration_ms as i64)),
            ("turns", Value::Int(self.turns as i64)),
            ("cycles", Value::Int(self.cycles as i64)),
            (
                "routed_nodes",
                Value::Arr(self.routed_nodes.iter().map(|n| json::s(n.as_str())).collect()),
            ),
            (
                "final_node_url",
                self.final_node_url.as_deref().map_or(Value::Null, json::s),
            ),
            (
                "model_id",
                self.model_id.as_deref().map_or(Value::Null, json::s),
            ),
            ("sticky_hits", Value::Int(self.sticky_hits as i64)),
            ("failovers", Value::Int(self.failovers as i64)),
            ("outcome", self.outcome.to_json_value()),
        ])
    }
}

/// Aggregate summary for a batch of dispatched swarm tasks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SwarmSummary {
    pub total_tasks: usize,
    pub completed: usize,
    pub handed_back: usize,
    pub blocked: usize,
    pub total_turns: usize,
    pub total_cycles: usize,
    pub total_sticky_hits: usize,
    pub total_failovers: usize,
    pub total_duration_ms: u64,
    pub per_node_tasks: Vec<(String, usize)>,
    pub reports: Vec<TaskReport>,
}

impl SwarmSummary {
    pub fn from_reports(reports: Vec<TaskReport>, total_duration_ms: u64) -> Self {
        let mut completed = 0usize;
        let mut handed_back = 0usize;
        let mut blocked = 0usize;
        let mut total_turns = 0usize;
        let mut total_cycles = 0usize;
        let mut total_sticky_hits = 0usize;
        let mut total_failovers = 0usize;
        let mut per_node: BTreeMap<String, usize> = BTreeMap::new();

        for report in &reports {
            match &report.outcome {
                TaskOutcome::Completed { .. } => completed += 1,
                TaskOutcome::HandBack { .. } => handed_back += 1,
                TaskOutcome::Blocked { .. } => blocked += 1,
            }
            total_turns += report.turns;
            total_cycles += report.cycles;
            total_sticky_hits += report.sticky_hits;
            total_failovers += report.failovers;
            if let Some(node) = &report.final_node_url {
                *per_node.entry(node.clone()).or_insert(0) += 1;
            }
        }

        Self {
            total_tasks: reports.len(),
            completed,
            handed_back,
            blocked,
            total_turns,
            total_cycles,
            total_sticky_hits,
            total_failovers,
            total_duration_ms,
            per_node_tasks: per_node.into_iter().collect(),
            reports,
        }
    }

    pub fn to_json_value(&self) -> Value {
        json::obj(vec![
            ("total_tasks", Value::Int(self.total_tasks as i64)),
            ("completed", Value::Int(self.completed as i64)),
            ("handed_back", Value::Int(self.handed_back as i64)),
            ("blocked", Value::Int(self.blocked as i64)),
            ("total_turns", Value::Int(self.total_turns as i64)),
            ("total_cycles", Value::Int(self.total_cycles as i64)),
            ("total_sticky_hits", Value::Int(self.total_sticky_hits as i64)),
            ("total_failovers", Value::Int(self.total_failovers as i64)),
            ("total_duration_ms", Value::Int(self.total_duration_ms as i64)),
            (
                "per_node_tasks",
                Value::Obj(
                    self.per_node_tasks
                        .iter()
                        .map(|(url, count)| (url.clone(), Value::Int(*count as i64)))
                        .collect(),
                ),
            ),
            (
                "reports",
                Value::Arr(self.reports.iter().map(TaskReport::to_json_value).collect()),
            ),
        ])
    }

    pub fn format_human(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "Local Swarm Summary: {}/{} completed, {} hand_back, {} blocked ({} ms total)\n",
            self.completed,
            self.total_tasks,
            self.handed_back,
            self.blocked,
            self.total_duration_ms
        ));
        out.push_str(&format!(
            "Telemetry: turns={} cycles={} sticky_hits={} failovers={}\n",
            self.total_turns, self.total_cycles, self.total_sticky_hits, self.total_failovers
        ));
        if !self.per_node_tasks.is_empty() {
            out.push_str("Nodes:\n");
            for (url, count) in &self.per_node_tasks {
                out.push_str(&format!("  - {url}: {count} task(s)\n"));
            }
        }
        for report in &self.reports {
            let node = report.final_node_url.as_deref().unwrap_or("-");
            let model = report.model_id.as_deref().unwrap_or("-");
            let detail = match &report.outcome {
                TaskOutcome::Completed { edits, .. } => format!("{} edit(s)", edits.len()),
                TaskOutcome::HandBack { reason, .. } => format!("HAND BACK: {reason}"),
                TaskOutcome::Blocked { reason } => format!("BLOCKED: {reason}"),
            };
            out.push_str(&format!(
                "  [{}] {} ({}) | node={} model={} turns={} cycles={} sticky={} ms={} | {}\n",
                report.outcome.kind_str(),
                report.task_id,
                report.title,
                node,
                model,
                report.turns,
                report.cycles,
                report.sticky_hits,
                report.duration_ms,
                detail
            ));
        }
        out
    }
}

/// Loads swarm tasks from a JSON file (either a top-level array or `{"tasks": [...]}`).
pub fn load_tasks_from_file(path: &Path) -> Result<Vec<SwarmTask>, String> {
    let bytes = std::fs::read(path)
        .map_err(|e| format!("failed to read tasks file '{}': {e}", path.display()))?;
    parse_tasks_json(&bytes)
}

/// Parses swarm tasks from JSON bytes (either `[...]` or `{"tasks": [...]}`).
pub fn parse_tasks_json(bytes: &[u8]) -> Result<Vec<SwarmTask>, String> {
    let root = json::parse_depth(bytes, json::TOOL_JSON_DEPTH)
        .map_err(|e| format!("invalid tasks json: {e}"))?;
    let items = match &root {
        Value::Arr(arr) => arr.as_slice(),
        Value::Obj(_) => root
            .get("tasks")
            .and_then(Value::as_arr)
            .ok_or_else(|| "tasks json object must contain a 'tasks' array".to_string())?,
        _ => return Err("tasks json must be an array or an object with a 'tasks' array".to_string()),
    };

    let mut tasks = Vec::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("task[{idx}] missing non-empty string field 'id'"))?
            .to_string();
        let title = item
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&id)
            .to_string();
        let prompt = item
            .get("prompt")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| format!("task[{idx}] ('{id}') missing non-empty string field 'prompt'"))?
            .to_string();
        let worktree_root = item
            .get("worktree_root")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("task[{idx}] ('{id}') missing string field 'worktree_root'"))?;
        let allowed_paths = match item.get("allowed_paths") {
            Some(Value::Arr(paths)) => {
                let mut parsed = Vec::with_capacity(paths.len());
                for (p_idx, val) in paths.iter().enumerate() {
                    let s = val.as_str().ok_or_else(|| {
                        format!("task[{idx}] ('{id}') allowed_paths[{p_idx}] must be a string")
                    })?;
                    parsed.push(PathBuf::from(s));
                }
                parsed
            }
            Some(Value::Null) | None => Vec::new(),
            _ => {
                return Err(format!(
                    "task[{idx}] ('{id}') field 'allowed_paths' must be an array of strings"
                ))
            }
        };
        let check_command = match item.get("check_command") {
            Some(Value::Arr(parts)) if !parts.is_empty() => {
                let mut cmd = Vec::with_capacity(parts.len());
                for (c_idx, val) in parts.iter().enumerate() {
                    let s = val.as_str().ok_or_else(|| {
                        format!("task[{idx}] ('{id}') check_command[{c_idx}] must be a string")
                    })?;
                    cmd.push(s.to_string());
                }
                Some(cmd)
            }
            Some(Value::Arr(_)) | Some(Value::Null) | None => None,
            _ => {
                return Err(format!(
                    "task[{idx}] ('{id}') field 'check_command' must be an array of strings"
                ))
            }
        };
        let prefix_id = item
            .get("prefix_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let model_family = item
            .get("model_family")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_MODEL_FAMILY)
            .to_string();
        let max_turns_per_cycle = match item.get("max_turns_per_cycle") {
            Some(v) => {
                let n = v.as_u64().ok_or_else(|| {
                    format!("task[{idx}] ('{id}') field 'max_turns_per_cycle' must be a positive integer")
                })?;
                if n == 0 {
                    return Err(format!(
                        "task[{idx}] ('{id}') field 'max_turns_per_cycle' must be >= 1"
                    ));
                }
                n as usize
            }
            None => DEFAULT_MAX_TURNS_PER_CYCLE,
        };

        tasks.push(SwarmTask {
            id,
            title,
            prompt,
            worktree_root: PathBuf::from(worktree_root),
            allowed_paths,
            check_command,
            prefix_id,
            model_family,
            max_turns_per_cycle,
        });
    }

    Ok(tasks)
}

pub(crate) fn truncate_middle(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if max_chars == 0 || total <= max_chars {
        return text.to_string();
    }
    let keep = max_chars.saturating_sub(24);
    let head = keep / 2;
    let tail = keep.saturating_sub(head);
    let start: String = text.chars().take(head).collect();
    let end: String = text
        .chars()
        .skip(total.saturating_sub(tail))
        .collect();
    format!("{start}\n... [truncated {} chars] ...\n{end}", total - keep)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tasks_json_array_and_wrapper_object() {
        let json_text = r#"{
            "tasks": [
                {
                    "id": "t1",
                    "title": "Fix parser",
                    "prompt": "Fix the bug in src/parser.rs",
                    "worktree_root": "/tmp/wt",
                    "allowed_paths": ["src/parser.rs"],
                    "check_command": ["cargo", "test", "parser"],
                    "prefix_id": "repo-v1"
                }
            ]
        }"#;
        let tasks = parse_tasks_json(json_text.as_bytes()).unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].id, "t1");
        assert_eq!(tasks[0].model_family, DEFAULT_MODEL_FAMILY);
        assert_eq!(tasks[0].max_turns_per_cycle, DEFAULT_MAX_TURNS_PER_CYCLE);
        assert_eq!(tasks[0].prefix_id.as_deref(), Some("repo-v1"));
        assert_eq!(
            tasks[0].check_command.as_deref(),
            Some(&["cargo".to_string(), "test".to_string(), "parser".to_string()][..])
        );

        let array_only = r#"[{"id":"t2","prompt":"Check","worktree_root":"/tmp/wt2"}]"#;
        let tasks2 = parse_tasks_json(array_only.as_bytes()).unwrap();
        assert_eq!(tasks2.len(), 1);
        assert_eq!(tasks2[0].title, "t2");
        assert!(tasks2[0].allowed_paths.is_empty());
    }
}
