//! External event-driven Design Preview AI listener binary
//! (`makepad-design-listener`).
//!
//! Spawned by the main orchestrator (never by Makepad Town) to listen to
//! `devhub preview` verdicts, iterate live with a persistent warm Codex Astra
//! or Gemini 4 Neon worker, stream coalesced thought/code deltas into Town's
//! Stream Drawer, publish updated revisions/branches, and report structured
//! NDJSON lifecycle events to stdout.

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(err) = makepad_ai_hub::providers::design_listener::run_cli(&args) {
        eprintln!("makepad-design-listener: {err}");
        std::process::exit(1);
    }
}
