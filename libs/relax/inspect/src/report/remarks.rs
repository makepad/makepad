//! `remarks`: the O3 tier's optimisation remarks (relax_compiler::inspect::remarks records them).

use relax_compiler::inspect::remarks::*;
use crate::jit::Unit;
use crate::{short, Out, Req};

const USAGE: &str = "usage: remarks <fn|@slot> [n=20] [json=1] [kind=all|inline|licm|bce|vec|spill|effect] [fresh=1]";

/// The default answer: Markdown, `n` rows per table.
fn markdown(fns: &[FnRemarks], n: usize) -> Vec<String> {
    let mut rows = Vec::new();
    for f in fns {
        let code = if f.tiers.is_empty() { "none".to_string() } else { f.tiers.join(", ") };
        let slot = f.slot.map_or_else(String::new, |s| format!(" (@{s})"));
        if f.inline.is_empty() && f.licm.is_empty() && f.bce.is_empty() && f.loops.is_empty() && f.spills.is_empty() && f.effects.is_empty() {
            rows.push(format!(
                "`{}`{}: {}; code: {}",
                short(&f.name, 100),
                slot,
                if f.recorded { "its last O3 build left no remark of these kinds (no call kept, no loop load or bounds check, no spill)" } else { "no O3 build recorded in this run (O3 code from the disk cache or the startup image carries no remarks: `remarks <fn> fresh=1` builds it again; why it is not at O3: `why-tier <fn>`)" },
                code
            ));
            continue;
        }
        let hot = f.inline.iter().filter(|r| r.1.hot).count();
        rows.push(format!("`{}`{}: its last O3 build kept {} call(s) ({} in hot blocks); code: {}", short(&f.name, 100), slot, f.inline.len(), hot, code));
        if !f.inline.is_empty() {
            rows.push(String::new());
            rows.push("| line | callee | hot | why it stayed a call |".into());
            rows.push("|---|---|---|---|".into());
        }
        for (at, r, callee, _) in f.inline.iter().take(n) {
            rows.push(format!("| {} | `{}` | {} | {} |", at.text("?"), short(&callee.replace('|', "/"), 80), if r.hot { "yes" } else { "" }, r.describe()));
        }
        if f.inline.len() > n {
            rows.push(format!("+{} more (n=)", f.inline.len() - n));
        }
        if !f.licm.is_empty() {
            rows.push(String::new());
            let kept = f.licm.iter().filter(|l| !l.2.hoisted()).count();
            rows.push(format!("licm: {} load(s) hoisted, {} left in their loop", f.licm.len() - kept, kept));
            rows.push("| load at | loop at | remark |".into());
            rows.push("|---|---|---|".into());
            // the ones left first
            let mut v: Vec<_> = f.licm.iter().collect();
            v.sort_by_key(|l| l.2.hoisted());
            for (at, lp, l, blocker) in v.into_iter().take(n) {
                let by = if blocker.line == 0 { String::new() } else { format!(" (at {})", blocker.text("?")) };
                rows.push(format!("| {} | {} | {}{} |", at.text("?"), lp.text("?"), l.reason.describe(), by));
            }
        }
        if !f.bce.is_empty() {
            rows.push(String::new());
            let gone = f.bce.iter().filter(|b| b.2.reason.eliminated()).count();
            rows.push(format!("bce: {} bounds check(s) removed, {} kept", gone, f.bce.len() - gone));
            rows.push("| check at | loop at | pass | remark |".into());
            rows.push("|---|---|---|---|".into());
            let mut v: Vec<_> = f.bce.iter().collect();
            v.sort_by_key(|b| b.2.reason.eliminated());
            for (at, lp, b) in v.into_iter().take(n) {
                rows.push(format!("| {} | {} | {} | {} |", at.text("?"), lp.text("-"), b.reason.pass(), b.reason.describe()));
            }
        }
        if !f.loops.is_empty() {
            rows.push(String::new());
            rows.push(format!("vectorisers: {} loop look(s), {} vectorised", f.loops.len(), f.loops.iter().filter(|l| l.1.done).count()));
            rows.push("| loop at | remark |".into());
            rows.push("|---|---|".into());
            for (at, l) in f.loops.iter().take(n) {
                rows.push(format!("| {} | {} |", at.text("?"), l.describe()));
            }
        }
        if !f.spills.is_empty() {
            rows.push(String::new());
            rows.push(format!("register allocation: {} value(s) spilled to stack slots ({} across calls, {} under pressure)", f.spills.len(), f.spills.iter().filter(|r| r.1.calls > 0).count(), f.spills.iter().filter(|r| r.1.pressure + 1 >= r.2).count()));
            rows.push("| defined at | spilled value |".into());
            rows.push("|---|---|".into());
            for (at, r, regs) in f.spills.iter().take(n) {
                rows.push(format!("| {} | {} |", at.text("(entry)"), r.describe(*regs)));
            }
            if f.spills.len() > n {
                rows.push(format!("+{} more spilled values", f.spills.len() - n));
            }
        }
        if !f.effects.is_empty() {
            rows.push(String::new());
            rows.push(format!("effects: {} violation(s) of its contract", f.effects.len()));
            rows.extend(f.effects.iter().take(n).map(|v| format!("- {v}")));
        }
    }
    rows
}

/// fresh=1: an O3 build now of each of `ids` that has no remarks in this run (O3 code from the
/// disk cache or the startup image), off the owner as tier-up builds.
fn build_fresh(up: *mut Unit, ids: Vec<u32>) -> Result<(), String> {
    let upv = up as usize;
    let r = crate::owner::call_within(crate::owner::Class::Job, 10_000, move || {
        let u = unsafe { &*(upv as *mut Unit) };
        (u.tier1.is_some(), ids.into_iter().filter(|&id| u.fns[id as usize].is_compiled()).collect::<Vec<u32>>())
    });
    let (o3, build) = r.ok_or_else(|| format!("the owner did not answer in 10 s ({})", crate::owner::serving_note()))?;
    if !o3 {
        return Err("O3 is off in this run (no tier-up): no O3 build to take remarks from".into());
    }
    if build.is_empty() {
        return Ok(());
    }
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let spawned = {
        let _k = crate::zone_alloc::kept();
        crate::run_threads::spawn("run-inspect-remarks", move || {
            crate::heap::exclude_this_thread();
            for id in build {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe { crate::jit::compile_tier1(upv as *mut Unit, id) }));
            }
            let _ = tx.send(());
        })
    };
    if spawned.is_err() {
        return Err("cannot start the O3 build thread".into());
    }
    rx.recv_timeout(std::time::Duration::from_secs(120)).map_err(|_| "the fresh O3 build still runs after 120 s: ask again without fresh=1".to_string())
}

/// `remarks <fn|@slot> [n=20] [json=1] [kind=..] [fresh=1]`: the O3 decisions of the fn's slots:
/// the calls the inliner kept (hot sites first) with the refusal and its numbers, the loads LICM
/// hoisted or left in their loops, the bounds checks removed or kept, the vectorisers' loops, the
/// spilled values, the violations of its effect contract, and the tier history of its code.
/// json=1: one `schema: 1` object; fresh=1: a slot without remarks in this run is built again.
pub(crate) fn cmd_remarks(req: &Req, out: &mut Out) {
    let Some(q) = req.pos.first().cloned() else {
        return out.err(USAGE);
    };
    let n = req.num("n", 20) as usize;
    let on = |k: &str| matches!(req.get(k), Some("1" | "true"));
    let (json_out, fresh) = (on("json"), on("fresh"));
    let kind = match Kind::parse(req.get("kind")) {
        Ok(k) => k,
        Err(e) => return out.err(&e),
    };
    let up = crate::jit::current_unit();
    if up.is_null() {
        return out.err("no running unit");
    }
    let upv = up as usize;
    let ids = crate::owner::call_within(crate::owner::Class::Job, 10_000, move || -> Result<Vec<u32>, String> {
        let u = unsafe { &*(upv as *mut Unit) };
        let ids: Vec<u32> = match q.strip_prefix('@').and_then(|s| s.parse::<u32>().ok()) {
            Some(id) if (id as usize) < u.fns.len() => vec![id],
            _ => crate::instrument::find_all(u, &q, 8).into_iter().map(|x| x.0).collect(),
        };
        if ids.is_empty() {
            return Err(format!("no fn matches `{}`{}; try: asm top", q, crate::instrument::closest(u, &q)));
        }
        Ok(ids)
    });
    let ids = match ids.unwrap_or_else(|| Err(format!("the owner did not answer in 10 s ({})", crate::owner::serving_note()))) {
        Ok(ids) => ids,
        Err(e) => return out.err(&e),
    };
    if fresh {
        let unbuilt: Vec<u32> = ids.iter().copied().filter(|&id| !recorded(id)).collect();
        if !unbuilt.is_empty() {
            if let Err(e) = build_fresh(up, unbuilt) {
                return out.err(&e);
            }
        }
    }
    let r = crate::owner::call_within(crate::owner::Class::Job, 10_000, move || {
        let u = unsafe { &*(upv as *mut Unit) };
        ids.iter().map(|&id| gather(u, id, kind, None)).collect::<Vec<FnRemarks>>()
    });
    let Some(fns) = r else {
        return out.err(&format!("the owner did not answer in 10 s ({})", crate::owner::serving_note()));
    };
    if json_out {
        return out.line(&json(&fns, kind));
    }
    for l in markdown(&fns, n) {
        out.line(&l);
    }
    out.line("more: remarks <fn> json=1 kind=licm|bce|..  remarks <fn> fresh=1  asm <fn> vs=rustc  versions <fn>  tier <fn> o3 fresh=1");
}

#[cfg(test)]
mod tests {
    use super::*;
    use relax_backend::remark::{BceReason, BceRemark, LicmReason, LicmRemark};
    use relax_codegen::opt::SiteRemark;

    fn at(file: &str, line: u32) -> Line {
        Line { file: file.into(), line }
    }

    /// The default answer keeps its tables and adds `licm:` and `bce:` summaries when present.
    #[test]
    fn remarks_markdown_names_licm_and_bce() {
        let f = FnRemarks {
            slot: Some(412),
            name: "<Foo as Bar<u32>>::baz".into(),
            tiers: vec!["O3 (installed)".into()],
            recorded: true,
            inline: vec![(at("lu.rs", 214), SiteRemark { pos: 1, callee: 88, why: relax_codegen::opt::WHY_NO_RULE, hot: true, size: 120, a: 0, b: 0 }, "core::iter::Zip<A, B>::next".into(), Some(88))],
            licm: vec![(at("lu.rs", 208), at("lu.rs", 205), LicmRemark { pos: 2, loop_pos: 3, reason: LicmReason::ParamCaptured, blocker_pos: 4 }, at("lu.rs", 199))],
            bce: vec![(at("lu.rs", 219), at("lu.rs", 205), BceRemark { pos: 5, loop_pos: 3, reason: BceReason::VariantBound })],
            ..Default::default()
        };
        let rows = markdown(&[f], 20).join("\n");
        assert!(rows.contains("(@412): its last O3 build kept 1 call(s) (1 in hot blocks)"), "{rows}");
        assert!(rows.contains("licm: 0 load(s) hoisted, 1 left in their loop") && rows.contains("(at lu.rs:199)"), "{rows}");
        assert!(rows.contains("bce: 0 bounds check(s) removed, 1 kept") && rows.contains("| lu.rs:219 | lu.rs:205 | version-bce |"), "{rows}");
        let none = FnRemarks { slot: Some(7), name: "f".into(), ..Default::default() };
        assert!(markdown(&[none], 20)[0].contains("no O3 build recorded"));
    }
}
