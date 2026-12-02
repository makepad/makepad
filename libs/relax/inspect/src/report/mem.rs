//! `memory`, `mem` and `diff` (relax_compiler::inspect::mem takes the snapshots).

use relax_compiler::inspect::mem::*;
use relax_session::sync::Mutex;
use crate::{json_str, now_ms, Out, Req};

pub(crate) static SNAPS: Mutex<Vec<(String, Snap)>> = Mutex::new(Vec::new());

pub(crate) const SNAPS_MAX: usize = 32;

pub(crate) fn keep(name: &str, s: Snap) {
    let _k = crate::zone_alloc::kept();
    let mut v = SNAPS.lock().unwrap_or_else(|e| e.into_inner());
    v.retain(|x| x.0 != name);
    if v.len() >= SNAPS_MAX {
        v.remove(0);
    }
    // The snapshot may have been measured in the compiler phase; copy its owned nodes.
    v.push((name.to_string(), Snap { at_ms: s.at_ms, nodes: s.nodes.clone() }));
}

/// An arena's resident bytes from its chunk states (`arena_states`): its small chunks' rows and its
/// large runs (the sparse and old rows count chunks of those rows again).
pub(crate) fn arena_resident(a: &[usize; 29]) -> usize {
    a[3] + a[7] + a[11] + a[15] + a[18]
}

/// `memory [compiler=1] [n=24]`: the snapshot as a ranked tree plus findings, and the growth since
/// the previous `memory` (kept as snapshot `last`).
pub(crate) fn cmd_memory(req: &Req, out: &mut Out) {
    out.line(&format!("{{\"freed_by_domain_teardown_bytes\":{}}}", crate::domain::freed_by_teardown()));
    // a domain heap's committed bytes are address space made writable a whole chunk at a time (each
    // thread's current chunk per size class), not memory: its resident bytes are what the footprint
    // counts (the chunk states' page query)
    let heaps = crate::domain::heap_states();
    let resident_of = |id: crate::domain::DomainId| heaps.iter().find(|h| h.0 == id).map_or(0, |h| arena_resident(&h.1));
    let domains = crate::domain::list();
    for d in &domains {
        out.line(&format!("{{\"domain\":{},\"package\":{},\"state\":{},\"arena_in_use_bytes\":{},\"arena_resident_bytes\":{},\"arena_committed_bytes\":{},\"arena_touched_small_bytes\":{},\"arena_live_slot_bytes\":{},\"arena_large_bytes\":{},\"arena_reserved_bytes\":{},\"static_committed_bytes\":{},\"threads\":{},\"thread_names\":[{}]}}",
            d.id, json_str(&d.package), json_str(&format!("{:?}", d.state)), d.arena_in_use, resident_of(d.id), d.arena_committed, d.arena_detail.0, d.arena_detail.1, d.arena_detail.2, d.arena_reserved, d.static_committed, d.threads,
            d.thread_names.iter().map(|s| json_str(s)).collect::<Vec<_>>().join(",")));
    }
    // chunk states with resident bytes (MB): attached / listed / released / full, then large, then sparse
    let st = |a: &[usize; 29]| {
        let mb = |b: usize| format!("{:.1}", b as f64 / 1048576.0);
        let row = |r: usize| format!("{{\"chunks\":{},\"touched_mb\":{},\"live_slots_mb\":{},\"resident_mb\":{}}}", a[r * 4], mb(a[r * 4 + 1]), mb(a[r * 4 + 2]), mb(a[r * 4 + 3]));
        format!("\"attached\":{},\"listed\":{},\"released\":{},\"full\":{},\"large\":{{\"runs\":{},\"committed_mb\":{},\"resident_mb\":{},\"requested_mb\":{}}},\"sparse\":{{\"chunks\":{},\"resident_mb\":{}}},\"old\":{{\"chunks\":{},\"live_slots_mb\":{},\"resident_mb\":{}}},\"free_granules\":{{\"attached_mb\":{},\"listed_mb\":{}}},\"attached_use\":{{\"requested_mb\":{},\"remote_pending_mb\":{}}}",
            row(0), row(1), row(2), row(3), a[16], mb(a[17]), mb(a[18]), mb(a[28]), a[19], mb(a[20]), a[21], mb(a[22]), mb(a[23]), mb(a[24]), mb(a[25]), mb(a[26]), mb(a[27]))
    };
    for (id, a) in &heaps {
        out.line(&format!("{{\"arena_states\":\"domain {id:?}\",{}}}", st(a)));
    }
    let (cs, bs) = crate::zone_alloc::arena_states();
    out.line(&format!("{{\"arena_states\":\"compiler\",{}}}", st(&cs)));
    out.line(&format!("{{\"arena_states\":\"burst\",{}}}", st(&bs)));
    let ss = crate::zone_alloc::slots_states();
    out.line(&format!("{{\"arena_states\":\"slots\",{}}}", st(&ss)));
    // the Relax arenas' resident pages, as the domain arenas': touched pages include the ones a
    // chunk handed back to the system after the compile that used them (a cold start's compiler arena:
    // 944 MB touched, 340 MB resident)
    let (c_resident, s_resident) = (arena_resident(&cs), arena_resident(&ss));
    let compiler = req.get("compiler") == Some("1");
    let n = req.num("n", 24) as usize;
    let mut partial = Vec::new();
    let snap = take(compiler, &mut partial);
    let prev = SNAPS.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|x| x.0 == "last").map(|x| x.1.nodes.clone());
    out.measured("memory now: OS mappings, allocator, Relax's own parts", "os + malloc + Relax counters (no owner unless compiler=1)", &partial);
    let rss = snap.get("rss");
    let mut total = format!("{{\"rss_mb\":{},\"peak_rss_mb\":{}", mb(rss), mb(snap.get("peak_rss")));
    if snap.get("footprint") > 0 {
        total.push_str(&format!(",\"footprint_mb\":{},\"peak_footprint_mb\":{},\"compressed_mb\":{}", mb(snap.get("footprint")), mb(snap.get("peak_footprint")), mb(snap.get("compressed"))));
    }
    let (inuse, free) = (snap.get("malloc/in use"), snap.get("malloc/held free"));
    total.push_str(&format!(",\"malloc_in_use_mb\":{},\"malloc_held_free_mb\":{}", mb(inuse), mb(free)));
    if snap.nodes.iter().any(|x| x.0 == "owned") {
        total.push_str(&format!(",\"owned_mb\":{},\"owned_parts_mb\":{{\"malloc_in_use\":{},\"relax_arenas_live\":{},\"domain_heaps_in_use\":{},\"outside_allocators\":{}}}",
            mb(snap.get("owned")), mb(snap.get("owned/malloc in use")), mb(snap.get("owned/Relax arenas live")), mb(snap.get("owned/domain heaps in use")), mb(snap.get("owned/outside allocators"))));
    }
    if let Some(p) = &prev {
        let was = p.iter().find(|x| x.0 == "rss").map_or(0, |x| x.1);
        total.push_str(&format!(",\"rss_since_last_mb\":{}", smb(rss as i64 - was as i64)));
    }
    total.push('}');
    out.line(&total);
    let ev = crate::zone_alloc::compiler_events();
    let jobs = crate::zone_alloc::job_stats();
    // The program's heap: a hosted app's is its domain's arena (malloc then holds makepad run's own
    // and its compiled-in crates' blocks), else the system malloc; held free = resident beyond use.
    let app = crate::run::app_domain().and_then(|id| domains.iter().find(|d| d.id == id && heaps.iter().any(|h| h.0 == id)));
    let (program, p_inuse, p_held, p_resident) = match app {
        Some(d) => (format!("domain {} arena", d.id), d.arena_in_use as u64, (resident_of(d.id) as u64).saturating_sub(d.arena_in_use as u64), resident_of(d.id) as u64),
        None => ("system malloc".to_string(), inuse, free, inuse + free),
    };
    // The program's malloc, the compiler's arenas and the JIT's mappings are accounted apart.
    out.line(&format!("{{\"trims\":{},\"last_trim_ms\":{}}}", crate::memstat::TRIMS.load(std::sync::atomic::Ordering::Relaxed), crate::memstat::LAST_TRIM_MS.load(std::sync::atomic::Ordering::Relaxed)));
    out.line(&format!(
        "{{\"split\":{{\"routing\":{},\"program_heap\":{},\"program_heap_in_use_mb\":{},\"program_heap_held_free_mb\":{},\"program_heap_resident_mb\":{},\"compiler_arena_committed_mb\":{},\"compiler_arena_live_mb\":{},\"slots_arena_committed_mb\":{},\"slots_arena_live_mb\":{},\"slots_arena_touched_mb\":{},\"slots_arena_large_mb\":{},\"jit_code_mb\":{},\"jit_ro_data_mb\":{},\"program_statics_mb\":{},\"burst_arena_committed_mb\":{},\"compiler_arena_touched_mb\":{},\"compiler_arena_live_slots_mb\":{},\"compiler_arena_large_mb\":{},\"compiler_arena_chunks_listed\":{},\"compiler_arena_resident_mb\":{},\"slots_arena_resident_mb\":{},\"compiler_arena_events\":{{\"contended_chunk\":{},\"contended_pool\":{},\"contended_warm\":{},\"contended_partial\":{},\"yields\":{},\"commits\":{},\"decommits\":{},\"pushes\":{},\"pops\":{}}},\"job_arena\":{{\"jobs\":{},\"survivor_jobs\":{},\"survivor_bytes\":{}}}}}}}",
        json_str(if crate::zone_alloc::compiler_arena_enabled() { "compiler arena" } else { "off (RELAX_COMPILER_ARENA=0)" }),
        json_str(&program),
        mb(p_inuse),
        mb(p_held),
        mb(p_resident),
        mb(snap.get("relax/compiler arena committed")),
        mb(snap.get("relax/compiler arena live")),
        mb(snap.get("relax/slot arena committed")),
        mb(snap.get("relax/slot arena live")),
        mb(snap.get("relax/slot arena/small chunks touched")),
        mb(snap.get("relax/slot arena/large blocks")),
        mb(snap.get("relax/JIT code (incl. thunks, stubs)")),
        mb(snap.get("relax/JIT read-only data")),
        mb(snap.get("relax/program statics")),
        mb(snap.get("relax/burst arena committed")),
        mb(snap.get("relax/compiler arena/small chunks touched")),
        mb(snap.get("relax/compiler arena/small live slots")),
        mb(snap.get("relax/compiler arena/large blocks")),
        snap.get("relax/compiler arena/chunks listed for reuse"),
        mb(c_resident as u64),
        mb(s_resident as u64),
        ev[0], ev[1], ev[2], ev[3], ev[4], ev[5], ev[6], ev[7], ev[8],
        jobs.0, jobs.1, jobs.2,
    ));
    // the arenas' census: committed bytes by small chunk / large run, and how much of the small
    // chunks' touched pages a few surviving blocks pin
    let (cc, bc) = crate::zone_alloc::arena_census();
    for (name, c) in [("compiler", cc), ("burst", bc), ("slots", crate::zone_alloc::slots_census())] {
        out.line(&format!("{{\"arena\":{},\"small_chunks\":{},\"small_touched_mb\":{},\"small_live_blocks\":{},\"small_live_slots_mb\":{},\"pinned_by_le4_blocks_mb\":{},\"large_runs\":{},\"large_mb\":{},\"largest_mb\":[{},{},{},{}]}}",
            json_str(name), c[0], mb(c[1] as u64), c[2], mb(c[3] as u64), mb(c[4] as u64), c[5], mb(c[6] as u64), mb(c[7] as u64), mb(c[8] as u64), mb(c[9] as u64), mb(c[10] as u64)));
    }
    // the tree: every node, ranked within its parent, top `n`
    let mut rows: Vec<&(String, u64)> = snap.nodes.iter().filter(|x| x.0.contains('/') && x.1 >= 1 << 20).collect();
    rows.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    for (k, v) in rows.iter().take(n) {
        let base = if k.starts_with("malloc") { inuse.max(1) } else { rss };
        let delta = prev.as_ref().map(|p| p.iter().find(|x| &x.0 == k).map_or(*v as i64, |x| *v as i64 - x.1 as i64));
        let d = delta.filter(|d| d.unsigned_abs() >= 1 << 20).map(|d| format!(",\"since_last_mb\":{}", smb(d))).unwrap_or_default();
        out.line(&format!("{{\"node\":{},\"mb\":{},\"pct\":{:.0}{}}}", json_str(k), mb(*v), *v as f64 * 100.0 / base.max(1) as f64, d));
    }
    // findings, ranked by bytes
    let mut f: Vec<(u64, String)> = Vec::new();
    if free > 64 << 20 {
        f.push((free, format!("malloc holds {} MB freed but not returned (retention; {:.0}% of its in-use bytes): a trim returns it", mb(free), free as f64 * 100.0 / inuse.max(1) as f64)));
    }
    let relax: u64 = snap.nodes.iter().filter(|x| x.0.starts_with("relax/") && !x.0["relax/".len()..].contains('/') && !x.0.ends_with(" live")).map(|x| x.1).sum();
    if relax > 0 {
        f.push((relax, format!("Relax's own reservations in use: {} MB (JIT code + data + statics + burst, compiler and slot arenas)", mb(relax))));
    }
    if let Some(p) = &prev {
        let mut growth: Vec<(i64, &String)> = snap.nodes.iter().map(|(k, v)| (*v as i64 - p.iter().find(|x| &x.0 == k).map_or(0, |x| x.1 as i64), k)).filter(|x| x.0 >= 16 << 20 && x.1.contains('/')).collect();
        growth.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));
        for (d, k) in growth.iter().take(3) {
            f.push((*d as u64, format!("{} grew +{} MB since the last `memory`", k, smb(*d))));
        }
    }
    let tracked = snap.get("malloc/in use/program (tracked stacks, est.)");
    if tracked > 0 {
        f.push((tracked, format!("program heap (tracked since `heap start`): {} MB live: `heap top` for the stacks", mb(tracked))));
    } else if !crate::memstat::enabled() {
        f.push((0, "program heap vs Relax's heap is not split yet: `heap start` tracks the program's allocations by stack, `heap start host=1` Relax's own (compiler + compiled-in crates, by stack and category)".into()));
    }
    f.sort_by(|a, b| b.0.cmp(&a.0));
    let lines: Vec<String> = f.iter().map(|x| json_str(&x.1)).collect();
    out.line(&format!("{{\"findings\":[{}],\"more\":[\"memory compiler=1\",\"mem timeline\",\"mem snap <name>\",\"diff <a> <b|now>\"]}}", lines.join(",")));
    keep("last", snap);
}

/// `mem snap <name>` / `mem timeline [step_ms=]` / `mem marks`.
pub(crate) fn cmd_mem(req: &Req, out: &mut Out) {
    match req.pos.first().map(String::as_str) {
        Some("trim") => {
            // what a trim gives back now (the monitor trims after 1 s without compiles and at
            // every 256 MB of growth)
            let r0 = crate::memstat::resident();
            let b0 = crate::zone_alloc::arena_census();
            let t = std::time::Instant::now();
            crate::memstat::trim();
            let ms = t.elapsed().as_secs_f64() * 1e3;
            let r1 = crate::memstat::resident();
            out.line(&format!("{{\"trim\":\"done\",\"rss_before_mb\":{},\"rss_after_mb\":{},\"ms\":{:.1},\"burst_small_chunks\":{},\"compiler_small_chunks\":{}}}",
                mb(r0), mb(r1), ms, b0.1[0], b0.0[0]));
        }
        Some("census") => {
            // every live block of the compiler arena's old chunks (the cold state's survivors after a
            // settle rebuild), by the tag it was allocated under: exact, where `heap top` samples
            let mut per = [[0usize; 3]; 64];
            let t = crate::zone_alloc::compiler_old_census(&crate::memstat::block_tag, &mut per);
            let g = crate::zone_alloc::GRANULE;
            out.measured("compiler arena, old chunks: live blocks by tag", "arena.rs old_census: each detached old chunk walked under its lock, off the free list, resident granules", &[]);
            out.line(&format!("{{\"old_chunks_walked\":{},\"attached_not_walked\":{},\"blocks\":{},\"granules_kept\":{},\"kept_mb\":{:.1},\"tags\":{}}}",
                t[0], t[3], t[1], t[2], (t[2] * g) as f64 / 1048576.0, if !crate::memstat::enabled() { "\"off (RELAX_MEM_REPORT unset): one row\"" } else { "\"memstat\"" }));
            let mut rows: Vec<(usize, [usize; 3])> = per.iter().copied().enumerate().filter(|r| r.1[0] > 0).collect();
            rows.sort_unstable_by(|a, b| b.1[2].cmp(&a.1[2]).then(b.1[0].cmp(&a.1[0])).then(a.0.cmp(&b.0)));
            for (tag, [blocks, bytes, granules]) in rows {
                let name = crate::memstat::TAG_NAMES.get(tag).copied().unwrap_or("no tag");
                out.line(&format!("{{\"tag\":{},\"blocks\":{},\"slot_mb\":{:.2},\"granules\":{},\"granule_mb\":{:.1}}}",
                    json_str(name), blocks, bytes as f64 / 1048576.0, granules, (granules * g) as f64 / 1048576.0));
            }
        }
        Some("snap") => {
            let name = req.pos.get(1).cloned().unwrap_or_else(|| format!("s{}", now_ms()));
            let mut partial = Vec::new();
            let s = take(req.get("compiler") == Some("1"), &mut partial);
            out.measured(&format!("snapshot `{}`", name), "os + malloc + Relax counters", &partial);
            out.line(&format!("{{\"snap\":{},\"rss_mb\":{},\"nodes\":{}}}", json_str(&name), mb(s.get("rss")), s.nodes.len()));
            mark(&format!("snap {}", name));
            keep(&name, s);
        }
        Some("timeline") => {
            let r = RING.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let marks = MARKS.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let from = req.num("from_ms", 0);
            let to = req.num("to_ms", u64::MAX);
            let pts: Vec<&(u64, u64)> = r.iter().filter(|p| p.0 >= from && p.0 <= to).collect();
            out.measured("resident size over time (detector ring) with phase markers", "ring", &[]);
            // at most 60 points: evenly picked, the peak always in
            let peak = pts.iter().max_by_key(|p| p.1).copied();
            let stride = (pts.len() / 60).max(1);
            let mut shown: Vec<(u64, u64)> = pts.iter().step_by(stride).map(|p| **p).collect();
            if let Some(p) = peak {
                if !shown.contains(p) {
                    shown.push(*p);
                    shown.sort_unstable();
                }
            }
            let s: Vec<String> = shown.iter().map(|(t, v)| format!("[{},{}]", t, v >> 20)).collect();
            out.line(&format!("{{\"rss_mb_at_ms\":[{}]}}", s.join(",")));
            if let Some(p) = peak {
                let phase = marks.iter().rev().find(|m| m.0 <= p.0).map(|m| m.1.clone()).unwrap_or_else(|| "start".into());
                out.line(&format!("{{\"peak\":{{\"rss_mb\":{},\"at_ms\":{},\"after\":{}}}}}", p.1 >> 20, p.0, json_str(&phase)));
            }
            let m: Vec<String> = marks.iter().filter(|m| m.0 >= from && m.0 <= to).map(|(t, l)| format!("[{},{}]", t, json_str(l))).collect();
            out.line(&format!("{{\"marks\":[{}]}}", m.join(",")));
        }
        _ => out.err("usage: mem snap <name> [compiler=1] | mem timeline [from_ms=] [to_ms=]"),
    }
}

/// `diff <a> <b|now>`: growth per node between two snapshots, largest first.
pub(crate) fn cmd_diff(req: &Req, out: &mut Out) {
    let (Some(a), Some(b)) = (req.pos.first(), req.pos.get(1).or(Some(&"now".to_string())).cloned()) else {
        out.err("usage: diff <snap a> <snap b|now>");
        return;
    };
    let mut partial = Vec::new();
    let snaps = SNAPS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(sa) = snaps.iter().find(|x| &x.0 == a).map(|x| (x.1.at_ms, x.1.nodes.clone())) else {
        let names: Vec<&str> = snaps.iter().map(|x| x.0.as_str()).collect();
        out.err(&format!("no snapshot `{}` (have: {})", a, names.join(", ")));
        return;
    };
    let sb = if b == "now" {
        drop(snaps);
        let s = take(false, &mut partial);
        (s.at_ms, s.nodes)
    } else {
        match snaps.iter().find(|x| x.0 == b).map(|x| (x.1.at_ms, x.1.nodes.clone())) {
            Some(s) => s,
            None => {
                out.err(&format!("no snapshot `{}`", b));
                return;
            }
        }
    };
    out.measured(&format!("memory growth from `{}` ({} ms) to `{}` ({} ms)", a, sa.0, b, sb.0), "snapshots", &partial);
    let mut keys: Vec<&String> = sa.1.iter().map(|x| &x.0).chain(sb.1.iter().map(|x| &x.0)).collect();
    keys.sort_unstable();
    keys.dedup();
    let val = |v: &Vec<(String, u64)>, k: &str| v.iter().find(|x| x.0 == k).map_or(0, |x| x.1) as i64;
    let mut d: Vec<(i64, &String)> = keys.iter().map(|k| (val(&sb.1, k) - val(&sa.1, k), *k)).filter(|x| x.0.unsigned_abs() >= 1 << 20).collect();
    d.sort_unstable_by(|x, y| y.0.abs().cmp(&x.0.abs()).then(x.1.cmp(y.1)));
    for (delta, k) in d.iter().take(req.num("n", 20) as usize) {
        out.line(&format!("{{\"node\":{},\"delta_mb\":{},\"from_mb\":{},\"to_mb\":{}}}", json_str(k), smb(*delta), mb(val(&sa.1, k) as u64), mb(val(&sb.1, k) as u64)));
    }
}
