//! `why-tier`: the answers from the tier-up decision records (relax_compiler::inspect::tierlog).

use relax_compiler::inspect::tierlog::*;

/// `why-tier uncounted`: the slots whose count stub is out of the slot while they still count
/// (other code was installed over it): their calls are not counted.
/// `why-tier stuck`: how many hot fns ended below O3 with nothing pending, by reason.
pub(crate) fn cmd_stuck(req: &crate::Req, out: &mut crate::Out) {
    let n = req.num("n", 20) as usize;
    let up = crate::jit::current_unit();
    if up.is_null() {
        return out.err("no running unit");
    }
    let r = crate::owner::call_within(crate::owner::Class::Job, 10_000, move || {
        let u = unsafe { &*up };
        let stuck = crate::jit::tier_stuck(u);
        let mut rows = vec![format!("{} hot fns are stuck below O3: their calls stopped being counted, and no queue, build, counted window or verdict is pending", stuck.len())];
        for (why, ids) in crate::jit::tier_stuck_reasons(&stuck) {
            rows.push(format!("{} x {}", ids.len(), why));
            rows.push("| slot | fn | code |".into());
            rows.push("|---|---|---|".into());
            for id in ids.iter().take(n) {
                let f = &u.fns[*id as usize];
                rows.push(format!("| S{} | `{}` | {} |", id, crate::short(&crate::display_name(u, *id, 0), 80), crate::codever::label(crate::codever::kind_at(u, f.code))));
            }
            if ids.len() > n {
                rows.push(format!("+{} more (n=)", ids.len() - n));
            }
        }
        rows
    });
    match r {
        Some(rows) => {
            for l in rows {
                out.line(&l);
            }
            out.line("more: why-tier @<slot>");
        }
        None => out.err("the owner did not answer in 10 s"),
    }
}

pub(crate) fn cmd_uncounted(req: &crate::Req, out: &mut crate::Out) {
    let n = req.num("n", 20) as usize;
    let up = crate::jit::current_unit();
    if up.is_null() {
        return out.err("no running unit");
    }
    let r = crate::owner::call_within(crate::owner::Class::Job, 10_000, move || {
        let u = unsafe { &*up };
        let v = crate::jit::tier_uncounted(u);
        let never = v.iter().filter(|x| x.1).count();
        let mut rows = vec![format!("{} slots are not counted: {} with their count stub replaced while they count, {} of a counted kind never armed (installed without a count stub): they never queue O3", v.len(), v.len() - never, never)];
        if !v.is_empty() {
            rows.push("| slot | fn | code | why |".into());
            rows.push("|---|---|---|---|".into());
            for &(id, never) in v.iter().take(n) {
                let f = &u.fns[id as usize];
                rows.push(format!("| S{} | `{}` | {} | {} |", id, crate::short(&crate::display_name(u, id, 0), 80), crate::codever::label(crate::codever::kind_at(u, f.code)), if never { "never armed" } else { "stub replaced" }));
            }
            if v.len() > n {
                rows.push(format!("+{} more (n=)", v.len() - n));
            }
        }
        rows
    });
    match r {
        Some(rows) => {
            for l in rows {
                out.line(&l);
            }
            out.line("more: why-tier @<slot>");
        }
        None => out.err("the owner did not answer in 10 s"),
    }
}

/// `why-tier parked`: the slots PGO parked in their counted code (a window of less than
/// PGO_MIN_WORK instructions a second of their own work: no O3 build while that holds), ranked by
/// the work of their last window, with the running share of all of it, their code now and whether
/// an O2 body was built (the code a parked slot gave up for its counted code).
pub(crate) fn cmd_parked(req: &crate::Req, out: &mut crate::Out) {
    let n = req.num("n", 20) as usize;
    let up = crate::jit::current_unit();
    if up.is_null() {
        return out.err("no running unit");
    }
    let mut v = crate::jit::tier_parked(crate::jit::wall_ns());
    v.sort_unstable_by_key(|p| (std::cmp::Reverse(p.1), p.0));
    let r = crate::owner::call_within(crate::owner::Class::Job, 10_000, move || {
        let u = unsafe { &*up };
        let v: Vec<_> = v.into_iter().filter(|p| (p.0 as usize) < u.fns.len()).collect();
        let o2 = |id: u32| crate::codever::bodies(u, id).iter().map(|b| b.start).collect::<Vec<u64>>().into_iter().any(|s| crate::codever::kind_at(u, s).tier == crate::jit::tier::O2);
        let with_o2: Vec<bool> = v.iter().map(|p| o2(p.0)).collect();
        let total: u128 = v.iter().map(|p| p.1 as u128).sum();
        let share = |k: usize| if total == 0 { 0.0 } else { v.iter().take(k).map(|p| p.1 as u128).sum::<u128>() as f64 * 100.0 / total as f64 };
        let mut rows = vec![format!(
            "{} slots are parked in their counted code (a window of less than {} instructions a second of their own work: no O3 build while that holds); their last windows: {:.1}M instructions a second, the top 100 {:.1}% of it, the top 1000 {:.1}%; {} have an O2 body",
            v.len(),
            crate::jit::pgo_min_work(),
            total as f64 / 1e6,
            share(100),
            share(1000),
            with_o2.iter().filter(|&&b| b).count()
        )];
        if !v.is_empty() {
            rows.push("| slot | fn | insts/s last window | insts/s this window | this window s | cum % | code | O2 body |".into());
            rows.push("|---|---|---:|---:|---:|---:|---|---|".into());
            let mut cum = 0u128;
            for (k, &(id, last, so_far, win)) in v.iter().take(n).enumerate() {
                cum += last as u128;
                let f = &u.fns[id as usize];
                rows.push(format!(
                    "| S{} | `{}` | {} | {} | {:.1} | {:.1} | {} | {} |",
                    id,
                    crate::short(&crate::display_name(u, id, 0), 80),
                    last,
                    so_far,
                    win as f64 / 1e9,
                    if total == 0 { 0.0 } else { cum as f64 * 100.0 / total as f64 },
                    crate::codever::label(crate::codever::kind_at(u, f.code)),
                    if with_o2[k] { "yes" } else { "no" }
                ));
            }
            if v.len() > n {
                rows.push(format!("+{} more (n=)", v.len() - n));
            }
        }
        rows
    });
    match r {
        Some(rows) => {
            for l in rows {
                out.line(&l);
            }
            out.line("more: why-tier @<slot>  tier @<slot> o3");
        }
        None => out.err("the owner did not answer in 10 s"),
    }
}

/// ms of the run, for tables.
pub(crate) fn at_s(t_ns: u64) -> String {
    format!("{:.2}", t_ns as f64 / 1e9)
}

/// `why-tier <fn|@slot>`: why each slot of the fn is (not) at O3 -- the verdict first, then its
/// tier-up state now and its decision history (counts by kind, the last events).
pub(crate) fn cmd_why_tier(req: &crate::Req, out: &mut crate::Out) {
    // run-ahead O3's counters, when the run has it
    if let Some(line) = crate::jit::ahead_o3_line() {
        out.line(&line);
    }
    let Some(q) = req.pos.first().cloned() else {
        return out.err("usage: why-tier <fn|file:line|@slot> | why-tier stuck [n=20] | why-tier uncounted [n=20] | why-tier parked [n=20]");
    };
    if q == "uncounted" {
        return cmd_uncounted(req, out);
    }
    if q == "parked" {
        return cmd_parked(req, out);
    }
    if q == "stuck" {
        return cmd_stuck(req, out);
    }
    let q2 = q.clone();
    let up = crate::jit::current_unit();
    if up.is_null() {
        return out.err("no running unit");
    }
    let r = crate::owner::call_within(crate::owner::Class::Job, 10_000, move || -> Result<Vec<String>, String> {
        let u = unsafe { &*up };
        let ids: Vec<u32> = match q.strip_prefix('@').and_then(|s| s.parse::<u32>().ok()) {
            Some(id) if (id as usize) < u.fns.len() => vec![id],
            _ => crate::instrument::find_all(u, &q, 8).into_iter().map(|x| x.0).collect(),
        };
        if ids.is_empty() {
            return Err(format!("no fn matches `{}`{}", q, crate::instrument::closest(u, &q)));
        }
        let kind = |a: u64| crate::codever::label(crate::codever::kind_at(u, a));
        let mut rows = Vec::new();
        let (_, lost, untracked) = history(u32::MAX);
        for id in ids {
            let (verdict, state) = crate::jit::tier_explain(u, id);
            rows.push(format!("`{}` (S{}): {}", crate::short(&crate::display_name(u, id, 0), 100), id, verdict));
            rows.push("| what | now |".into());
            rows.push("|---|---|".into());
            for (w, v) in state {
                rows.push(format!("| {} | {} |", w, v.replace('|', "/")));
            }
            match history(id).0 {
                Some(h) => {
                    let counts: Vec<String> = (1..ev::N).filter(|&k| h.n[k] > 0).map(|k| format!("{} {}", ev::NAMES[k], h.n[k])).collect();
                    rows.push(format!("decisions: {}", counts.join(", ")));
                    rows.push("| at s | decision |".into());
                    rows.push("|---|---|".into());
                    for e in &h.recent {
                        rows.push(format!("| {} | {} |", at_s(e.t), describe(e, &kind)));
                    }
                }
                None => rows.push("decisions: none recorded beyond being armed (no cost check, queue, build or drop)".into()),
            }
            rows.push(String::new());
        }
        if lost > 0 {
            rows.push(format!("(the tier log's ring overflowed: {} events lost between drains)", lost));
        }
        if untracked > 0 {
            rows.push(format!("(the tier log tracks at most {} slots: {} events of other slots not kept)", MAX_SLOTS, untracked));
        }
        Ok(rows)
    });
    match r.unwrap_or_else(|| Err(format!("the owner did not answer in 10 s ({})", crate::owner::serving_note()))) {
        Ok(rows) => {
            for l in rows {
                out.line(&l);
            }
            out.line(&format!("more: versions {q2}  remarks {q2}  tier {q2} o3  count {q2}"));
        }
        Err(e) => out.err(&e),
    }
}
