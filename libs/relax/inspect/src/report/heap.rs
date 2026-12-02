//! `heap`: the reports over the tracker's tables (relax_compiler::inspect::heap records them).

use relax_compiler::inspect::heap::*;
use std::sync::atomic::Ordering::{Acquire, Relaxed};
use relax_session::sync::Mutex;
use crate::{json_str, now_ms, Out, Req};

/// (id, live bytes, live samples, alloc bytes, alloc samples, freed bytes, peak) per stack
pub(crate) type Row = (usize, i64, i64, i64, i64, i64, i64);

pub(crate) fn rows(t: &Tables) -> Vec<Row> {
    let n = t.used.load(Acquire);
    (0..n)
        .map(|i| {
            let s = &t.stacks[i];
            (i, s.live_bytes.load(Relaxed), s.live_blocks.load(Relaxed), s.alloc_bytes.load(Relaxed), s.alloc_blocks.load(Relaxed), s.freed_bytes.load(Relaxed), s.peak_bytes.load(Relaxed))
        })
        .collect()
}

/// The live samples whose block lies in one arena (`heap top host=1 zone=burst|compiler|slots|old|new`), per
/// stack: what survives there (a few surviving blocks pin a whole chunk of the burst arena).
pub(crate) fn zone_rows(t: &Tables, zone: &str) -> Vec<Row> {
    let mut r: Vec<Row> = rows(t).into_iter().map(|x| (x.0, 0, 0, x.3, x.4, x.5, x.6)).collect();
    for (k, v) in t.keys.iter().zip(t.vals.iter()) {
        let a = k.load(Relaxed);
        if a <= 2 {
            continue;
        }
        let inside = match zone {
            "burst" => crate::zone_alloc::burst_owns(a as *const u8),
            "compiler" => crate::zone_alloc::compiler_owns(a as *const u8),
            "slots" => crate::zone_alloc::slots_owns(a as *const u8),
            // the compiler arena's chunks from before the last settle rebuild, and those after
            "old" | "cold" => crate::zone_alloc::placement(a as *const u8) == 0,
            "new" => crate::zone_alloc::placement(a as *const u8) == 1,
            _ => crate::zone_alloc::placement(a as *const u8) == 3,
        };
        if !inside {
            continue;
        }
        let v = v.load(Relaxed);
        if zone == "cold" && v & AFTER_MARK != 0 {
            continue;
        }
        if let Some(x) = r.get_mut((v >> 40) as usize) {
            x.1 += (v & WEIGHT) as i64;
            x.2 += 1;
        }
    }
    r
}

pub(crate) static SNAPS: Mutex<Vec<(String, bool, u64, Vec<Row>)>> = Mutex::new(Vec::new());

pub(crate) fn stack_names(t: &Tables, ids: &[usize], partial: &mut Vec<String>) -> Vec<Vec<crate::Frame>> {
    let raw: Vec<Vec<u64>> = ids
        .iter()
        .map(|&i| {
            let s = &t.stacks[i];
            // symbolise wants the first pc exact, the rest return addresses: all are return
            // addresses here
            (0..s.n.load(Relaxed) as usize).map(|k| s.frames[k].load(Relaxed)).enumerate().map(|(k, f)| if k == 0 { f.wrapping_sub(1) } else { f }).collect()
        })
        .collect();
    // the owner may be busy (a cache write): stack names may wait longer than a hang probe
    crate::symbolise_within(&raw, partial, 3000)
}

/// Allocator plumbing, skipped when naming a site: std's allocation paths (Relax's std keeps
/// alloc's types under core::), Rust's global allocator, memstat, and this tracker.
pub(crate) fn plumbing(name: &str) -> bool {
    let n = name.trim_start_matches('<');
    [
        "alloc::", "core::alloc", "core::heap", "std::alloc", "core::ptr::", "core::boxed", "core::vec", "core::string", "core::str", "core::fmt", "core::clone", "core::collections", "std::collections",
        "core::iter", "core::sync", "core::rc", "core::slice", "std::sync", "std::ffi", "core::ffi", "relax_base::memstat", "relax_compiler::inspect::heap", "__rust", "__rdl", "hashbrown::", "<hashbrown",
        "relax_base::zone_alloc", "std::sys::alloc",
    ]
    .iter()
    .any(|p| n.starts_with(p))
}

pub(crate) fn site_json(frames: &[crate::Frame], depth: usize) -> String {
    // the logical frames (an inlined copy's levels, innermost first) with their physical frame:
    // the site is the first logical frame that is not allocator plumbing (an allocation in
    // `format!` inlined into `render_label` is render_label's)
    let logical: Vec<(usize, &str, &str)> = frames
        .iter()
        .enumerate()
        .flat_map(|(i, f)| {
            if f.levels.is_empty() {
                vec![(i, f.name.as_str(), f.at.as_str())]
            } else {
                f.levels.iter().map(|(n, at)| (i, n.as_str(), at.as_str())).collect()
            }
        })
        .collect();
    let skip = logical.iter().position(|l| !plumbing(l.1) && !l.1.starts_with("(inlined")).unwrap_or(0);
    let what = logical.get(..skip).and_then(|v| v.iter().rev().find(|l| !l.1.starts_with("(inlined"))).map(|l| crate::short(l.1, 90)).unwrap_or_default();
    let first = logical.get(skip).map_or(0, |l| l.0);
    let fr: Vec<String> = frames.iter().skip(first).take(depth).map(crate::frame_json).collect();
    let site = logical.get(skip).map(|l| format!("\"site\":{},\"site_at\":{},", json_str(&crate::short(l.1, 140)), json_str(l.2))).unwrap_or_default();
    if what.is_empty() {
        format!("{}\"frames\":[{}]", site, fr.join(","))
    } else {
        format!("{}\"via\":{},\"frames\":[{}]", site, json_str(&what), fr.join(","))
    }
}

pub(crate) fn mbs(v: i64) -> String {
    format!("{:.2}", v as f64 / 1048576.0)
}

pub(crate) fn tag_name(t: &Tables, id: usize) -> &'static str {
    crate::memstat::TAG_NAMES.get(t.stacks[id].tag.load(Relaxed) as usize).copied().unwrap_or("other")
}

/// `heap start [host=1] [rate=65536] [ttl_s=600]` | `heap stop [host=1]` | `heap status` |
/// `heap top [host=1] [by=live|alloc|freed|peak] [n=15] [depth=5] [group=stack|tag] [zone=burst|compiler|slots|old|cold|new|other]` (cold: in old chunks, sampled before the settle rebuild) |
/// `heap snap <name> [host=1]` | `heap diff <a> <b|now>` | `heap path H<id> [host=1]`
pub(crate) fn cmd_heap(req: &Req, out: &mut Out) {
    let host = req.get("host") == Some("1");
    let tr = if host { &HOST } else { &PROGRAM };
    let what = if host { "Relax's own heap (compiler + compiled-in crates)" } else { "program heap" };
    let pre = if host { "R" } else { "H" };
    match req.pos.first().map(String::as_str).unwrap_or("status") {
        "start" => {
            // life=<frames>: lifetime mode (every allocation of the next <frames> UI frames, classified at its free)
            let life = (!host).then(|| req.num("life", 0)).filter(|&f| f > 0);
            let rate = if life.is_some() { 1 } else { req.num("rate", 64 << 10) };
            let ttl = req.num("ttl_s", 600);
            match start_life(host, rate, life) {
                Ok(()) => {
                    tr.off_at_ms.store(now_ms() + ttl * 1000, Relaxed);
                    crate::mem::mark(if host { "heap start host" } else { "heap start" });
                    out.line(&format!("{{\"heap\":\"tracking\",\"of\":{},\"rate_bytes\":{},\"ttl_s\":{},\"more\":[\"heap top\",\"heap snap <name>\",\"heap diff <a> now\",\"heap stop\"]}}", json_str(what), rate, ttl));
                }
                Err(e) => out.err(e),
            }
        }
        "stop" => {
            stop(host);
            out.line("{\"heap\":\"stopped\",\"note\":\"tables kept for top/diff until the next start\"}");
        }
        "status" => {
            for (name, t) in [("program", &PROGRAM), ("host", &HOST)] {
                let live: i64 = t.tables().map_or(0, |x| x.stacks.upto(x.used.load(Acquire)).map(|s| s.live_bytes.load(Relaxed)).sum());
                out.line(&format!(
                    "{{\"heap\":\"{}\",\"tracking\":{},\"rate_bytes\":{},\"since_ms\":{},\"stacks\":{},\"live_mb_est\":{},\"dropped_samples\":{}}}",
                    name,
                    t.on.load(Relaxed),
                    t.tables().map_or(0, |x| x.rate),
                    t.tables().map_or(0, |x| x.started_ms),
                    t.tables().map_or(0, |x| x.used.load(Acquire)),
                    mbs(live),
                    t.dropped.load(Relaxed)
                ));
            }
        }
        "top" => {
            let Some(t) = tr.tables() else {
                out.err(&format!("no {} tracking yet: `heap start{}`", what, if host { " host=1" } else { "" }));
                return;
            };
            let by = req.get("by").unwrap_or("live");
            let n = req.num("n", 15) as usize;
            let depth = req.num("depth", 5) as usize;
            let mut all = match req.get("zone") {
                Some(z) => zone_rows(t, z),
                None => rows(t),
            };
            // `tag=<category>`: the stacks of one compiler category (what `group=tag` sums)
            if let Some(tn) = req.get("tag") {
                all.retain(|x| tag_name(t, x.0) == tn);
            }
            let key = |x: &Row| match by {
                "alloc" => x.3,
                "freed" | "churn" => x.5,
                "peak" => x.6,
                _ => x.1,
            };
            let secs = (now_ms().saturating_sub(t.started_ms) as f64 / 1000.0).max(0.001);
            let mut partial = Vec::new();
            if req.get("group") == Some("tag") {
                out.measured(&format!("{} by compiler category, sampled 1 per {} bytes over {:.1} s (estimates)", what, t.rate, secs), "heap hooks", &partial);
                let mut g: Vec<(&str, i64, i64)> = Vec::new();
                for x in &all {
                    let tn = tag_name(t, x.0);
                    match g.iter_mut().find(|e| e.0 == tn) {
                        Some(e) => {
                            e.1 += key(x);
                            e.2 += x.3;
                        }
                        None => g.push((tn, key(x), x.3)),
                    }
                }
                g.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
                for (tn, v, a) in g.iter().take(n) {
                    out.line(&format!("{{\"category\":{},\"{}_mb\":{},\"alloc_mb\":{}}}", json_str(tn), by, mbs(*v), mbs(*a)));
                }
                return;
            }
            let mut r = all;
            r.sort_unstable_by(|a, b| key(b).cmp(&key(a)).then(a.0.cmp(&b.0)));
            // the totals, and what the cut leaves out
            let (tl, ta) = r.iter().fold((0i64, 0i64), |s, x| (s.0 + x.1 as i64, s.1 + x.3 as i64));
            let (rl, ra) = r.iter().skip(n).fold((0i64, 0i64), |s, x| (s.0 + x.1 as i64, s.1 + x.3 as i64));
            let rest = format!("{{\"sites\":{},\"total_live_mb\":{},\"total_alloc_mb\":{},\"window_s\":{:.1},\"not_shown\":{},\"not_shown_live_mb\":{},\"not_shown_alloc_mb\":{}}}", r.len(), mbs(tl), mbs(ta), secs, r.len().saturating_sub(n), mbs(rl), mbs(ra));
            r.truncate(n);
            let ids: Vec<usize> = r.iter().map(|x| x.0).collect();
            let names = stack_names(t, &ids, &mut partial);
            out.measured(&format!("{} by allocation stack, sampled 1 per {} bytes over {:.1} s (estimates)", what, t.rate, secs), "heap hooks", &partial);
            for (k, x) in r.iter().enumerate() {
                let tag = if host { format!(",\"category\":{}", json_str(tag_name(t, x.0))) } else { String::new() };
                out.line(&format!(
                    "{{\"id\":\"{}{}\",\"live_mb\":{},\"live_samples\":{},\"alloc_mb\":{},\"alloc_mb_per_s\":{:.2},\"freed_mb\":{}{},{}}}",
                    pre,
                    x.0,
                    mbs(x.1),
                    x.2,
                    mbs(x.3),
                    x.3 as f64 / 1048576.0 / secs,
                    mbs(x.5),
                    tag,
                    site_json(&names[k], depth)
                ));
            }
            out.line(&rest);
        }
        "snap" => {
            let Some(t) = tr.tables() else {
                out.err("no heap tracking yet: `heap start`");
                return;
            };
            let name = req.pos.get(1).cloned().unwrap_or_else(|| format!("h{}", now_ms()));
            let mut s = SNAPS.lock().unwrap_or_else(|e| e.into_inner());
            s.retain(|x| !(x.0 == name && x.1 == host));
            if s.len() >= 16 {
                s.remove(0);
            }
            s.push((name.clone(), host, now_ms(), rows(t)));
            crate::mem::mark(&format!("heap snap {}", name));
            out.line(&format!("{{\"heap_snap\":{},\"of\":{},\"stacks\":{}}}", json_str(&name), json_str(what), t.used.load(Acquire)));
        }
        "frame" | "rate" => {
            // allocation per frame: the tracked stacks' allocations over a window / the UI frames in it
            let Some(t) = tr.tables() else {
                out.err(&format!("no {} tracking: `heap start rate=4096` first (byte sampling: a smaller rate sees more small blocks)", what));
                return;
            };
            let secs = req.get("s").and_then(|v| v.parse::<f64>().ok()).unwrap_or(2.0).clamp(0.2, 30.0);
            let n = req.num("n", 12) as usize;
            let a = rows(t);
            let f0 = crate::timeline::FRAMES.load(Relaxed);
            let t0 = std::time::Instant::now();
            let gone = out.gone();
            while t0.elapsed().as_secs_f64() < secs && !gone() {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            let took = t0.elapsed().as_secs_f64();
            let b = rows(t);
            let frames = crate::timeline::FRAMES.load(Relaxed).saturating_sub(f0);
            let mut d: Vec<(usize, i64, i64)> = b.iter().map(|x| {
                let (bytes0, blocks0) = a.get(x.0).map_or((0, 0), |y| (y.3, y.4));
                (x.0, x.3 - bytes0, x.4 - blocks0)
            }).filter(|x| x.2 > 0).collect();
            d.sort_unstable_by(|x, y| y.2.cmp(&x.2).then(x.0.cmp(&y.0)));
            let (tb, tn): (i64, i64) = d.iter().fold((0, 0), |s, x| (s.0 + x.1, s.1 + x.2));
            let per = |v: i64| if frames > 0 { format!("{:.1}", v as f64 / frames as f64) } else { "-".into() };
            out.line(&format!(
                "{} allocations ({:.1} KB) in {:.1} s, {} frames: {} allocs/frame, {:.0} allocs/s (estimates from 1-in-{}-bytes sampling)",
                tn, tb as f64 / 1024.0, took, frames, per(tn), tn as f64 / took.max(0.01), t.rate
            ));
            let ids: Vec<usize> = d.iter().take(n).map(|x| x.0).collect();
            let mut partial = Vec::new();
            let names = stack_names(t, &ids, &mut partial);
            out.line("");
            out.line("| site | allocs/frame | KB/frame | allocs/s | stack |");
            out.line("|---|---:|---:|---:|---|");
            for (k, x) in d.iter().take(n).enumerate() {
                let fr = names.get(k).cloned().unwrap_or_default();
                let site = fr.iter().find(|f| !plumbing(&f.name)).map(|f| format!("{} {}", crate::short(&f.name, 70), f.at)).unwrap_or_else(|| "?".into());
                let path: Vec<String> = fr.iter().filter(|f| !plumbing(&f.name)).take(3).map(|f| crate::short(&crate::asm_plain(&f.name), 40)).collect();
                out.line(&format!(
                    "| H{} {} | {} | {} | {:.0} | {} |",
                    x.0,
                    site.replace('|', "/"),
                    per(x.2),
                    if frames > 0 { format!("{:.2}", x.1 as f64 / 1024.0 / frames as f64) } else { "-".into() },
                    x.2 as f64 / took.max(0.01),
                    path.join(" < ").replace('|', "/")
                ));
            }
            if d.len() > n {
                out.line(&format!("+{} more sites", d.len() - n));
            }
            if frames == 0 {
                out.line("note: no UI frames in the window (not a makepad UI app, or nothing redrew): per-second rates only");
            }
            for p in partial {
                out.line(&format!("note: {}", p));
            }
            out.line("more: path H<n>  heap snap a; heap diff a now (leak candidates)  memory (fragmentation: malloc in use vs held free)");
        }
        "life" => {
            // lifetime mode's answer (STACKALLOC.MEASURE): per allocating stack, how its blocks died
            let Some(t) = PROGRAM.tables().filter(|t| t.sites.is_some()) else {
                out.err("no lifetime tracking: `heap start life=<frames>` first");
                return;
            };
            let sites = t.sites.as_ref().unwrap();
            let used = t.used.load(Acquire);
            let frames = crate::timeline::FRAMES.load(Relaxed).wrapping_sub(t.start_frame).min(t.frame_limit).max(1);
            // (the stacks past the first LIFE_SITES ids have no lifetime classes)
            let mut ids: Vec<usize> = (0..used.min(sites.len())).filter(|&i| t.stacks[i].alloc_blocks.load(Relaxed) > 0).collect();
            ids.sort_unstable_by_key(|&i| (std::cmp::Reverse(t.stacks[i].alloc_blocks.load(Relaxed)), i));
            let n = (req.num("n", 400) as usize).min(ids.len());
            let mut partial = Vec::new();
            let names = crate::symbolise_within(
                &ids[..n].iter().map(|&i| {
                    let s = &t.stacks[i];
                    (0..s.n.load(Relaxed) as usize).map(|k| s.frames[k].load(Relaxed)).enumerate().map(|(k, f)| if k == 0 { f.wrapping_sub(1) } else { f }).collect()
                }).collect::<Vec<Vec<u64>>>(),
                &mut partial,
                req.num("ms", 20000),
            );
            // relative classes: 0 local to the site's frame, 1 returned to its caller, 2 to a caller further up,
            // 3 freed elsewhere in the same UI frame, 4 in a later UI frame, 5 still live
            let mut tot = [0u64; 6];
            let mut tot_hist = [[0u64; LIFE_BUCKETS]; 6];
            let (mut tfit, mut tover, mut treal, mut talloc) = (0u64, 0u64, 0u64, 0u64);
            let mut lines = Vec::new();
            for (j, &id) in ids.iter().enumerate() {
                let st = &t.stacks[id];
                let sl = &sites[id];
                // physical frames of allocator plumbing above the site (its frame index)
                let (k, site) = match names.get(j).filter(|_| j < n) {
                    Some(fr) => {
                        let k = fr.iter().position(|f| {
                            if f.levels.is_empty() { !plumbing(&f.name) } else { f.levels.iter().any(|(nm, _)| !plumbing(nm) && !nm.starts_with("(inlined")) }
                        }).unwrap_or(0);
                        (k, site_json(fr, 4))
                    }
                    None => (0, String::from("\"frames\":[]")),
                };
                let mut rel = [0u64; 6];
                let mut hist = [[0u64; LIFE_BUCKETS]; 6];
                for c in 0..LIFE_CLASSES {
                    let r = if c < LIFE_FRAMES { (c.saturating_sub(k)).min(2) } else { c - LIFE_FRAMES + 3 };
                    rel[r] += sl.class[c].load(Relaxed);
                    for b in 0..LIFE_BUCKETS {
                        hist[r][b] += sl.hist[c][b].load(Relaxed) as u64;
                    }
                }
                rel[5] = st.live_blocks.load(Relaxed).max(0) as u64;
                let allocs = st.alloc_blocks.load(Relaxed).max(0) as u64;
                talloc += allocs;
                for r in 0..6 {
                    tot[r] += rel[r];
                    for b in 0..LIFE_BUCKETS {
                        tot_hist[r][b] += hist[r][b];
                    }
                }
                let (fit, over, re) = (sl.fit.load(Relaxed), sl.over.load(Relaxed), sl.reallocs.load(Relaxed));
                tfit += fit;
                tover += over;
                treal += re;
                if j < n {
                    let h = |r: usize| hist[r].iter().map(|v| v.to_string()).collect::<Vec<_>>().join(" ");
                    lines.push(format!(
                        "{{\"id\":\"H{}\",\"allocs\":{},\"per_frame\":{:.2},\"k\":{},\"local\":{},\"ret1\":{},\"ret2p\":{},\"esc_same_frame\":{},\"esc_later\":{},\"live\":{},\"reallocs\":{},\"bytes\":{},\"guess\":{},\"fit\":{},\"over\":{},\"same_body\":{},\"size_min\":{},\"size_max\":{},\"hist_local\":\"{}\",\"hist_ret1\":\"{}\",\"hist_ret2p\":\"{}\",\"hist_esc_same\":\"{}\",\"hist_esc_later\":\"{}\",{}}}",
                        id, allocs, allocs as f64 / frames as f64, k, rel[0], rel[1], rel[2], rel[3], rel[4], rel[5], re, sl.bytes.load(Relaxed), sl.guess.load(Relaxed), fit, over, sl.same_body.load(Relaxed), sl.size_min.load(Relaxed).min(sl.size_max.load(Relaxed)), sl.size_max.load(Relaxed), h(0), h(1), h(2), h(3), h(4), site
                    ));
                }
            }
            out.measured(&format!("program allocations of {} UI frames, every block, by how it died", frames), "heap hooks (lifetime mode)", &partial);
            let th = |r: usize| tot_hist[r].iter().map(|v| v.to_string()).collect::<Vec<_>>().join(" ");
            out.line(&format!(
                "{{\"life_frames\":{},\"allocs\":{},\"per_frame\":{:.1},\"sites\":{},\"local\":{},\"ret1\":{},\"ret2p\":{},\"esc_same_frame\":{},\"esc_later\":{},\"live\":{},\"reallocs\":{},\"fit\":{},\"over\":{},\"dropped\":{},\"hist_local\":\"{}\",\"hist_ret1\":\"{}\",\"hist_ret2p\":\"{}\",\"hist_esc_same\":\"{}\",\"hist_esc_later\":\"{}\"}}",
                frames, talloc, talloc as f64 / frames as f64, ids.len(), tot[0], tot[1], tot[2], tot[3], tot[4], tot[5], treal, tfit, tover, PROGRAM.dropped.load(Relaxed), th(0), th(1), th(2), th(3), th(4)
            ));
            // file=<path>: every site line goes to the file (JSON lines), the answer keeps the summary
            match req.get("file") {
                Some(f) => {
                    let body = lines.join("\n") + "\n";
                    match std::fs::write(f, body) {
                        Ok(()) => out.line(&format!("{{\"written\":{},\"site_lines\":{}}}", json_str(f), lines.len())),
                        Err(e) => out.err(&format!("write {}: {}", f, e)),
                    }
                }
                None => {
                    for l in lines {
                        out.line(&l);
                    }
                }
            }
        }
        "diff" => {
            let Some(t) = tr.tables() else {
                out.err("no heap tracking yet: `heap start`");
                return;
            };
            let (Some(a), b) = (req.pos.get(1), req.pos.get(2).map(String::as_str).unwrap_or("now")) else {
                out.err("usage: heap diff <snap a> <snap b|now> [host=1]");
                return;
            };
            let s = SNAPS.lock().unwrap_or_else(|e| e.into_inner());
            let Some((_, _, ta, ra)) = s.iter().find(|x| &x.0 == a && x.1 == host).cloned() else {
                out.err(&format!("no heap snapshot `{}`", a));
                return;
            };
            let (tb, rb) = if b == "now" {
                (now_ms(), rows(t))
            } else {
                match s.iter().find(|x| x.0 == b && x.1 == host) {
                    Some(x) => (x.2, x.3.clone()),
                    None => {
                        out.err(&format!("no heap snapshot `{}`", b));
                        return;
                    }
                }
            };
            drop(s);
            let get = |r: &Vec<Row>, id: usize| r.iter().find(|x| x.0 == id).copied().unwrap_or((id, 0, 0, 0, 0, 0, 0));
            let mut d: Vec<(usize, i64, i64, i64)> = rb
                .iter()
                .map(|x| {
                    let o = get(&ra, x.0);
                    (x.0, x.1 - o.1, x.2 - o.2, x.3 - o.3)
                })
                .filter(|x| x.1 != 0)
                .collect();
            d.sort_unstable_by(|x, y| y.1.cmp(&x.1).then(x.0.cmp(&y.0)));
            let n = req.num("n", 15) as usize;
            let top: Vec<(usize, i64, i64, i64)> = d.iter().take(n).copied().collect();
            let mut partial = Vec::new();
            let names = stack_names(t, &top.iter().map(|x| x.0).collect::<Vec<_>>(), &mut partial);
            let total: i64 = d.iter().map(|x| x.1).sum();
            let secs = (tb.saturating_sub(ta) as f64 / 1000.0).max(0.001);
            out.measured(&format!("{} growth by stack from `{}` to `{}` ({:.1} s; sampled estimates)", what, a, b, secs), "heap hooks", &partial);
            out.line(&format!("{{\"live_growth_mb\":{},\"per_s_mb\":{:.2}}}", mbs(total), total as f64 / 1048576.0 / secs));
            for (k, x) in top.iter().enumerate() {
                out.line(&format!("{{\"id\":\"{}{}\",\"live_growth_mb\":{},\"samples\":{},\"allocated_mb\":{},{}}}", pre, x.0, mbs(x.1), x.2, mbs(x.3), site_json(&names[k], req.num("depth", 5) as usize)));
            }
        }
        "path" => {
            let id_s = req.pos.get(1).map(String::as_str).unwrap_or("");
            let host = id_s.starts_with('R') || host;
            let tr = if host { &HOST } else { &PROGRAM };
            let Some(t) = tr.tables() else {
                out.err("no heap tracking yet");
                return;
            };
            let Some(id) = id_s.trim_start_matches(['H', 'R']).parse::<usize>().ok().filter(|&i| i < t.used.load(Acquire)) else {
                out.err("usage: heap path H<id>|R<id>");
                return;
            };
            let mut partial = Vec::new();
            let names = stack_names(t, &[id], &mut partial);
            out.measured(&format!("allocation stack {}", id_s), "heap hooks", &partial);
            let fr: Vec<String> = names[0].iter().map(crate::frame_json).collect();
            let x = rows(t)[id];
            out.line(&format!("{{\"id\":{},\"live_mb\":{},\"alloc_mb\":{},\"freed_mb\":{},\"frames\":[{}]}}", json_str(id_s), mbs(x.1), mbs(x.3), mbs(x.5), fr.join(",")));
        }
        _ => out.err("usage: heap start [host=1] [rate=] [ttl_s=] [life=<frames>] | life [n=] | stop | status | top [by=live|alloc|freed|peak] [group=tag] | snap <name> | diff <a> <b|now> | path H<id>|R<id>"),
    }
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    relax_session::reset_static(&SNAPS, Mutex::new(Vec::new()));
}
