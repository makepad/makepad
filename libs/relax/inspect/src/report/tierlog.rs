//! `why-tier`: the answers from the tier-up decision records (relax_compiler::inspect::tierlog).

use relax_compiler::inspect::tierlog::*;

/// `why-tier stuck`: how many fns asked for O3 ended below it with nothing pending, by reason.
pub(crate) fn cmd_stuck(req: &crate::Req, out: &mut crate::Out) {
    let n = req.num("n", 20) as usize;
    let up = crate::jit::current_unit();
    if up.is_null() {
        return out.err("no running unit");
    }
    let r = crate::owner::call_within(crate::owner::Class::Job, 10_000, move || {
        let u = unsafe { &*up };
        let stuck = crate::jit::tier_stuck(u);
        let mut rows = vec![format!("{} fns are stuck below O3: their O3 build was asked for, and no queue, build or verdict is pending", stuck.len())];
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

/// ms of the run, for tables.
pub(crate) fn at_s(t_ns: u64) -> String {
    format!("{:.2}", t_ns as f64 / 1e9)
}

/// `why-tier <fn|@slot>`: why each slot of the fn is (not) at O3 -- the verdict first, then its
/// tier-up state now and its decision history (counts by kind, the last events).
pub(crate) fn cmd_why_tier(req: &crate::Req, out: &mut crate::Out) {
    let Some(q) = req.pos.first().cloned() else {
        return out.err("usage: why-tier <fn|file:line|@slot> | why-tier stuck [n=20]");
    };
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
                None => rows.push("decisions: none recorded beyond being armed (no queue, build or drop)".into()),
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
