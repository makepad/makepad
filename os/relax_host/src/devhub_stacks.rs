//! Stack captures for one MakepadOS domain, using the PAL's thread ids.

#![forbid(unsafe_code)]

use makepad_os_core::abi::{
    PalThreadStat, PAL_CORE_CLASS_HARD_RT, PAL_THREAD_BLOCKED, PAL_THREAD_EXITING,
    PAL_THREAD_RUNNABLE, PAL_THREAD_RUNNING,
};
use relax_compiler::inspect::{self, events::Parked, json_str, threads::Raw, Out, Req};
use std::sync::atomic::Ordering;
use std::sync::Arc;

struct Stack {
    source: &'static str,
    pcs: Vec<u64>,
    err: Option<&'static str>,
    stop: Option<&'static str>,
}

impl Stack {
    fn unavailable(reason: &'static str) -> Self {
        Self { source: "unavailable", pcs: Vec::new(), err: Some(reason), stop: None }
    }
}

/// A timer sample has no timestamp. Discard earlier samples before attempting the
/// live walk, so any fallback PC was observed during this request. A sampled FP
/// is never safe to walk after the thread has resumed.
fn live(
    capture: impl FnOnce() -> Result<Raw, &'static str>,
    mut drain: impl FnMut(&mut [[u64; 2]]) -> usize,
) -> Stack {
    // The full x86 scheduler SampleRing. The ARM PAL currently returns zero.
    let mut samples = [[0; 2]; 64];
    drain(&mut samples);
    match capture() {
        Ok(raw) => Stack { source: "signal", pcs: raw.frames().to_vec(), err: None, stop: raw.stop },
        Err(reason) => {
            let n = drain(&mut samples).min(samples.len());
            let Some(&[pc, _]) = samples[..n].iter().rev().find(|s| s[0] != 0) else {
                return Stack::unavailable(reason);
            };
            Stack { source: "timer", pcs: vec![pc], err: Some(reason), stop: Some("timer sample has only a PC") }
        }
    }
}

fn select<'a>(owned: &[u64], main: Option<u64>, stats: &'a [PalThreadStat], req: &Req) -> Vec<&'a PalThreadStat> {
    let sel = req.get("thread").or_else(|| req.pos.first().map(String::as_str)).unwrap_or("all");
    let tid = sel.parse::<u64>().ok().or_else(|| inspect::tid_of(sel));
    let label = sel.strip_prefix('T').is_some_and(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit()));
    stats.iter().filter(|t| t.tid != 0 && owned.contains(&t.tid) && match sel {
        "all" | "" => true,
        "main" => main == Some(t.tid),
        "owner" => relax_compiler::owner::owner_tid() == t.tid,
        _ if tid.is_some() || label => tid == Some(t.tid),
        _ => t.name_bytes().starts_with(sel.as_bytes()),
    }).collect()
}

fn stack(
    domain: u32, t: &PalThreadStat, parked: &[Arc<Parked>], capture: impl FnOnce() -> Stack,
) -> Stack {
    if let Some(p) = parked.iter().rev().find(|p| p.domain == Some(domain) && p.os_id == t.tid
        && p.decision.load(Ordering::Acquire) == 0 && !p.frames.is_empty()) {
        // The panic/fault collector saves lookup PCs. symbolise expects the first
        // PC as-is and a return address for each subsequent frame.
        let pcs = p.frames.iter().enumerate().map(|(i, &pc)| if i == 0 { pc } else { pc.wrapping_add(1) }).collect();
        return Stack { source: "parked", pcs, err: None, stop: None };
    }
    if t.is_rt != 0 || t.core_class == PAL_CORE_CLASS_HARD_RT { return Stack::unavailable("real-time thread"); }
    if t.state == PAL_THREAD_EXITING { return Stack::unavailable("thread exiting"); }
    if t.tid == inspect::threads::self_os_id() || t.name_bytes().starts_with(b"run-inspect")
        || t.name_bytes().starts_with(b"makepad-remote") {
        return Stack::unavailable("inspect thread");
    }
    capture()
}

fn write_stacks(mut rows: Vec<(&PalThreadStat, Stack)>, req: &Req, out: &mut Out, mut partial: Vec<String>) {
    rows.sort_by_key(|(_, s)| (s.source != "parked", s.err.is_some()));
    let depth = req.num("depth", 12) as usize;
    let pcs: Vec<_> = rows.iter_mut().map(|(_, s)| {
        if s.pcs.len() > depth { s.pcs.truncate(depth); s.stop = None; }
        std::mem::take(&mut s.pcs)
    }).collect();
    let frames = inspect::symbolise(&pcs, &mut partial);
    out.measured(&format!("stacks of {} thread(s)", rows.len()), "MakepadOS", &partial);
    for ((t, s), frames) in rows.into_iter().zip(frames) {
        let state = match t.state {
            PAL_THREAD_RUNNING => "running",
            PAL_THREAD_RUNNABLE => "runnable",
            PAL_THREAD_BLOCKED => "waiting",
            PAL_THREAD_EXITING => "exiting",
            _ => "unknown",
        };
        let name = json_str(&format!("{} ({})", String::from_utf8_lossy(t.name_bytes()), inspect::tid_label(t.tid)));
        let frames = frames.iter().map(inspect::frame_json).collect::<Vec<_>>().join(",");
        let err = s.err.map(|e| format!(",\"err\":{}", json_str(e))).unwrap_or_default();
        let stop = s.stop.map(|e| format!(",\"stops\":{}", json_str(e))).unwrap_or_default();
        out.line(&format!("{{\"threads\":[{name}],\"tid\":{},\"state\":\"{state}\",\"source\":\"{}\",\"frames\":[{frames}]{err}{stop}}}", t.tid, s.source));
    }
}

#[cfg(not(test))]
pub(super) fn report(
    pal: &makepad_os_core::abi::KernelPalTable, d: &relax_compiler::domain::DomainInfo, lease: bool,
    stats: &[PalThreadStat], req: &Req, out: &mut Out,
) {
    use relax_compiler::domain;
    let selected = select(&d.thread_tids, domain::main_tid(d.id), stats, req);
    if selected.is_empty() { return out.err("no matching PAL thread in this domain") }
    let mut read = || {
        let mut partial = Vec::new();
        let mut rows = Vec::with_capacity(selected.len());
        {
            let guard = inspect::capture::lock("stacks", 2000).ok();
            let Some(active) = domain::info(d.id).filter(|now| now.base == d.base) else { return out.err("domain ended") };
            let skip = inspect::SERVER_TIDS.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let parked = match inspect::events::PARKED.try_lock() {
                Ok(list) => list.iter().filter(|p| p.domain == Some(d.id)).cloned().collect::<Vec<_>>(),
                Err(_) => { partial.push("parked frames busy".into()); Vec::new() }
            };
            for &t in &selected {
                if !active.thread_tids.contains(&t.tid) { continue; }
                let result = stack(d.id, t, &parked, || {
                    if guard.is_none() { return Stack::unavailable("stack capture busy") }
                    if skip.contains(&t.tid) { return Stack::unavailable("inspect thread") }
                    live(
                        || inspect::threads::capture_makepados(t.tid),
                        |samples| (pal.sample_drain)(t.tid, samples.as_mut_ptr(), samples.len()),
                    )
                });
                rows.push((t, result));
            }
        }
        // No thread is stopped while the owner resolves names. A host callback
        // can leave this domain during capture, so check ownership again.
        let Some(now) = domain::info(d.id).filter(|now| now.base == d.base) else { return out.err("domain ended") };
        rows.retain(|(t, _)| now.thread_tids.contains(&t.tid));
        if rows.len() != selected.len() { partial.push("thread left the domain during capture".into()); }
        write_stacks(rows, req, out, partial);
    };
    if lease {
        if domain::with_lease(d.id, read).is_none() { out.err("lease ended during capture"); }
    } else {
        read();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stat(tid: u64, name: &str) -> PalThreadStat {
        let mut row = PalThreadStat { tid, ..Default::default() };
        row.set_name(name.as_bytes());
        row
    }

    #[test]
    fn only_domain_threads_can_match_a_stack_request() {
        let stats = [stat(17, "worker"), stat(18, "worker"), stat(19, "app")];
        let selected = |line: &str| select(&[18, 19], Some(19), &stats, &Req::parse(line))
            .into_iter().map(|t| t.tid).collect::<Vec<_>>();
        assert_eq!(selected("stacks"), [18, 19]);
        assert_eq!(selected("stacks thread=main"), [19]);
        assert_eq!(selected("stacks work"), [18]);
        assert_eq!(selected("stacks thread=18"), [18]);
        assert_eq!(selected(&format!("stacks thread={}", inspect::tid_label(18))), [18]);
        assert!(selected("stacks thread=17").is_empty());
        assert!(selected(&format!("stacks thread={}", inspect::tid_label(17))).is_empty());
        assert!(select(&[18], None, &[stat(18, "T0")], &Req::parse("stacks thread=T0")).is_empty());
        let mut row = stat(20, "audio");
        row.is_rt = 1;
        assert_eq!(stack(3, &row, &[], || panic!("interrupted an RT thread")).err, Some("real-time thread"));
        row.is_rt = 0;
        row.state = PAL_THREAD_EXITING;
        assert!(stack(3, &row, &[], || panic!("interrupted an exiting thread")).pcs.is_empty());
    }

    #[test]
    fn parked_frames_match_both_domain_and_tid_and_round_trip_lookup_pcs() {
        let park = |domain, tid, pc, decision| Arc::new(Parked {
            id: 1, seq: 1, os_id: tid, domain: Some(domain), decision: std::sync::atomic::AtomicU32::new(decision),
            words: Default::default(), event: "{}".into(), what: Default::default(),
            frames: vec![pc, pc + 1, pc + 2], regs: Vec::new(), kind: inspect::events::ParkKind::Stale,
        });
        let row = stat(34, "worker \"A\"");
        let parked = [park(3, 34, 20, 0), park(3, 34, 30, 1), park(4, 34, 40, 0), park(3, 35, 50, 0)];
        let captured = stack(3, &row, &parked, || panic!("should use the saved frames"));
        assert_eq!(captured.pcs, [20, 22, 23]);
        let mut reply = Vec::new();
        write_stacks(vec![(&row, captured)], &Req::parse("stacks depth=2"), &mut Out::new(&mut reply), vec![]);
        let reply = String::from_utf8(reply).unwrap();
        assert!(reply.contains(r#""source":"parked""#) && reply.contains(r#"worker \"A\""#));
        assert_eq!(reply.matches(r#""fn":"#).count(), 2);
        assert!(!reply.contains(r#""err":"#));
    }

    #[test]
    fn timer_fallback_never_treats_the_sample_history_as_a_stack() {
        let mut calls = 0;
        let failed = || Err("no signal reply");
        let captured = live(failed, |buf| {
            calls += 1;
            buf[0] = [10, 11];
            if calls == 1 { return 1 }
            buf[1] = [40, 41];
            2
        });
        assert_eq!(calls, 2);
        assert_eq!(captured.source, "timer");
        assert_eq!(captured.pcs, [40]);
        assert_eq!(captured.err, Some("no signal reply"));
        let mut first = true;
        let missing = live(failed, |buf| {
            buf[0] = [90, 91];
            usize::from(std::mem::take(&mut first))
        });
        assert!(missing.pcs.is_empty());
        assert_eq!(missing.source, "unavailable");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn capture_resumes_the_worker_before_returning() {
        let _guard = inspect::capture::lock("stacks", 2000).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            tx.send(inspect::threads::self_os_id()).unwrap();
            std::thread::park();
        });
        let tid = rx.recv().unwrap();
        let result = inspect::threads::capture_makepados(tid);
        let held = inspect::threads::is_held(tid);
        worker.thread().unpark();
        worker.join().unwrap();
        let raw = result.unwrap();
        assert_ne!(raw.frames()[0], 0);
        assert_ne!(raw.sp, 0);
        assert!(!held);
        assert!(!inspect::threads::is_held(tid));
        assert!(inspect::threads::capture_makepados(inspect::threads::self_os_id()).is_err());
    }
}
