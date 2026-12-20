//! Structure sizes for the memory report (RELAX_MEM): the unit's big arrays, RIR functions and
//! the trees' nested vectors. memstat.rs holds the counting allocator and the tags these numbers
//! are printed with.

fn vbytes<V: HeapBytes>(v: &V) -> u64 {
    v.heap_bytes_u64()
}

/// Heap bytes of an owned array (a mapped Arena holds none).
pub trait HeapBytes {
    fn heap_bytes_u64(&self) -> u64;
}

impl<T> HeapBytes for Vec<T> {
    fn heap_bytes_u64(&self) -> u64 {
        (self.capacity() * std::mem::size_of::<T>()) as u64
    }
}

impl<T: crate::crate_image::Codec> HeapBytes for crate::collected::ImageVec<T> {
    fn heap_bytes_u64(&self) -> u64 {
        self.heap_bytes() as u64
    }
}

impl<T> HeapBytes for crate::arena::Arena<T> {
    fn heap_bytes_u64(&self) -> u64 {
        self.heap_bytes() as u64
    }
}

/// Shallow sizes of the unit's big structures (top-level arrays; nested vectors not followed),
/// for the report: parsed files by crate and part, names, definitions, slots and their RIR.
pub fn unit_sizes(u: &crate::jit::Unit) -> Vec<(String, u64)> {
    let p = &u.prog;
    let mut out: Vec<(String, u64)> = Vec::new();
    let (mut src, mut toks, mut ast, mut side) = (0u64, 0u64, 0u64, 0u64);
    let mut by_crate: Vec<u64> = vec![0; p.crates.len()];
    for (fi, f) in p.files.iter().enumerate() {
        let a = &f.ast;
        let (hot, cold) = a.heap_bytes();
        let ab = hot + cold;
        let sb = (f.exp_map.heap_bytes() as u64) + (f.tok_origin.heap_bytes() as u64) + (f.token_origins.heap_bytes() as u64) + (f.rules_exp.heap_bytes() as u64) + (f.body_origin.heap_bytes() as u64) + (f.meta_origin.heap_bytes() as u64) + (f.pm_editions.heap_bytes() as u64) + f.line_starts.get().map_or(0, |l| vbytes(l));
        src += f.src.heap_bytes() as u64;
        toks += f.toks.heap_bytes() as u64;
        ast += ab;
        side += sb;
        if let Some(c) = p.file_crate.get(fi) {
            if let Some(x) = by_crate.get_mut(*c as usize) {
                *x += (f.src.heap_bytes() as u64) + (f.toks.heap_bytes() as u64) + ab + sb;
            }
        }
    }
    let (mut used, mut cap) = (0u64, 0u64);
    for f in p.files.iter() {
        let a = &f.ast;
        used += (a.exprs.len() * std::mem::size_of::<crate::ast::Expr>() + a.pats.len() * std::mem::size_of::<crate::ast::Pat>() + a.tys.len() * std::mem::size_of::<crate::ast::Ty>() + a.items.len() * std::mem::size_of::<crate::ast::Item>() + a.blocks.len() * std::mem::size_of::<crate::ast::Block>() + f.toks.len() * std::mem::size_of::<crate::lexer::Tok>() + f.src.len()) as u64;
        cap += vbytes(&a.exprs) + vbytes(&a.pats) + vbytes(&a.tys) + vbytes(&a.items) + vbytes(&a.blocks) + (f.toks.heap_bytes() as u64) + (f.src.heap_bytes() as u64);
    }
    let n_exprs: usize = p.files.iter().map(|f| f.ast.exprs.len()).sum();
    // the value is the HEAP share (owned arrays' capacity); `used` counts every array's logical
    // bytes, mapped ones included (those are cache file pages, not malloc)
    out.push((format!("files: arenas+toks+src on the heap (logical {:.0} MB incl. arrays mapped from the cache)", used as f64 / 1048576.0), cap));
    out.push((format!("  node sizes expr {} pat {} ty {} item {} block {} tok {}; {} exprs", std::mem::size_of::<crate::ast::Expr>(), std::mem::size_of::<crate::ast::Pat>(), std::mem::size_of::<crate::ast::Ty>(), std::mem::size_of::<crate::ast::Item>(), std::mem::size_of::<crate::ast::Block>(), std::mem::size_of::<crate::lexer::Tok>(), n_exprs), 0));
    out.push((format!("files: source ({} files)", p.files.len()), src));
    out.push(("files: tokens".to_string(), toks));
    out.push(("files: ast arenas (shallow)".to_string(), ast));
    out.push(("files: position side tables".to_string(), side));
    let mut bc: Vec<(u64, usize)> = by_crate.iter().enumerate().map(|(i, b)| (*b, i)).collect();
    bc.sort_by_key(|x| std::cmp::Reverse(x.0));
    for (b, i) in bc.iter().take(8) {
        out.push((format!("  crate {}", p.syms.str(p.crates[*i].name)), *b));
    }
    out.push(("front: retained crate records".into(), p.front_ahead.iter().map(vbytes).sum()));
    out.push(("front: retained file records".into(), p.front_files.iter().map(|(_, _, b)| vbytes(b)).sum()));
    out.push(("sources: authored registry".into(), p.sources.heap_bytes()));
    let (n_syms, sym_bytes) = p.syms.heap_bytes();
    out.push((format!("interner ({} names)", n_syms), sym_bytes));
    out.push((format!("defs ({})", p.defs.len()), vbytes(&p.defs)));
    let mut mods = vbytes(&p.mods);
    for m in &p.mods {
        mods += m.heap_bytes();
    }
    out.push((format!("modules ({})", p.mods.len()), mods));
    out.push((format!("imports ({})", p.imports.len()), vbytes(&p.imports)));
    out.push((format!("item_defs map ({})", p.item_defs.len()), (p.item_defs.capacity() * 13) as u64));
    out.push((format!("fn sigs ({})", u.tcx.signature_count()), u.tcx.signature_bytes() as u64));
    let (mut n_rir, mut rir, mut spec, mut pcm, mut names) = (0u64, 0u64, 0u64, 0u64, 0u64);
    let mut history = 0u64;
    let (a, b) = u.copy_index_bytes();
    let (mut copies, mut copy_hosts) = (a as u64, b as u64);
    history += copies + copy_hosts;
    let (mut n_fns, mut n_meta, mut n_build) = (0u64, 0u64, 0u64);
    let (mut rir_by, mut rir_n) = ([0u64; 3], [0u64; 3]);
    let mut parts = [0u64; 4];
    let (mut n_extra, mut extra) = (0u64, 0u64);
    for f in u.fns.iter() {
        n_fns += 1;
        n_meta += u64::from(f.meta.is_some());
        // the bodies a slot keeps beside its RIR (an O2 build's normal body, a baseline lowering)
        for r in [&f.meta().normal_rir, &f.meta().lowering].into_iter().flatten() {
            n_extra += 1;
            extra += rir_bytes(r);
        }
        names += f.name().len() as u64;
        pcm += f.meta().pc_map.bytes() as u64;
        if let Some(h) = &f.meta().history {
            let [(_, a), (_, b)] = h.copy_storage();
            history += std::mem::size_of::<crate::jit::SlotHistory>() as u64 + vbytes(&h.prev) + vbytes(&h.retired) + (a + b) as u64;
            copies += a as u64;
            copy_hosts += b as u64;
            pcm += h.prev.iter().map(|p| p.2.bytes() as u64).sum::<u64>() + h.retired.iter().map(|p| p.2.bytes() as u64).sum::<u64>();
        }
        if let Some(r) = &f.meta().rir {
            n_rir += 1;
            let b = rir_bytes(r);
            let pp = rir_parts(r);
            for k in 0..4 {
                parts[k] += pp[k];
            }
            rir += b;
            let n = relax_codegen::opt::inst_count(r);
            let k = if n > 600 { 2 } else if n > 120 { 1 } else { 0 };
            rir_by[k] += b;
            rir_n[k] += 1;
        }
        if let Some(s) = &f.meta().spec {
            spec += std::mem::size_of::<crate::jit::SpecCode>() as u64 + vbytes(&s.code) + s.map.bytes() as u64 + vbytes(&s.relocs);
        }
    }
    // Per-slot placement: unit-lifetime data belongs in slots, apart from disposable RIR.
    {
        let mut pl = [[0u64; 5]; 10];
        let mut put = |k: usize, p: *const u8, n: usize| {
            if n != 0 {
                pl[k][crate::zone_alloc::placement(p)] += n as u64;
            }
        };
        for f in u.fns.iter() {
            put(0, f.name().as_ptr(), f.name().len());
            if let Some(p) = f.meta().pc_map.own_ptr() {
                put(1, p, f.meta().pc_map.bytes());
            }
            if let Some(h) = &f.meta().history {
                put(2, (&**h as *const crate::jit::SlotHistory).cast(), std::mem::size_of::<crate::jit::SlotHistory>());
                put(2, h.prev.as_ptr().cast(), h.prev.capacity() * std::mem::size_of::<(u64, u32, crate::jit::PcMap, u32)>());
                put(2, h.retired.as_ptr().cast(), h.retired.capacity() * std::mem::size_of::<(u64, u32, crate::jit::PcMap, u32)>());
                for (p, bytes) in h.copy_storage() { put(2, p, bytes); }
                for x in h.prev.iter() {
                    if let Some(p) = x.2.own_ptr() { put(1, p, x.2.bytes()); }
                }
                for x in h.retired.iter() {
                    if let Some(p) = x.2.own_ptr() { put(1, p, x.2.bytes()); }
                }
            }
            if let Some(r) = &f.meta().rir {
                put(3, std::sync::Arc::as_ptr(r).cast(), rir_bytes(r) as usize);
            }
            if let Some(sc) = &f.meta().spec {
                put(4, (&**sc as *const crate::jit::SpecCode).cast(), std::mem::size_of::<crate::jit::SpecCode>());
                put(4, sc.code.as_ptr(), sc.code.capacity());
                if let Some(p) = sc.map.own_ptr() { put(4, p, sc.map.bytes()); }
                put(4, sc.relocs.as_ptr().cast(), sc.relocs.capacity() * std::mem::size_of::<relax_backend::rir::RelocAt>());
            }
            match f.key() {
                crate::jit::FnKey::Inst(_, v) | crate::jit::FnKey::Shim(crate::jit::ShimInstance { args: v, .. }) => {
                    put(5, v.as_ptr().cast(), v.capacity() * std::mem::size_of::<relax_types::types::TyId>());
                }
                _ => {}
            }
            put(6, f.meta().calls.as_ptr().cast(), f.meta().calls.len() * 4);
            put(7, f.rir_refs().as_ptr().cast(), f.rir_refs().len() * 4);
            if let Some(e) = &f.meta().build_err {
                put(8, e.as_ptr(), e.len());
            }
            if let Some(m) = &f.meta {
                put(9, (&**m as *const crate::jit::FnCompilerMeta).cast(), std::mem::size_of::<crate::jit::FnCompilerMeta>());
                if let Some(b) = &m.build {
                    n_build += 1;
                    put(9, (&**b as *const crate::jit::FnBuildState).cast(), std::mem::size_of::<crate::jit::FnBuildState>());
                }
            }
        }
        for (k, name) in ["names", "pc maps", "histories", "RIR kept", "spec code", "keys (type args)", "calls", "RIR refs", "build errors", "compiler state"].iter().enumerate() {
            let mb = |b: u64| b as f64 / 1048576.0;
            out.push((format!("placement of slot {name}: compiler old {:.1} / compiler new {:.1} / burst {:.1} / other {:.1} / slots {:.1} MB", mb(pl[k][0]), mb(pl[k][1]), mb(pl[k][2]), mb(pl[k][3]), mb(pl[k][4])), pl[k].iter().sum()));
        }
    }
    // a replaced front state is dropped with the settle rebuild's old state: one still alive is
    // held by something that outlived the replace, and pins the cold state's chunks
    for f in crate::jit::settle_rebuild::replaced_fronts_alive() {
        for (k, v) in f.mem_lines() {
            out.push((format!("replaced front state still alive: {k}"), v));
        }
    }
    out.push((format!("slots ({}; FnEntry)", n_fns), n_fns * std::mem::size_of::<crate::jit::FnEntry>() as u64));
    out.push((format!("slot compiler state ({}; FnCompilerMeta)", n_meta), n_meta * std::mem::size_of::<crate::jit::FnCompilerMeta>() as u64));
    out.push((format!("slot build state ({n_build}; FnBuildState)"), n_build * std::mem::size_of::<crate::jit::FnBuildState>() as u64));
    out.push(("slot names".to_string(), names));
    out.push(("slot histories".to_string(), history));
    out.push(("slot histories: of which copy records (inlined_into)".to_string(), copies));
    out.push(("slot histories: of which copy hosts (copy_hosts)".to_string(), copy_hosts));
    out.push(("slot pc maps".to_string(), pcm));
    // the variable tables in the installed bodies' pc maps (makepad inspect `locals`) and the
    // debug tables the retained RIR carries
    let (mut n_vars, mut var_bytes, mut dbg_bytes) = (0u64, 0u64, 0u64);
    for f in u.fns.iter() {
        // Only owned maps contribute to the slot arena. Leave mapped
        // diagnostics cold and stop before either debug payload.
        if f.meta().pc_map.bytes() != 0 {
            let mut prev = (0, 0);
            f.meta().pc_map.each(|o, p| {
                if o == relax_backend::dbgloc::PC_VARS {
                    n_vars += 1;
                    var_bytes += relax_backend::dbgloc::varint_bytes(prev, &[(o, p)]) + p as u32 as u64;
                }
                prev = (o, p);
                o < relax_backend::dbgloc::PC_VARS
            });
        }
        if let Some(r) = &f.meta().rir {
            dbg_bytes += vbytes(&r.dbg) + r.dbg.iter().map(|d| vbytes(&d.k) + match &d.loc { relax_backend::rir::DbgLoc::Regs(v) => vbytes(v), _ => 0 }).sum::<u64>();
        }
    }
    out.push((format!("slot pc maps: of which variable tables ({} bodies)", n_vars), var_bytes));
    out.push(("RIR debug tables (Func::dbg)".to_string(), dbg_bytes));
    if relax_backend::dbgloc::stats_on() {
        let st = &relax_backend::dbgloc::STATS;
        let g = |k: usize| st[k].load(std::sync::atomic::Ordering::Relaxed);
        out.push((format!("compiled: {} of {} bodies with a table; table bytes", g(0), g(1)), g(2)));
        out.push(("compiled: the tables' pc-map bytes".to_string(), g(3)));
        out.push(("compiled: the code entries' pc-map bytes".to_string(), g(4)));
    }
    out.push((format!("slot RIR kept ({} fns; inst {} B, block {} B, func {} B)", n_rir, std::mem::size_of::<relax_backend::rir::Inst>(), std::mem::size_of::<relax_backend::rir::Block>(), std::mem::size_of::<relax_backend::rir::Func>()), rir));
    out.push((format!("slot RIR kept beside it ({} normal bodies and baseline lowerings)", n_extra), extra));
    let (entries, bodies, body_bytes, key_bytes) = crate::jit::prep_shared_mem();
    out.push((format!("O3 shared preparations ({entries} entries, {bodies} bodies)"), body_bytes + key_bytes));
    out.push((format!("  RIR insts used (of {:.1} MB capacity)", parts[1] as f64 / 1048576.0), parts[0]));
    out.push((format!("  RIR positions used (of {:.1} MB capacity)", parts[3] as f64 / 1048576.0), parts[2]));
    out.push((format!("  RIR of fns <= 120 insts ({})", rir_n[0]), rir_by[0]));
    out.push((format!("  RIR of fns 121..600 insts ({})", rir_n[1]), rir_by[1]));
    out.push((format!("  RIR of fns > 600 insts ({}; never inlined)", rir_n[2]), rir_by[2]));
    out.push(("speculative code not yet installed".to_string(), spec));
    let bs = std::mem::size_of::<crate::typeck::Body>();
    out.push((format!("checked bodies kept for closures ({}; {} B each + heap)", u.bodies.len(), bs), u.bodies.values().map(|b| bs + b.heap_bytes()).sum::<usize>() as u64));
    out.push((format!("old-version bodies ({})", u.old_bodies.len()), u.old_bodies.values().map(|b| bs + b.heap_bytes()).sum::<usize>() as u64));
    out.extend(file_arrays(&u.prog));
    out.extend(u.front.mem_lines());
    out.extend(u.prog.memo_mem_lines());
    out.extend(u.tcx.mem_lines());
    out.extend(u.lay.mem_lines());
    if let Some(c) = u.cache.as_ref() { out.extend(c.mem_lines()); }
    {
        let t = u.code.read().unwrap_or_else(|e| e.into_inner());
        out.push((format!("code index ({})", t.index.len()), vbytes(&t.index)));
        out.extend(t.mem_lines());
    }
    {
        let lists = |m: &crate::fxhash::HashMap<u32, Vec<u32>>| (m.capacity() * (std::mem::size_of::<(u32, Vec<u32>)>() + 1)) as u64 + m.values().map(vbytes).sum::<u64>();
        out.push((format!("unit body_deps ({} slots)", u.body_deps.len()), lists(&u.body_deps)));
        let deps = u.summary_deps();
        let (inlined, nounwind, nocapture, files) = u.fact_deps.mem_bytes(deps);
        out.push((format!("unit fact_deps.inlined ({} slots)", u.fact_deps.inlined.len()), inlined as u64));
        out.push((format!("unit fact_deps.nounwind ({} slots)", deps.nounwind.len()), nounwind as u64));
        out.push((format!("unit fact_deps.nocapture ({} slots)", deps.nocapture.len()), nocapture as u64));
        out.push((format!("unit fact_deps.summary_file_hosts ({} files)", u.fact_deps.summary_file_hosts.len()), files as u64));
    }
    if std::env::var_os("RELAX_AST_STATS").is_some() {
        out.extend(ast_nested(&u.prog));
    }
    out
}

/// Per-array heap and logical bytes, including immutable body segments. Mapped
/// arrays have logical bytes but no heap capacity. Only called by memory reports.
fn file_arrays(p: &crate::program::Program) -> Vec<(String, u64)> {
    let mut totals = std::collections::BTreeMap::<String, (u64, u64)>::new();
    fn add<T>(totals: &mut std::collections::BTreeMap<String, (u64, u64)>, name: String, a: &crate::arena::Arena<T>) {
        let n = totals.entry(name).or_default();
        n.0 += a.heap_bytes() as u64;
        n.1 += std::mem::size_of_val(&**a) as u64;
    }
    fn add_src(totals: &mut std::collections::BTreeMap<String, (u64, u64)>, name: String, a: &crate::parser::FileSrc) {
        let n = totals.entry(name).or_default();
        n.0 += a.heap_bytes() as u64;
        n.1 += a.len() as u64;
    }
    fn add_toks(totals: &mut std::collections::BTreeMap<String, (u64, u64)>, name: String, a: &crate::packed::PackedToks) {
        let n = totals.entry(name).or_default();
        n.0 += a.heap_bytes() as u64;
        n.1 += (a.words().len() * 4) as u64;
    }
    fn add_t<K: crate::origin_table::Kind>(totals: &mut std::collections::BTreeMap<String, (u64, u64)>, name: String, t: &crate::origin_table::Table<K>) {
        let n = totals.entry(name).or_default();
        n.0 += t.heap_bytes() as u64;
        n.1 += t.bytes().len() as u64;
    }
    for f in &p.files {
        macro_rules! tables {
            ($prefix:expr, $value:expr, $($field:ident),*) => {
                $(add_t(&mut totals, format!("{}{}", $prefix, stringify!($field)), &$value.$field);)*
            };
        }
        macro_rules! arrays {
            ($prefix:expr, $value:expr, $($field:ident),*) => {
                $(add(&mut totals, format!("{}{}", $prefix, stringify!($field)), &$value.$field);)*
            };
        }
        add_src(&mut totals, "main.src".into(), &f.src);
        add_toks(&mut totals, "main.toks".into(), &f.toks);
        tables!("main.", f, exp_map, tok_origin, token_origins, rules_exp, body_origin, meta_origin, pm_editions);
        for part in f.parts() {
            arrays!("part.", part, ext);
            add_toks(&mut totals, "part.toks".into(), &part.toks);
            tables!("part.", part, exp_map, tok_origin, token_origins, rules_exp, body_origin, pm_editions);
        }
        let mut a = Some(&f.ast);
        let mut prefix = "main.ast.";
        while let Some(ast) = a {
            arrays!(prefix, ast, exprs, pats, tys, blocks, root_attrs, root_items, path_segs, stmts,
                expr_lists, pat_lists, ty_lists, attrs, items, fn_sigs);
            if let Some(c) = ast.cold() {
                arrays!(prefix, c, mac_args, field_exprs, arms, closure_params, field_pats, qselfs,
                    generic_args, fn_ptrs, generic_arg_lists, bounds, generic_params, ident_lists,
                    asm_ops, params, field_defs, variants, use_trees, item_lists, where_preds,
                    method_calls, for_exprs, closure_exprs, struct_exprs, mac_calls, while_exprs,
                    let_stmts, attrs_stmts, stmt_attrs, use_items, struct_items, union_items, enum_items,
                    alias_items, trait_items, trait_alias_items, impl_items, foreign_mods, vis_paths,
                    generic_bindings, generic_constraints, paren_args, block_attrs, tuple_struct_pats,
                    struct_pats, path_seg_overflow, expr_hi_overflow);
            }
            a = ast.part.get().map(|a| &**a);
            prefix = "part.ast.";
        }
    }
    totals.into_iter().map(|(name, (heap, used))| {
        (format!("files: {name} heap ({} logical bytes)", used), heap)
    }).collect()
}

/// Shallow bytes of one RIR function (blocks, insts, positions, vregs, slots).
/// (insts bytes used, insts capacity, pos used, pos capacity) of one RIR function
pub fn rir_parts(f: &relax_backend::rir::Func) -> [u64; 4] {
    let mut r = [0u64; 4];
    for blk in &f.blocks {
        r[0] += (blk.insts.len() * std::mem::size_of::<relax_backend::rir::Inst>()) as u64;
        r[1] += vbytes(&blk.insts);
        r[2] += (blk.pos.len() * 8) as u64;
        r[3] += vbytes(&blk.pos);
    }
    r
}

pub fn rir_bytes(f: &relax_backend::rir::Func) -> u64 {
    rir_storage(f, false)
}

/// A cache entry can become the last owner of a shared digest. Charge
/// it at admission so other workers dropping their copies costs no space.
pub(crate) fn rir_storage(f: &relax_backend::rir::Func, charge_shared: bool) -> u64 {
    use relax_backend::rir::{Callee, CArg, CSig, DbgLoc, Inst, Term};
    fn signature(s: &CSig) -> u64 {
        let mut bytes = std::mem::size_of_val(s) as u64 + vbytes(&s.args);
        for arg in &s.args {
            if let CArg::Agg(agg) = arg { bytes += vbytes(&agg.fields); }
        }
        if let Some(ret) = &s.ret { bytes += vbytes(&ret.fields); }
        bytes
    }
    // a callee's own boxes (a foreign signature, an assembly block)
    fn callee(c: &Callee) -> u64 {
        match c {
            Callee::CHost(_, s) | Callee::CIndirect(_, s) | Callee::CFn(_, s) => signature(s),
            Callee::Asm(a) => std::mem::size_of_val(&**a) as u64 + vbytes(&a.code) + vbytes(&a.fixups) + vbytes(&a.ins) + vbytes(&a.outs),
            _ => 0,
        }
    }
    // the struct itself (the Arc's payload) and every array it owns
    let mut b = std::mem::size_of::<relax_backend::rir::Func>() as u64 + f.name.capacity() as u64;
    b += vbytes(&f.blocks) + vbytes(&f.vregs) + vbytes(&f.slots) + vbytes(&f.params) + vbytes(&f.rets);
    b += vbytes(&f.noalias) + vbytes(&f.withheld_noalias) + vbytes(&f.deref) + vbytes(&f.sret_callees) + vbytes(&f.notes);
    b += vbytes(&f.nocapture) + vbytes(&f.nounwind_inputs) + vbytes(&f.call_summaries) + vbytes(&f.pending) + vbytes(&f.owned) + vbytes(&f.nonnull);
    b += vbytes(&f.param_ints) + vbytes(&f.ranged) + vbytes(&f.inl) + vbytes(&f.inl_slots) + vbytes(&f.dbg) + vbytes(&f.halves);
    b += vbytes(&f.guard_calls) + vbytes(&f.unguarded_flags) + vbytes(&f.inl_digest) + vbytes(&f.inl_waits);
    if let Some(s) = &f.cabi {
        b += signature(s);
    }
    for (c, ..) in &f.nocapture {
        b += callee(c);
    }
    for d in &f.dbg {
        b += vbytes(&d.k);
        if let DbgLoc::Regs(v) = &d.loc {
            b += vbytes(v);
        }
    }
    if let Some(d) = f.digest.as_ref().filter(|d| charge_shared || std::sync::Arc::strong_count(d) == 1) {
        b += std::mem::size_of_val(&**d) as u64 + vbytes(&d.slots) + vbytes(&d.syms);
    }
    for blk in &f.blocks {
        b += vbytes(&blk.insts) + vbytes(&blk.pos);
        for i in &blk.insts {
            if let Inst::Call(c, args, rets) = i {
                b += vbytes(args) + vbytes(rets) + callee(c);
            }
        }
        match &blk.term {
            Term::Ret(v) => b += vbytes(v),
            Term::Switch(_, table) => {
                b += std::mem::size_of_val(&**table) as u64 + vbytes(&table.targets) + vbytes(&table.succ);
            }
            _ => {}
        }
    }
    if let Some(l) = &f.lowering {
        b += rir_storage(l, charge_shared);
    }
    b
}

/// RELAX_AST_STATS=1: heap bytes the trees' nested vectors and boxes hold, by node kind
/// (capacity x element size, + 16 bytes malloc overhead per block): what a flat tree saves.
pub fn ast_nested(p: &crate::program::Program) -> Vec<(String, u64)> {
    use crate::ast::*;
    fn path(p: &Path) -> u64 {
        if p.has_qself() {
            64
        } else {
            0
        }
    }
    let mut k: std::collections::BTreeMap<&'static str, (u64, u64)> = Default::default();
    let mut add = |name: &'static str, b: u64| {
        let e = k.entry(name).or_insert((0, 0));
        e.0 += b;
        e.1 += 1;
    };
    let visit = |a: &Ast, add: &mut dyn FnMut(&'static str, u64)| {
        for e in &a.exprs {
            match &e.kind() {
                ExprKind::Path(p) => add("expr Path/Struct qself", path(p)),
                ExprKind::Struct(r) => add("expr Path/Struct qself", path(&a.row(*r).path)),
                ExprKind::Mac(m) => add("expr Mac qself", path(&a.row(*m).path)),
                _ => add("expr (no nested)", 0),
            }
        }
        for p in &a.pats {
            match p {
                Pat::Path(x) => add("pat Path qself", path(x)),
                Pat::TupleStruct(r) => add("pat Path qself", path(&a.row(*r).path)),
                Pat::Struct(r) => add("pat Path qself", path(&a.row(*r).path)),
                _ => add("pat (no nested)", 0),
            }
        }
        for t in &a.tys {
            match t {
                Ty::Path(x) => add("ty Path qself", path(x)),
                _ => add("ty (no nested)", 0),
            }
        }
        let (hot, cold) = a.heap_bytes();
        add("hot AST arenas", hot);
        add("cold AST storage and part bases", cold);
    };
    for f in &p.files {
        visit(&f.ast, &mut add);
        if let Some(part) = f.ast.part.get() {
            visit(part, &mut add);
        }
    }
    k.into_iter().map(|(n, (b, c))| (format!("nested {} ({} nodes)", n, c), b)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use relax_backend::rir::{Callee, Cls, Func, Inst, Term};

    #[test]
    fn a_bodys_bytes_count_its_struct_and_nested_arrays() {
        let mut f = Func::new(String::new(), 0);
        let empty = rir_bytes(&f);
        assert!(empty >= std::mem::size_of::<Func>() as u64, "the struct itself");
        let b = f.block() as usize;
        let v = f.vreg(Cls::I);
        f.blocks[b].insts = vec![Inst::Call(Callee::Fn(1), Vec::new(), Vec::new())];
        f.blocks[b].pos = vec![0];
        f.blocks[b].term = Term::Ret(Vec::new());
        let bare = rir_bytes(&f);
        f.blocks[b].insts[0] = Inst::Call(Callee::Fn(1), vec![v; 8], vec![v; 4]);
        f.blocks[b].term = Term::Ret(vec![v; 2]);
        let operands = 14 * std::mem::size_of_val(&v) as u64;
        assert_eq!(rir_bytes(&f) - bare, operands, "call and return operands");
        let before = rir_bytes(&f);
        f.inl = vec![(0, 0); 3];
        f.nonnull = vec![v; 5];
        f.param_ints = vec![(v, 4, false); 2];
        assert!(rir_bytes(&f) >= before + 3 * 16 + 5 * 4 + 2 * 8, "the side arrays");
        let before = rir_bytes(&f);
        f.lowering = Some(std::sync::Arc::new(Func::new(String::new(), 0)));
        assert_eq!(rir_bytes(&f) - before, empty, "a carried lowering");
        let before = rir_bytes(&f);
        let digest = std::sync::Arc::new(relax_backend::rir::BodyDigest { raw: 0, slots: vec![1; 16], syms: vec![2; 4] });
        f.digest = Some(digest.clone());
        let charged = rir_storage(&f, true);
        assert!(charged >= before + 20 * 4);
        assert_eq!(rir_bytes(&f), before);
        drop(digest);
        assert_eq!(rir_bytes(&f), charged);
    }
}
