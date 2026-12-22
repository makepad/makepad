//! `code`, `versions`, `tier` and `cache`: the answers about the installed code's versions (relax_compiler::inspect::codever).

use relax_compiler::inspect::codever::*;
use crate::jit::{FnKey, Unit};
use std::sync::atomic::Ordering::Relaxed;
use crate::{json_str, short, Out, Req};

/// `versions <fn|file:line>`: every code version of the fn's slots (installed, replaced, retired:
/// tier, origin, address, patch generation, cache key), which thread runs in which, and the
/// slots whose code holds an inlined copy of it (with their versions and threads).
/// `code [n=<top>]`: JIT code growth. Code is append-only (no version is ever freed), so this is
/// where growth shows: bytes and installs by source, then the fns with the most versions.
pub(crate) fn cmd_code(req: &Req, out: &mut Out) {
    use std::sync::atomic::Ordering;
    let n = req.num("n", 10) as usize;
    let lease = crate::domain::current_lease().is_some();
    if !lease {
        let total: u64 = crate::jit::code_growth().iter().map(|c| c.load(Ordering::Relaxed)).sum();
        let mut by = Vec::new();
        for k in 0..crate::jit::grow_names().len() {
            by.push(format!("{} {:.2} MB / {} installs", crate::jit::grow_names()[k], crate::jit::code_growth()[k].load(Ordering::Relaxed) as f64 / 1048576.0, crate::jit::code_installs()[k].load(Ordering::Relaxed)));
        }
        out.line(&format!("code installed {:.2} MB (append-only, never freed): {}", total as f64 / 1048576.0, by.join(", ")));
    }
    let up = crate::jit::current_unit();
    if !lease && !up.is_null() {
        out.line(&crate::jit::window_line(unsafe { &*up }));
        // what the lean point said: the window then, and the slots with the most versions
        if let Some(report) = crate::jit::lean_report(unsafe { &*up }) {
            for line in report.lines() {
                out.line(&format!("  lean point: {}", line));
            }
        }
    }
    if !lease { out.line(&crate::invalid::stats_line()); }
    if up.is_null() {
        return;
    }
    let r = crate::owner::call_within(crate::owner::Class::Job, 10_000, move || {
        let u = unsafe { &*up };
        let (installs, top) = crate::jit::version_stats(u, n);
        (u.stats.code_bytes, u.stats.tier1_code_bytes, u.fns.len(), installs, top.iter().map(|(ver, len, name)| format!("  {} versions  {} B now  {}", ver, len, name)).collect::<Vec<_>>())
    });
    match r {
        Some((bytes, o3, slots, installs, lines)) => {
            if lease {
                out.line(&format!("code installed {bytes} B in this lease, {o3} B at O3"));
            }
            out.line(&format!("{} slots, {} versions in all (every install and rollback counts one)", slots, installs));
            if lines.is_empty() {
                out.line("no fn has more than one version");
            } else {
                out.line("top fns by versions:");
                for l in lines {
                    out.line(&l);
                }
            }
        }
        None if lease => out.err("the compiler owner is busy"),
        None => out.line("(top fns: the owner is busy; counts above are current)"),
    }
}

pub(crate) fn cmd_versions(req: &Req, out: &mut Out) {
    let Some(q) = req.pos.first().cloned() else {
        out.err("usage: versions <fn|file:line>");
        return;
    };
    let up = crate::jit::current_unit();
    if up.is_null() {
        return out.err("no running unit");
    }
    // every thread's stack, captured now (no owner): which code each one is in
    let caps = crate::capture_all(&|_| true).unwrap_or_default();
    let stacks: Vec<(String, Vec<u64>)> = caps
        .iter()
        .map(|c| (format!("{} ({})", if c.t.name.is_empty() { "-" } else { &c.t.name }, crate::tid_label(c.t.os_id)), c.frames.iter().enumerate().map(|(i, &pc)| if i == 0 { pc } else { pc.wrapping_sub(1) }).collect()))
        .collect();
    let r = crate::owner::call_within(crate::owner::Class::Program, 10_000, move || -> Result<Vec<String>, String> {
        let u = unsafe { &mut *up };
        let found = crate::instrument::find_targets(u, &q, 32);
        if found.is_empty() {
            return Err(format!("no fn or line matches `{}`{}", q, crate::instrument::closest(u, &q)));
        }
        let threads_in = |start: u64, len: u32| -> Vec<String> {
            stacks
                .iter()
                .filter_map(|(n, pcs)| pcs.iter().position(|&pc| pc >= start && pc < start + len as u64).map(|d| if d == 0 { n.clone() } else { format!("{} (frame {})", n, d) }))
                .collect()
        };
        let mut rows = Vec::new();
        let mut lines = Vec::new();
        let mut targets = Vec::new();
        for (id, line, _) in &found {
            targets.push(*id);
            let cache_key = {
                let mut c = u.cache.take();
                let k = c.as_mut().and_then(|c| crate::jit::inspect_key(c, u, *id));
                u.cache = c;
                k
            };
            let f = &u.fns[*id as usize];
            let word = crate::jit::slot_word(u, *id);
            let key = match f.key() {
                FnKey::Inst(..) => "fn".to_string(),
                FnKey::Closure(..) => "closure".to_string(),
                FnKey::Plain(b) => format!("SPEC-V unverified twin of slot {}", b),
                FnKey::Sandbox(b) => format!("sandboxed twin of slot {}", b),
                FnKey::Ctfe(b) => format!("ctfe twin of slot {}", b),
                FnKey::Glue(..) => "glue".to_string(),
                FnKey::Shim(..) => "shim".to_string(),
            };
            let pin = pin_of(*id);
            rows.push(format!(
                "{{\"slot\":{},\"fn\":{},\"kind\":{},\"compiled\":{},\"version\":{},\"table_word\":\"{:#x}\",\"runs\":{},\"o3_mark\":{},\"unverified\":{},\"cache_key\":{},\"build\":{}{}{}}}",
                id,
                json_str(&short(&crate::display_name(u, *id, 0), 160)),
                json_str(&key),
                f.is_compiled(),
                f.version,
                word,
                json_str(&if !f.is_compiled() { "nothing yet (lazy stub: compiled on its next call)".to_string() } else if word == f.code { format!("{:#x} (its installed code)", f.code) } else { format!("{:#x} (a stub in front of {:#x}: tier-up counter or replay)", word, f.code) }),
                f.is_o3(Relaxed),
                f.is_unverified(Relaxed),
                cache_key.map_or("null".to_string(), |k| format!("\"{:032x}\"", k)),
                json_str(crate::jit::PROVENANCE),
                line.map_or(String::new(), |l| format!(",\"line\":{}", l)),
                pin.map_or(String::new(), |p| format!(",\"pinned\":{}", json_str(&p))),
            ));
            // why it is (not) at O3, one line (`why-tier` has the evidence)
            rows.push(format!("{{\"tier_why\":{},\"verdict\":{}}}", id, json_str(&crate::jit::tier_explain(u, *id).0)));
            for b in bodies(u, *id) {
                let mut j = body_json(u, *id, b.start, b.len, b.state, b.gen);
                j.pop();
                if let Some((inl, n)) = inlined_names(u, b.start, 24) {
                    let names: Vec<String> = inl.iter().map(|name| json_str(&short(name, 100))).collect();
                    j.push_str(&format!(",\"inlined\":[{}]{}", names.join(","), if n > inl.len() { format!(",\"inlined_more\":{}", n - inl.len()) } else { String::new() }));
                }
                let th = threads_in(b.start, b.len);
                j.push_str(&format!(",\"threads\":[{}]}}", th.iter().map(|t| json_str(t)).collect::<Vec<_>>().join(",")));
                rows.push(format!("{{\"version\":{}}}", j));
            }
            match line {
                Some(l) => {
                    if let Some((file, _, _)) = fn_lines(u, *id) {
                        lines.push(Lines { file, lo: *l, hi: *l });
                    }
                }
                None => {
                    if let Some((file, lo, hi)) = fn_lines(u, *id) {
                        lines.push(Lines { file, lo, hi });
                    }
                }
            }
        }
        // inlined copies: every slot whose code (installed, or an older body a thread runs) holds
        // the fn's lines
        let mut n = 0;
        for (c, start, state) in holders(u, &lines, &[], true) {
            if own_slot(u, c, &targets) {
                continue;
            }
            let th = threads_in(start, u.fns[c as usize].code_len.max(1));
            if state != "installed" && th.is_empty() {
                continue;
            }
            n += 1;
            if n > 64 {
                continue;
            }
            let len = bodies(u, c).iter().find(|b| b.start == start).map_or(0, |b| b.len);
            let th = threads_in(start, len);
            let mut j = body_json(u, c, start, len, state, 0);
            j.pop();
            j.push_str(&format!(",\"threads\":[{}]}}", th.iter().map(|t| json_str(t)).collect::<Vec<_>>().join(",")));
            rows.push(format!("{{\"inlined_into\":{}}}", j));
        }
        if n > 64 {
            rows.push(format!("{{\"inlined_into_more\":{}}}", n - 64));
        }
        rows.push(format!("{{\"inliners\":{},\"more\":[{},{},{}]}}", n, json_str(&format!("tier {} o1", q)), json_str(&format!("tier {} o3", q)), json_str(&format!("count {}", q))));
        Ok(rows)
    });
    match r.unwrap_or_else(|| Err(format!("the owner did not answer in 10 s ({})", crate::owner::serving_note()))) {
        Ok(rows) => {
            out.measured("code versions", "code tables + slot history (owner) + stacks (os)", &[]);
            for l in rows {
                out.line(&l);
            }
        }
        Err(e) => out.err(&e),
    }
}

pub(crate) static NEXT_PIN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);

/// `tier <fn|file:line> o1|o3|auto [fresh=1]` | `tier` (the pins): runs a fn -- and every slot whose
/// code holds an inlined copy of it -- at one tier, in the live process, to A/B a suspected
/// miscompile. o1: O1 code generation of their O1 RIR, kept (no O2 / O3 install replaces it, no new
/// build inlines the fn). o3: the o1 pin goes (the code from before it comes back) and every one of
/// them not running O3 code -- all of them with fresh=1 -- gets an O3 build now (fresh: compiled in
/// this run, never from the disk cache). auto: the pins go.
pub(crate) fn cmd_tier(req: &Req, out: &mut Out) {
    let (Some(q), Some(level)) = (req.pos.first().cloned(), req.pos.get(1).cloned()) else {
        let pins = PINS.lock().unwrap_or_else(|e| e.into_inner()).clone();
        out.measured(&format!("{} tier pin(s)", pins.len()), "inspect pins", &[]);
        for (n, q, t, slots) in pins {
            out.line(&format!("{{\"pin\":\"pin{}\",\"fn\":{},\"tier\":\"{}\",\"slots\":{:?}}}", n, json_str(&q), t, slots));
        }
        out.line("{\"usage\":\"tier <fn|file:line|@slot> o1|o3|auto [fresh=1]\"}");
        return;
    };
    let level: &'static str = match level.to_ascii_lowercase().as_str() {
        "o1" => "o1",
        "o3" => "o3",
        "auto" | "off" | "rm" => "auto",
        l => return out.err(&format!("tier {}: o1 | o3 | auto", l)),
    };
    let fresh = req.get("fresh") == Some("1");
    let up = crate::jit::current_unit();
    if up.is_null() {
        return out.err("no running unit");
    }
    let qq = q.clone();
    let slot = qq.strip_prefix('@').filter(|s| s.parse::<u32>().is_ok()).map(|s| format!("S{}", s));
    if let Err(e) = crate::instrument::name_targets(slot.as_deref().unwrap_or(&qq), 16) {
        return out.err(&e);
    }
    // on the owner: the targets, the old pins gone, the o1 pin's rebuilds; for o3 the slots to build
    let r = crate::owner::call_within(crate::owner::Class::Program, 30_000, move || -> Result<(Vec<String>, Vec<u32>), String> {
        let _kept = crate::zone_alloc::kept();
        let u = unsafe { &mut *up };
        // `@slot`: one slot by number (a shim, or a name with spaces the request splits)
        let mut found: Vec<(u32, Option<u32>)> = match qq.strip_prefix('@').and_then(|s| s.parse::<u32>().ok()) {
            Some(id) if (id as usize) < u.fns.len() => vec![(id, None)],
            Some(id) => return Err(format!("no slot @{} (have @0..@{})", id, u.fns.len().saturating_sub(1))),
            None => crate::instrument::find_targets(u, &qq, 16).into_iter().map(|x| (x.0, x.1)).collect(),
        };
        if found.is_empty() {
            return Err(format!("no fn or line matches `{}`{}", qq, crate::instrument::closest(u, &qq)));
        }
        // a slot's SPEC-V twin runs the same fn
        for k in 0..found.len() {
            let (id, line) = found[k];
            let sib = match *u.fns[id as usize].key() {
                FnKey::Plain(b) => Some(b),
                FnKey::Inst(..) | FnKey::Closure(..) => crate::jit::plain_twin_of(u, id),
                _ => None,
            };
            if let Some(s) = sib.filter(|&s| u.fns[s as usize].is_compiled() && !found.iter().any(|f| f.0 == s)) {
                found.push((s, line));
            }
        }
        let ids: Vec<u32> = found.iter().map(|x| x.0).collect();
        let mut rows = Vec::new();
        // earlier pins of these slots go first (their code from before the pin comes back)
        let old: Vec<(u32, String)> = {
            let mut p = PINS.lock().unwrap_or_else(|e| e.into_inner());
            let (gone, keep): (Vec<_>, Vec<_>) = p.drain(..).partition(|x| x.3.iter().any(|s| ids.contains(s)));
            *p = keep;
            gone.into_iter().map(|x| (x.0, format!("tier {} {}", x.1, x.2))).collect()
        };
        for (n, what) in old {
            let owner = crate::patches::Owner::Pin(n);
            // SAFETY: the owner holds the selected unit through removal.
            let slots = unsafe { crate::patches::owner_slots(&*up, owner) };
            unsafe { crate::patches::remove_owner(up, owner) };
            let u = unsafe { &*up };
            rows.push(format!("{{\"unpinned\":\"pin{}\",\"was\":{},\"slots\":[{}]}}", n, json_str(&what), slots.iter().map(|s| installed_json(u, s.0)).collect::<Vec<_>>().join(",")));
        }
        let u = unsafe { &*up };
        match level {
            "auto" => {
                for &id in &ids {
                    rows.push(format!("{{\"slot\":{},\"now\":{}}}", id, installed_json(u, id)));
                }
                Ok((rows, Vec::new()))
            }
            "o1" => {
                let n = NEXT_PIN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let owner = crate::patches::Owner::Pin(n);
                for &(id, _) in &found {
                    let before = snapshot(unsafe { &*up }, id);
                    let r = unsafe { crate::patches::add(up, id, owner, crate::patches::Edit::Pin) };
                    let u = unsafe { &*up };
                    rows.push(format!("{{\"pinned\":{},\"slot\":{},\"ok\":{},{}}}", json_str(&short(&crate::display_name(u, id, 0), 160)), id, matches!(r, Ok(true)), patched_row(u, id, &before, &r)));
                    if let Err(e) = r {
                        rows.push(format!("{{\"slot\":{},\"error\":{}}}", id, json_str(&e)));
                    }
                }
                rows.extend(unsafe { cover_inliners(up, owner, &found, true) });
                // SAFETY: the owner is still serving this synchronous pin.
                let mut slots = unsafe { crate::patches::owner_slots(&*up, owner) }.into_iter().map(|s| s.0).collect::<Vec<u32>>();
                slots.extend(ids.iter().copied());
                slots.sort_unstable();
                slots.dedup();
                let _k = crate::zone_alloc::kept();
                PINS.lock().unwrap_or_else(|e| e.into_inner()).push((n, qq.as_str().to_string(), "o1", slots.as_slice().to_vec()));
                rows.push(format!("{{\"pin\":\"pin{}\",\"tier\":\"o1\",\"more\":[{},{},{}]}}", n, json_str(&format!("tier {} o3", qq)), json_str(&format!("tier {} auto", qq)), json_str(&format!("versions {}", qq))));
                Ok((rows, Vec::new()))
            }
            _ => {
                if u.tier1.is_none() {
                    return Err("O3 is off in this run (no tier-up): nothing to build at o3".into());
                }
                let lines = target_lines(u, &found);
                let mut build: Vec<u32> = ids.clone();
                for (c, _, _) in holders(u, &lines, &[], false) {
                    if !build.contains(&c) {
                        build.push(c);
                    }
                }
                let build: Vec<u32> = build
                    .into_iter()
                    .filter(|&id| {
                        let f = &u.fns[id as usize];
                        if !f.is_compiled() {
                            return false;
                        }
                        let k = kind_at(u, f.code);
                        fresh || !(k.tier == crate::jit::tier::O3)
                    })
                    .collect();
                for &id in &ids {
                    if !build.contains(&id) {
                        rows.push(format!("{{\"slot\":{},\"kept\":true,\"why\":{},\"now\":{}}}", id, json_str(if u.fns[id as usize].is_compiled() { "it runs O3 code already (fresh=1 builds it again in this run)" } else { "it has no code of its own (it runs inlined)" }), installed_json(u, id)));
                    }
                }
                Ok((rows, build))
            }
        }
    });
    let (mut rows, build) = match r.unwrap_or_else(|| Err(format!("the owner did not take the request in 30 s ({})", crate::owner::serving_note()))) {
        Ok(x) => x,
        Err(e) => return out.err(&e),
    };
    if level == "o3" {
        // O3 builds run off the owner, as the tier-up threads run them
        let n = NEXT_PIN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (tx, rx) = std::sync::mpsc::channel::<Vec<String>>();
        let list = build.clone();
        // (the unit's address crosses to the build thread as a number)
        let upv = up as usize;
        let spawned = {
            let _k = crate::zone_alloc::kept();
            crate::run_threads::spawn("run-inspect-tier", move || {
                crate::heap::exclude_this_thread();
                let up = upv as *mut Unit;
                let mut rows = Vec::new();
                for id in list {
                    let before = crate::owner::call(crate::owner::Class::Program, || snapshot(unsafe { &*up }, id));
                    let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe { crate::jit::compile_tier1(up, id) })).unwrap_or(false);
                    let row = crate::owner::call(crate::owner::Class::Program, || {
                        let u = unsafe { &*up };
                        let r: Result<bool, String> = if ok { Ok(true) } else { Err("the O3 build was dropped (not verified, instrumented by a probe, outdated, or failed: RELAX_O3_TRACE=1 says why)".into()) };
                        let mut s = format!("{{\"o3\":{},\"slot\":{},\"installed\":{},{}", json_str(&short(&crate::display_name(u, id, 0), 160)), id, ok, patched_row(u, id, &before, &r));
                        if !ok {
                            s.push_str(&format!(",\"why\":{}", json_str(r.as_ref().err().unwrap())));
                        }
                        s.push('}');
                        s
                    });
                    rows.push(row);
                }
                let _ = tx.send(rows);
            })
        };
        if spawned.is_err() {
            return out.err("cannot start the O3 build thread");
        }
        match rx.recv_timeout(std::time::Duration::from_secs(120)) {
            Ok(r) => rows.extend(r),
            Err(_) => rows.push("{\"o3\":\"still building after 120 s: `versions` shows what is installed\"}".into()),
        }
        let _k = crate::zone_alloc::kept();
        PINS.lock().unwrap_or_else(|e| e.into_inner()).push((n, q.as_str().to_string(), "o3", build.as_slice().to_vec()));
        rows.push(format!("{{\"pin\":\"pin{}\",\"tier\":\"o3\",\"note\":\"O3 code stays until a live patch or a pin replaces it\",\"more\":[{},{}]}}", n, json_str(&format!("tier {} o1", q)), json_str(&format!("versions {}", q))));
    }
    out.measured(&format!("tier {} {}", q, level), "owner: pins and rebuilds", &[]);
    for r in rows {
        out.line(&r);
    }
}

/// `cache`: where this session's code came from -- the warm cache's lookups by outcome (misses by
/// reason), the startup image, and the installed code by tier and origin (fresh = compiled in this
/// run). Markdown, answer first.
pub(crate) fn cmd_cache(req: &Req, out: &mut Out) {
    if req.pos.first().map(String::as_str) == Some("verify") {
        return cmd_cache_verify(req, out);
    }
    let up = crate::jit::current_unit();
    if up.is_null() {
        return out.err("no running unit");
    }
    let r = crate::owner::call_within(crate::owner::Class::Job, 10_000, move || -> Vec<String> {
        let u = unsafe { &*up };
        // installed code by (origin, tier)
        let mut by: std::collections::BTreeMap<(u8, u8), u64> = Default::default();
        let mut tiers: std::collections::BTreeSet<u8> = Default::default();
        for id in 0..u.fns.len() as u32 {
            let f = &u.fns[id as usize];
            if f.is_compiled() && f.code_len > 0 {
                let k = kind_at(u, f.code);
                *by.entry((k.origin, k.tier)).or_default() += 1;
                tiers.insert(k.tier);
            }
        }
        let mut rows = vec![crate::cache::warm_summary()];
        rows.push(String::new());
        let mut head = vec!["installed code from".to_string()];
        head.extend(tiers.iter().map(|t| crate::jit::CodeKind::new(*t, 0).tier_name().to_string()));
        head.push("all".into());
        rows.push(format!("| {} |", head.join(" | ")));
        rows.push(format!("|{}", "---|".repeat(head.len())));
        let origins: std::collections::BTreeSet<u8> = by.keys().map(|k| k.0).collect();
        for o in origins {
            let mut row = vec![crate::jit::CodeKind::new(0, o).origin_name().to_string()];
            let mut all = 0;
            for t in &tiers {
                let n = by.get(&(o, *t)).copied().unwrap_or(0);
                all += n;
                row.push(n.to_string());
            }
            row.push(all.to_string());
            rows.push(format!("| {} |", row.join(" | ")));
        }
        rows
    });
    match r {
        Some(rows) => {
            for l in rows {
                out.line(&l);
            }
            out.line("more: pf jit  versions <fn>  why-tier <fn>");
        }
        None => out.err(&format!("the owner did not answer in 10 s ({})", crate::owner::serving_note())),
    }
}

/// `cache verify [fn|all] [n=40]`: whether every inlined copy in the installed code is one an
/// edit rebuilds. The code's line table names each fn its build took in (an inline stack level);
/// an edit of that fn rebuilds the slots its own slots list as hosts (`inlined_into`, reload
/// hosts_of, transitively, with their twins), and code from the disk cache or the startup image
/// stays valid across sessions only through the inputs its entry recorded (the slots it inlined,
/// their body deps: the certificate). A copy no edit of its fn rebuilds keeps running the old
/// text after the edit (unless a patch-flag guard exits it: `guarded`); one the recorded inputs
/// miss too is taken from the cache again after an edit in a later session. Runs on the owner
/// (tens of ms for a few thousand slots).
pub(crate) fn cmd_cache_verify(req: &Req, out: &mut Out) {
    let q = req.pos.get(1).cloned().unwrap_or_else(|| "all".to_string());
    let n = req.num("n", 40) as usize;
    let up = crate::jit::current_unit();
    if up.is_null() {
        return out.err("no running unit");
    }
    let r = crate::owner::call_within(crate::owner::Class::Program, 120_000, move || -> Result<(String, Vec<String>), String> {
        let u = unsafe { &mut *up };
        let targets: Vec<u32> = if q == "all" {
            (0..u.fns.len() as u32).collect()
        } else {
            let mut v: Vec<u32> = crate::instrument::find_targets(u, &q, 64).into_iter().map(|x| x.0).collect();
            if v.is_empty() {
                return Err(format!("no fn or line matches `{}`{}", q, crate::instrument::closest(u, &q)));
            }
            v.sort_unstable();
            v.dedup();
            v
        };
        let c = check_copies(u, &targets, n);
        let rows = c
            .rows
            .iter()
            .map(|(x, ds, guarded, recorded)| {
                let names: Vec<String> = ds.iter().map(|&d| crate::lower::display_path(&u.prog, d)).collect();
                format!(
                    "{{\"host\":{},\"slot\":{},\"code\":{},\"copy_of\":{},\"guarded\":{},\"recorded_input\":{}}}",
                    json_str(&short(&crate::display_name(u, *x, 0), 140)),
                    x,
                    json_str(&label(kind_at(u, u.fns[*x as usize].code))),
                    json_str(&short(&names.join(" | "), 200)),
                    guarded,
                    recorded
                )
            })
            .collect();
        let by: Vec<String> = c.by_code.iter().map(|(k, v)| format!("{} {}", v, k)).collect();
        let head = format!(
            "{} untracked inlined copies of {} in {} slots' code ({} unguarded, {} missing from the recorded inputs{}); inline levels left out: {} without a position (generated code), {} in no fn item, {} in fns without a slot{}",
            c.untracked,
            c.copies,
            c.checked,
            c.unguarded,
            c.unrecorded,
            if by.is_empty() { String::new() } else { format!("; by code: {}", by.join(", ")) },
            c.positionless,
            c.unresolved,
            c.unmapped,
            if c.no_table > 0 { format!("; {} bodies without an inline table", c.no_table) } else { String::new() },
        );
        Ok((head, rows))
    });
    match r {
        Some(Ok((head, rows))) => {
            out.measured(&head, "owner: the installed code's line tables", &[]);
            for l in rows {
                out.line(&l);
            }
            out.line("more: versions <fn>  cache");
        }
        Some(Err(e)) => out.err(&e),
        None => out.err(&format!("the owner did not answer in 120 s ({})", crate::owner::serving_note())),
    }
}
