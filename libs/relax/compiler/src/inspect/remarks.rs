//! Optimisation remarks: what the O3 tier decided about a fn and why, recorded at every O3 build
//! (cheap: the inliner's own refusals, kept as fixed-size records) and queryable afterwards
//! (`remarks <fn>`, and `asm` names the reason next to each call it kept). Keyed by slot; a slot's
//! next O3 build replaces its remarks.

use super::json_str;
use crate::jit::Unit;
use relax_backend::remark::{BceRemark, LicmRemark, LoopRemark, SpillRemark};
use relax_codegen::opt::SiteRemark;
use relax_types::effects::EffectViolation;
use std::collections::HashMap;

/// One kind of remark, per slot.
type PerSlot<T> = relax_session::sync::Mutex<Option<HashMap<u32, Vec<T>>>>;

pub static INLINE: PerSlot<SiteRemark> = relax_session::sync::Mutex::new(None);
static SPILLS: PerSlot<SpillRemark> = relax_session::sync::Mutex::new(None);
static LOOPS: PerSlot<LoopRemark> = relax_session::sync::Mutex::new(None);
static LICM: PerSlot<LicmRemark> = relax_session::sync::Mutex::new(None);
static BCE: PerSlot<BceRemark> = relax_session::sync::Mutex::new(None);

fn record<T: Clone>(m: &PerSlot<T>, id: u32, v: Vec<T>) {
    let _k = crate::zone_alloc::kept();
    // a copy in the kept heap: `v` was built in the O3 job's arena (a shrink moves it only when
    // it has spare capacity; an exact-sized one stayed behind as a job survivor)
    let v = v.to_vec();
    m.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).insert(id, v);
}

fn of<T: Clone>(m: &PerSlot<T>, id: u32) -> Vec<T> {
    m.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|m| m.get(&id).cloned()).unwrap_or_default()
}

/// The values slot `id`'s last O3 build spilled (the register allocator's choices).
pub fn record_spills(id: u32, v: Vec<SpillRemark>) {
    record(&SPILLS, id, v);
}

/// The spilled values of slot `id`'s last O3 build.
pub fn spills_of(id: u32) -> Vec<SpillRemark> {
    of(&SPILLS, id)
}

/// The loads LICM moved out of slot `id`'s last O3 build's loops or left in them, and why.
pub fn record_licm(id: u32, v: Vec<LicmRemark>) {
    record(&LICM, id, v);
}

/// The LICM remarks of slot `id`'s last O3 build.
pub fn licm_of(id: u32) -> Vec<LicmRemark> {
    of(&LICM, id)
}

/// What became of the bounds checks of slot `id`'s last O3 build.
pub fn record_bce(id: u32, v: Vec<BceRemark>) {
    record(&BCE, id, v);
}

/// The bounds-check remarks of slot `id`'s last O3 build.
pub fn bce_of(id: u32) -> Vec<BceRemark> {
    of(&BCE, id)
}

/// Slot `id` has remarks of an O3 build in this run.
pub fn recorded(id: u32) -> bool {
    INLINE.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|m| m.contains_key(&id))
}

/// Usable registers per class on this target (int, float) for the spill remarks' wording.
pub fn usable_regs(flt: bool) -> u32 {
    match (relax_backend::asm::Arch::host(), flt) {
        #[cfg(not(target_arch = "aarch64"))]
        (relax_backend::asm::Arch::X64, false) => 14,
        #[cfg(not(target_arch = "aarch64"))]
        (relax_backend::asm::Arch::X64, true) => 16,
        #[cfg(target_arch = "aarch64")]
        (relax_backend::asm::Arch::Arm64, false) => 27,
        #[cfg(target_arch = "aarch64")]
        (relax_backend::asm::Arch::Arm64, true) => 32,
    }
}

/// The loops slot `id`'s last O3 build's vectorisers looked at, and how far each got.
pub fn record_loops(id: u32, v: Vec<LoopRemark>) {
    record(&LOOPS, id, v);
}

/// The vectoriser remarks of slot `id`'s last O3 build.
pub fn loops_of(id: u32) -> Vec<LoopRemark> {
    of(&LOOPS, id)
}

static COUNTS: relax_session::sync::Mutex<Option<HashMap<u32, Vec<(u64, u64)>>>> = relax_session::sync::Mutex::new(None);

/// The PGO counts slot `id`'s O3 code was built from: (source position, executions of its block
/// in the counted window), one entry per position and block, sorted by position.
pub fn record_counts(id: u32, f: &relax_backend::rir::Func) {
    let _k = crate::zone_alloc::kept();
    let mut v: Vec<(u64, u64)> = Vec::new();
    for b in f.blocks.iter().filter(|b| b.count() >= 0.0) {
        for p in b.pos().iter().chain(std::iter::once(b.term_pos())) {
            if p != 0 {
                v.push((p, b.count() as u64));
            }
        }
    }
    v.sort_unstable();
    v.dedup_by(|a, b| a.0 == b.0 && {
        b.1 = b.1.max(a.1);
        true
    });
    v.shrink_to_fit();
    COUNTS.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).insert(id, v);
}

/// The PGO counts of slot `id`'s last O3 build by position (empty: none).
pub fn counts_of(id: u32) -> Vec<(u64, u64)> {
    COUNTS.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|m| m.get(&id).cloned()).unwrap_or_default()
}

/// The O3 build of slot `id` kept these call sites as calls (its last inlining round).
pub fn record_inline(id: u32, v: Vec<SiteRemark>) {
    record(&INLINE, id, v);
}

/// The kept call sites of slot `id`'s last O3 build.
pub fn inline_of(id: u32) -> Vec<SiteRemark> {
    of(&INLINE, id)
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&INLINE, relax_session::sync::Mutex::new(None));
    reset(&SPILLS, relax_session::sync::Mutex::new(None));
    reset(&LOOPS, relax_session::sync::Mutex::new(None));
    reset(&LICM, relax_session::sync::Mutex::new(None));
    reset(&BCE, relax_session::sync::Mutex::new(None));
    reset(&COUNTS, relax_session::sync::Mutex::new(None));
}

/// The remarks a request shows (`kind=`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    All,
    Inline,
    Licm,
    Bce,
    Vec,
    Spill,
    Effect,
}

impl Kind {
    pub fn parse(s: Option<&str>) -> Result<Kind, String> {
        Ok(match s.unwrap_or("all") {
            "all" => Kind::All,
            "inline" => Kind::Inline,
            "licm" => Kind::Licm,
            "bce" => Kind::Bce,
            "vec" => Kind::Vec,
            "spill" => Kind::Spill,
            "effect" => Kind::Effect,
            k => return Err(format!("remarks kind={k}: all | inline | licm | bce | vec | spill | effect")),
        })
    }

    pub fn shows(self, k: Kind) -> bool {
        self == Kind::All || self == k
    }
}

/// A source line by file name; `line` 0: not known.
#[derive(Clone, Default, PartialEq, Debug)]
pub struct Line {
    pub file: String,
    pub line: u32,
}

impl Line {
    pub fn of(u: &Unit, pos: u64) -> Line {
        super::codever::pos_line(u, pos).map_or_else(Line::default, |(fi, line)| Line {
            file: u.prog.file_paths.get(fi as usize).map(|p| p.rsplit('/').next().unwrap_or(p).to_string()).unwrap_or_default(),
            line,
        })
    }

    pub fn text(&self, unknown: &str) -> String {
        if self.line == 0 { unknown.to_string() } else { format!("{}:{}", self.file, self.line) }
    }

    /// `"<key>file":..,"<key>line":..` (null: not known)
    fn json(&self, key: &str) -> String {
        if self.line == 0 {
            format!("\"{key}file\":null,\"{key}line\":null")
        } else {
            format!("\"{key}file\":{},\"{key}line\":{}", json_str(&self.file), self.line)
        }
    }
}

/// One fn's remarks, their positions as source lines.
#[derive(Default)]
pub struct FnRemarks {
    /// None: a fn of an offline check that no remark was asked of (there for its effects)
    pub slot: Option<u32>,
    pub name: String,
    pub tiers: Vec<String>,
    /// an O3 build of it in this process recorded remarks
    pub recorded: bool,
    /// (site, remark, callee name, callee slot), hot sites first
    pub inline: Vec<(Line, SiteRemark, String, Option<u32>)>,
    /// (load, loop, remark, blocker)
    pub licm: Vec<(Line, Line, LicmRemark, Line)>,
    /// (check, loop, remark)
    pub bce: Vec<(Line, Line, BceRemark)>,
    pub loops: Vec<(Line, LoopRemark)>,
    /// (definition, remark, usable registers of its class), the most used first
    pub spills: Vec<(Line, SpillRemark, u32)>,
    pub effects: Vec<EffectViolation>,
}

/// Slot `id`'s remarks of the kinds `kind` shows (on the owner). Its effect violations: those of
/// `package` its fn owns (an offline check verified the whole package), else the search from its
/// own contract alone.
pub fn gather(u: &Unit, id: u32, kind: Kind, package: Option<&[EffectViolation]>) -> FnRemarks {
    let tiers = super::codever::bodies(u, id).iter().map(|b| format!("{} ({})", super::codever::label(super::codever::kind_at(u, b.start)), b.state)).collect();
    let mut r = FnRemarks { slot: Some(id), name: super::display_name(u, id, 0), tiers, recorded: recorded(id), ..Default::default() };
    if kind.shows(Kind::Inline) {
        let mut v = inline_of(id);
        v.sort_by_key(|s| (!s.hot, s.pos));
        r.inline = v.into_iter().map(|s| {
            let (callee, slot) = if (s.callee as usize) < u.fns.len() { (super::display_name(u, s.callee, 0), Some(s.callee)) } else { (format!("fn#{}", s.callee), None) };
            (Line::of(u, s.pos), s, callee, slot)
        }).collect();
    }
    if kind.shows(Kind::Licm) {
        r.licm = licm_of(id).into_iter().map(|l| (Line::of(u, l.pos), Line::of(u, l.loop_pos), l, Line::of(u, l.blocker_pos))).collect();
    }
    if kind.shows(Kind::Bce) {
        r.bce = bce_of(id).into_iter().map(|b| (Line::of(u, b.pos), Line::of(u, b.loop_pos), b)).collect();
    }
    if kind.shows(Kind::Vec) {
        r.loops = loops_of(id).into_iter().map(|l| (Line::of(u, l.pos), l)).collect();
    }
    if kind.shows(Kind::Spill) {
        let mut sp = spills_of(id);
        // the most used first: their stack traffic costs most
        sp.sort_by_key(|s| (std::cmp::Reverse(s.uses), s.pos));
        r.spills = sp.into_iter().map(|s| (Line::of(u, s.pos), s, usable_regs(s.flt))).collect();
    }
    if kind.shows(Kind::Effect) {
        r.effects = match (super::codever::slot_def(u, id), package) {
            (Some(d), Some(all)) => all.iter().filter(|v| v.owner == d).cloned().collect(),
            (Some(d), None) => relax_types::effects::verify_fn(&u.prog, &u.tcx, d),
            (None, _) => Vec::new(),
        };
    }
    r
}

/// The `schema: 1` answer (`remarks <fn> json=1`, `makepad check --remarks --json`):
/// `{"schema":1,"functions":[..]}` with the kinds `kind` shows.
pub fn json(fns: &[FnRemarks], kind: Kind) -> String {
    fn list<T>(o: &mut String, key: &str, v: &[T], row: impl Fn(&T) -> String) {
        o.push_str(&format!(",\"{key}\":["));
        o.push_str(&v.iter().map(row).collect::<Vec<_>>().join(","));
        o.push(']');
    }
    let mut o = String::from("{\"schema\":1,\"functions\":[");
    for (k, f) in fns.iter().enumerate() {
        if k > 0 {
            o.push(',');
        }
        let tiers: Vec<String> = f.tiers.iter().map(|t| json_str(t)).collect();
        let slot = f.slot.map_or("null".into(), |s| s.to_string());
        o.push_str(&format!("{{\"slot\":{slot},\"name\":{},\"tiers\":[{}],\"remarks_recorded\":{}", json_str(&f.name), tiers.join(","), f.recorded));
        if kind.shows(Kind::Inline) {
            list(&mut o, "inline_blocked", &f.inline, |(at, s, callee, slot)| {
                let attrs = if s.why != relax_codegen::opt::WHY_NO_RULE {
                    String::new()
                } else if s.a as u8 & relax_codegen::opt::ATTR_ALWAYS != 0 {
                    ",\"attrs\":\"always\"".into()
                } else if s.a as u8 & relax_codegen::opt::ATTR_HINT != 0 {
                    ",\"attrs\":\"inline\"".into()
                } else {
                    ",\"attrs\":\"none\"".into()
                };
                format!("{{{},\"callee\":{},\"callee_slot\":{},\"hot\":{},\"reason\":\"{}\",\"size\":{},\"a\":{},\"b\":{}{attrs}}}",
                    at.json(""), json_str(callee), slot.map_or("null".into(), |s| s.to_string()), s.hot, s.why_code(), s.size, s.a, s.b)
            });
        }
        if kind.shows(Kind::Licm) {
            list(&mut o, "licm", &f.licm, |(at, lp, l, blocker)| {
                format!("{{{},{},\"hoisted\":{},\"reason\":\"{}\",{}}}", at.json(""), lp.json("loop_"), l.hoisted(), l.reason.code(), blocker.json("blocker_"))
            });
        }
        if kind.shows(Kind::Bce) {
            list(&mut o, "bce", &f.bce, |(at, lp, b)| {
                format!("{{{},{},\"pass\":\"{}\",\"eliminated\":{},\"reason\":\"{}\"}}", at.json(""), lp.json("loop_"), b.reason.pass(), b.reason.eliminated(), b.reason.code())
            });
        }
        if kind.shows(Kind::Vec) {
            list(&mut o, "vectorize", &f.loops, |(at, l)| {
                let reason = if l.reason.is_empty() { "null".into() } else { json_str(l.reason) };
                format!("{{{},\"pass\":{},\"stage\":{},\"vectorized\":{},\"reason\":{reason}}}", at.json(""), json_str(l.pass), l.stage, l.done)
            });
        }
        if kind.shows(Kind::Spill) {
            list(&mut o, "spills", &f.spills, |(at, s, regs)| {
                format!("{{{},\"class\":\"{}\",\"uses\":{},\"calls\":{},\"pressure\":{},\"usable_regs\":{regs},\"span_insts\":{},\"reason\":\"{}\"}}",
                    at.json(""), if s.flt { "flt" } else { "int" }, s.uses, s.calls, s.pressure, s.span / 2, s.why_code(*regs))
            });
        }
        if kind.shows(Kind::Effect) {
            list(&mut o, "effects", &f.effects, effect_json);
        }
        o.push('}');
    }
    o.push_str("]}");
    o
}

/// One effect violation as JSON; `message` is its diagnostic's text.
fn effect_json(v: &EffectViolation) -> String {
    let opt = |s: Option<&str>| s.map_or("null".into(), json_str);
    let num = |n: Option<u8>| n.map_or("null".into(), |n| n.to_string());
    let hops: Vec<String> = v.witness.iter().map(|h| format!("{{\"fn\":{},\"file\":{},\"line\":{},\"col\":{}}}", json_str(&h.name), json_str(&h.file), h.line, h.col)).collect();
    format!(
        "{{\"fn\":{},\"file\":{},\"line\":{},\"col\":{},\"code\":\"{}\",\"kind\":\"{}\",\"contract\":{},\"forbidden\":{},\"rank\":{},\"site\":{},\"site_rank\":{},\"witness\":[{}],\"message\":{}}}",
        json_str(&v.fn_name), json_str(&v.file), v.line, v.col, v.kind.error(), v.kind.code(), opt(v.contract), json_str(&v.forbidden), num(v.rank),
        opt(v.site.as_deref()), num(v.site_rank), hops.join(","), json_str(&v.to_string())
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use relax_backend::remark::{BceReason, LicmReason};

    fn at(file: &str, line: u32) -> Line {
        Line { file: file.into(), line }
    }

    fn sample() -> FnRemarks {
        FnRemarks {
            slot: Some(412),
            name: "<Foo as Bar<u32>>::baz \"q\"".into(),
            tiers: vec!["O3 (installed)".into()],
            recorded: true,
            inline: vec![(at("lu.rs", 214), SiteRemark { pos: 1, callee: 88, why: relax_codegen::opt::WHY_NO_RULE, hot: true, size: 120, a: relax_codegen::opt::ATTR_HINT as u32, b: 0 }, "core::iter::Zip<A, B>::next".into(), Some(88))],
            licm: vec![(at("lu.rs", 208), at("lu.rs", 205), LicmRemark { pos: 2, loop_pos: 3, reason: LicmReason::ParamCaptured, blocker_pos: 4 }, at("lu.rs", 199))],
            bce: vec![(at("lu.rs", 219), at("lu.rs", 205), BceRemark { pos: 5, loop_pos: 3, reason: BceReason::VariantBound })],
            loops: vec![(at("lu.rs", 205), LoopRemark { pos: 3, pass: "stream-map", stage: 1, done: false, reason: "non_stream_op" })],
            spills: vec![(Line::default(), SpillRemark { pos: 0, flt: true, uses: 14, calls: 1, pressure: 8, span: 84 }, 16)],
            effects: Vec::new(),
        }
    }

    /// json: one object of schema 1 that a strict parser reads back, names with generics and
    /// quotes intact; a kind keeps only its list; an offline fn without a slot has a null one.
    #[test]
    fn remarks_json_is_schema_1_and_follows_kind() {
        let all = json(&[sample()], Kind::All);
        let v = makepad_strict_json::parse(all.as_bytes()).unwrap_or_else(|e| panic!("{e}: {all}"));
        assert_eq!(v.get("schema").and_then(|s| s.as_u64()), Some(1));
        let f = &v.get("functions").and_then(|f| f.as_arr()).unwrap()[0];
        assert_eq!(f.get("name").and_then(|n| n.as_str()), Some("<Foo as Bar<u32>>::baz \"q\""));
        assert_eq!(f.get("slot").and_then(|n| n.as_u64()), Some(412));
        for key in ["inline_blocked", "licm", "bce", "vectorize", "spills", "effects"] {
            assert!(f.get(key).and_then(|x| x.as_arr()).is_some(), "{key}: {all}");
        }
        let inline = &f.get("inline_blocked").unwrap().as_arr().unwrap()[0];
        assert_eq!((inline.get("reason").and_then(|x| x.as_str()), inline.get("attrs").and_then(|x| x.as_str()), inline.get("callee").and_then(|x| x.as_str())), (Some("no_rule"), Some("inline"), Some("core::iter::Zip<A, B>::next")));
        let licm = &f.get("licm").unwrap().as_arr().unwrap()[0];
        assert_eq!((licm.get("reason").and_then(|x| x.as_str()), licm.get("hoisted").and_then(|x| x.as_bool()), licm.get("loop_line").and_then(|x| x.as_u64()), licm.get("blocker_line").and_then(|x| x.as_u64())), (Some("param_captured"), Some(false), Some(205), Some(199)));
        let bce = &f.get("bce").unwrap().as_arr().unwrap()[0];
        assert_eq!((bce.get("pass").and_then(|x| x.as_str()), bce.get("reason").and_then(|x| x.as_str()), bce.get("eliminated").and_then(|x| x.as_bool())), (Some("version-bce"), Some("variant_bound"), Some(false)));
        let spill = &f.get("spills").unwrap().as_arr().unwrap()[0];
        assert!(spill.get("line").is_some_and(|x| x.is_null()) && spill.get("reason").and_then(|x| x.as_str()) == Some("across_calls"), "{all}");
        let licm_only = json(&[sample()], Kind::Licm);
        let v = makepad_strict_json::parse(licm_only.as_bytes()).unwrap();
        let f = &v.get("functions").and_then(|f| f.as_arr()).unwrap()[0];
        assert!(f.get("licm").is_some() && ["inline_blocked", "bce", "vectorize", "spills", "effects"].iter().all(|k| f.get(k).is_none()), "{licm_only}");
        let offline = json(&[FnRemarks { name: "app::irq".into(), ..Default::default() }], Kind::Effect);
        let v = makepad_strict_json::parse(offline.as_bytes()).unwrap();
        assert!(v.get("functions").and_then(|f| f.as_arr()).unwrap()[0].get("slot").is_some_and(|s| s.is_null()), "{offline}");
        assert_eq!(Kind::parse(Some("bce")), Ok(Kind::Bce));
        assert!(Kind::parse(Some("loops")).is_err());
    }

    #[test]
    fn record_remarks_never_retain_burst_arena_buffers() {
        let test_slot = u32::MAX - 17;
        let _comp = crate::zone_alloc::compiler();
        {
            let _job = crate::zone_alloc::job("test-remarks", true);
            // Exact power-of-two capacity (`len == cap`), where `Vec::shrink_to_fit` is a no-op.
            let mut inlines = Vec::with_capacity(4);
            for i in 0..4u32 {
                inlines.push(SiteRemark { pos: i as u64, callee: i, why: 1, hot: false, size: 10, a: 0, b: 0 });
            }
            assert_eq!(inlines.len(), inlines.capacity());
            record_inline(test_slot, inlines);

            let mut spills = Vec::with_capacity(4);
            for i in 0..4u32 {
                spills.push(relax_backend::remark::SpillRemark { pos: i as u64, flt: false, uses: 1, calls: 0, pressure: 4, span: 8 });
            }
            assert_eq!(spills.len(), spills.capacity());
            record_spills(test_slot, spills);

            let mut loops = Vec::with_capacity(4);
            for i in 0..4u32 {
                loops.push(relax_backend::remark::LoopRemark { pos: i as u64, pass: "test", stage: 1, done: true, reason: "" });
            }
            assert_eq!(loops.len(), loops.capacity());
            record_loops(test_slot, loops);

            let mut licm = Vec::with_capacity(4);
            for i in 0..4u64 {
                licm.push(LicmRemark { pos: i, loop_pos: 1, reason: relax_backend::remark::LicmReason::Hoisted, blocker_pos: 0 });
            }
            assert_eq!(licm.len(), licm.capacity());
            record_licm(test_slot, licm);

            let mut bce = Vec::with_capacity(4);
            for i in 0..4u64 {
                bce.push(BceRemark { pos: i, loop_pos: 1, reason: relax_backend::remark::BceReason::UnprovenRange });
            }
            assert_eq!(bce.len(), bce.capacity());
            record_bce(test_slot, bce);
        }

        {
            let g = INLINE.lock().unwrap_or_else(|e| e.into_inner());
            let v = g.as_ref().and_then(|m| m.get(&test_slot)).expect("inline remarks recorded");
            assert_eq!(v.len(), 4);
            assert!(!crate::zone_alloc::burst_owns(v.as_ptr() as *const u8), "INLINE retained a burst arena buffer");
        }
        {
            let g = SPILLS.lock().unwrap_or_else(|e| e.into_inner());
            let v = g.as_ref().and_then(|m| m.get(&test_slot)).expect("spill remarks recorded");
            assert_eq!(v.len(), 4);
            assert!(!crate::zone_alloc::burst_owns(v.as_ptr() as *const u8), "SPILLS retained a burst arena buffer");
        }
        {
            let g = LOOPS.lock().unwrap_or_else(|e| e.into_inner());
            let v = g.as_ref().and_then(|m| m.get(&test_slot)).expect("loop remarks recorded");
            assert_eq!(v.len(), 4);
            assert!(!crate::zone_alloc::burst_owns(v.as_ptr() as *const u8), "LOOPS retained a burst arena buffer");
        }
        {
            let g = LICM.lock().unwrap_or_else(|e| e.into_inner());
            let v = g.as_ref().and_then(|m| m.get(&test_slot)).expect("licm remarks recorded");
            assert_eq!(v.len(), 4);
            assert!(!crate::zone_alloc::burst_owns(v.as_ptr() as *const u8), "LICM retained a burst arena buffer");
        }
        {
            let g = BCE.lock().unwrap_or_else(|e| e.into_inner());
            let v = g.as_ref().and_then(|m| m.get(&test_slot)).expect("bce remarks recorded");
            assert_eq!(v.len(), 4);
            assert!(!crate::zone_alloc::burst_owns(v.as_ptr() as *const u8), "BCE retained a burst arena buffer");
        }
        assert!(recorded(test_slot) && licm_of(test_slot).len() == 4 && bce_of(test_slot).len() == 4);

        // Clean up test slot entries so other tests in the process never observe them.
        if let Some(m) = INLINE.lock().unwrap_or_else(|e| e.into_inner()).as_mut() { m.remove(&test_slot); }
        if let Some(m) = SPILLS.lock().unwrap_or_else(|e| e.into_inner()).as_mut() { m.remove(&test_slot); }
        if let Some(m) = LOOPS.lock().unwrap_or_else(|e| e.into_inner()).as_mut() { m.remove(&test_slot); }
        if let Some(m) = LICM.lock().unwrap_or_else(|e| e.into_inner()).as_mut() { m.remove(&test_slot); }
        if let Some(m) = BCE.lock().unwrap_or_else(|e| e.into_inner()).as_mut() { m.remove(&test_slot); }
    }

    /// A run's end leaves no slot's remarks for the next run in the process.
    #[test]
    fn reset_statics_forgets_every_kind_of_remark() {
        isolated_test!(reset_statics_forgets_every_kind_of_remark);
        let _comp = crate::zone_alloc::compiler();
        let slot = u32::MAX - 18;
        record_inline(slot, vec![SiteRemark { pos: 1, callee: 1, why: 1, hot: false, size: 1, a: 0, b: 0 }]);
        record_licm(slot, vec![LicmRemark { pos: 1, loop_pos: 1, reason: relax_backend::remark::LicmReason::NoPreheader, blocker_pos: 0 }]);
        record_bce(slot, vec![BceRemark { pos: 1, loop_pos: 1, reason: relax_backend::remark::BceReason::MaxLoopsCap }]);
        assert!(recorded(slot) && !licm_of(slot).is_empty() && !bce_of(slot).is_empty());
        // SAFETY: an isolated test: no other thread of this process reads the remarks.
        unsafe { reset_statics() };
        assert!(!recorded(slot) && licm_of(slot).is_empty() && bce_of(slot).is_empty() && inline_of(slot).is_empty());
    }
}
