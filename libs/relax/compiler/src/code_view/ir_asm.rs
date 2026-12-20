//! Inspect one function without running it. A cache hit supplies machine code
//! directly. RIR is regenerated because the stores retain only its digest.

use super::format::location;
use super::index::CodeViewIndex;
use super::{quote, Query};
use crate::cache::inspect::{self, Tier};
use crate::json::Json;
use crate::jit::{FnKey, Unit};
use crate::owner::{self, Class as Owner};
use crate::program::{DefId, DefKind};
use relax_backend::asm::dis::{self, Class, Insn};
use relax_backend::asm::Arch;
use relax_backend::rir::{self, Callee, Func, Inst, IrFeature, Reloc, RelocKind};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

impl Tier {
    fn parse(params: &Json) -> Result<Option<Self>, String> {
        let Some(tier) = params.get("tier") else { return Ok(None) };
        match tier.str() {
            "o1" => Ok(Some(Self::O1)),
            "o3" => Ok(Some(Self::O3)),
            other => Err(format!("--tier expects o1|o3, not '{other}'")),
        }
    }

    /// O3 has no profile here: not the code a hot running program ends up with.
    fn name(self) -> &'static str {
        match self { Self::O1 => "O1", Self::O3 => "O3-static" }
    }
}

/// The decoder and the code generator are built for the host only.
fn check_arch(params: &Json) -> Result<&'static str, String> {
    let host = std::env::consts::ARCH;
    match params.get("arch").map_or("host", Json::str) {
        a if a == "host" || a == host => Ok(host),
        other => Err(format!("--arch {other} is not available: this build generates and decodes {host} only")),
    }
}

/// What both views are made from.
struct Built {
    symbol: String,
    sem_hash: u128,
    tier: &'static str,
    ir_tier: Tier,
    cached: bool,
    func: Option<Func>,
    used_features: u64,
    code: Vec<u8>,
    insns: Vec<Insn>,
    text_len: usize,
    frame_size: u32,
    pc_map: Vec<(u32, u64)>,
    relocs: BTreeMap<u64, String>,
    /// slot -> path, for every slot the body or its relocations name
    slots: BTreeMap<u32, String>,
    inlined: Vec<String>,
}

/// Counts that say whether the optimiser did what the source hoped for.
#[derive(Default)]
struct Metrics {
    bounds_checks: usize,
    panic_calls: usize,
    stack_loads: usize,
    stack_stores: usize,
    vector_ops: usize,
    vector_mem_ops: usize,
}

/// A call that ends in a panic, and whether it is an index or slice range check.
pub(super) fn panic_kind(name: &str) -> Option<bool> {
    let name = name.split('<').next().unwrap_or(name);
    let last = name.rsplit("::").next().unwrap_or(name);
    // `panic_bounds` and `panic_site` are the runtime entries lowering emits its own checks with
    let bounds = matches!(last, "panic_bounds" | "panic_bounds_check")
        || last.ends_with("_fail") && (last.starts_with("slice_") || last.contains("index"));
    let panics = bounds || last == "panic" || last.starts_with("panic_") || last.ends_with("_fail") || last.ends_with("_failed");
    panics.then_some(bounds)
}

/// A load or store of 128 bits or more through a vector register. Also used for plain copies,
/// so it is counted apart from the lane-wise operations.
fn wide_vector_mem(i: &Insn) -> bool {
    if !i.mem { return false; }
    if cfg!(target_arch = "aarch64") {
        i.ops.strip_prefix('q').is_some_and(|r| r.starts_with(|c: char| c.is_ascii_digit()))
    } else {
        i.ops.contains("ymm") || i.ops.contains("zmm")
            || matches!(i.mnem.trim_start_matches('v'), "movups" | "movupd" | "movaps" | "movapd" | "movdqu" | "movdqa")
    }
}

fn reachable_insts(f: &Func) -> impl Iterator<Item = &Inst> {
    let reach = relax_backend::regalloc::reachable(f);
    f.blocks.iter().zip(reach).filter(|(_, live)| *live).flat_map(|(b, _)| &b.insts)
}

impl Built {
    /// A branch field inside this instruction, or the pool word it reads.
    fn target(&self, i: &Insn) -> Option<&str> {
        let inside = self.relocs.range(i.off as u64..i.off as u64 + i.len as u64).next();
        inside.or_else(|| self.relocs.get_key_value(&i.pc_ref?)).map(|(_, name)| name.as_str())
    }

    fn metrics(&self, unit: &Unit) -> Metrics {
        let mut m = Metrics::default();
        for inst in self.func.iter().flat_map(reachable_insts) {
            let Inst::Call(callee, ..) = inst else { continue };
            let kind = match callee {
                Callee::Fn(c) | Callee::CFn(c, _) => self.slots.get(c).and_then(|n| panic_kind(n)),
                Callee::Host(s) | Callee::CHost(s, _) => panic_kind(&sym_name(unit, *s)),
                _ => None,
            };
            if let Some(bounds) = kind {
                m.panic_calls += 1;
                m.bounds_checks += usize::from(bounds);
            }
        }
        for i in &self.insns {
            // Cached ASM does not need RIR. Count the emitted references to
            // panic entries, including calls through shared pool words.
            if self.func.is_none() {
                if let Some(bounds) = self.target(i).and_then(panic_kind) {
                    m.panic_calls += 1;
                    m.bounds_checks += usize::from(bounds);
                }
            }
            match i.class {
                Class::StackLoad => m.stack_loads += 1,
                Class::StackStore => m.stack_stores += 1,
                Class::Vector => m.vector_ops += 1,
                _ => {}
            }
            m.vector_mem_ops += usize::from(wide_vector_mem(i));
        }
        m
    }

    /// The RIR with a legend for the slot and runtime symbol numbers its calls show.
    fn rir_lines(&self, unit: &Unit, func: &Func) -> Vec<String> {
        let mut lines: Vec<_> = self.slots.iter().map(|(id, name)| format!("; Fn({id}) = {name}")).collect();
        let hosts: BTreeSet<u32> = reachable_insts(func).filter_map(|i| match i {
            Inst::Call(Callee::Host(s) | Callee::CHost(s, _), ..) => Some(s.id),
            _ => None,
        }).collect();
        lines.extend(hosts.into_iter().map(|id| format!("; Sym {id} = {}", sym_name(unit, rir::Sym::new(id)))));
        lines.extend(func.dump().lines().map(str::to_owned));
        lines
    }

    fn asm_lines(&self, unit: &Unit) -> Vec<String> {
        let mut positions = self.pc_map.iter().filter(|p| p.0 != u32::MAX).peekable();
        let mut shown = String::new();
        let mut lines = Vec::with_capacity(self.insns.len());
        for i in &self.insns {
            let mut pos = None;
            while let Some(p) = positions.next_if(|p| p.0 <= i.off) { pos = Some(p.1); }
            if let Some(at) = pos.and_then(|p| source_line(unit, p)) {
                if at != shown {
                    lines.push(format!("; {at}"));
                    shown = at;
                }
            }
            let mut line = format!("  {:#06x}: {}", i.off, i.text());
            if self.cached {
                line.push_str("  ; ");
                let at = i.off as usize;
                for byte in &self.code[at..at + i.len as usize] { let _ = write!(line, "{byte:02x}"); }
            }
            if let Some(name) = self.target(i) {
                let _ = write!(line, "  ; -> {name}");
            }
            lines.push(line);
        }
        lines
    }
}

fn sym_name(unit: &Unit, s: rir::Sym) -> String {
    match unit.syms.kind_ref(s.id) {
        Some(crate::syms::SymKind::Static(d)) => unit.prog.def_path(*d),
        Some(crate::syms::SymKind::Rt(name)) => (*name).to_owned(),
        Some(crate::syms::SymKind::Foreign(name) | crate::syms::SymKind::Missing(name) | crate::syms::SymKind::Provided(name)) => name.clone(),
        Some(kind) => format!("{kind:?}"),
        None => format!("sym{}", s.id),
    }
}

fn source_line(unit: &Unit, pos: u64) -> Option<String> {
    // A linked PC map marks a changed file with all high bits set. Check
    // before pos_file strips the inline context down to a 16-bit index.
    if (pos >> 32) as u32 == u32::MAX { return None; }
    let file = rir::pos_file(pos) as usize;
    let (source, path) = (unit.prog.files.get(file)?, unit.prog.file_paths.get(file)?);
    let at = rir::pos_plain(pos) as u32;
    if at == 0 || at as usize > source.src.len() { return None; }
    let (line, _) = source.line_col(at);
    // with its folder: a bare `mod.rs` names nothing
    let mut parts = path.rsplit(['/', '\\']);
    let (name, folder) = (parts.next()?, parts.next());
    Some(folder.map_or_else(|| format!("{name}:{line}"), |f| format!("{f}/{name}:{line}")))
}

/// The JIT's RIR for slot `id` at `tier` (`check --remarks` builds its O3 remarks from it too).
///
/// # Safety
/// `up` is a live unit that runs no code, and the caller is its owner thread.
pub(crate) unsafe fn lower(up: *mut Unit, id: u32, tier: Tier) -> Result<Func, String> {
    // SAFETY: the caller's contract is that of every call below; each borrow of the unit ends
    // before the next call.
    unsafe {
        if tier == Tier::O1 { return crate::jit::export_rir(up, id, false); }
        // O3 builds from a slot that has code: its O1 body, in this process's memory, never called
        let (code, pc_map, relocs) = crate::jit::compile_fn(up, id)?;
        let unit = &mut *up;
        unit.install(id, &code, &relocs, pc_map, 0)?;
        if unit.tier1.is_none() {
            let mut options = unit.session.options.clone();
            options.tier1 = true;
            unit.tier1 = crate::jit::Tier1Cfg::from_options(&options);
        }
        crate::jit::export_o3_rir(up, id)
    }.ok_or_else(|| "the O3 pipeline did not build this function (O3 is off for the target, or the build was refused)".into())
}

/// `f`'s native code for this host, as `tier` builds it.
pub(crate) fn emit(unit: &Unit, f: &Func, tier: Tier) -> Result<rir::Compiled, String> {
    let e = &unit.env;
    let env = HostEnv { slots: e.slots, tls_key: e.tls_key, tls_slow: e.tls_slow, resume: e.resume,
        opt_regs: tier == Tier::O3, syms: e.syms, sym_class: e.sym_class, near: e.near };
    relax_codegen::native::compile(&unit.session.options, f, &env)
}

fn build(unit: &mut Unit, def: DefId, symbol: String, requested: Option<Tier>, want_ir: bool) -> Result<Built, String> {
    owner::call(Owner::Program, || crate::zone_alloc::kept_with(|| {
        let id = unit.fn_id(FnKey::Inst(def, Vec::new()));
        let sem_hash = inspect::sem_hash(unit, def);
        let stored = inspect::lookup(unit, id, requested);
        let cached = stored.is_some();
        let ir_tier = stored.as_ref().map_or_else(|| requested.unwrap_or(Tier::O3), |r| r.ir_tier);
        // SAFETY: the owner holds the only reference, and no JIT code runs.
        let func = if want_ir || !cached {
            let hint = |e: String| if ir_tier == Tier::O3 { format!("{e}; try --tier o1") } else { e };
            Some(unsafe { lower(unit, id, ir_tier) }.map_err(hint)?)
        } else { None };
        let (tier, used_features, (mut code, pc_map, relocs), inlined, emitted) = if let Some(row) = stored {
            (row.tier, row.used_features, row.body, row.inlined, None)
        } else {
            let f = func.as_ref().expect("a miss always lowers the body");
            let c = emit(unit, f, ir_tier)?;
            (ir_tier.name(), c.used_features, (c.code, c.pc_map, c.relocs), f.inl_slots.clone(), Some((c.text_len, c.frame_size)))
        };
        let split = rir::split_unwind_info(&code);
        code.truncate(split.code_len);
        let (text_len, frame_size, insns) = if let Some((len, frame)) = emitted {
            let text = code.get(..len as usize).ok_or("code generator returned a short body")?;
            (text.len(), frame, dis::decode(Arch::host(), text, 0))
        } else {
            // Like live inspection, trim padding and literal data after decoding.
            let mut insns = dis::decode(Arch::host(), &code, 0);
            let dropped = dis::trim_tail_data(&mut insns);
            // x64's frame-pointer offset also includes the saved registers.
            let frame = split.host.map_or(0, |h| if cfg!(target_arch = "x86_64") {
                h.sp_off.saturating_sub(8 * h.saved.len() as u32)
            } else { h.sp_off });
            (code.len() - dropped as usize, frame, insns)
        };
        let mut named: BTreeSet<u32> = func.iter().flat_map(reachable_insts).filter_map(|i| match i {
            Inst::Call(Callee::Fn(c) | Callee::CFn(c, _), ..) | Inst::FnAddr(_, c) => Some(*c),
            _ => None,
        }).collect();
        named.extend(relocs.iter().filter_map(|r| match r.target {
            Reloc::Call(s) | Reloc::Slot(s) | Reloc::Thunk(s) | Reloc::Body(s) => Some(s),
            _ => None,
        }));
        let name = |s: u32| if (s as usize) < unit.fns.len() { unit.fns[s as usize].name().to_string() } else { format!("Fn({s})") };
        let slots: BTreeMap<_, _> = named.into_iter().map(|s| (s, name(s))).collect();
        let mut inlined: Vec<String> = inlined.iter().filter(|&&s| s != id).map(|&s| name(s)).collect();
        inlined.sort_unstable();
        inlined.dedup();
        let relocs: BTreeMap<u64, String> = relocs.iter().filter(|r| r.kind != RelocKind::Note)
            .map(|r| (r.at as u64, match r.target {
                Reloc::Call(s) | Reloc::Slot(s) | Reloc::Thunk(s) | Reloc::Body(s) =>
                    slots.get(&s).cloned().unwrap_or_else(|| format!("Fn({s})")),
                Reloc::Sym(s) => sym_name(unit, s),
                other => format!("{other:?}"),
            })).collect();
        Ok(Built { symbol, sem_hash, tier, ir_tier, cached, func, used_features, code, insns, text_len, frame_size, pc_map, relocs, slots, inlined })
    }))
}

#[test]
fn code_view_reads_run_cache_after_trivia_edits() {
    isolated_test!(code_view_reads_run_cache_after_trivia_edits);
    crate::borrowck::lazy::disable_gandalf();
    let root = std::env::temp_dir().join(format!("relax-code-view-store-{}-{}", std::process::id(), crate::clock::wall_ns()));
    std::env::set_var("RELAX_CACHE_DIR", &root);
    std::env::set_var("RELAX_CACHE", "on");
    let load = |live: bool, src: &str| {
        let mut session = crate::Session::default();
        session.options.live = live;
        session.options.const_fuel = !live;
        session.options.t0_baseline = crate::options::Tier0Baseline::Off;
        crate::jit::tests::unit_of_session("inspect_cache", src, &["first", "ahead"], session)
    };
    let src = "#![no_std]\npub fn first(x: u64) -> u64 { x ^ 42 }\npub fn ahead(x: u64) -> u64 { x ^ 17 }";
    let (mut cold, ids) = load(true, src);
    let expected = owner::call(Owner::Program, || {
        let mut cache = crate::cache::tests::open_test_cache(&cold, &root);
        let mut expected = Vec::new();
        for (&id, tier) in ids.iter().zip([Tier::O1, Tier::O3]) {
            // SAFETY: isolated unit, called on its owner with no active code.
            let f = unsafe { lower(&mut *cold, id, tier) }.unwrap();
            let c = emit(&cold, &f, tier).unwrap();
            if tier == Tier::O1 {
                cache.record(&cold, id, &c.code, &c.relocs, &c.pc_map, c.used_features);
            } else {
                let record = cache.defer_record_o3_baseline(&cold, id, &c.code, &c.relocs, &c.pc_map, c.used_features,
                    &f.inl_slots, &[], crate::gate::of_func(&f)).unwrap();
                cache.record_pending(&cold, &record);
            }
            let FnKey::Inst(def, _) = cold.fns[id as usize].key() else { unreachable!() };
            let first = &c.code[..dis::decode(Arch::host(), &c.code, 0)[0].len as usize];
            let hex = first.iter().map(|b| format!("{b:02x}")).collect::<String>();
            expected.push((inspect::sem_hash(&cold, *def), c.used_features, rir::split_unwind_info(&c.code).code_len, hex));
        }
        assert!(cache.flush().unwrap() >= 2);
        expected
    });
    let edited = src.replace("{ x ^", "{ /* comment */\n    x   ^");
    let (warm, ids) = load(false, &edited);
    let mut s = crate::serve::Session::from_load(warm, 0, Vec::new(), crate::run::CheckSession::Inspect);
    let query = |s: &mut crate::serve::Session, op, name: &str, tier: &str| {
        let params = format!(r#"{{"target":"{name}","one_shot":true{tier}}}"#);
        let out = s.code_query(op, &crate::json::parse(params.as_bytes()).unwrap()).unwrap();
        crate::json::parse(out.as_bytes()).unwrap()
    };
    for (i, (name, tier)) in [("first", "O1"), ("ahead", "O3-baseline")].into_iter().enumerate() {
        let v = query(&mut s, "code.asm", name, "");
        assert_eq!(v.get("source").unwrap().str(), "cached_rcs");
        assert_eq!(v.get("tier").unwrap().str(), tier);
        assert_eq!(v.get("sem_hash").unwrap().str(), format!("{:032x}", expected[i].0));
        assert_eq!(v.get("used_features_mask").unwrap().str(), format!("0x{:016x}", expected[i].1));
        assert!(v.get("used_features").unwrap().arr().iter().any(|n| n.str() == "CoreAbi"));
        assert_eq!(v.get("code_bytes").unwrap().num(), expected[i].2 as f64);
        let asm = v.get("asm").unwrap().str();
        assert!(asm.contains("ret") && asm.lines().next().unwrap().contains(&format!("  ; {}", expected[i].3)));
        assert!(!asm.contains(".rs:"));
        let f = &s.unit.fns[ids[i] as usize];
        assert!(!f.is_compiled() && f.meta().rir.is_none() && s.unit.cache.is_none());
    }
    let ir = query(&mut s, "code.ir", "first", "");
    assert_eq!(ir.get("source").unwrap().str(), "cached_rcs");
    assert_eq!(ir.get("ir_source").unwrap().str(), "compiled");
    assert!(ir.get("ir").unwrap().str().contains("b0:"));
    let miss = query(&mut s, "code.asm", "ahead", r#","tier":"o1""#);
    assert_eq!(miss.get("source").unwrap().str(), "compiled");
    assert_eq!(miss.get("tier").unwrap().str(), "O1");
    let (changed, _) = load(false, &edited.replace("42", "43"));
    let mut s = crate::serve::Session::from_load(changed, 0, Vec::new(), crate::run::CheckSession::Inspect);
    let miss = query(&mut s, "code.asm", "first", r#","tier":"o1""#);
    assert_eq!(miss.get("source").unwrap().str(), "compiled");
    assert_ne!(miss.get("sem_hash").unwrap().str(), format!("{:032x}", expected[0].0));
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(target_arch = "aarch64")]
use relax_backend::arm64::Env as HostEnv;
#[cfg(not(target_arch = "aarch64"))]
use relax_backend::x64::Env as HostEnv;

/// How many of `lines` fit in `room` bytes of output (`cost`: one line's serialized size).
fn fitting(lines: &[String], room: usize, cost: impl Fn(&str) -> usize) -> usize {
    let total: usize = lines.iter().map(|l| cost(l)).sum();
    if total <= room { return lines.len(); }
    // room for the truncation marker itself
    let mut used = 80;
    lines.iter().take_while(|l| { used += cost(l); used <= room }).count()
}

/// The header is always delivered; the budget cuts the listing at a line boundary.
fn render(b: &Built, m: &Metrics, q: &Query<'_>, arch: &str, mut lines: Vec<String>) -> String {
    let marker = |omitted: usize| format!("// ... [truncated {omitted} lines; raise --budget]");
    let mut out = String::new();
    let source = if b.cached { "cached_rcs" } else { "compiled" };
    let features: Vec<_> = IrFeature::names(b.used_features).collect();
    if q.json {
        let inlined = b.inlined.iter().map(|n| quote(n)).collect::<Vec<_>>().join(",");
        let names = features.iter().map(|n| quote(n)).collect::<Vec<_>>().join(",");
        let _ = write!(out, "{{\"symbol\":{},\"tier\":\"{}\",\"arch\":\"{arch}\",\"source\":\"{source}\",\"sem_hash\":\"{:032x}\",\"used_features\":[{names}],\"used_features_mask\":\"0x{:016x}\",",
            quote(&b.symbol), b.tier, b.sem_hash, b.used_features);
        if q.op == "ir" { let _ = write!(out, "\"ir_source\":\"compiled\",\"ir_tier\":\"{}\",", b.ir_tier.name()); }
        let _ = write!(out, "\"code_bytes\":{},\"text_bytes\":{},\"instructions\":{},\"frame_bytes\":{},\"bounds_checks\":{},\"panic_calls\":{},\"stack_loads\":{},\"stack_stores\":{},\"vector_ops\":{},\"vector_mem_ops\":{},\"inlined\":[{inlined}],",
            b.code.len(), b.text_len, b.insns.len(), b.frame_size, m.bounds_checks, m.panic_calls, m.stack_loads, m.stack_stores, m.vector_ops, m.vector_mem_ops);
    } else {
        let _ = writeln!(out, "{} tier={} arch={arch} source={source}", b.symbol, b.tier);
        if q.op == "ir" && b.cached { let _ = writeln!(out, "ir_source=compiled ir_tier={}", b.ir_tier.name()); }
        let _ = writeln!(out, "sem_hash={:032x} used_features={}", b.sem_hash, features.join(","));
        let _ = writeln!(out, "code {} B (text {} B), {} instructions, frame {} B", b.code.len(), b.text_len, b.insns.len(), b.frame_size);
        let _ = writeln!(out, "bounds checks {}, panic calls {}, stack loads {} / stores {}, vector ops {}, vector loads+stores {}",
            m.bounds_checks, m.panic_calls, m.stack_loads, m.stack_stores, m.vector_ops, m.vector_mem_ops);
        if !b.inlined.is_empty() { lines.insert(0, format!("inlined: {}", b.inlined.join(", "))); }
    }
    let cost = |l: &str| if q.json { quote(l).len() } else { l.len() + 1 };
    let kept = fitting(&lines, q.budget.saturating_sub(out.len()), cost);
    let omitted = lines.len() - kept;
    let mut body = lines[..kept].join("\n");
    if omitted != 0 {
        if !body.is_empty() { body.push('\n'); }
        body.push_str(&marker(omitted));
    }
    if q.json {
        let _ = write!(out, "\"truncated\":{},\"omitted_lines\":{omitted},\"{}\":{}}}", omitted != 0, q.op, quote(&body));
    } else {
        out.push_str(&body);
        out.push('\n');
    }
    out
}

impl CodeViewIndex {
    pub(super) fn compiled(&self, session: &mut crate::serve::Session, q: &Query<'_>, params: &Json) -> Result<String, String> {
        // a resident server's RIR outlives body edits
        if !matches!(params.get("one_shot"), Some(Json::Bool(true))) {
            return Err(format!("code.{} compiles in its own session: use `code {}` on the command line", q.op, q.op));
        }
        let tier = Tier::parse(params)?;
        let arch = check_arch(params)?;
        let unit = &session.unit;
        let def = self.resolve(&unit.prog, session.root, q.target, q.budget)?;
        let item = &self.items[&def];
        if !matches!(unit.prog.def(def).kind, DefKind::Fn | DefKind::AssocFn) {
            return Err(format!("{} is not a function ({})", item.path, location(&unit.prog, def, 0)));
        }
        if unit.tcx.fn_item_sig(&unit.prog, def).is_some_and(|s| s.n_generics != 0) {
            return Err(format!("{} is generic: inspect a non-generic caller, where its instance is compiled or inlined", item.path));
        }
        let symbol = item.path.clone();
        let built = build(&mut session.unit, def, symbol, tier, q.op == "ir")?;
        let unit = &*session.unit;
        let metrics = built.metrics(unit);
        let lines = if q.op == "ir" { built.rir_lines(unit, built.func.as_ref().expect("an IR query always lowers the body")) } else { built.asm_lines(unit) };
        Ok(render(&built, &metrics, q, arch, lines))
    }
}
