//! `remarks`: the O3 tier's optimisation remarks (relax_compiler::inspect::remarks records them).

use relax_compiler::inspect::remarks::*;
use crate::{json_str, short, Out, Req};

/// `remarks <fn|@slot> [n=20]`: the O3 decisions of the fn's slots: the calls the inliner kept
/// (hot sites first) with the refusal and its numbers, the tier history of its code.
pub(crate) fn cmd_remarks(req: &Req, out: &mut Out) {
    let Some(q) = req.pos.first().cloned() else {
        return out.err("usage: remarks <fn|@slot> [n=20]");
    };
    let n = req.num("n", 20) as usize;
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
            return Err(format!("no fn matches `{}`{}; try: asm top", q, crate::instrument::closest(u, &q)));
        }
        let mut rows = Vec::new();
        for id in ids {
            let f = &u.fns[id as usize];
            let mut v = inline_of(id);
            let tiers: Vec<String> = crate::codever::bodies(u, id).iter().map(|b| format!("{} ({})", crate::codever::label(crate::codever::kind_at(u, b.start)), b.state)).collect();
            let built = INLINE.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|m| m.contains_key(&id));
            if v.is_empty() && spills_of(id).is_empty() && loops_of(id).is_empty() {
                rows.push(format!(
                    "`{}` (@{}): {}; code: {}",
                    short(&f.name, 100),
                    id,
                    if built { "its last O3 build kept no call as a call and spilled no value" } else { "no O3 build recorded in this run (O3 code from the disk cache or the startup image carries no remarks: `tier <fn> o3 fresh=1` builds it again; why it is not at O3: `why-tier <fn>`)" },
                    if tiers.is_empty() { "none".into() } else { tiers.join(", ") }
                ));
                continue;
            }
            v.sort_by_key(|r| (!r.hot, r.pos));
            let hot = v.iter().filter(|r| r.hot).count();
            rows.push(format!("`{}` (@{}): its last O3 build kept {} call(s) ({} in hot blocks); code: {}", short(&crate::display_name(u, id, 0), 100), id, v.len(), hot, tiers.join(", ")));
            if !v.is_empty() {
                rows.push(String::new());
                rows.push("| line | callee | hot | why it stayed a call |".into());
                rows.push("|---|---|---|---|".into());
            }
            for r in v.iter().take(n) {
                let at = crate::codever::pos_line(u, r.pos).map(|(fi, l)| format!("{}:{}", u.prog.file_paths.get(fi as usize).map(|p| p.rsplit('/').next().unwrap_or(p)).unwrap_or("?"), l)).unwrap_or_else(|| "?".into());
                let callee = if (r.callee as usize) < u.fns.len() { crate::display_name(u, r.callee, 0) } else { format!("fn#{}", r.callee) };
                rows.push(format!("| {} | `{}` | {} | {} |", at, short(&callee.replace('|', "/"), 80), if r.hot { "yes" } else { "" }, r.describe()));
            }
            if v.len() > n {
                rows.push(format!("+{} more (n=)", v.len() - n));
            }
            let lp = loops_of(id);
            if !lp.is_empty() {
                rows.push(String::new());
                rows.push(format!("vectorisers: {} loop look(s), {} vectorised", lp.len(), lp.iter().filter(|l| l.done).count()));
                rows.push("| loop at | remark |".into());
                rows.push("|---|---|".into());
                for l in lp.iter().take(n) {
                    let at = crate::codever::pos_line(u, l.pos).map(|(fi, ln)| format!("{}:{}", u.prog.file_paths.get(fi as usize).map(|p| p.rsplit('/').next().unwrap_or(p)).unwrap_or("?"), ln)).unwrap_or_else(|| "?".into());
                    rows.push(format!("| {} | {} |", at, l.describe()));
                }
            }
            let mut sp = spills_of(id);
            if !sp.is_empty() {
                // the most used first: their stack traffic costs most
                sp.sort_by_key(|r| (std::cmp::Reverse(r.uses), r.pos));
                rows.push(String::new());
                rows.push(format!("register allocation: {} value(s) spilled to stack slots ({} across calls, {} under pressure)", sp.len(), sp.iter().filter(|r| r.calls > 0).count(), sp.iter().filter(|r| r.pressure + 1 >= usable_regs(r.flt)).count()));
                rows.push("| defined at | spilled value |".into());
                rows.push("|---|---|".into());
                for r in sp.iter().take(n) {
                    let at = crate::codever::pos_line(u, r.pos).map(|(fi, l)| format!("{}:{}", u.prog.file_paths.get(fi as usize).map(|p| p.rsplit('/').next().unwrap_or(p)).unwrap_or("?"), l)).unwrap_or_else(|| "(entry)".into());
                    rows.push(format!("| {} | {} |", at, r.describe(usable_regs(r.flt))));
                }
                if sp.len() > n {
                    rows.push(format!("+{} more spilled values", sp.len() - n));
                }
            }
        }
        Ok(rows)
    });
    match r.unwrap_or_else(|| Err(format!("the owner did not answer in 10 s ({})", crate::owner::serving_note()))) {
        Ok(rows) => {
            for l in rows {
                out.line(&l);
            }
            out.line("more: asm <fn> vs=rustc  versions <fn>  tier <fn> o3 fresh=1");
        }
        Err(e) => out.err(&e),
    }
    let _ = json_str;
}
