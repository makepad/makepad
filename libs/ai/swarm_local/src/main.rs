#![forbid(unsafe_code)]
//! `local-swarm` CLI for planning and running local multi-GPU coding/testing
//! mini-swarm batches against an `aihub` fleet.
//!
//! Usage:
//! - `local-swarm plan --fleet <file> --tasks <json>`
//! - `local-swarm run --fleet <file> --tasks <json> [--concurrency N] [--dry-run]`

use makepad_ai_hub::fleet::{BoxSnapshot, FleetConfig};
use makepad_ai_hub::protocol::{HealthJson, ModelInfoJson};
use makepad_ai_swarm_local::{
    load_tasks_from_file, plan_allocations, DispatcherConfig, HubFleetBackend, HubFleetConfig,
    SwarmBackend, SwarmDispatcher,
};
use makepad_micro_serde::DeJson;
use makepad_strict_json::{self as json, Value};
use std::path::{Path, PathBuf};

fn main() {
    if let Err(err) = run_cli() {
        eprintln!("local-swarm: {err}");
        std::process::exit(1);
    }
}

fn usage() -> &'static str {
    "usage:\n  local-swarm plan --fleet <file> --tasks <json>\n  local-swarm run --fleet <file> --tasks <json> [--concurrency N] [--dry-run]"
}

fn run_cli() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(subcommand) = args.first().map(String::as_str) else {
        return Err(usage().to_string());
    };
    if matches!(subcommand, "-h" | "--help" | "help") {
        println!("{}", usage());
        return Ok(());
    }

    let mut fleet_path: Option<PathBuf> = None;
    let mut tasks_path: Option<PathBuf> = None;
    let mut concurrency: Option<usize> = None;
    let mut dry_run = false;

    let mut i = 1usize;
    while i < args.len() {
        match args[i].as_str() {
            "--fleet" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| "--fleet requires a file path".to_string())?;
                fleet_path = Some(PathBuf::from(val));
                i += 2;
            }
            "--tasks" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| "--tasks requires a json file path".to_string())?;
                tasks_path = Some(PathBuf::from(val));
                i += 2;
            }
            "--concurrency" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| "--concurrency requires a positive integer".to_string())?;
                let parsed: usize = val
                    .parse()
                    .map_err(|_| format!("invalid --concurrency '{val}'"))?;
                if parsed == 0 {
                    return Err("--concurrency must be >= 1".to_string());
                }
                concurrency = Some(parsed);
                i += 2;
            }
            "--dry-run" => {
                dry_run = true;
                i += 1;
            }
            "-h" | "--help" => {
                println!("{}", usage());
                return Ok(());
            }
            other => return Err(format!("unknown argument '{other}'\n{}", usage())),
        }
    }

    let fleet_path = fleet_path.ok_or_else(|| format!("missing --fleet <file>\n{}", usage()))?;
    let tasks_path = tasks_path.ok_or_else(|| format!("missing --tasks <json>\n{}", usage()))?;
    let tasks = load_tasks_from_file(&tasks_path)?;

    match subcommand {
        "plan" => {
            let snapshots = load_or_probe_fleet(&fleet_path)?;
            let plan = plan_allocations(&snapshots, &tasks);
            println!("{}", plan.format_human());
            println!("{}", plan.to_json_value().to_json());
            Ok(())
        }
        "run" => {
            if dry_run {
                let snapshots = load_or_probe_fleet(&fleet_path)?;
                let plan = plan_allocations(&snapshots, &tasks);
                println!("{}", plan.format_human());
                println!("{}", plan.to_json_value().to_json());
                return Ok(());
            }

            let fleet = FleetConfig::load_file(&fleet_path)
                .map_err(|e| format!("failed to load fleet '{}': {e}", fleet_path.display()))?;
            let backend = HubFleetBackend::new(HubFleetConfig::new(fleet));
            backend
                .refresh_fleet()
                .map_err(|e| format!("fleet probe failed: {e}"))?;

            let mut cfg = DispatcherConfig::default();
            cfg.concurrency = concurrency;
            let dispatcher = SwarmDispatcher::new(&backend, cfg);
            let summary = dispatcher.run_batch(&tasks);

            println!("{}", summary.format_human());
            println!("{}", summary.to_json_value().to_json());
            if summary.handed_back > 0 || summary.blocked > 0 {
                std::process::exit(2);
            }
            Ok(())
        }
        other => Err(format!("unknown subcommand '{other}'\n{}", usage())),
    }
}

/// Loads a fleet file: either a pre-captured JSON snapshot file (starting with
/// `[` or `{`) for offline planning, or a line-based [`FleetConfig`] URL list
/// probed live via [`HubFleetBackend`].
fn load_or_probe_fleet(path: &Path) -> Result<Vec<BoxSnapshot>, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("failed to read fleet file '{}': {e}", path.display()))?;
    let trimmed = raw.trim_start();
    if trimmed.starts_with('[') || trimmed.starts_with('{') {
        return parse_fleet_snapshots_json(trimmed.as_bytes());
    }
    let fleet = FleetConfig::parse(&raw);
    let backend = HubFleetBackend::new(HubFleetConfig::new(fleet));
    backend
        .refresh_fleet()
        .map_err(|e| format!("fleet probe failed: {e}"))?;
    Ok(backend.fleet_snapshots())
}

fn parse_fleet_snapshots_json(bytes: &[u8]) -> Result<Vec<BoxSnapshot>, String> {
    let root = json::parse_depth(bytes, json::TOOL_JSON_DEPTH)
        .map_err(|e| format!("invalid fleet snapshot json: {e}"))?;
    let items = match &root {
        Value::Arr(arr) => arr.as_slice(),
        Value::Obj(_) => root
            .get("nodes")
            .or_else(|| root.get("snapshots"))
            .and_then(Value::as_arr)
            .ok_or_else(|| "fleet snapshot json object must contain 'nodes' or 'snapshots' array".to_string())?,
        _ => return Err("fleet snapshot json must be an array or object".to_string()),
    };

    let mut snaps = Vec::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        let base_url = item
            .get("base_url")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("fleet snapshot[{idx}] missing string field 'base_url'"))?;
        let mut snap = BoxSnapshot::new(base_url);
        if let Some(health_val) = item.get("health").filter(|v| !v.is_null()) {
            let health = HealthJson::deserialize_json_lenient(&health_val.to_json())
                .map_err(|e| format!("fleet snapshot[{idx}] invalid 'health': {e:?}"))?;
            snap.health = Some(health);
        }
        if let Some(models_val) = item.get("models").and_then(Value::as_arr) {
            for (m_idx, mv) in models_val.iter().enumerate() {
                let model = ModelInfoJson::deserialize_json_lenient(&mv.to_json())
                    .map_err(|e| format!("fleet snapshot[{idx}].models[{m_idx}] invalid: {e:?}"))?;
                snap.models.push(model);
            }
        }
        snaps.push(snap);
    }
    Ok(snaps)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_offline_fleet_snapshot_json() {
        let raw = r#"{
            "nodes": [
                {
                    "base_url": "http://192.0.2.1:8123",
                    "health": {
                        "service": "makepad-asset-ai",
                        "version": "0.3.0",
                        "models_loaded": ["qwen4-35b-a3b-q8"],
                        "vram_total_mb": 98304,
                        "vram_free_mb": 49152,
                        "vram_reserve_mb": 2048,
                        "capabilities": ["chat", "text"],
                        "lanes": {
                            "model": "qwen4-35b-a3b-q8",
                            "slots_total": 16,
                            "slots_claimed": 0,
                            "slots_free": 16,
                            "lanes_active": 0,
                            "context_per_slot": 65536,
                            "queue_depth": 0
                        }
                    },
                    "models": [
                        {
                            "id": "qwen4-35b-a3b-q8",
                            "domain": "text",
                            "backend": "llm",
                            "available": true,
                            "gated": false,
                            "vram_gb": 56.0,
                            "state": "loaded"
                        }
                    ]
                }
            ]
        }"#;
        let snaps = parse_fleet_snapshots_json(raw.as_bytes()).unwrap();
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].base_url, "http://192.0.2.1:8123");
        assert!(snaps[0].is_up());
        assert_eq!(snaps[0].models.len(), 1);
        assert_eq!(snaps[0].models[0].id, "qwen4-35b-a3b-q8");
    }
}
