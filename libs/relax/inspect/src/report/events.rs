//! `watch` and `panics` over the event log (relax_compiler::inspect::events).

use relax_compiler::inspect::events::*;
use std::sync::atomic::Ordering::{Relaxed, SeqCst};
use crate::{Out, Req};

/// `watch [on=..] [since=<seq>] [timeout_s=N]`: the first event after `since` (default: now; a
/// panic parked now always counts), as one line.
pub(crate) fn cmd_watch(req: &Req, out: &mut Out) {
    let on = kinds(req);
    // A run that does not watch its sources never emits a patch event: say so now, not after
    // the caller's timeout.
    if on.as_ref().is_some_and(|v| v.iter().any(|k| k.starts_with("patch"))) && !crate::layout::LIVE_SESSION.load(Relaxed) {
        out.line("{\"err\":\"not a live session: this run does not watch its sources, so no edit patches in (a run from a store is live with RELAX_STORE_LIVE=1 and an edits folder)\"}");
        return;
    }
    let parked_since = PARKED.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|p| p.seq).min().map_or(u64::MAX, |s| s - 1);
    let since = req.get("since").and_then(|s| s.parse().ok()).unwrap_or_else(|| SEQ.load(SeqCst).min(parked_since));
    let timeout = req.num("timeout_s", 0);
    let t0 = std::time::Instant::now();
    WATCHERS.fetch_add(1, SeqCst);
    crate::timeline::set_frame_watch(true);
    retry_update();
    let mut q = EVENTS.lock().unwrap_or_else(|e| e.into_inner());
    let found = loop {
        if let Some(e) = q.iter().find(|e| e.seq > since && wanted(&on, e.kind)) {
            break Some((e.seq, e.json.clone()));
        }
        if timeout > 0 && t0.elapsed().as_secs() >= timeout {
            break None;
        }
        // the client went away: the watch ends (it counted as a watcher)
        if out.cancelled() {
            break None;
        }
        q = NEW.wait_timeout(q, std::time::Duration::from_millis(500)).unwrap_or_else(|e| e.into_inner()).0;
    };
    drop(q);
    if WATCHERS.fetch_sub(1, SeqCst) == 1 && !crate::AGENT.load(Relaxed) {
        crate::timeline::set_frame_watch(false);
    }
    retry_update();
    if found.is_none() && out.cancelled() {
        return;
    }
    match found {
        Some((seq, json)) => out.line(&format!("{},\"rearm\":\"watch since={}\"}}", &json[..json.len() - 1], seq)),
        None => out.line(&format!("{{\"event\":\"none\",\"waited_s\":{},\"rearm\":\"watch since={}\"}}", timeout, since)),
    }
}

pub(crate) fn cmd_panics(out: &mut Out) {
    let list = PARKED.lock().unwrap_or_else(|e| e.into_inner());
    out.measured("parked panics", "event queue", &[]);
    for p in list.iter() {
        out.line(&p.event);
    }
}
