//! Which code runs (lane INSPECT-TIERS): every code body the JIT installed is one *code version*
//! of its slot -- an address range with the tier it was made at (baseline, O1, O2, O3, O3 with
//! guards, inspect's instrumented build, an error stub) and where it came from (compiled in this
//! run, the warm disk cache, the startup image, a live patch, inspect). The code tables record
//! that per body (jit::CodeKind), so frames, probes and `versions` say exactly which optimised
//! code a pc is in -- also without the owner -- and a frame whose position lies outside its
//! slot's fn is named as the inlined fn it is ("inlined into <slot> (its version)").
//!
//! Also here: finding the code that holds a fn's or a line's source *as inlined copies* in
//! other slots' code (their pc maps), `versions <fn>` and `tier <fn> o1|o3|auto`.

use super::{json_str, short};
use crate::jit::{Callee, CodeKind, FnKey, PcMap, Unit};
use std::sync::atomic::Ordering::Relaxed;

/// Source lines a slot's own fn spans: (file, first line, last line). Closures and twins are
/// their parent's / base's fn (a closure's source lies inside its parent fn).
pub fn fn_lines(u: &Unit, id: u32) -> Option<(u32, u32, u32)> {
    fn_lines_depth(u, id, 0)
}

fn fn_lines_depth(u: &Unit, id: u32, depth: u32) -> Option<(u32, u32, u32)> {
    if depth > 8 || id as usize >= u.fns.len() {
        return None;
    }
    match u.fns[id as usize].key() {
        FnKey::Inst(d, _) => def_lines(u, *d),
        FnKey::Plain(b) | FnKey::Sandbox(b) | FnKey::Ctfe(b) => fn_lines_depth(u, *b, depth + 1),
        FnKey::Closure(_, _, p) => fn_lines_depth(u, *p, depth + 1),
        _ => None,
    }
}

/// The lines of fn item `d` (None: not a fn with a body in a loaded file).
pub fn def_lines(u: &Unit, d: crate::program::DefId) -> Option<(u32, u32, u32)> {
    let def = u.prog.def(d);
    let file = u.prog.files.get(def.file as usize)?;
    let item = file.ast.item(def.item);
    if !matches!(item.kind, crate::ast::ItemKind::Fn(..)) {
        return None;
    }
    Some((def.file, file.line_col(item.lo).0 as u32, file.line_col(item.hi).0 as u32))
}

/// (file, line) of a RIR / pc-map position.
pub fn pos_line(u: &Unit, p: u64) -> Option<(u32, u32)> {
    if p == 0 {
        return None;
    }
    let file = relax_backend::rir::pos_file(p);
    let f = u.prog.files.get(file as usize)?;
    Some((file, f.line_col(p as u32).0 as u32))
}

/// Same source file (any loaded version of the path).
pub fn same_file(u: &Unit, a: u32, b: u32) -> bool {
    a == b || matches!((u.prog.file_paths.get(a as usize), u.prog.file_paths.get(b as usize)), (Some(x), Some(y)) if x == y)
}

/// A source range code is looked for in: a fn's lines or one line.
#[derive(Clone, Copy, Debug)]
pub struct Lines {
    pub file: u32,
    pub lo: u32,
    pub hi: u32,
}

impl Lines {
    pub fn holds(&self, u: &Unit, p: u64) -> bool {
        matches!(pos_line(u, p), Some((f, l)) if l >= self.lo && l <= self.hi && same_file(u, f, self.file))
    }
}

/// Whether a code body's pc map has an instruction in `lines`.
pub fn map_holds(u: &Unit, map: &PcMap, lines: &[Lines]) -> bool {
    let mut hit = false;
    map.each(|o, p| {
        // (the variable table's entries hold no positions)
        if o != relax_backend::dbgloc::PC_VARS && lines.iter().any(|l| l.holds(u, p)) {
            hit = true;
            return false;
        }
        true
    });
    hit
}

/// One code body of a slot.
pub struct Body<'a> {
    pub start: u64,
    pub len: u32,
    pub map: &'a PcMap,
    /// "installed" (the slot's code now), "replaced" (an earlier version, kept for rollback),
    /// "retired" (replaced by O3 code; frames may still run in it)
    pub state: &'static str,
    pub gen: u32,
}

/// Every code body of slot `id`: its code now first, then the replaced and retired ones.
pub fn bodies(u: &Unit, id: u32) -> Vec<Body<'_>> {
    let f = &u.fns[id as usize];
    let mut v = Vec::new();
    if f.is_compiled() && f.code_len > 0 {
        v.push(Body { start: f.code, len: f.code_len, map: &f.meta().pc_map, state: "installed", gen: f.patch_gen() });
    }
    for (c, l, m, g) in f.history().prev.iter().rev() {
        if *l > 0 && *c != f.code {
            v.push(Body { start: *c, len: *l, map: m, state: "replaced", gen: *g });
        }
    }
    for (c, l, m, _) in f.history().retired.iter().rev() {
        if *l > 0 && *c != f.code {
            v.push(Body { start: *c, len: *l, map: m, state: "retired", gen: 0 });
        }
    }
    v
}

/// The kind of the code body at `start` (the code tables: a leaf lock).
pub fn kind_at(u: &Unit, start: u64) -> CodeKind {
    u.code.read().unwrap_or_else(|e| e.into_inner()).kind_of(start)
}

/// A short label of a code version: "O3 warm-cache", "O1 fresh", "instrumented inspect".
pub fn label(k: CodeKind) -> String {
    format!("{} {}", k.tier_name(), k.origin_name())
}

/// One code body as a JSON object: slot, fn, tier, origin, address range, state, patch generation.
pub fn body_json(u: &Unit, id: u32, start: u64, len: u32, state: &str, gen: u32) -> String {
    let k = kind_at(u, start);
    let f = &u.fns[id as usize];
    let mut s = format!(
        "{{\"slot\":{},\"fn\":{},\"tier\":\"{}\",\"origin\":\"{}\",\"code\":\"{:#x}+{:#x}\",\"state\":\"{}\"",
        id,
        json_str(&short(&f.name(), 140)),
        k.tier_name(),
        k.origin_name(),
        start,
        len,
        state
    );
    if gen > 0 {
        s.push_str(&format!(",\"gen\":{}", gen));
    }
    if k.origin == crate::jit::origin::CACHE || k.origin == crate::jit::origin::IMAGE {
        s.push_str(&format!(",\"build\":{}", json_str(crate::jit::PROVENANCE)));
    }
    s.push('}');
    s
}

/// The installed code of slot `id` as JSON (`body_json` of its code now; "none" when it has none).
pub fn installed_json(u: &Unit, id: u32) -> String {
    let f = &u.fns[id as usize];
    if f.is_borrowed() && !f.is_compiled() {
        // SPEC-V: it runs its twin's code until its own build (background) is installed
        let twin = u.plain_twin_of(id).map_or(String::new(), |t| format!(" (#{} {})", t, short(&u.fns[t as usize].name(), 120)));
        return format!("{{\"slot\":{},\"fn\":{},\"state\":{}}}", id, json_str(&short(&f.name(), 140)), json_str(&format!("no code of its own yet: runs its unverified-mode twin's code{} until its own build (queued in the background) is installed", twin)));
    }
    if !f.is_compiled() || f.code_len == 0 {
        return format!("{{\"slot\":{},\"fn\":{},\"state\":\"no code (lazy: compiled on its next call)\"}}", id, json_str(&short(&f.name(), 140)));
    }
    body_json(u, id, f.code, f.code_len, "installed", f.patch_gen())
}

/// Slot `id`'s installed code before a change: its JSON and kind.
pub fn snapshot(u: &Unit, id: u32) -> (String, Option<CodeKind>) {
    let f = &u.fns[id as usize];
    (installed_json(u, id), (f.is_compiled() && f.code_len > 0).then(|| kind_at(u, f.code)))
}

/// The fields of an answer row about a slot inspect rebuilt: the code it replaced, the code now,
/// and what that means for the diagnosis.
pub fn patched_row(u: &Unit, id: u32, before: &(String, Option<CodeKind>), r: &Result<bool, String>) -> String {
    use crate::jit::tier;
    let now = installed_json(u, id);
    let mut s = format!("\"replaced\":{},\"now\":{}", before.0, now);
    let o3 = |t: u8| t == tier::O3 || t == tier::INSTRUMENTED_O3;
    if let (Ok(true), Some(k)) = (r, before.1) {
        let new = kind_at(u, u.fns[id as usize].code);
        if (o3(k.tier) && !o3(new.tier)) || (k.tier == tier::O2 && !o3(new.tier) && new.tier != tier::O2) {
            s.push_str(&format!(
                ",\"note\":{}",
                json_str(&format!(
                    "its {} code was replaced by {} code: while this is installed the {} code does not run (a miscompile there cannot show). Compare in place: `tier <fn> o3` / `tier <fn> o1`",
                    label(k),
                    label(new),
                    k.tier_name()
                ))
            ));
        }
    }
    if let Some(n) = super::patches::tier_note(u, id) {
        s.push_str(&format!(",\"tier_note\":{}", json_str(&n)));
    }
    s
}

/// The lines a target covers: a fn's (None) or one line of its file.
pub fn target_lines(u: &Unit, targets: &[(u32, Option<u32>)]) -> Vec<Lines> {
    let mut v: Vec<Lines> = Vec::new();
    for &(id, line) in targets {
        if let Some((file, lo, hi)) = fn_lines(u, id) {
            let l = match line {
                Some(l) => Lines { file, lo: l, hi: l },
                None => Lines { file, lo, hi },
            };
            if !v.iter().any(|x| x.file == l.file && x.lo == l.lo && x.hi == l.hi) {
                v.push(l);
            }
        }
    }
    v
}

/// The slots, other than `targets` and their own twins and closures, whose installed code holds an
/// inlined copy of them.
pub fn inliners(u: &Unit, targets: &[(u32, Option<u32>)]) -> Vec<u32> {
    let ids: Vec<u32> = targets.iter().map(|t| t.0).collect();
    let mut v: Vec<u32> = holders(u, &target_lines(u, targets), &[], false).into_iter().map(|x| x.0).filter(|&c| !own_slot(u, c, &ids)).collect();
    v.dedup();
    v
}

/// The slots whose installed code holds an inlined copy of `targets` (a fn or a line) are rebuilt
/// for `owner`: without inlining (probes, counters, breakpoints: they then call the instrumented
/// code) or, `pin`, at O1 (the pinned fn runs at O1 in them too). Later installs with a copy are
/// watched (patches::code_installed). On the owner. Returns one answer row per inliner.
pub unsafe fn cover_inliners(up: *mut Unit, owner: super::patches::Owner, targets: &[(u32, Option<u32>)], pin: bool) -> Vec<String> {
    let u = &*up;
    let ids: Vec<u32> = targets.iter().map(|t| t.0).collect();
    let lines = target_lines(u, targets);
    let mut rows = Vec::new();
    let found = inliners(u, targets);
    const MAX: usize = 64;
    for (k, &c) in found.iter().enumerate() {
        let u = &*up;
        let name = super::display_name(u, c, 0);
        if k >= MAX {
            rows.push(format!("{{\"inliner\":{},\"slot\":{},\"rebuilt\":false,\"why\":{}}}", json_str(&short(&name, 160)), c, json_str(&format!("more than {} slots hold an inlined copy: this one still runs unprobed", MAX))));
            continue;
        }
        let before = snapshot(u, c);
        let r = super::patches::add(up, c, owner, if pin { super::patches::Edit::Pin } else { super::patches::Edit::Uninline });
        let u = &*up;
        let still = map_holds(u, &u.fns[c as usize].meta().pc_map, &lines);
        let now_tier = kind_at(u, u.fns[c as usize].code).tier_name();
        let why = match (&r, pin, still) {
            (Ok(true), true, _) => "its code held an inlined copy: built again at O1 (the pinned fn runs at O1 here too)".to_string(),
            (Ok(true), false, false) => format!("its code held an inlined copy: built again ({}) without inlining the fn, so it calls the instrumented code", now_tier),
            (Ok(true), false, true) => "rebuilt without inlining, but its code still holds the line (a core adapter's inlined closure?): that copy runs unprobed".to_string(),
            (Ok(false), ..) => "the rebuild found no place: its inlined copy runs unprobed".to_string(),
            (Err(e), ..) => format!("not rebuilt ({}): its inlined copy runs unprobed", e),
        };
        rows.push(format!(
            "{{\"inliner\":{},\"slot\":{},\"rebuilt\":{},\"unprobed_copy\":{},\"why\":{},{}}}",
            json_str(&short(&name, 160)),
            c,
            matches!(r, Ok(true)),
            !pin && (still || !matches!(r, Ok(true))),
            json_str(&why),
            patched_row(u, c, &before, &r)
        ));
    }
    super::patches::watch(&*up, owner, lines, ids, pin);
    rows
}

/// What a JIT pc is in: its slot's code version and, when its source position lies outside the
/// slot's own fn, the fn whose inlined copy it is.
pub struct PcCode {
    pub slot: u32,
    pub start: u64,
    pub len: u32,
    pub kind: CodeKind,
    pub state: &'static str,
    pub gen: u32,
    /// file:line:col
    pub at: String,
    /// the inlined fn, when the pc's position lies outside the slot's own fn
    pub inlined: Option<Inlined>,
    /// the pc lies in a split body's patched path (relax_codegen::patched): its frame left the
    /// fast code at an exit after a patch of a fn the build inlined
    pub patched: bool,
}

/// The fn an inlined copy comes from.
pub struct Inlined {
    /// its slot, when the code's inlined slots name it
    pub slot: Option<u32>,
    pub name: String,
    /// the inline stack (the code's line table), innermost first: (fn, its def, file:line:col);
    /// the last level is the slot's own fn at the outermost call site. Empty: code made before
    /// the line table kept inline stacks (the fn was found by its source span)
    pub stack: Vec<(String, Option<crate::program::DefId>, String)>,
    /// a chain deeper than the context field holds
    pub lost: bool,
}

/// Copy the handles before any decode or type query, which can reenter the owner.
fn inlined(u: &Unit, start: u64) -> Option<Vec<Callee>> {
    u.code.read().unwrap_or_else(|e| e.into_inner()).inlined_at(start).map(<[Callee]>::to_vec)
}

/// The first `limit` names for a version report and the complete inline count.
pub fn inlined_names(u: &Unit, start: u64, limit: usize) -> Option<(Vec<String>, usize)> {
    let list = inlined(u, start)?;
    let names = list.iter().take(limit).map(|&c| {
        if let Some(slot) = u.resolve_callee(c).as_slot() {
            return u.fns[slot as usize].name().to_string();
        }
        u.callee_symbol(c).map(|s| s.0).unwrap_or_else(|| match c.as_ident() {
            Some((lin, id)) => format!("ident#{lin}:{id}"),
            None => "(unknown)".to_string(),
        })
    }).collect();
    Some((names, list.len()))
}

/// What the code body took in directly and what came through the host's RIR.
pub(super) fn inline_inputs(u: &Unit, id: u32, start: u64) -> Vec<Callee> {
    let mut inputs = inlined(u, start).unwrap_or_default();
    let mut work = vec![id];
    let mut seen = std::collections::HashSet::new();
    while let Some(s) = work.pop() {
        if !seen.insert(s) { continue; }
        if let Some(deps) = u.body_deps.get(&s) {
            for &c in deps {
                inputs.push(Callee::from_slot(c));
                work.push(c);
            }
        }
    }
    inputs
}

/// Finds which fn an inlined position belongs to: the slots the code inlined (O3 bodies record
/// them; O1 code its slot's body_deps), else any fn item of the file spanning the line.
pub struct Resolver {
    by_file: std::collections::HashMap<u32, Vec<(u32, u32, crate::program::DefId)>>,
    /// a file's fn items by byte span (lo, hi, def)
    by_file_bytes: std::collections::HashMap<u32, Vec<(u32, u32, crate::program::DefId)>>,
}

impl Resolver {
    pub fn new() -> Resolver {
        Resolver { by_file: Default::default(), by_file_bytes: Default::default() }
    }

    fn file_fns(&mut self, u: &Unit, file: u32) -> &[(u32, u32, crate::program::DefId)] {
        if !self.by_file.contains_key(&file) {
            let spans = u.prog.files.get(file as usize).map(|f| self.file_fn_bytes(u, file).iter()
                .map(|&(lo, hi, d)| (f.line_col(lo).0 as u32, f.line_col(hi).0 as u32, d)).collect()).unwrap_or_default();
            self.by_file.insert(file, spans);
        }
        &self.by_file[&file]
    }

    /// Every fn item of a file by its byte span (expansions included: their bytes follow the source).
    fn file_fn_bytes(&mut self, u: &Unit, file: u32) -> &[(u32, u32, crate::program::DefId)] {
        self.by_file_bytes.entry(file).or_insert_with(|| {
            let mut v = Vec::new();
            for &d in u.prog.defs_in_file(file) {
                let d = crate::program::DefId(d);
                let def = u.prog.def(d);
                if !matches!(def.kind, crate::program::DefKind::Fn | crate::program::DefKind::AssocFn) {
                    continue;
                }
                if let Some(f) = u.prog.files.get(def.file as usize) {
                    let item = f.ast.item(def.item);
                    if matches!(item.kind, crate::ast::ItemKind::Fn(..)) {
                        v.push((item.lo, item.hi, d));
                    }
                }
            }
            // An edit retargets a surviving def to the new file. Its old AST and item_defs
            // entry still identify the exact function at a byte of that version.
            if !u.prog.is_current_version(file) {
                if let Some(f) = u.prog.files.get(file as usize) {
                    for (i, item) in f.ast.items.iter().enumerate() {
                        if matches!(item.kind, crate::ast::ItemKind::Fn(..)) {
                            if let Some(&d) = u.prog.item_defs.get(&(file, i as u32)) {
                                if u.prog.def(d).file != file { v.push((item.lo, item.hi, d)); }
                            }
                        }
                    }
                }
            }
            v
        })
    }

    /// The fn a position inside slot `id`'s code at `start` comes from, when not its own.
    /// The innermost fn item spanning a position (by its file's fn items).
    pub fn fn_at(&mut self, u: &Unit, p: u64) -> Option<crate::program::DefId> {
        self.fns_at(u, p).first().copied()
    }

    /// Every fn item tied for the innermost span holding `p`: one, except where fns share a span
    /// (a `#[derive(..)]`'s impls all sit on the derive: Clone::clone, PartialEq::eq, Debug::fmt, ..).
    fn fns_at(&mut self, u: &Unit, p: u64) -> Vec<crate::program::DefId> {
        let Some((pf, pl)) = pos_line(u, p) else { return Vec::new() };
        // by bytes first: a macro's or derive's expansion has bytes of its own past the source (its
        // fns share the call's LINES, not their bytes), so the innermost item holding the byte is exact
        let b = p as u32;
        let mut by_byte: Option<(u32, crate::program::DefId)> = None;
        for &(lo, hi, d) in self.file_fn_bytes(u, pf) {
            if b >= lo && b < hi && by_byte.map_or(true, |x| hi - lo < x.0) {
                by_byte = Some((hi - lo, d));
            }
        }
        if let Some((_, d)) = by_byte {
            return vec![d];
        }
        let mut best = u32::MAX;
        let mut out = Vec::new();
        for &(lo, hi, d) in self.file_fns(u, pf) {
            if pl >= lo && pl <= hi {
                if hi - lo < best {
                    best = hi - lo;
                    out.clear();
                }
                if hi - lo == best {
                    out.push(d);
                }
            }
        }
        out
    }

    /// The fn an inlined level's position names: the innermost fn item spanning it; among fns that
    /// share that span (derived impls), the one the body at `start` inlined, else all of them named
    /// as one ambiguous level (never a wrong single name).
    fn level_fn(&mut self, u: &Unit, id: u32, inputs: &[Callee], symbols: &[(String, crate::program::DefId)], p: u64) -> (Option<crate::program::DefId>, Option<String>) {
        let ds = self.fns_at(u, p);
        if ds.len() <= 1 {
            return (ds.first().copied(), None);
        }
        // what the body took in: its inlined slots (O3) and, transitively, what their RIR (and the
        // slot's own) took in at O1 (a derived impl inlined into an O1 callee the O3 body inlined)
        let mut slots: Vec<u32> = inputs.iter().filter_map(|&c| u.resolve_callee(c).as_slot()).collect();
        slots.push(id);
        let mut seen = std::collections::HashSet::new();
        let mut inlined: Vec<crate::program::DefId> = symbols.iter().map(|s| s.1).collect();
        while let Some(c) = slots.pop() {
            if !seen.insert(c) || seen.len() > 4096 || (c as usize) >= u.fns.len() {
                continue;
            }
            if let FnKey::Inst(d, _) = *u.fns[c as usize].key() {
                inlined.push(d);
            }
            if let Some(deps) = u.body_deps.get(&c) {
                slots.extend(deps.iter().copied());
            }
        }
        let hit: Vec<crate::program::DefId> = ds.iter().copied().filter(|d| inlined.contains(d)).collect();
        if hit.len() == 1 {
            return (Some(hit[0]), None);
        }
        let pick = if hit.is_empty() { &ds } else { &hit };
        // `Vec3f::{clone|eq|fmt}`: the type once (generics and trait qualifiers dropped), the fns listed
        // without `::` inside the braces, so keys that take a name's last two segments keep it whole
        let plain: Vec<String> = pick.iter().map(|&d| super::asm_plain(&crate::lower::display_path(&u.prog, d))).collect();
        let ty = plain[0].rsplit_once("::").map_or(plain[0].as_str(), |x| x.0).rsplit("::").next().unwrap_or("").to_string();
        let mut fns: Vec<&str> = plain.iter().map(|n| n.rsplit("::").next().unwrap_or(n)).collect();
        fns.sort_unstable();
        fns.dedup();
        (None, Some(format!("{}::{{{}}} (derived, not resolved)", ty, fns.join("|"))))
    }

    /// The inline stack of position `p` in a body whose pc map is `map` (its inline entries,
    /// rir::inline_pc_entries): None when `p` is the body's own code.
    pub fn inline_stack(&mut self, u: &Unit, id: u32, start: u64, map: &PcMap, p: u64) -> Option<Inlined> {
        use relax_backend::rir::{pos_ctx, POS_CTX_LOST};
        if pos_ctx(p) == 0 {
            return None;
        }
        let mut table: Vec<u64> = Vec::new();
        map.each(|o, q| {
            if o == u32::MAX {
                table.push(q);
            }
            true
        });
        let pstr = |q: u64| u.pos_str(relax_backend::rir::pos_file(q), q as u32);
        let inputs = inlined(u, start).unwrap_or_default();
        let symbols: Vec<_> = inputs.iter().filter_map(|&c| {
            u.resolve_callee(c).as_ident()?;
            let (name, def) = u.callee_symbol(c)?;
            Some((name, def?))
        }).collect();
        let mut stack = Vec::new();
        let mut cur = p;
        let mut lost = false;
        for _ in 0..256 {
            let c = pos_ctx(cur);
            if c == 0 {
                break;
            }
            if c == POS_CTX_LOST || (c as usize) * 2 > table.len() {
                lost = true;
                break;
            }
            let (call, anchor) = (table[(c as usize - 1) * 2], table[(c as usize - 1) * 2 + 1]);
            // the callee's anchor (a position in its own body), else this level's own position
            // (where the pc is in that fn: it lies in its body too)
            let (mut def, mut amb) = self.level_fn(u, id, &inputs, &symbols, anchor);
            if def.is_none() && amb.is_none() {
                (def, amb) = self.level_fn(u, id, &inputs, &symbols, cur);
            }
            let name = match (def, amb) {
                (Some(d), _) => {
                    let mut matches = symbols.iter().filter(|s| s.1 == d);
                    match matches.next() {
                        Some((name, _)) if matches.all(|s| s.0 == *name) => name.clone(),
                        _ => crate::lower::display_path(&u.prog, d),
                    }
                }
                (None, Some(n)) => n,
                (None, None) => "(inlined fn)".to_string(),
            };
            stack.push((name, def, pstr(cur)));
            cur = call;
        }
        stack.push((super::display_name(u, id, 0), None, pstr(cur)));
        let (name, def) = (stack[0].0.clone(), stack[0].1);
        let slot = def.and_then(|d| {
            // A slot for a different specialization is not the inlined one.
            if symbols.iter().any(|s| s.1 == d) { return None; }
            u.fns.iter().position(|f| matches!(f.key(), FnKey::Inst(x, _) if *x == d)).map(|i| i as u32)
        });
        Some(Inlined { slot, name, stack, lost })
    }

    pub fn inlined_fn(&mut self, u: &Unit, id: u32, start: u64, p: u64) -> Option<Inlined> {
        let (pf, pl) = pos_line(u, p)?;
        let own = fn_lines(u, id);
        if let Some((f, lo, hi)) = own {
            if same_file(u, f, pf) && pl >= lo && pl <= hi {
                return None;
            }
        } else if !matches!(*u.fns[id as usize].key(), FnKey::Inst(..) | FnKey::Closure(..) | FnKey::Plain(..) | FnKey::Ctfe(..)) {
            // glue and shims: generated code, positions of what they forward to
            return None;
        }
        // candidates: what this body (O3) or the slot's RIR (O1) took in
        let mut best: Option<(u32, Callee, Option<String>)> = None;
        for c in inline_inputs(u, id, start) {
            let c = u.resolve_callee(c);
            let (lines, name) = match c.as_slot() {
                Some(id) => (fn_lines(u, id), None),
                None => {
                    let Some((name, Some(d))) = u.callee_symbol(c) else { continue };
                    (def_lines(u, d), Some(name))
                }
            };
            if let Some((f, lo, hi)) = lines {
                if same_file(u, f, pf) && pl >= lo && pl <= hi && best.as_ref().is_none_or(|b| hi - lo < b.0) {
                    best = Some((hi - lo, c, name));
                }
            }
        }
        if let Some((_, c, name)) = best {
            let name = match name { Some(n) => n, None => super::display_name(u, c.as_slot()?, 0) };
            return Some(Inlined { slot: c.as_slot(), name, stack: Vec::new(), lost: false });
        }
        // any fn item of the file that spans the line (innermost)
        let mut inner: Option<(u32, crate::program::DefId)> = None;
        for &(lo, hi, d) in self.file_fns(u, pf) {
            if pl >= lo && pl <= hi && inner.map_or(true, |x| hi - lo < x.0) {
                inner = Some((hi - lo, d));
            }
        }
        match inner {
            Some((_, d)) => Some(Inlined { slot: None, name: crate::lower::display_path(&u.prog, d), stack: Vec::new(), lost: false }),
            None => Some(Inlined { slot: None, name: format!("(inlined code of {}:{})", u.prog.file_paths.get(pf as usize).map(String::as_str).unwrap_or("?"), pl), stack: Vec::new(), lost: false }),
        }
    }
}

/// What JIT pc `pc` is in (on the owner or with the unit otherwise stable: reads slots).
pub fn describe_pc(u: &Unit, r: &mut Resolver, pc: u64) -> Option<PcCode> {
    let (start, len, id, kind, part) = {
        let t = u.code.read().unwrap_or_else(|e| e.into_inner());
        let (start, len, id) = t.entry_at(pc)?;
        (start, len, id, t.kind_of(start), t.function_base(start, pc) != start)
    };
    let all = bodies(u, id);
    let b = all.iter().find(|b| b.start == start);
    let (state, gen, map) = match b {
        Some(b) => (b.state, b.gen, Some(b.map)),
        None => ("replaced", 0, None),
    };
    let pos = map.and_then(|m| m.lookup((pc - start) as u32));
    let at = match pos {
        Some(p) => u.pos_str(relax_backend::rir::pos_file(p), p as u32),
        None => u.prog.file_paths.get(u.fns[id as usize].file as usize).cloned().unwrap_or_default(),
    };
    // the line table's inline stack, else (older code) the fn whose span holds the position
    let inlined = pos.and_then(|p| map.and_then(|m| r.inline_stack(u, id, start, m, p)).or_else(|| r.inlined_fn(u, id, start, p)));
    let patched = part || pos.is_some_and(relax_backend::rir::pos_patched);
    Some(PcCode { slot: id, start, len, kind, state, gen, at, inlined, patched })
}

/// Whether pc `pc` of slot `id`'s code body at `start` lies in a split body's patched path.
pub fn in_patched_path(u: &Unit, id: u32, start: u64, pc: u64) -> bool {
    {
        let t = u.code.read().unwrap_or_else(|e| e.into_inner());
        if !t.entry_at(pc).is_some_and(|(s, _, slot)| s == start && slot == id) { return false; }
        if t.function_base(start, pc) != start { return true; }
    }
    bodies(u, id).iter().find(|b| b.start == start).and_then(|b| b.map.lookup((pc - start) as u32)).is_some_and(relax_backend::rir::pos_patched)
}

/// The frame fields of a described pc: (fn name, file:line:col, module label, code JSON).
pub fn frame_fields(u: &Unit, c: &PcCode) -> (String, String, String, String) {
    let slot_name = super::display_name(u, c.slot, 0);
    let mut module = format!("jit/{}", label(c.kind));
    if c.state != "installed" {
        module.push_str(&format!(" ({})", c.state));
    }
    let mut code = format!(
        "{{\"slot\":{},\"tier\":\"{}\",\"origin\":\"{}\",\"code\":\"{:#x}+{:#x}\",\"state\":\"{}\"",
        c.slot,
        c.kind.tier_name(),
        c.kind.origin_name(),
        c.start,
        c.len,
        c.state
    );
    if c.gen > 0 {
        code.push_str(&format!(",\"gen\":{}", c.gen));
    }
    if c.kind.origin == crate::jit::origin::CACHE || c.kind.origin == crate::jit::origin::IMAGE {
        code.push_str(&format!(",\"build\":{}", json_str(crate::jit::PROVENANCE)));
    }
    if u.fns[c.slot as usize].is_instrumented(std::sync::atomic::Ordering::Acquire) {
        code.push_str(&format!(",\"inspect\":\"instrumented or pinned by {tool} inspect (probes)\"", tool = crate::tool_name()));
    }
    // code made inaccessible for good (invalid.rs): a frame in it parks at its next instruction
    if let Some(r) = crate::stale::lookup(c.start) {
        module.push_str(" INVALIDATED");
        code.push_str(&format!(",\"invalidated\":{}", json_str(&r.reason)));
    }
    if c.patched {
        module.push_str(&format!(" patched path of {}", short(&slot_name, 80)));
        code.push_str(&format!(",\"patched_path\":{}", json_str(&format!("runs the patched path of `{}`: it left the fast code at an exit after a patch of a fn the build inlined, and its copies call their fns", short(&slot_name, 140)))));
    }
    let name = match &c.inlined {
        Some(i) => {
            code.push_str(&format!(",\"inlined_into\":{}", json_str(&short(&slot_name, 140))));
            if let Some(cs) = i.slot {
                code.push_str(&format!(",\"inlined_slot\":{}", cs));
            }
            if i.stack.is_empty() {
                module.push_str(&format!(" inlined into {}", short(&slot_name, 80)));
                // code made before the line table kept inline stacks
                code.push_str(",\"call_site\":\"not recorded (code without an inline stack)\"");
            } else {
                let call = &i.stack[i.stack.len() - 1].2;
                module.push_str(&format!(" inlined at {} in {}", call, short(&slot_name, 80)));
                let levels: Vec<String> = i.stack.iter().map(|(n, _, at)| format!("{{\"fn\":{},\"at\":{}}}", json_str(&short(n, 140)), json_str(at))).collect();
                code.push_str(&format!(",\"call_site\":{},\"inline_stack\":[{}]", json_str(call), levels.join(",")));
                if i.lost {
                    code.push_str(",\"inline_stack_cut\":true");
                }
            }
            i.name.clone()
        }
        None => slot_name,
    };
    code.push('}');
    (name, c.at.clone(), module, code)
}

/// Without the owner (it is busy): the code tables still name the version.
pub fn frame_fields_no_owner(u: &Unit, pc: u64) -> Option<(String, String, String, String)> {
    let t = u.code.try_read().ok()?;
    let (start, len, id) = t.entry_at(pc)?;
    let k = t.kind_of(start);
    Some((
        format!("slot#{}+{:#x}", id, pc - start),
        String::new(),
        format!("jit/{}", label(k)),
        format!("{{\"slot\":{},\"tier\":\"{}\",\"origin\":\"{}\",\"code\":\"{:#x}+{:#x}\",\"state\":\"? (owner busy)\"}}", id, k.tier_name(), k.origin_name(), start, len),
    ))
}

/// A report uses the slot's stored diagnostic name; resolving its display name needs the owner.
pub fn report_name(u: &Unit, pc: u64) -> Option<String> {
    let t = u.code.try_read().ok()?;
    let Some((start, _, id)) = t.entry_at(pc) else {
        return t.glue_at(pc).map(|(_, name)| name.to_string());
    };
    let name = crate::jit::slot_name(id)?;
    Some(format!("{name} (slot#{id}+{:#x})", pc - start))
}

/// JIT code that is no fn body: a shared runtime entry, a slot's thunk, its lazy stub, or a veneer
/// (a branch to a host function or a far target): (name, module label). A profile sample on one
/// is the cost of reaching the callee (a fetch of a thunk line that is not in the i-cache).
pub fn glue_name(u: &Unit, pc: u64) -> Option<(String, &'static str)> {
    if u.thunk_receivers.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|range| range.contains(&pc)) {
        return Some(("[thunk receiver]".to_string(), "jit/glue thunk"));
    }
    {
        let code = u.code.read().unwrap_or_else(|e| e.into_inner());
        if let Some((_, name)) = code.glue_at(pc) {
            return Some((name.to_string(), "jit/glue"));
        }
    }
    // the hop between a slot's table word and its body word: the live harness's entry mark, or
    // an aux unit's plain thunk
    if let Some((id, _, marked)) = u.entry_thunk_at(pc).filter(|e| (e.0 as usize) < u.fns.len()) {
        let name = super::display_name(u, id, 0);
        return Some(if marked { (format!("[entry mark of {}]", name), "jit/glue entry mark") } else { (format!("[entry thunk of {}]", name), "jit/glue entry") });
    }
    for (kind, what, module) in [(0usize, "thunk of", "jit/glue thunk"), (1, "lazy stub of", "jit/glue stub")] {
        if let Some((id, _)) = u.slots.find(kind, pc).filter(|(id, _)| (*id as usize) < u.fns.len()) {
            return Some((format!("[{} {}]", what, super::display_name(u, id, 0)), module));
        }
    }
    // a call counter's stub (tier record word 2: where the slot's counting stub is)
    #[cfg(target_arch = "aarch64")]
    let cs = relax_backend::arm64::COUNT_STUB_SIZE as u64;
    #[cfg(not(target_arch = "aarch64"))]
    let cs = relax_backend::x64::COUNT_STUB_SIZE as u64;
    for id in 0..u.fns.len() as u32 {
        if !u.slots.has_seg(relax_backend::rir::SlotTable::locate(id).0) {
            break;
        }
        let stub = unsafe { (*(u.slots.tier(id) as *const std::sync::atomic::AtomicU64).add(2)).load(Relaxed) };
        if stub != 0 && pc >= stub && pc < stub + cs {
            return Some((format!("[count stub of {}]", super::display_name(u, id, 0)), "jit/glue count"));
        }
    }
    let v = u.veneers.try_lock().ok()?;
    let (target, _) = v.iter().find(|(_, &at)| pc >= at && pc < at + 16)?;
    let to = match u.code.try_read().ok().and_then(|t| t.entry_at(*target)) {
        Some((_, _, id)) => super::display_name(u, id, 0),
        None => match u.slots.find(0, *target).filter(|(id, _)| (*id as usize) < u.fns.len()) {
            Some((id, _)) => format!("thunk of {}", super::display_name(u, id, 0)),
            None => super::symbols::host_symbol(*target).map_or(format!("{:#x}", target), |s| s.0),
        },
    };
    Some((format!("[veneer to {}]", to), "jit/glue veneer"))
}

// ------------------------------------------------------------------ inlined copies

/// Slots (other than `skip`) whose code holds an instruction of `lines` (their installed code;
/// also an older body a thread may still run, when `all` is set): (slot, body start, state).
pub fn holders(u: &Unit, lines: &[Lines], skip: &[u32], all: bool) -> Vec<(u32, u64, &'static str)> {
    let mut out = Vec::new();
    if lines.is_empty() {
        return out;
    }
    for id in 0..u.fns.len() as u32 {
        if skip.contains(&id) {
            continue;
        }
        let f = &u.fns[id as usize];
        if !f.is_compiled() {
            continue;
        }
        // (a body is only read when the slot's file or what it inlined could hold the lines: any
        // file; the pc map decides)
        for b in bodies(u, id) {
            if b.state != "installed" && !all {
                continue;
            }
            if map_holds(u, b.map, lines) {
                out.push((id, b.start, b.state));
            }
        }
    }
    out
}

/// The slots that are the target fn itself for `lines` of a fn query: the target slots and their
/// twins and closures (whose source is inside the fn).
pub fn own_slot(u: &Unit, id: u32, targets: &[u32]) -> bool {
    let mut s = id;
    for _ in 0..8 {
        if targets.contains(&s) {
            return true;
        }
        s = match *u.fns[s as usize].key() {
            FnKey::Plain(b) | FnKey::Sandbox(b) | FnKey::Ctfe(b) => b,
            FnKey::Closure(_, _, p) => p,
            _ => return false,
        };
    }
    false
}

// ------------------------------------------------------------------ tier <fn> o1|o3|auto

/// The `tier` pins: (pin, query, tier asked, target slots).
pub static PINS: relax_session::sync::Mutex<Vec<(u32, String, &'static str, Vec<u32>)>> = relax_session::sync::Mutex::new(Vec::new());

/// The pin a slot is under: "o1 (pin<n>)" / "o3 (pin<n>)".
pub fn pin_of(id: u32) -> Option<String> {
    PINS.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|p| p.3.contains(&id)).map(|p| format!("{} (pin{}: tier {} {})", p.2, p.0, p.1, p.2))
}

/// The live pins as owners (`probes` lists their slots).
pub fn pin_owners() -> Vec<(super::patches::Owner, String)> {
    PINS.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|p| p.2 == "o1").map(|p| (super::patches::Owner::Pin(p.0), format!("tier {} o1", p.1))).collect()
}

// ------------------------------------------------------------------ probes: where each one is

/// `probes`: per probe / group / pin, the code versions it is on -- every slot it rebuilt (the fn
/// itself, inliners rebuilt to call it, pinned inliners), the code there now and the code it
/// replaced. Asks the owner briefly (2 s); None when it is busy.
pub fn owner_rows(owners: Vec<(super::patches::Owner, String)>) -> Option<Vec<String>> {
    if owners.is_empty() {
        return Some(Vec::new());
    }
    let up = crate::jit::current_unit();
    if up.is_null() {
        return None;
    }
    crate::owner::call_within(crate::owner::Class::Job, 2_000, move || {
        let u = unsafe { &*up };
        let mut rows = Vec::new();
        for (owner, what) in owners {
            for (slot, role, before) in super::patches::owner_slots(u, owner) {
                let replaced = if before == 0 {
                    "\"none (the slot had no code: lazy)\"".to_string()
                } else {
                    let b = bodies(u, slot);
                    let (len, state, gen) = b.iter().find(|x| x.start == before).map_or((0, "replaced", 0), |x| (x.len, x.state, x.gen));
                    body_json(u, slot, before, len, state, gen)
                };
                rows.push(format!(
                    "{{\"on\":\"{}\",\"what\":{},\"slot\":{},\"role\":\"{}\",\"now\":{},\"replaced\":{}}}",
                    owner.label(),
                    json_str(&short(&what, 120)),
                    slot,
                    role,
                    installed_json(u, slot),
                    replaced
                ));
            }
        }
        rows
    })
}

/// The fn item slot `id` runs: an instance's own, a twin's base's, a closure's enclosing fn's.
pub(super) fn slot_def(u: &Unit, id: u32) -> Option<crate::program::DefId> {
    let mut s = id;
    for _ in 0..8 {
        if s as usize >= u.fns.len() {
            return None;
        }
        match u.fns[s as usize].key() {
            FnKey::Inst(d, _) => return Some(*d),
            FnKey::Plain(b) | FnKey::Sandbox(b) | FnKey::Ctfe(b) => s = *b,
            FnKey::Closure(_, _, p) => s = *p,
            _ => return None,
        }
    }
    None
}

/// What `cache verify` found in the code of a set of slots.
#[derive(Default)]
pub struct CopyCheck {
    /// slots with installed code
    pub checked: u64,
    /// inlined copies their line tables name (one per inlined fn per slot)
    pub copies: u64,
    /// copies no edit of their fn rebuilds: an edit leaves them running the old text
    pub untracked: u64,
    /// of those, the ones no patch flag of the fn guards
    pub unguarded: u64,
    /// of those, the ones the inputs the code was recorded with miss (a later session's edit
    /// leaves the entry valid)
    pub unrecorded: u64,
    /// inline levels without a source position (generated code: glue, shims) and levels whose
    /// position no fn item spans
    pub positionless: u64,
    pub unresolved: u64,
    /// levels in fns no slot runs (a trait's declaration a call shim forwards through)
    pub unmapped: u64,
    /// bodies with inline positions but no inline table (code from before the tables)
    pub no_table: u64,
    /// untracked copies by the host code's tier and origin
    pub by_code: std::collections::BTreeMap<String, u64>,
    /// the first `n` untracked copies: (host slot, the inlined fn items, guarded, recorded)
    pub rows: Vec<(u32, Vec<crate::program::DefId>, bool, bool)>,
}

/// The inlined copies in the installed code of `targets` that no edit of the inlined fn
/// rebuilds (see cmd_cache_verify), the first `n` of them listed. On the owner.
pub fn check_copies(u: &mut Unit, targets: &[u32], n: usize) -> CopyCheck {
    u.fold_linked_copies();
    let mut by_def: crate::fxhash::HashMap<crate::program::DefId, Vec<Callee>> = Default::default();
    // The reverse of reload's host walk. Include slotless copies, also
    // through intermediate wrappers, and each twin's base.
    let mut took: crate::fxhash::HashMap<u32, Vec<Callee>> = Default::default();
    for c in 0..u.fns.len() as u32 {
        if let Some(d) = slot_def(u, c) {
            by_def.entry(d).or_default().push(Callee::from_slot(c));
        }
        let f = &u.fns[c as usize];
        for &h in u.copies_of(c).iter() {
            took.entry(h).or_default().push(Callee::from_slot(c));
        }
        if let FnKey::Plain(b) | FnKey::Sandbox(b) | FnKey::Ctfe(b) = *f.key() {
            took.entry(c).or_default().push(Callee::from_slot(b));
        }
    }
    for c in u.ident_copy_inputs() {
        if let Some((d, _)) = u.callee_item(c) { by_def.entry(d).or_default().push(c); }
        for &h in u.ident_copies_of(c) {
            took.entry(h).or_default().push(c);
        }
    }
    let mut r = Resolver::new();
    let mut fns_at: std::collections::HashMap<u64, Vec<crate::program::DefId>> = Default::default();
    let mut out = CopyCheck::default();
    for &x in targets {
        let f = &u.fns[x as usize];
        if !f.is_compiled() || f.code_len == 0 {
            continue;
        }
        out.checked += 1;
        let start = f.code;
        let own = slot_def(u, x);
        // the line table's inline levels (call, anchor) and, per level, a position inside it
        let mut table: Vec<u64> = Vec::new();
        let mut inside: std::collections::HashMap<u64, u64> = Default::default();
        f.meta().pc_map.each(|o, p| {
            if o == u32::MAX {
                table.push(p);
            } else if o != relax_backend::dbgloc::PC_VARS {
                let c = relax_backend::rir::pos_ctx(p);
                if c != 0 && c != relax_backend::rir::POS_CTX_LOST {
                    inside.entry(c).or_insert(p);
                }
            }
            true
        });
        if table.is_empty() {
            out.no_table += !inside.is_empty() as u64;
            continue;
        }
        // per level the fn items it can be (one; several where they share a span: derived impls)
        let mut levels: Vec<Vec<crate::program::DefId>> = Vec::new();
        for c in 1..=(table.len() / 2) as u64 {
            let at: Vec<u64> = [Some(table[(c as usize - 1) * 2 + 1]), inside.get(&c).copied()].into_iter().flatten().filter(|&p| p as u32 != 0).collect();
            if at.is_empty() {
                out.positionless += 1;
                continue;
            }
            let mut ds = Vec::new();
            for p in at {
                ds = fns_at.entry(p).or_insert_with(|| r.fns_at(u, p)).clone();
                if !ds.is_empty() {
                    break;
                }
            }
            if ds.is_empty() {
                out.unresolved += 1;
            } else if !ds.iter().any(|d| Some(*d) == own) {
                ds.sort_unstable();
                levels.push(ds);
            }
        }
        levels.sort_unstable();
        levels.dedup();
        if levels.is_empty() {
            continue;
        }
        // The callees an edit of which rebuilds this code, and the inputs
        // its entry recorded (what it inlined and their transitive body deps).
        let mut reach = crate::fxhash::HashSet::default();
        let mut work = vec![Callee::from_slot(x)];
        while let Some(c) = work.pop() {
            if reach.insert(c) {
                if let Some(v) = c.as_slot().and_then(|s| took.get(&s)) {
                    work.extend(v.iter().copied());
                }
            }
        }
        let mut rec = crate::fxhash::HashSet::default();
        let mut work = inlined(u, start).unwrap_or_default();
        work.push(Callee::from_slot(x));
        while let Some(c) = work.pop() {
            let c = u.resolve_callee(c);
            if rec.insert(c) {
                if let Some(d) = c.as_slot().and_then(|s| u.body_deps.get(&s)) {
                    work.extend(d.iter().copied().map(Callee::from_slot));
                }
            }
        }
        let kind = kind_at(u, start);
        for ds in levels {
            out.copies += 1;
            let inputs: Vec<_> = ds.iter().flat_map(|d| by_def.get(d).into_iter().flatten().copied()).collect();
            if inputs.is_empty() {
                out.unmapped += 1;
                continue;
            }
            if inputs.iter().any(|c| reach.contains(c)) {
                continue;
            }
            out.untracked += 1;
            let guarded = inputs.iter().filter_map(|c| c.as_slot()).any(|s| u.copy_hosts_of(s).binary_search(&x).is_ok());
            let recorded = inputs.iter().any(|c| rec.contains(c));
            out.unguarded += !guarded as u64;
            out.unrecorded += !recorded as u64;
            *out.by_code.entry(label(kind)).or_default() += 1;
            if out.rows.len() < n {
                out.rows.push((x, ds, guarded, recorded));
            }
        }
    }
    out
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&PINS, relax_session::sync::Mutex::new(Vec::new()));
}
