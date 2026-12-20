#![forbid(unsafe_code)]
//! Integration tests for `makepad-ai-swarm-local`:
//! - 12 parallel synthetic coding/testing tasks across a heterogeneous 7-node fleet
//!   (1x 96 GB / 16 slots, 1x 32 GB / 6 slots, 5x 24 GB / 2 slots, RFC 5737 URLs)
//! - 2-cycle reasoning escalation (`Low` -> check fails -> `High` on same sticky session)
//! - Automatic `HAND BACK` on exhausted cycles and explicit model `HAND BACK:`
//! - Fleet failover via `StickySessionRouter::invalidate_node` when a pinned node drops mid-run
//! - Graceful saturation backpressure when concurrent workers exceed total fleet slots

use makepad_ai_hub::protocol::ReasoningEffort;
use makepad_ai_swarm_local::{
    plan_allocations, CheckOutput, CheckRunner, DispatcherConfig, MockFleetNode, MockSwarmBackend,
    MockTurnReply, SlotRoute, SwarmBackend, SwarmDispatcher, SwarmTask, TaskOutcome, TurnRequest,
};
use makepad_strict_json::{self as json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::Duration;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempWorktree {
    path: PathBuf,
}

impl TempWorktree {
    fn new(label: &str) -> Self {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "makepad_swarm_int_{label}_{}_{}",
            std::process::id(),
            seq
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp worktree");
        Self { path }
    }
}

impl Drop for TempWorktree {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Heterogeneous 7-node fleet using RFC 5737 documentation addresses:
/// - 1x 96 GB / 16 slots (`qwen4-35b-a3b-q8`)
/// - 1x 32 GB / 6 slots (`qwen4-35b-a3b-q4`)
/// - 5x 24 GB / 2 slots (`qwen4-35b-a3b-iq4xs`)
fn heterogeneous_seven_node_fleet() -> Vec<MockFleetNode> {
    let mut nodes = vec![
        MockFleetNode {
            base_url: "http://192.0.2.1:8123".to_string(),
            model_id: "qwen4-35b-a3b-q8".to_string(),
            vram_total_mb: 96 * 1024,
            slots_total: 16,
            context_per_slot: 65_536,
            gpu_label: "96 GB card".to_string(),
        },
        MockFleetNode {
            base_url: "http://192.0.2.2:8123".to_string(),
            model_id: "qwen4-35b-a3b-q4".to_string(),
            vram_total_mb: 32 * 1024,
            slots_total: 6,
            context_per_slot: 65_536,
            gpu_label: "32 GB card".to_string(),
        },
    ];
    for idx in 3..=7 {
        nodes.push(MockFleetNode {
            base_url: format!("http://192.0.2.{idx}:8123"),
            model_id: "qwen4-35b-a3b-iq4xs".to_string(),
            vram_total_mb: 24 * 1024,
            slots_total: 2,
            context_per_slot: 65_536,
            gpu_label: "24 GB card".to_string(),
        });
    }
    nodes
}

/// Deterministic file-content oracle: passes iff the file named in `command[1]`
/// contains the expected substring in `command[2]`.
struct ContentExpectationChecker;

impl CheckRunner for ContentExpectationChecker {
    fn run(&self, worktree_root: &Path, command: &[String]) -> Result<CheckOutput, String> {
        if command.len() < 3 || command[0] != "check-contains" {
            return Err(format!("unexpected check command: {command:?}"));
        }
        let target = worktree_root.join(&command[1]);
        let expected = &command[2];
        let actual = std::fs::read_to_string(&target)
            .map_err(|e| format!("failed to read '{}': {e}", target.display()))?;
        let passed = actual.contains(expected);
        Ok(CheckOutput {
            passed,
            exit_code: Some(if passed { 0 } else { 1 }),
            stdout: if passed {
                format!("test {} ... ok", command[1])
            } else {
                String::new()
            },
            stderr: if passed {
                String::new()
            } else {
                format!(
                    "assertion failed in {}: expected `{expected}`, found `{}`",
                    command[1],
                    actual.trim()
                )
            },
            command: command.to_vec(),
        })
    }
}

fn fenced_tool(name: &str, args: Value) -> String {
    let payload = json::obj(vec![("tool", json::s(name)), ("arguments", args)]).to_json();
    format!("<think>calling {name}</think>\n```json\n{payload}\n```")
}

#[test]
fn twelve_parallel_tasks_across_seven_node_heterogeneous_fleet() {
    let wt = TempWorktree::new("12tasks_7nodes");
    std::fs::create_dir_all(wt.path.join("src")).unwrap();

    // Shared sibling file that NO task is allowed to edit (verifies zero cross-leash bleed).
    let untouched = wt.path.join("src/protected.rs");
    std::fs::write(&untouched, "pub const GUARD: &str = \"intact\";\n").unwrap();

    let shared_prefix = "repo-qwen4-coding-prefix-v1";
    let mut tasks = Vec::with_capacity(12);
    for i in 1..=12usize {
        let rel = format!("src/mod_{i:02}.rs");
        std::fs::write(
            wt.path.join(&rel),
            format!("pub fn val_{i:02}() -> i32 {{ 0 }}\n"),
        )
        .unwrap();

        let task = SwarmTask::new(
            format!("task-{i:02}"),
            format!("Fix mod_{i:02}"),
            format!("Update val_{i:02} in {rel} to return {i}"),
            &wt.path,
            vec![PathBuf::from(&rel)],
        )
        .with_check_command(vec![
            "check-contains".to_string(),
            rel.clone(),
            format!("return_ok_{i:02} = {i}"),
        ])
        .with_prefix_id(shared_prefix)
        .with_max_turns_per_cycle(6);
        tasks.push(task);
    }

    let nodes = heterogeneous_seven_node_fleet();
    let slot_caps: HashMap<String, u64> = nodes
        .iter()
        .map(|n| (n.base_url.clone(), n.slots_total))
        .collect();

    // Barrier forces all 12 workers to hold fleet slots simultaneously on Turn 1,
    // proving true 12-way parallel execution and balanced placement across all 7 nodes.
    let turn1_barrier = Arc::new(Barrier::new(12));
    let barrier_clone = Arc::clone(&turn1_barrier);

    let backend = MockSwarmBackend::new(
        nodes,
        Arc::new(move |req: &TurnRequest, _route: &SlotRoute| {
            let num: usize = req
                .task_id
                .strip_prefix("task-")
                .unwrap()
                .parse()
                .unwrap();
            let rel = format!("src/mod_{num:02}.rs");

            // Tasks 11 and 12 intentionally emit a buggy edit in Cycle 1 (Low) and fix it
            // in Cycle 2 (High) to verify Cycle-1 -> Cycle-2 sticky affinity inside the parallel batch.
            let escalate = num >= 11;

            match (req.cycle, req.turn_index) {
                (1, 1) => {
                    barrier_clone.wait();
                    MockTurnReply::Text(fenced_tool(
                        "read_file",
                        json::obj(vec![("path", json::s(&rel))]),
                    ))
                }
                (1, 2) => {
                    let replacement = if escalate {
                        format!("pub fn val_{num:02}() -> i32 {{ let bug = 999; bug }}")
                    } else {
                        format!(
                            "pub fn val_{num:02}() -> i32 {{ let return_ok_{num:02} = {num}; return_ok_{num:02} }}"
                        )
                    };
                    MockTurnReply::Text(fenced_tool(
                        "edit_file",
                        json::obj(vec![
                            ("path", json::s(&rel)),
                            (
                                "target",
                                json::s(format!("pub fn val_{num:02}() -> i32 {{ 0 }}")),
                            ),
                            ("replacement", json::s(replacement)),
                        ]),
                    ))
                }
                (1, 3) => {
                    if escalate {
                        MockTurnReply::Text("DONE: applied initial edit".to_string())
                    } else {
                        MockTurnReply::Text(fenced_tool("run_check", Value::Obj(Vec::new())))
                    }
                }
                (1, 4) => MockTurnReply::Text(format!("DONE: fixed {rel}")),
                (2, 4) => {
                    assert_eq!(req.reasoning_effort, ReasoningEffort::High);
                    MockTurnReply::Text(fenced_tool(
                        "edit_file",
                        json::obj(vec![
                            ("path", json::s(&rel)),
                            (
                                "target",
                                json::s(format!(
                                    "pub fn val_{num:02}() -> i32 {{ let bug = 999; bug }}"
                                )),
                            ),
                            (
                                "replacement",
                                json::s(format!(
                                    "pub fn val_{num:02}() -> i32 {{ let return_ok_{num:02} = {num}; return_ok_{num:02} }}"
                                )),
                            ),
                        ]),
                    ))
                }
                (2, 5) => MockTurnReply::Text(fenced_tool("run_check", Value::Obj(Vec::new()))),
                (2, _) => MockTurnReply::Text(format!("DONE: fixed {rel} in cycle 2")),
                _ => MockTurnReply::Text("HAND BACK: unexpected turn".to_string()),
            }
        }),
    );

    let checker = ContentExpectationChecker;
    let mut cfg = DispatcherConfig::default();
    cfg.concurrency = Some(12);
    let dispatcher = SwarmDispatcher::with_check_runner(&backend, &checker, cfg);
    let summary = dispatcher.run_batch(&tasks);

    // 1. All 12 tasks complete cleanly.
    assert_eq!(summary.total_tasks, 12);
    assert_eq!(summary.completed, 12);
    assert_eq!(summary.handed_back, 0);
    assert_eq!(summary.blocked, 0);
    assert_eq!(summary.total_failovers, 0);

    // 2. Every task's file has exact expected content; protected sibling untouched.
    for i in 1..=12usize {
        let content = std::fs::read_to_string(wt.path.join(format!("src/mod_{i:02}.rs"))).unwrap();
        let expected = format!("return_ok_{i:02} = {i}");
        assert!(
            content.contains(&expected),
            "task-{i:02} missing expected edit in file: {content}"
        );
    }
    assert_eq!(
        std::fs::read_to_string(&untouched).unwrap(),
        "pub const GUARD: &str = \"intact\";\n"
    );

    // 3. SlotHeadroom balanced across ALL 7 nodes without oversubscribing any node.
    let peaks = backend.peak_claimed_by_node();
    assert_eq!(
        peaks.len(),
        7,
        "expected all 7 fleet nodes to participate, got {peaks:?}"
    );
    for (url, peak) in &peaks {
        let cap = slot_caps[url];
        assert!(
            *peak >= 1 && *peak <= cap,
            "node {url} peak concurrency {peak} violated bounds 1..={cap}"
        );
    }
    // After batch completes, every local slot reservation must be released.
    assert_eq!(backend.local_claimed_total(), 0);

    // 4. Sticky-session affinity kept all multi-turn & Cycle-1 -> Cycle-2 turns on the same node,
    //    and shared prefix_id was forwarded consistently on every single request.
    let recorded = backend.recorded_turns();
    assert!(!recorded.is_empty());
    let mut nodes_by_task: HashMap<String, HashSet<String>> = HashMap::new();
    for turn in &recorded {
        assert_eq!(
            turn.prefix_id.as_deref(),
            Some(shared_prefix),
            "shared prefix_id must be forwarded on every turn"
        );
        if turn.cycle == 1 {
            assert_eq!(turn.reasoning_effort, ReasoningEffort::Low);
        } else {
            assert_eq!(turn.reasoning_effort, ReasoningEffort::High);
        }
        nodes_by_task
            .entry(turn.task_id.clone())
            .or_default()
            .insert(turn.node_url.clone());
        if turn.turn_index > 1 {
            assert!(
                turn.sticky_hit,
                "turn {} of {} (cycle {}) lost sticky affinity",
                turn.turn_index, turn.task_id, turn.cycle
            );
        }
    }
    for (task_id, node_set) in &nodes_by_task {
        assert_eq!(
            node_set.len(),
            1,
            "{task_id} hopped nodes without failover: {node_set:?}"
        );
    }

    // Tasks 11 & 12 verified 2 cycles; tasks 1..=10 verified 1 cycle.
    for report in &summary.reports {
        let num: usize = report.task_id.strip_prefix("task-").unwrap().parse().unwrap();
        let expected_cycles = if num >= 11 { 2 } else { 1 };
        assert_eq!(report.cycles, expected_cycles);
        assert!(report.sticky_hits >= 3);
        assert!(matches!(report.outcome, TaskOutcome::Completed { .. }));
    }
}

#[test]
fn escalation_cycle_one_low_fails_then_cycle_two_high_fixes_on_same_sticky_session() {
    let wt = TempWorktree::new("escalation");
    std::fs::create_dir_all(wt.path.join("src")).unwrap();
    let target_file = wt.path.join("src/math.rs");
    std::fs::write(&target_file, "pub fn add(a: i32, b: i32) -> i32 { a - b }\n").unwrap();

    let task = SwarmTask::new(
        "esc-1",
        "Fix add()",
        "Fix add() in src/math.rs so it returns a + b",
        &wt.path,
        vec![PathBuf::from("src/math.rs")],
    )
    .with_check_command(vec![
        "check-contains".to_string(),
        "src/math.rs".to_string(),
        "a + b".to_string(),
    ])
    .with_prefix_id("esc-prefix")
    .with_max_turns_per_cycle(4);

    let saw_diagnostics_in_cycle2 = Arc::new(AtomicBool::new(false));
    let saw_diag_clone = Arc::clone(&saw_diagnostics_in_cycle2);

    let backend = MockSwarmBackend::new(
        heterogeneous_seven_node_fleet(),
        Arc::new(move |req: &TurnRequest, _route: &SlotRoute| match (req.cycle, req.turn_index) {
            (1, 1) => {
                assert_eq!(req.reasoning_effort, ReasoningEffort::Low);
                // Cycle 1 produces a buggy edit (multiplication instead of addition).
                MockTurnReply::Text(fenced_tool(
                    "edit_file",
                    json::obj(vec![
                        ("path", json::s("src/math.rs")),
                        ("target", json::s("a - b")),
                        ("replacement", json::s("a * b")),
                    ]),
                ))
            }
            (1, 2) => MockTurnReply::Text("DONE: changed operator".to_string()),
            (2, 3) => {
                assert_eq!(req.reasoning_effort, ReasoningEffort::High);
                let last_user = req.messages.last().map(|m| m.text.as_str()).unwrap_or("");
                if last_user.contains("assertion failed in src/math.rs")
                    && last_user.contains("a + b")
                {
                    saw_diag_clone.store(true, Ordering::SeqCst);
                }
                // Cycle 2 fixes the bug using the verification diagnostics.
                MockTurnReply::Text(fenced_tool(
                    "edit_file",
                    json::obj(vec![
                        ("path", json::s("src/math.rs")),
                        ("target", json::s("a * b")),
                        ("replacement", json::s("a + b")),
                    ]),
                ))
            }
            (2, _) => MockTurnReply::Text("DONE: fixed add() to use a + b".to_string()),
            _ => MockTurnReply::Text("HAND BACK: unexpected turn".to_string()),
        }),
    );

    let checker = ContentExpectationChecker;
    let dispatcher =
        SwarmDispatcher::with_check_runner(&backend, &checker, DispatcherConfig::default());
    let report = dispatcher.run_task(&task);

    assert!(
        saw_diagnostics_in_cycle2.load(Ordering::SeqCst),
        "Cycle 2 must receive Cycle 1 verification diagnostics"
    );
    assert_eq!(report.cycles, 2);
    assert_eq!(report.routed_nodes.len(), 1);
    assert_eq!(report.failovers, 0);
    assert!(report.sticky_hits >= 3);

    match report.outcome {
        TaskOutcome::Completed {
            edits,
            cycles,
            route,
            check_output,
            ..
        } => {
            assert_eq!(cycles, 2);
            assert_eq!(edits.len(), 2);
            assert_eq!(route.failovers, 0);
            assert!(route.sticky_hits >= 3);
            assert!(check_output.unwrap().passed);
        }
        other => panic!("expected Completed, got {other:?}"),
    }

    let recorded = backend.recorded_turns();
    assert_eq!(recorded.len(), 4);
    assert_eq!(recorded[0].reasoning_effort, ReasoningEffort::Low);
    assert_eq!(recorded[1].reasoning_effort, ReasoningEffort::Low);
    assert_eq!(recorded[2].reasoning_effort, ReasoningEffort::High);
    assert_eq!(recorded[3].reasoning_effort, ReasoningEffort::High);
    // Cycle 1 -> Cycle 2 stayed on the exact same sticky node.
    assert!(recorded[2].sticky_hit);
    assert_eq!(recorded[0].node_url, recorded[2].node_url);
    assert_eq!(
        std::fs::read_to_string(&target_file).unwrap(),
        "pub fn add(a: i32, b: i32) -> i32 { a + b }\n"
    );
}

#[test]
fn automatic_hand_back_on_exhausted_cycles_and_explicit_directive() {
    let wt = TempWorktree::new("handback");
    std::fs::create_dir_all(wt.path.join("src")).unwrap();
    std::fs::write(wt.path.join("src/stub.rs"), "pub fn f() -> i32 { 0 }\n").unwrap();

    // Case A: Unsolvable task exhausts Cycle 1 + Cycle 2 verification and hands back cleanly.
    let unsolvable = SwarmTask::new(
        "hb-exhaust",
        "Impossible requirement",
        "Make stub.rs pass an impossible check",
        &wt.path,
        vec![PathBuf::from("src/stub.rs")],
    )
    .with_check_command(vec![
        "check-contains".to_string(),
        "src/stub.rs".to_string(),
        "IMPOSSIBLE_TOKEN_XYZ".to_string(),
    ])
    .with_max_turns_per_cycle(2);

    let backend_exhaust = MockSwarmBackend::new(
        heterogeneous_seven_node_fleet(),
        Arc::new(|req: &TurnRequest, _route: &SlotRoute| {
            if req.turn_index == 1 {
                MockTurnReply::Text(fenced_tool(
                    "edit_file",
                    json::obj(vec![
                        ("path", json::s("src/stub.rs")),
                        ("target", json::s("0")),
                        ("replacement", json::s("1")),
                    ]),
                ))
            } else {
                MockTurnReply::Text("DONE: tried my best".to_string())
            }
        }),
    );

    let checker = ContentExpectationChecker;
    let dispatcher = SwarmDispatcher::with_check_runner(
        &backend_exhaust,
        &checker,
        DispatcherConfig::default(),
    );
    let report = dispatcher.run_task(&unsolvable);
    assert_eq!(report.cycles, 2);
    match report.outcome {
        TaskOutcome::HandBack {
            reason,
            cycles,
            last_error,
            touched_files,
        } => {
            assert_eq!(cycles, 2);
            assert!(reason.contains("verification failed after 2 cycles"));
            assert!(last_error
                .as_deref()
                .is_some_and(|e| e.contains("IMPOSSIBLE_TOKEN_XYZ")));
            assert_eq!(touched_files, vec![PathBuf::from("src/stub.rs")]);
        }
        other => panic!("expected HandBack, got {other:?}"),
    }

    // Case B: Model emits explicit `HAND BACK:` on Cycle 1 -> stops immediately without Cycle 2.
    let explicit_task = SwarmTask::new(
        "hb-explicit",
        "Out-of-scope architecture change",
        "Redesign core runtime",
        &wt.path,
        vec![PathBuf::from("src/stub.rs")],
    )
    .with_max_turns_per_cycle(5);

    let turns_seen = Arc::new(AtomicUsize::new(0));
    let turns_clone = Arc::clone(&turns_seen);
    let backend_explicit = MockSwarmBackend::new(
        heterogeneous_seven_node_fleet(),
        Arc::new(move |_req: &TurnRequest, _route: &SlotRoute| {
            turns_clone.fetch_add(1, Ordering::SeqCst);
            MockTurnReply::Text(
                "<think>needs edits outside allowed_paths</think>\n\
                 HAND BACK: requires modifying files outside allowed_paths"
                    .to_string(),
            )
        }),
    );

    let dispatcher2 = SwarmDispatcher::with_check_runner(
        &backend_explicit,
        &checker,
        DispatcherConfig::default(),
    );
    let report2 = dispatcher2.run_task(&explicit_task);
    assert_eq!(turns_seen.load(Ordering::SeqCst), 1, "must not waste further turns");
    assert_eq!(report2.cycles, 1);
    match report2.outcome {
        TaskOutcome::HandBack {
            reason,
            cycles,
            touched_files,
            ..
        } => {
            assert_eq!(cycles, 1);
            assert_eq!(reason, "requires modifying files outside allowed_paths");
            assert!(touched_files.is_empty());
        }
        other => panic!("expected explicit HandBack, got {other:?}"),
    }
}

#[test]
fn fleet_failover_invalidates_dropped_node_and_reroutes_stickily_to_healthy_peer() {
    let wt = TempWorktree::new("failover");
    std::fs::create_dir_all(wt.path.join("src")).unwrap();
    let file = wt.path.join("src/item.rs");
    std::fs::write(&file, "pub const VALUE: i32 = 1;\n").unwrap();

    let task = SwarmTask::new(
        "failover-1",
        "Update constant",
        "Set VALUE to 99 in src/item.rs",
        &wt.path,
        vec![PathBuf::from("src/item.rs")],
    )
    .with_check_command(vec![
        "check-contains".to_string(),
        "src/item.rs".to_string(),
        "99".to_string(),
    ])
    .with_prefix_id("failover-prefix")
    .with_max_turns_per_cycle(6);

    let initial_node: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let initial_clone = Arc::clone(&initial_node);
    let dropped_once = Arc::new(AtomicBool::new(false));
    let dropped_clone = Arc::clone(&dropped_once);

    let backend = MockSwarmBackend::new(
        heterogeneous_seven_node_fleet(),
        Arc::new(move |req: &TurnRequest, route: &SlotRoute| {
            match req.turn_index {
                1 => {
                    *initial_clone.lock().unwrap() = Some(route.node_url.clone());
                    MockTurnReply::Text(fenced_tool(
                        "read_file",
                        json::obj(vec![("path", json::s("src/item.rs"))]),
                    ))
                }
                2 => {
                    let first = initial_clone.lock().unwrap().clone().unwrap();
                    if route.node_url == first && !dropped_clone.swap(true, Ordering::SeqCst) {
                        // Simulate the pinned node dropping mid-run!
                        // MockSwarmBackend calls `StickySessionRouter::invalidate_node`
                        // and transparently retries on a healthy peer.
                        return MockTurnReply::NodeDropped("connection reset by peer".to_string());
                    }
                    MockTurnReply::Text(fenced_tool(
                        "edit_file",
                        json::obj(vec![
                            ("path", json::s("src/item.rs")),
                            ("target", json::s("1")),
                            ("replacement", json::s("99")),
                        ]),
                    ))
                }
                3 => MockTurnReply::Text(fenced_tool("run_check", Value::Obj(Vec::new()))),
                _ => MockTurnReply::Text("DONE: updated VALUE to 99".to_string()),
            }
        }),
    );

    let checker = ContentExpectationChecker;
    let dispatcher =
        SwarmDispatcher::with_check_runner(&backend, &checker, DispatcherConfig::default());
    let report = dispatcher.run_task(&task);

    assert!(dropped_once.load(Ordering::SeqCst));
    assert_eq!(report.failovers, 1);
    assert_eq!(report.routed_nodes.len(), 2);
    assert_ne!(report.routed_nodes[0], report.routed_nodes[1]);

    match report.outcome {
        TaskOutcome::Completed { route, .. } => {
            assert_eq!(route.failovers, 1);
            assert_eq!(route.node_url, report.routed_nodes[1]);
        }
        other => panic!("expected Completed after failover, got {other:?}"),
    }

    // Verify Turn 2 failed over to healthy peer and Turns 3 & 4 stayed sticky on the new peer.
    let turns = backend.recorded_turns();
    assert_eq!(turns.len(), 4);
    let old_node = turns[0].node_url.clone();
    let new_node = turns[1].node_url.clone();
    assert_ne!(old_node, new_node);
    assert!(turns[1].failover_occurred);
    assert_eq!(turns[2].node_url, new_node);
    assert!(turns[2].sticky_hit);
    assert_eq!(turns[3].node_url, new_node);
    assert!(turns[3].sticky_hit);
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "pub const VALUE: i32 = 99;\n"
    );
}

#[test]
fn graceful_backpressure_never_oversubscribes_saturated_fleet() {
    let wt = TempWorktree::new("backpressure");
    std::fs::create_dir_all(wt.path.join("src")).unwrap();

    // Only 2 total slots across 2 nodes (1 slot each), but 6 workers launched concurrently!
    let tiny_fleet = vec![
        MockFleetNode {
            base_url: "http://192.0.2.21:8123".to_string(),
            model_id: "qwen4-35b-a3b-iq4xs".to_string(),
            vram_total_mb: 24 * 1024,
            slots_total: 1,
            context_per_slot: 65_536,
            gpu_label: "24 GB card".to_string(),
        },
        MockFleetNode {
            base_url: "http://192.0.2.22:8123".to_string(),
            model_id: "qwen4-35b-a3b-iq4xs".to_string(),
            vram_total_mb: 24 * 1024,
            slots_total: 1,
            context_per_slot: 65_536,
            gpu_label: "24 GB card".to_string(),
        },
    ];

    let mut tasks = Vec::new();
    for i in 1..=6usize {
        let rel = format!("src/bp_{i}.rs");
        std::fs::write(wt.path.join(&rel), format!("pub const N: usize = 0;\n")).unwrap();
        tasks.push(
            SwarmTask::new(
                format!("bp-{i}"),
                format!("Backpressure task {i}"),
                "Update N",
                &wt.path,
                vec![PathBuf::from(&rel)],
            )
            .with_prefix_id("bp-prefix"),
        );
    }

    let backend = MockSwarmBackend::new(
        tiny_fleet,
        Arc::new(|req: &TurnRequest, _route: &SlotRoute| {
            // Brief delay so waiting workers genuinely hit FleetSaturated and wait on Condvar.
            std::thread::sleep(Duration::from_millis(8));
            let i: usize = req.task_id.strip_prefix("bp-").unwrap().parse().unwrap();
            let rel = format!("src/bp_{i}.rs");
            if req.turn_index == 1 {
                MockTurnReply::Text(fenced_tool(
                    "edit_file",
                    json::obj(vec![
                        ("path", json::s(&rel)),
                        ("target", json::s("0")),
                        ("replacement", json::s(i.to_string())),
                    ]),
                ))
            } else {
                MockTurnReply::Text("DONE: updated".to_string())
            }
        }),
    );

    let mut cfg = DispatcherConfig::default();
    cfg.concurrency = Some(6);
    cfg.slot_wait_step = Duration::from_millis(5);
    let dispatcher = SwarmDispatcher::new(&backend, cfg);
    let summary = dispatcher.run_batch(&tasks);

    assert_eq!(summary.completed, 6);
    assert_eq!(summary.blocked, 0);
    assert_eq!(summary.handed_back, 0);

    // Peak claimed slots per node must NEVER exceed slots_total (1).
    let peaks: BTreeMap<String, u64> = backend.peak_claimed_by_node();
    assert_eq!(peaks.len(), 2);
    for (url, peak) in peaks {
        assert_eq!(peak, 1, "node {url} oversubscribed: peak={peak}");
    }
    assert_eq!(backend.local_claimed_total(), 0);
}

#[test]
fn dry_run_plan_and_summary_json_formatting() {
    let fleet_snaps: Vec<_> = heterogeneous_seven_node_fleet()
        .into_iter()
        .map(MockFleetNode::into_snapshot)
        .collect();
    let tasks: Vec<SwarmTask> = (1..=35)
        .map(|i| {
            SwarmTask::new(
                format!("p-{i:02}"),
                format!("Plan task {i}"),
                "Run check",
                PathBuf::from("."),
                vec![PathBuf::from("src/lib.rs")],
            )
            .with_prefix_id("plan-prefix")
        })
        .collect();

    let plan = plan_allocations(&fleet_snaps, &tasks);
    assert_eq!(plan.total_fleet_slots, 32);
    // 32 immediate across all 7 nodes, 3 queued for backpressure.
    assert_eq!(plan.queued_for_backpressure, 3);
    assert_eq!(plan.unroutable, 0);
    let human = plan.format_human();
    assert!(human.contains("32 total fleet slot(s)"));
    assert!(human.contains("3 queued"));
    let json_text = plan.to_json_value().to_json();
    let reparsed = json::parse_depth(json_text.as_bytes(), json::TOOL_JSON_DEPTH).unwrap();
    assert_eq!(reparsed.get("total_fleet_slots").and_then(Value::as_u64), Some(32));
}
