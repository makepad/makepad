//! Native GPU inspection. Reports come from the HAL ledger, without a Cx mailbox or callback.

use crate::ledger::{Group, Report, ReportItem};
use makepad_remote_core::{json_str, Out, Req};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

pub const COMMANDS: &[(&str, &str, &str)] = &[
    (
        "gpu",
        "",
        "GPU bytes by session, kind and owner, reconciled against the device",
    ),
    (
        "gpu device",
        "",
        "the current HAL backend, device name and whether it is a software device",
    ),
    (
        "gpu top",
        "[by=bytes|owner|site|churn] [n=15]",
        "largest allocations or allocating owners/sites",
    ),
    (
        "gpu idle",
        "[frames=1800] [n=15]",
        "textures unused for this many submitted frames, or never used",
    ),
    ("gpu snap", "<name>", "keep a named HAL ledger snapshot"),
    (
        "hal pump",
        "",
        "each session's pump turns and wake causes, totals and per second since the last call",
    ),
    (
        "hal pace",
        "",
        "the WM-hosted shell's frame pacing: frame asked and not granted, Tick open, Ticks/TickDones/requests and requests sent mid-Tick, per window requested/awaiting/in flight",
    ),
    (
        "hal shell",
        "",
        "the shell backend, WM connection and windows, without asking the shell thread",
    ),
    (
        "hal stats",
        "",
        "each session's frame counters so far: frames, passes, draws, instance rows, binds, set writes, upload / uniform bytes, commands, buffer updates / parts, arenas taken, copy commands / regions, upload barriers, submissions, driver uploads, build / walk / exec / upload ns, GPU frames and ns",
    ),
    (
        "hal lose",
        "",
        "the GPU device is taken for lost, as a driver reset would: every session hears DeviceLost, then DeviceReset on a new device (refused by a backend that cannot replace one)",
    ),
    (
        "gpu diff",
        "<a> <b|now>",
        "byte growth by owner and new/freed handles",
    ),
    (
        "gpu path",
        "<session>:<kind>:<index>:<generation>",
        "allocation owner and creation site",
    ),
];

static SNAPS: Mutex<Vec<(String, Arc<Report>)>> = Mutex::new(Vec::new());

fn key(item: &ReportItem) -> String {
    format!(
        "{}:{}:{}:{}",
        item.session,
        item.kind.name(),
        item.index,
        item.gen
    )
}

fn item(item: &ReportItem, out: &mut Out) {
    out.line(&format!(
        "{{\"id\":{},\"session\":{},\"kind\":{},\"bytes\":{},\"objects\":{},\"owner\":{},\"site\":{},\"created_frame\":{},\"last_used_frame\":{}{}}}",
        json_str(&key(item)), item.session, json_str(item.detail), item.bytes, item.objects, json_str(&item.owner),
        json_str(&item.site), item.created_frame, item.last_used_frame, note(item.note),
    ));
}

/// A row's note (`ledger::NO_SIZE`) as a trailing field, or nothing.
fn note(note: &str) -> String {
    if note.is_empty() { String::new() } else { format!(",\"note\":{}", json_str(note)) }
}

fn groups(groups: &[Group], n: usize, out: &mut Out) {
    for g in groups.iter().take(n) {
        out.line(&format!(
            "{{\"name\":{},\"bytes\":{},\"count\":{}{}}}",
            json_str(&g.key),
            g.bytes,
            g.count,
            note(g.note)
        ));
    }
}

fn fresh(req: &Req) -> Report {
    let idle = req
        .get("frames")
        .and_then(|n| n.parse().ok())
        .unwrap_or(1800);
    crate::Hal::global().report_all(idle)
}

fn gpu(out: &mut Out) {
    use crate::{backend_id, device_kind};
    let Some(info) = crate::Hal::global().backend_info() else {
        return out.err("GPU backend is not initialized");
    };
    let backend = match info.backend {
        backend_id::METAL => "metal",
        backend_id::VULKAN => "vulkan",
        backend_id::D3D11 => "d3d11",
        backend_id::GL => "gl",
        backend_id::NVCHANNEL => "nvchannel",
        backend_id::MALI => "mali",
        backend_id::AMD => "amd",
        backend_id::INTEL => "intel",
        backend_id::AGX => "agx",
        backend_id::HEADLESS => "headless",
        backend_id::NONE => "none",
        _ => "unknown",
    };
    out.line(&format!(
        "{{\"backend\":{},\"device\":{},\"software\":{}}}",
        json_str(backend), json_str(&info.device_name()), info.device_kind == device_kind::SOFTWARE
    ));
}

/// `hal lose`: what a driver reset does to every session (tests of the recovery path).
fn lose(out: &mut Out) {
    let Some(info) = crate::Hal::global().backend_info() else {
        return out.err("GPU backend is not initialized");
    };
    if info.flags & crate::info_flags::DEVICE_RESET == 0 {
        return out.err("this backend cannot replace a lost device");
    }
    crate::Hal::global().simulate_device_loss();
    out.line("{\"lost\":true}");
}

/// True when this is a GPU or HAL command. The endpoint thread reads the native ledger directly.
#[relax_api::relax_api(loader = "the loader serves the GPU and HAL inspect commands in its host: JIT code answers its UI commands only")]
pub fn dispatch(req: &Req, out: &mut Out) -> bool {
    if crate::framecap::dispatch(req, out) {
        return true;
    }
    if matches!(req.cmd.as_str(), "gpu" | "hal") && req.pos.first().map(String::as_str) != Some("prof") {
        let words = std::iter::once(req.cmd.as_str()).chain(req.pos.first().map(String::as_str)).collect::<Vec<_>>().join(" ");
        if let Some(params) = makepad_remote_core::params::inspect(&words) {
            if let Err(e) = req.validate_params(params) { out.err(&e); return true; }
        }
    }
    if req.cmd == "hal" {
        match req.pos.first().map(String::as_str) {
            Some("pump") => pump(out),
            Some("pace") => pace(out),
            Some("shell") => out.line(&crate::backend::shell::line()),
            Some("stats") => stats(out),
            Some("lose") => lose(out),
            _ => out.err("hal pump|pace|shell|stats|lose"),
        }
        return true;
    }
    if req.cmd != "gpu" {
        return false;
    }
    if crate::gpu_prof::dispatch(req, out) {
        return true;
    }
    let sub = req.pos.first().map(String::as_str).unwrap_or("");
    if sub == "device" {
        gpu(out);
        return true;
    }
    if sub == "diff" {
        diff(req, out);
        return true;
    }
    let mut snap = fresh(req);
    let n = req.get("n").and_then(|n| n.parse().ok()).unwrap_or(15);
    match sub {
        "" => {
            let opt = |b: Option<u64>| b.map_or_else(|| "null".into(), |b| b.to_string());
            // what a counter holds beyond the ledger (negative: the ledger counts more)
            let signed = |b: Option<u64>, ledger: u64| b.map_or_else(|| "null".into(), |b| (b as i128 - ledger as i128).to_string());
            out.line(&format!(
                "{{\"ledger_bytes\":{},\"device_bytes\":{},\"device_gap\":{},\"os_graphics_bytes\":{},\"os_gap\":{},\"items\":{}}}",
                snap.total_bytes,
                opt(snap.device_allocated),
                signed(snap.device_allocated, snap.total_bytes),
                opt(snap.os_graphics),
                signed(snap.os_graphics, snap.total_bytes),
                snap.items.len()
            ));
            for session in &snap.by_session {
                out.line(&format!(
                    "{{\"session\":{},\"frame\":{},\"ledger_bytes\":{},\"items\":{}}}",
                    session.session, session.frame, session.bytes, session.count
                ));
            }
            groups(&snap.by_kind, usize::MAX, out);
            groups(&snap.by_owner, usize::MAX, out);
        }
        "top" => match req.get("by").unwrap_or("bytes") {
            "bytes" => {
                for i in snap.items.iter().take(n) {
                    item(i, out);
                }
            }
            "owner" => groups(&snap.by_owner, n, out),
            "site" => groups(&snap.by_site, n, out),
            "churn" => {
                let mut sites: HashMap<&str, (u64, u64)> = HashMap::new();
                for (site, count, bytes) in &snap.churn {
                    let totals = sites.entry(site).or_default();
                    totals.0 += count;
                    totals.1 += bytes;
                }
                let mut sites: Vec<_> = sites.into_iter().collect();
                sites.sort_by_key(|(_, (_, bytes))| std::cmp::Reverse(*bytes));
                for (site, (count, bytes)) in sites.into_iter().take(n) {
                    out.line(&format!(
                        "{{\"site\":{},\"handles_created\":{},\"bytes_created\":{}}}",
                        json_str(site),
                        count,
                        bytes
                    ));
                }
            }
            _ => out.err("gpu top: by=bytes|owner|site|churn"),
        },
        "idle" => {
            snap.idle.sort_by(|a, b| b.bytes.cmp(&a.bytes).then(a.session.cmp(&b.session)).then(a.index.cmp(&b.index)));
            for i in snap.idle.iter().take(n) {
                item(i, out);
            }
        }
        "path" => match req
            .pos
            .get(1)
            .and_then(|id| snap.items.iter().find(|i| key(i) == *id))
        {
            Some(i) => item(i, out),
            None => out.err("gpu path: allocation not found (use an id from gpu top)"),
        },
        "snap" => {
            let Some(name) = req.pos.get(1) else {
                out.err("gpu snap <name>");
                return true;
            };
            let mut snaps = SNAPS.lock().unwrap_or_else(|e| e.into_inner());
            snaps.retain(|(n, _)| n != name);
            out.line(&format!(
                "{{\"snap\":{},\"ledger_bytes\":{}}}",
                json_str(name),
                snap.total_bytes
            ));
            snaps.push((name.clone(), Arc::new(snap)));
        }
        _ => out.err("gpu | gpu memory | gpu top | gpu idle | gpu snap | gpu diff | gpu path | gpu prof start|stop|status|frames|frame|lanes|top|util|diff"),
    }
    true
}

fn diff(req: &Req, out: &mut Out) {
    let (Some(a), Some(b)) = (req.pos.get(1), req.pos.get(2)) else {
        out.err("gpu diff <a> <b|now>");
        return;
    };
    let lookup = |name: &str| {
        SNAPS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, s)| s.clone())
    };
    let Some(a) = lookup(a) else {
        out.err("first snapshot not found");
        return;
    };
    let b = if b == "now" {
        Some(Arc::new(fresh(req)))
    } else {
        lookup(b)
    };
    let Some(b) = b else {
        out.err("second snapshot not found");
        return;
    };
    let mut growth: HashMap<&str, i128> = HashMap::new();
    for g in &a.by_owner {
        *growth.entry(&g.key).or_default() -= g.bytes as i128;
    }
    for g in &b.by_owner {
        *growth.entry(&g.key).or_default() += g.bytes as i128;
    }
    let mut growth: Vec<_> = growth.into_iter().filter(|(_, b)| *b != 0).collect();
    growth.sort_by_key(|(_, b)| std::cmp::Reverse(*b));
    for (owner, bytes) in growth {
        out.line(&format!(
            "{{\"owner\":{},\"growth_bytes\":{}}}",
            json_str(owner),
            bytes
        ));
    }
    let before: HashMap<_, _> = a.items.iter().map(|i| (key(i), i)).collect();
    let after: HashMap<_, _> = b.items.iter().map(|i| (key(i), i)).collect();
    for (id, i) in &after {
        if !before.contains_key(id) {
            out.line(&format!(
                "{{\"new\":{},\"bytes\":{}}}",
                json_str(id),
                i.bytes
            ));
        }
    }
    for (id, i) in &before {
        if !after.contains_key(id) {
            out.line(&format!(
                "{{\"freed\":{},\"bytes\":{}}}",
                json_str(id),
                i.bytes
            ));
        }
    }
}

/// The last `hal pump` answer, for the rates of the next one.
static PUMP_LAST: Mutex<Option<(std::time::Instant, Vec<(u32, crate::PumpCounts)>)>> = Mutex::new(None);

fn pace(out: &mut Out) {
    #[cfg(all(target_os = "linux", not(makepad_os)))]
    {
        let lines = crate::backend::linux::wm::pace_lines();
        if !lines.is_empty() {
            for line in lines { out.line(&line); }
            return;
        }
    }
    out.line("{\"pace\":\"no WM-hosted window in this process\"}");
}

fn stats(out: &mut Out) {
    let counts = crate::Hal::global().with_world(|w| {
        w.session_ids().into_iter().filter_map(|id| w.session(id).map(|s| (id, s.stats))).collect::<Vec<_>>()
    });
    for (id, s) in counts {
        out.line(&format!(
            "{{\"session\":{},\"frames\":{},\"passes\":{},\"draws\":{},\"instance_rows\":{},\"skipped_draws\":{},\
             \"binds\":{},\"set_writes\":{},\"upload_bytes\":{},\"uniform_bytes\":{},\"commands\":{},\"buffer_updates\":{},\"buffer_parts\":{},\
             \"arenas_taken\":{},\"copy_cmds\":{},\"copy_regions\":{},\"upload_barriers\":{},\"submissions\":{},\"driver_uploads\":{},\
             \"build_ns\":{},\"walk_ns\":{},\"exec_ns\":{},\"upload_ns\":{},\"buffer_creates\":{},\"staged_bytes\":{},\"arena_creates\":{},\"gpu_frames\":{},\"gpu_ns_total\":{}}}",
            id, s.frames, s.passes, s.draws, s.instance_rows, s.skipped_draws,
            s.binds, s.set_writes, s.upload_bytes, s.uniform_bytes, s.commands, s.buffer_updates, s.buffer_parts,
            s.arenas_taken, s.copy_cmds, s.copy_regions, s.upload_barriers, s.submissions, s.driver_uploads,
            s.build_ns, s.walk_ns, s.exec_ns, s.upload_ns, s.buffer_creates, s.staged_bytes, s.arena_creates, s.gpu_frames, s.gpu_ns_total,
        ));
    }
}

fn pump(out: &mut Out) {
    let now = std::time::Instant::now();
    let counts = crate::Hal::global().pump_counts();
    let mut last = PUMP_LAST.lock().unwrap_or_else(|e| e.into_inner());
    let before = last.take();
    for (sid, c) in &counts {
        let rates = before.as_ref().and_then(|(t, prev)| {
            let secs = now.duration_since(*t).as_secs_f64();
            let p = prev.iter().find(|(id, _)| id == sid).map(|(_, p)| *p).unwrap_or_default();
            (secs > 0.0).then(|| format!(
                ",\"secs\":{:.2},\"turns_per_s\":{:.1},\"calls_per_s\":{:.1},\"event_per_s\":{:.1},\"wake_per_s\":{:.1},\"all_per_s\":{:.1},\"timeout_per_s\":{:.1}",
                secs,
                (c.turns - p.turns) as f64 / secs,
                (c.calls - p.calls) as f64 / secs,
                (c.by_event - p.by_event) as f64 / secs,
                (c.by_wake - p.by_wake) as f64 / secs,
                (c.by_all - p.by_all) as f64 / secs,
                (c.by_timeout - p.by_timeout) as f64 / secs,
            ))
        });
        out.line(&format!(
            "{{\"session\":{},\"calls\":{},\"turns\":{},\"delivered\":{},\"by_event\":{},\"by_wake\":{},\"by_all\":{},\"by_timeout\":{}{}}}",
            sid, c.calls, c.turns, c.delivered, c.by_event, c.by_wake, c.by_all, c.by_timeout,
            rates.unwrap_or_default(),
        ));
    }
    *last = Some((now, counts));
}

/// (`hal::end_run`) The named reports and pump counts of the ended run.
pub(crate) fn end_run() {
    let snaps = std::mem::take(&mut *SNAPS.lock().unwrap_or_else(|e| e.into_inner()));
    drop(snaps);
    *PUMP_LAST.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

#[cfg(test)]
mod parameter_tests {
    use super::*;

    fn run(line: &str) -> String {
        let mut bytes = Vec::new();
        assert!(dispatch(&Req::parse(line), &mut Out::new(&mut bytes)));
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn gpu_rejects_unknown_parameters() {
        let error = run("gpu top count=0");
        assert!(error.contains("unknown parameter \\\"count\\\"") && error.contains("known: by, n"), "{error}");
        let ok = run("gpu top by=bytes n=0");
        assert!(!ok.contains("\"err\""), "{ok}");
        assert!(run("gpu device n=1").contains("unknown parameter"));
    }

    #[test]
    fn hal_rejects_unknown_parameters() {
        assert!(run("hal pace timeout=1").contains("unknown parameter"));
        let ok = run("hal pace");
        assert!(!ok.contains("\"err\""), "{ok}");
    }

    #[test]
    fn cap_rejects_unknown_parameters() {
        let error = run("cap grab timeout_ms=1");
        assert!(error.contains("unknown parameter") && error.contains("timeout,"), "{error}");
        let ok = run("cap list");
        assert!(!ok.contains("\"err\""), "{ok}");
        assert!(run("cap tex X0 mip=1").contains("unknown parameter"));
    }

    #[test]
    fn gpu_prof_rejects_unknown_parameters() {
        let error = run("gpu prof start seconds=1");
        assert!(error.contains("unknown parameter") && error.contains("known: s, split"), "{error}");
        let ok = run("gpu prof status as=md");
        assert!(!ok.contains("\"err\""), "{ok}");
        assert!(run("gpu prof frames split=1").contains("unknown parameter"));
    }
}
