//! `probe`: compiling a probe an agent wrote, its aggregates and removal (relax_compiler::inspect::probes runs in the hooked code).

use relax_compiler::inspect::probes::*;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::{Relaxed, SeqCst}};
use std::sync::Arc;
use relax_session::sync::Mutex;
use crate::{json_str, now_ms, short, Out, Req};

/// The probe's parameters as (name, T) when every one is a shared reference `name: &T` (the by-name
/// form: locals and parameters in scope at a line).
pub(crate) fn by_name_params(u: &crate::jit::Unit, probe: crate::program::DefId) -> Option<Vec<(String, crate::types::TyId)>> {
    use crate::types::TyKind;
    let sig = u.tcx.fn_sig(&u.prog, probe)?;
    let def = u.prog.def(probe);
    let file = &u.prog.files[def.file as usize];
    let crate::ast::ItemKind::Fn(fsig, _, _) = &file.ast.item(def.item).kind else { return None };
    let names: Vec<String> = file
        .ast
        .list(file.ast.fn_sig(*fsig).params)
        .iter()
        .map(|p| match file.ast.pat(p.pat) {
            crate::ast::Pat::Ident { name, .. } => file.text(*name).to_string(),
            _ => "_".into(),
        })
        .collect();
    if names.len() != sig.params(&u.tcx.tys).len() || names.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    for (n, t) in names.iter().zip(sig.params(&u.tcx.tys).iter()) {
        match u.tcx.tys.kind(u.tcx.tys.erase_all_regions(*t)) {
            TyKind::Ref(false, inner, _) => out.push((n.clone(), *inner)),
            _ => return None,
        }
    }
    Some(out)
}

/// Checks the probe fn's parameters against the hooked slot's: same count and types, a by-value
/// type that needs dropping declared `ManuallyDrop<T>`, `&mut` only with `mutate`.
pub(crate) fn check_params(u: &crate::jit::Unit, hooked: u32, probe: crate::program::DefId, mutate: bool) -> Result<(), String> {
    use crate::types::TyKind;
    // a SPEC-V twin (`[unverified]`) runs its base slot's fn: same signature
    let crate::jit::FnKey::Inst(d, gargs) = crate::instrument::base_key(u, hooked) else { return Err("the hooked slot is not a fn instance".into()) };
    let hs = u.tcx.fn_sig(&u.prog, *d).ok_or("the hooked fn has no signature")?;
    let ps = u.tcx.fn_sig(&u.prog, probe).ok_or("the probe fn has no signature")?;
    if ps.n_generics != 0 {
        return Err("the probe fn must not be generic".into());
    }
    // types modulo regions (late-bound ones included: the probe's `&[u8]` is the hooked fn's
    // `&'a [u8]`), aliases normalized: the same values in the same registers
    let env = crate::tcx::TypingEnv::fully_monomorphized(&u.prog);
    let key = |t: crate::types::TyId| u.tcx.tys.erase_all_regions(u.tcx.normalize_erasing_late_bound_regions(&u.prog, env, t));
    let hp: Vec<crate::types::TyId> = hs.params(&u.tcx.tys).iter().map(|t| key(u.tcx.tys.subst(*t, gargs))).collect();
    let pp: Vec<crate::types::TyId> = ps.params(&u.tcx.tys).iter().map(|t| key(*t)).collect();
    let show = |t: crate::types::TyId| crate::typeck::ty_to_string(false, &u.prog, &u.tcx, t);
    // two types that print the same: where they differ (another crate revision of the same item,
    // ...), with crate and definition ids
    let differ = |h: crate::types::TyId, p: crate::types::TyId| {
        let (a, b) = (show(h), show(p));
        if a != b {
            return (a, b);
        }
        let (a, b) = (crate::typeck::ty_to_string_paths(&u.prog, &u.tcx, h), crate::typeck::ty_to_string_paths(&u.prog, &u.tcx, p));
        if a != b {
            return (a, b);
        }
        (format!("{} (type #{})", a, h.0), format!("{} (type #{})", b, p.0))
    };
    if hp.len() != pp.len() {
        let want: Vec<String> = hp.iter().map(|t| show(*t)).collect();
        return Err(format!("the probe takes {} parameter(s), the hooked fn {}: ({})", pp.len(), hp.len(), want.join(", ")));
    }
    for (k, (h, p)) in hp.iter().zip(pp.iter()).enumerate() {
        let same = h == p;
        let wrapped = match u.tcx.tys.kind(*p) {
            TyKind::Adt(ad, args, _) => u.prog.def_path(*ad).ends_with("ManuallyDrop") && u.tcx.tys.list(*args).first() == Some(h),
            _ => false,
        };
        if !same && !wrapped {
            let (a, b) = differ(*h, *p);
            return Err(format!("parameter {}: the hooked fn has `{}`, the probe `{}`", k + 1, a, b));
        }
        if same && u.needs_drop_glue(*h) {
            return Err(format!("parameter {}: `{}` is dropped by the hooked fn -- declare it `std::mem::ManuallyDrop<{}>` in the probe", k + 1, show(*h), show(*h)));
        }
        if !mutate && matches!(u.tcx.tys.kind(*h), TyKind::Ref(true, _, _)) {
            return Err(format!("parameter {}: `{}` gives the probe write access -- add mutate=1 to allow it", k + 1, show(*h)));
        }
    }
    Ok(())
}

pub(crate) fn add(hook: &str, src: Vec<u8>, mutate: bool, low: bool) -> Result<(Arc<Probe>, Vec<String>, Vec<String>), String> {
    let up = crate::jit::current_unit();
    if up.is_null() {
        return Err("no running unit".into());
    }
    let id = NEXT.fetch_add(1, SeqCst) as u32;
    let path = crate::staged_path(&format!("probe_{}.rs", id));
    // (on disk too: an error's line is the agent's own text)
    let _ = std::fs::write(&path, &src);
    let hook = hook.to_string();
    let src_text = String::from_utf8_lossy(&src).into_owned();
    crate::owner_loading(30_000, || -> Result<Result<(Arc<Probe>, Vec<String>, Vec<String>), crate::FrontBusy>, String> {
        let u = unsafe { &mut *up };
        let found = crate::instrument::find_targets(u, &hook, 8);
        if found.is_empty() {
            return Err(format!("no compiled fn or line matches `{}`{}", hook, crate::instrument::closest(u, &hook)));
        }
        // the probe is a child module of the hooked fn's module: its private items, its `use`s
        // and `crate::` paths are the probe's too
        let scope = match crate::instrument::base_key(u, found[0].0) {
            crate::jit::FnKey::Inst(d, _) => crate::modules::scope_of(u, *d),
            _ => return Err("the hooked slot is not a fn instance".into()),
        };
        let name = format!("__relax_probe_{}", id);
        let v = u.prog.child_parse_snapshot(scope, &name, &path).parse(src.clone()).map_err(|e| format!("{}: {}", path, e))?;
        let (child, _) = match unsafe { crate::modules::load_in_module(up, scope, &name, v) } {
            Ok(c) => c,
            Err(crate::modules::InModuleErr::FrontBusy) => return Ok(Err(crate::FrontBusy)),
            Err(crate::modules::InModuleErr::Errors(e)) => return Err(e.join("\n")),
        };
        let u = unsafe { &mut *up };
        let sym = u.prog.syms.get("probe").ok_or("the probe module has no `fn probe`")?;
        let pd = *u.prog.mods[child as usize].values.get(&sym).ok_or("the probe module has no `fn probe`")?;
        let probe_slot = u.fn_id(crate::jit::FnKey::Inst(pd, Vec::new()));
        let mut lines = Vec::new();
        let mut slots = Vec::new();
        let mut ok: Vec<(u32, Option<u32>)> = Vec::new();
        // by name: every probe parameter is `&T`, at a file:line -- locals and parameters in scope
        // there, by the probe parameters' names
        let by_name = by_name_params(u, pd);
        for (slot, line, fname) in found {
            match (&by_name, line) {
                (Some(_), Some(_)) => ok.push((slot, line)),
                _ => match check_params(u, slot, pd, mutate) {
                    Ok(()) => ok.push((slot, line)),
                    Err(e) => lines.push(format!(
                        "{}: not hooked: {}{}",
                        fname,
                        e,
                        if line.is_some() { " (or name locals in scope: every parameter `name: &T`)" } else { "" }
                    )),
                },
            }
        }
        // the probe's record and the edits that name it are kept state (the program heap: the
        // probe code keeps calling in)
        let _kept = crate::zone_alloc::kept();
        let (p, idx) = register_probe(id, &hook, emit_exprs(&src_text));
        crate::patches::with_low_tier(low, || {
        let mut rows = Vec::new();
        let owner = crate::patches::Owner::Probe(id);
        for &(slot, line) in &ok {
            let u = unsafe { &*up };
            let fname = u.display_name(slot).into_owned();
            let file = crate::codever::fn_lines(u, slot).map_or(u32::MAX, |x| x.0);
            let edit = match (&by_name, line) {
                (Some(params), Some(l)) => crate::patches::Edit::ProbeLocals {
                    idx,
                    point: Arc::new(crate::lower::ProbePoint { slot, line: l, probe_slot, params: params.clone() }),
                },
                _ => crate::patches::Edit::Probe { idx, probe_slot, line: line.map(|l| (file, l)) },
            };
            let before = crate::codever::snapshot(u, slot);
            let r = unsafe { crate::patches::add(up, slot, owner, edit) };
            let u = unsafe { &*up };
            rows.push(format!("{{\"hooked_slot\":{},\"fn\":{},\"hooked\":{},{}}}", slot, json_str(&short(&fname, 160)), matches!(r, Ok(true)), crate::codever::patched_row(u, slot, &before, &r)));
            match r {
                Ok(true) => {
                    slots.push(slot);
                    lines.push(format!("{}: hooked", fname));
                }
                Ok(false) => lines.push(format!("{}: line not found in its code", fname)),
                Err(e) => lines.push(format!("{}: not hooked: {}", fname, e)),
            }
        }
        // inlined copies of the hooked fn / line in other slots' code: rebuilt to call it
        if !slots.is_empty() {
            rows.extend(unsafe { crate::codever::cover_inliners(up, owner, &ok, false) });
        }
        *p.slots.lock().unwrap_or_else(|e| e.into_inner()) = slots;
        Ok(Ok((p, lines, rows)))
        })
    })
}

/// A new probe's record (its index): kept state whatever the caller's phase.
pub(crate) fn register_probe(id: u32, hook: &str, emits: Vec<(u32, Vec<String>)>) -> (Arc<Probe>, u64) {
    let _k = crate::zone_alloc::kept();
    let p = Arc::new(Probe {
        id,
        hook: hook.to_string(),
        slots: Mutex::new(Vec::new()),
        on: AtomicBool::new(true),
        hits: AtomicU64::new(0),
        ns: AtomicU64::new(0),
        timed: AtomicU64::new(0),
        failed: Mutex::new(None),
        agg: Mutex::new(Aggregates::default()),
        emits,
    });
    let mut ps = PROBES.lock().unwrap_or_else(|e| e.into_inner());
    ps.push(p.clone());
    (p, ps.len() as u64 - 1)
}

/// `remove`, with a row per slot saying which code is back.
pub(crate) fn remove_rows(id: Option<u32>) -> (usize, Vec<String>) {
    let up = crate::jit::current_unit();
    let take: Vec<Arc<Probe>> = PROBES.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|p| id.map_or(true, |k| k == p.id) && !p.slots.lock().unwrap_or_else(|e| e.into_inner()).is_empty()).cloned().collect();
    for p in &take {
        p.on.store(false, SeqCst);
    }
    let ids: Vec<u32> = take.iter().map(|p| p.id).collect();
    let rows = crate::owner::call_within(crate::owner::Class::Program, 10_000, move || {
        let mut rows = Vec::new();
        for id in ids {
            let owner = crate::patches::Owner::Probe(id);
            let slots = crate::patches::owner_slots(owner);
            unsafe { crate::patches::remove_owner(up, owner) };
            let u = unsafe { &*up };
            for (slot, role, _) in slots {
                rows.push(format!("{{\"removed\":\"P{}\",\"slot\":{},\"role\":\"{}\",\"back\":{}}}", id, slot, role, crate::codever::installed_json(u, slot)));
            }
        }
        rows
    }).unwrap_or_default();
    for p in &take {
        p.slots.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
    (take.len(), rows)
}

pub(crate) fn read_json(p: &Probe, n_recent: usize) -> Vec<String> {
    let a = p.agg.lock().unwrap_or_else(|e| e.into_inner());
    let mut out = Vec::new();
    // the latest emitted values first (newest last), each with its fields when the emit named them
    let now = now_ms();
    let skip = a.recent.len().saturating_sub(n_recent);
    for (t, line, v) in a.recent.iter().skip(skip) {
        out.push(format!("{{\"emit\":{},\"ago_ms\":{},\"line\":{}{}}}", json_str(v), now.saturating_sub(*t), line, named_fields(p, *line, v)));
    }
    if skip > 0 {
        out.push(format!("{{\"emits_not_shown\":{},\"kept\":{}}}", skip, a.recent.len()));
    }
    let mut counts: Vec<(&String, &u64)> = a.counts.iter().collect();
    counts.sort_unstable_by(|x, y| y.1.cmp(x.1).then(x.0.cmp(y.0)));
    for (k, v) in counts.iter().take(30) {
        out.push(format!("{{\"count\":{},\"n\":{}}}", json_str(k), v));
    }
    let mut hk: Vec<&String> = a.hists.keys().collect();
    hk.sort_unstable();
    for k in hk.iter().take(20) {
        let h = &a.hists[*k];
        let b: Vec<String> = h.buckets.iter().enumerate().filter(|x| *x.1 > 0).map(|(i, c)| format!("[{},{}]", if i == 0 { 0.0 } else { (2f64).powi(i as i32 - 1) }, c)).collect();
        out.push(format!("{{\"hist\":{},\"n\":{},\"min\":{},\"max\":{},\"mean\":{},\"log2_buckets\":[{}]}}", json_str(k), h.n, h.min, h.max, h.sum / h.n.max(1) as f64, b.join(",")));
    }
    let mut sk: Vec<&String> = a.samples.keys().collect();
    sk.sort_unstable();
    for k in sk.iter().take(20) {
        let (seen, v) = &a.samples[*k];
        let vs: Vec<String> = v.iter().take(32).map(|x| json_str(x)).collect();
        out.push(format!("{{\"sample\":{},\"seen\":{},\"values\":[{}]}}", json_str(k), seen, vs.join(",")));
    }
    out.push(format!("{{\"emitted\":{},\"emit_dropped\":{}}}", a.emitted, a.emit_dropped));
    out
}

/// `probe add <fn|file:line> <probe.rs | code> [mutate=1]` | `probe list` | `probe read P<n>` |
/// `probe rm <P<n>|all>`
pub(crate) fn cmd(req: &Req, out: &mut Out) {
    // a Splash line (`game.splash:76`) or a Splash probe (`SP3`): the script VM's line probes
    let sub = req.pos.first().map(String::as_str).unwrap_or("list");
    let target = req.pos.get(1).map(String::as_str).unwrap_or("");
    let splash = match sub {
        "add" => target.rsplit_once(':').is_some_and(|(f, _)| f.ends_with(".splash")),
        "read" | "rm" => target.starts_with("SP"),
        _ => false,
    };
    if splash {
        if !crate::host_query("sprobe", req, out) {
            out.err(&format!("Splash line probes need a host with Splash VMs ({tool} run of a makepad app)", tool = crate::tool_name()));
        }
        return;
    }
    match sub {
        "add" => {
            // the client sends the code (or a file's path) as `code`; a typed line has it as words
            let src = req.get("code").map(str::to_string).or_else(|| (req.pos.len() > 2).then(|| req.pos[2..].join(" ")));
            let (Some(hook), Some(src)) = (req.pos.get(1), src) else {
                out.err("usage: probe add <fn|file:line> <probe.rs file | code with `fn probe(..)`> [mutate=1]");
                return;
            };
            // a file path, else the code itself
            let code = match std::fs::read(src.trim()) {
                Ok(b) => b,
                Err(_) => src.into_bytes(),
            };
            match add(hook, code, req.get("mutate") == Some("1"), req.get("tier").is_some_and(|t| t.eq_ignore_ascii_case("o1"))) {
                Ok((p, lines, rows)) => {
                    out.measured(&format!("probe P{} at {}", p.id, p.hook), "owner: module load + instrumented builds", &[]);
                    for r in rows {
                        out.line(&r);
                    }
                    out.line(&format!("{{\"probe\":\"P{}\",\"hooked\":{},\"notes\":[{}],\"more\":[\"probe read P{}\",\"probe list\",\"probe rm P{}\",\"events follow=1 on=probe\"]}}", p.id, p.slots.lock().unwrap_or_else(|e| e.into_inner()).len(), lines.iter().map(|l| json_str(l)).collect::<Vec<_>>().join(","), p.id, p.id));
                }
                Err(e) => out.err(&e),
            }
        }
        "list" => {
            out.measured("probes", "probe counters", &[]);
            // the Splash line probes (SP<n>) first
            let _ = crate::host_query("sprobe", req, out);
            for p in PROBES.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|p| !p.slots.lock().unwrap_or_else(|e| e.into_inner()).is_empty()) {
                let (hits, ns, timed) = (p.hits.load(Relaxed), p.ns.load(Relaxed), p.timed.load(Relaxed));
                let failed = p.failed.lock().unwrap_or_else(|e| e.into_inner()).clone();
                out.line(&format!(
                    "{{\"probe\":\"P{}\",\"at\":{},\"slots\":{},\"on\":{},\"hits\":{},\"us_per_hit\":{:.3}{}}}",
                    p.id,
                    json_str(&p.hook),
                    p.slots.lock().unwrap_or_else(|e| e.into_inner()).len(),
                    p.on.load(Relaxed),
                    hits,
                    ns as f64 / 1e3 / timed.max(1) as f64,
                    failed.map(|f| format!(",\"failed\":{}", json_str(&short(&f, 200)))).unwrap_or_default()
                ));
            }
        }
        "read" => {
            let Some(id) = req.pos.get(1).and_then(|s| s.trim_start_matches('P').parse::<u32>().ok()) else {
                out.err("usage: probe read P<n>");
                return;
            };
            let ps = PROBES.lock().unwrap_or_else(|e| e.into_inner());
            match ps.iter().find(|p| p.id == id && !p.slots.lock().unwrap_or_else(|e| e.into_inner()).is_empty()).cloned() {
                Some(p) => {
                    drop(ps);
                    out.measured(&format!("probe P{} aggregates ({} hits)", p.id, p.hits.load(Relaxed)), "probe tables", &[]);
                    let n = req.get("n").and_then(|v| v.parse::<usize>().ok()).unwrap_or(12).clamp(1, RECENT);
                    for l in read_json(&p, n) {
                        out.line(&l);
                    }
                }
                None => out.err(&format!("no probe P{}", id)),
            }
        }
        "rm" => {
            let w = req.pos.get(1).map(String::as_str).unwrap_or("all");
            let id = if w == "all" { None } else { w.trim_start_matches('P').parse::<u32>().ok() };
            let (n, rows) = remove_rows(id);
            for r in rows {
                out.line(&r);
            }
            out.line(&format!("{{\"removed\":{}}}", n));
        }
        _ => out.err("usage: probe add <fn|file:line> <probe.rs|code> [mutate=1] | list | read P<n> | rm <P<n>|all>"),
    }
}
