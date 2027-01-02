//! Reuse an optimized module only while the unit's source and link inputs
//! still certify it. Replay the inliner on the changed path. A changed
//! edge, price category, symbol use or query outside the recorded set
//! sends the whole link back through discovery.
use super::{graph, packed::{Wire, read_bytes, write_bytes}, *};
use super::super::{Linked, Placement};
use crate::sip::Sip128;
use relax_backend::{passes::{RoRead, RoReader}, rir::{CallRef, Callee, OpPool}, wasm::{Builtin, HostBind}};
use std::{collections::HashMap, fs, io::Write, hash::Hash, path::PathBuf, sync::Mutex};

fn digest(bytes: &[u8]) -> u128 {
    let mut h = Sip128::new();
    h.write(bytes);
    h.finish128()
}

type Query = (u32, i64, u32);
type Answer = (u8, u64, i64);

#[derive(Default)]
struct Reads {
    answers: HashMap<Query, Answer>,
    missed: bool,
}

// RoReader takes a plain callback. Only one wasm32 window can be active
// in a process. Scope its fold witnesses to this link, including on unwind.
static READS: Mutex<Option<Reads>> = Mutex::new(None);

struct Witness;

impl Witness {
    fn start(answers: HashMap<Query, Answer>) -> Option<Self> {
        let mut slot = READS.lock().ok()?;
        if slot.is_some() { return None; }
        *slot = Some(Reads { answers, missed: false });
        Some(Self)
    }

    fn finish(self) -> Option<HashMap<Query, Answer>> {
        let reads = READS.lock().ok()?.take()?;
        (!reads.missed).then_some(reads.answers)
    }
}

impl Drop for Witness {
    fn drop(&mut self) {
        READS.lock().unwrap_or_else(|e| e.into_inner()).take();
    }
}

fn record(ctx: usize, s: Sym, n: u32) -> RoRead {
    let value = super::super::ro_read(ctx, s, n);
    let answer = match value {
        RoRead::No => (0, 0, 0),
        RoRead::Range(len) => (1, len, 0),
        RoRead::Ptr(p) => (2, p.id as u64, p.off),
        RoRead::Bytes(b) => (3, b, 0),
        RoRead::Fn(id) => (4, id as u64, 0),
    };
    if let Some(reads) = READS.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        let old = reads.answers.insert((s.id, s.off, n), answer);
        reads.missed |= old.is_some_and(|v| v != answer);
    }
    value
}

fn replay(_: usize, s: Sym, n: u32) -> RoRead {
    let mut guard = READS.lock().unwrap_or_else(|e| e.into_inner());
    let reads = guard.as_mut().unwrap();
    match reads.answers.get(&(s.id, s.off, n)).copied() {
        Some((0, _, _)) => RoRead::No,
        Some((1, len, _)) => RoRead::Range(len),
        Some((2, id, off)) => RoRead::Ptr(Sym { id: id as u32, off }),
        Some((3, b, _)) => RoRead::Bytes(b),
        Some((4, id, _)) => RoRead::Fn(id as u32),
        _ => { reads.missed = true; RoRead::No }
    }
}

fn key(u: &Unit, opts: &StaticWasmOptions, roots: &BTreeMap<String, DefId>) -> u128 {
    let prog = &u.prog;
    let mut h = Sip128::new();
    ("wasm-closure-v1", crate::SRC_STAMP, relax_backend::SRC_STAMP, relax_codegen::SRC_STAMP,
        relax_types::SRC_STAMP, relax_front::SRC_STAMP, relax_base::SRC_STAMP, relax_session::SRC_STAMP,
        crate::codegen_id::id(), prog.session.options.fingerprint()).hash(&mut h);
    (&opts.wasm, opts.web, opts.custom_sections, opts.export_table, opts.growable_table,
        opts.no_location_detail, u.aot_root_crate).hash(&mut h);
    for (name, d) in roots { (name, d.0).hash(&mut h); }
    for c in &prog.crates {
        (prog.syms.str(c.name), c.root_path(), c.edition, c.env().map(|e| (e.node(), e.digest())), &c.cfg.set).hash(&mut h);
        for &(name, dep) in &c.deps { (prog.syms.str(name), dep).hash(&mut h); }
    }
    (&prog.file_paths, &prog.file_crate).hash(&mut h);
    // A deferred module has no parsed source in prog.files yet.
    let mut skipped: Vec<_> = prog.skipped_files.iter().map(|(m, (path, ..))| (*m, path)).collect();
    skipped.sort_unstable();
    for (m, path) in skipped {
        (m, path, crate::vfs::read(path).ok().map(|src| digest(&src))).hash(&mut h);
    }
    h.finish128()
}

fn sources(prog: &Program) -> Vec<u128> {
    prog.files.iter().zip(&prog.file_paths).map(|(f, path)| f.source_hash(path)).collect()
}

// The one editable region is an ordinary runtime scalar expression, never
// an initializer, nested item, closure, macro expansion or a signature.
// Hash the entire enclosing source except that expression. Keep the local
// binding and scalar type in the hash so a new trait call cannot match.
fn sites(u: &Unit, b: &crate::typeck::Body, compact: bool) -> Vec<u128> {
    use crate::{ast::{BinOp, ExprKind, ItemKind}, types::TyKind, typeck::Res};
    let d = u.prog.def(b.def);
    let file = &u.prog.files[d.file as usize];
    let ast = &file.ast;
    let ItemKind::Fn(sig, ..) = ast.item(d.item).kind else { return Vec::new() };
    if ast.fn_sig(sig).konst || ast.fn_sig(sig).asyncness || b.file != d.file
        || b.res.values().any(|r| matches!(r, Res::Def(d) if u.prog.def(*d).kind == DefKind::Static)) {
        return Vec::new();
    }
    let Ok(Some(block)) = u.prog.fn_body(d.file, d.item) else { return Vec::new() };
    let block = ast.block(block);
    if block.hi > file.src_len || block.lo >= block.hi { return Vec::new(); }
    let ids = || (0..b.expr_ty.len()).filter(|&i| b.expr_typed.get(i)).map(|i| b.expr_at(i));
    let excluded: Vec<_> = ids().filter(|&e| matches!(ast.expr(e).kind(),
        ExprKind::Closure(_) | ExprKind::ConstBlock(_) | ExprKind::Async(..) | ExprKind::Mac(_)))
        .map(|e| ast.expr_span(e)).collect();
    file.src.with_authored(file.src_len as usize, |src| {
        let start = block.lo as usize;
        let end = block.hi as usize;
        let mut outer = None;
        let mut keys = Vec::new();
        for e in ids() {
            let ty @ (TyKind::Float(_) | TyKind::Int(_)) = u.tcx.tys.kind(b.ty(e)) else { continue };
            let (lo, hi) = ast.expr_span(e);
            if lo < block.lo || hi > block.hi || lo >= hi || excluded.iter().any(|&(a, z)| a <= lo && lo < z) { continue; }
            let (lo, hi) = (lo as usize, hi as usize);
            let (local, name_end) = match ast.expr(e).kind() {
                // A scalar literal returned directly cannot change a promoted object.
                ExprKind::Lit(_) if src[start..lo].iter().all(|c| *c == b'{' || c.is_ascii_whitespace())
                    && src[hi..end].iter().all(|c| *c == b'}' || c.is_ascii_whitespace()) => (None, lo),
                kind => {
                    let base = match kind {
                        ExprKind::Path(_) => e,
                        ExprKind::Binary(BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div, a, r)
                            if matches!(ast.expr(r).kind(), ExprKind::Lit(_)) && !b.binops.contains_key(&e.0) => a,
                        _ => continue,
                    };
                    let Some(Res::Local(local)) = b.res.get(&base.0) else { continue };
                    let pos = ast.expr_hi(base) as usize;
                    if pos <= lo || pos > hi || !src[lo..pos].iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_') { continue; }
                    (Some(local), pos)
                }
            };
            if !src[name_end..hi].iter().all(|c| matches!(c, b' ' | b'.' | b'0'..=b'9' | b'+' | b'-' | b'*' | b'/'))
                || src[hi..].iter().take_while(|&&c| c != b'\n').any(|&c| c == b'!') { continue; }
            let outside = outer.get_or_insert_with(|| (digest(&src[..start]), digest(&src[end..])));
            let mut h = Sip128::new();
            // Detailed caller locations elsewhere on the line include their columns.
            (*outside, local, ty, (!compact).then_some(hi), &src[start..name_end], &src[hi..end]).hash(&mut h);
            keys.push(h.finish128());
        }
        keys
    })
}

/// The symbol `i` names: an address's or a host call's.
fn named_sym(ops: &OpPool, i: &Inst) -> Option<Sym> {
    match *i {
        Inst::Addr(_, s) | Inst::TlsAddr(_, s) | Inst::TlsStatic(_, s) => Some(s),
        _ => match ops.as_call(i)?.callee {
            Callee::Host(s) | Callee::CHost(s, _) => Some(s),
            _ => None,
        },
    }
}

fn references(u: &Unit, f: &mut Func) -> Vec<(u32, u128)> {
    let mut ids = Vec::new();
    f.fn_slots_mut(&mut |id| {
        let mut h = Sip128::new();
        match u.fns[*id as usize].key() {
            FnKey::Inst(d, args) => {
                d.0.hash(&mut h);
                for &t in args { crate::typeck::ty_to_string(true, &u.prog, &u.tcx, t).hash(&mut h); }
            }
            _ => crate::syms::stable_fn_name(u, *id).hash(&mut h),
        }
        ids.push((*id, h.finish128()));
    });
    for i in f.blocks.iter().flat_map(|b| b.insts) {
        if let Some(s) = named_sym(&f.ops, i) {
            ids.push((s.id, digest(crate::syms::describe(u, s).as_bytes())));
        }
    }
    ids
}

fn remap(u: &Unit, f: &mut Func, ids: &[(u32, u128)]) -> Option<()> {
    let now = references(u, f);
    if !now.iter().map(|x| x.1).eq(ids.iter().map(|x| x.1)) { return None; }
    let mut targets = ids.iter();
    f.fn_slots_mut(&mut |id| *id = targets.next().unwrap().0);
    for bi in 0..f.blocks.len() {
        for i in &mut *f.blocks.insts_mut(bi) {
            if let Some(mut s) = named_sym(&f.ops, i) {
                s.id = targets.next()?.0;
                match i {
                    Inst::Addr(_, to) | Inst::TlsAddr(_, to) | Inst::TlsStatic(_, to) => *to = s,
                    _ => match f.ops.as_call(i).unwrap().callee {
                        Callee::CHost(old, sig) if old != s => f.ops.set_callee(i, Callee::CHost(s, sig)),
                        Callee::Host(old) if old != s => f.ops.set_callee(i, Callee::Host(s)),
                        _ => {}
                    },
                }
            }
        }
    }
    Some(())
}

// A replay may change arithmetic and register allocation. Everything the
// outer scheduler reads must stay identical, including edge order.
fn shape(id: u32, f: &Func) -> u128 {
    let mut h = Sip128::new();
    let (price, depth) = graph::classify(id, f);
    price.hash(&mut h);
    for p in &f.params { f.cls(p.vreg).hash(&mut h); }
    (&f.rets(), f.sret().is_some(), &f.aux().cabi).hash(&mut h);
    for (bi, i) in f.blocks.iter().enumerate().flat_map(|(bi, b)| b.insts.iter().map(move |i| (bi, i))) {
        match i {
            _ if let Some(CallRef { callee: Callee::Fn(t), .. }) = f.ops.as_call(i) => (0u8, t, depth.get(bi).is_some_and(|d| *d != 0)).hash(&mut h),
            _ if let Some(CallRef { callee: Callee::CFn(t, _), .. }) = f.ops.as_call(i) => (1u8, t).hash(&mut h),
            Inst::FnAddr(_, t) => (2u8, t).hash(&mut h),
            Inst::Addr(_, s) => (3u8, s).hash(&mut h),
            Inst::TlsAddr(_, s) => (4u8, s).hash(&mut h),
            Inst::TlsStatic(_, s) => (5u8, s).hash(&mut h),
            _ if let Some(CallRef { callee: Callee::Host(s) | Callee::CHost(s, _), .. }) = f.ops.as_call(i) => (6u8, s).hash(&mut h),
            _ => {}
        }
    }
    h.finish128()
}

struct Staged {
    path: PathBuf,
    file: fs::File,
    hash: Sip128,
}

impl Drop for Staged {
    fn drop(&mut self) { let _ = fs::remove_file(&self.path); }
}

pub(super) struct Cache {
    staged: Option<Staged>,
    path: PathBuf,
    key: u128,
    files: Vec<u128>,
    pub(super) affected: Vec<bool>,
    seeds: Vec<(u32, u32, u32, Vec<u128>)>,
    saved: Vec<u8>,
    steps: Vec<u8>,
    witness: Option<Witness>,
    trace: bool,
    compact: bool,
}

impl Cache {
    pub(super) fn new(u: &Unit, opts: &StaticWasmOptions, roots: &BTreeMap<String, DefId>, trace: bool) -> Option<Self> {
        if opts.memory64 || !opts.module_inline || opts.merge_similar
            || opts.opt_objective != OptObjective::SizeCompressed || !opts.wasm.panic_abort
            || opts.splash_record.is_some() || opts.wasm.names { return None; }
        let path = opts.cache_path.as_ref()?.with_extension("rir");
        let key = key(u, opts, roots);
        Some(Self { path, key, staged: None, files: sources(&u.prog), affected: Vec::new(), seeds: Vec::new(),
            saved: Vec::new(), steps: Vec::new(), witness: None, trace, compact: opts.no_location_detail })
    }

    pub(super) fn seed(&mut self, u: &Unit, id: u32, body: &crate::typeck::Body) {
        let prog = &u.prog;
        let Some(root) = u.aot_root_crate else { return };
        let d = prog.def(body.def);
        if !body.args.is_empty() || !matches!(d.kind, DefKind::Fn | DefKind::AssocFn)
            || Path::new(prog.crates[d.krate as usize].root_path()).parent()
                != Path::new(prog.crates[root as usize].root_path()).parent() { return; }
        let keys = sites(u, body, self.compact);
        if !keys.is_empty() { self.seeds.push((id, body.def.0, d.file, keys)); }
    }

    pub(super) fn begin(&mut self, u: &Unit, graph: &graph::Graph) {
        self.affected.resize(graph.nodes.len(), false);
        for (id, _, _, _) in &self.seeds {
            let node = graph.nodes[*id as usize].as_ref().unwrap();
            let mut f = Func::get(&mut &*node.bytes).unwrap();
            references(u, &mut f).put(&mut self.saved);
            write_bytes(&mut self.saved, &node.bytes);
            self.affected[*id as usize] = true;
        }
        self.witness = Witness::start(HashMap::new());
    }

    pub(super) fn reader(&self, ro: RoReader) -> RoReader {
        RoReader::new(record, ro.ctx)
    }

    pub(super) fn redirect(&mut self, dest: &HashMap<u32, u32>) {
        if dest.is_empty() { return; }
        self.steps.push(0);
        dest.iter().map(|(&a, &b)| (a, b)).collect::<Vec<_>>().put(&mut self.steps);
    }

    pub(super) fn step(&mut self, id: u32, step: Vec<u8>) {
        if step.is_empty() { return; }
        self.affected[id as usize] = true;
        self.steps.extend_from_slice(&step);
    }

    pub(super) fn snapshot(&mut self, graph: &graph::Graph, exports: &[(String, u32)]) {
        self.steps.push(2);
        exports.to_vec().put(&mut self.steps);
        graph.order.put(&mut self.steps);
        // Stream the frozen bodies before expanding survivors for ABI work.
        // The trailer seals them together with the link image and the source key.
        let stage = || -> std::io::Result<Staged> {
            if let Some(dir) = self.path.parent() { fs::create_dir_all(dir)?; }
            let path = self.path.with_extension(format!("rir.{}.tmp", std::process::id()));
            let file = fs::OpenOptions::new().write(true).create_new(true).open(&path)?;
            let mut s = Staged { path, file, hash: Sip128::new() };
            let mut writer = std::io::BufWriter::new(&mut s.file);
            let mut append = |bytes: &[u8]| {
                s.hash.write(bytes);
                writer.write_all(bytes)
            };
            append(&self.saved)?;
            append(&self.steps)?;
            let ticker = Ticker::new("snapshot", graph.order.len());
            for &id in &graph.order {
                let body = &graph.nodes[id as usize].as_ref().unwrap().bytes;
                append(&(body.len() as u64).to_le_bytes())?;
                append(body)?;
                ticker.tick();
            }
            writer.flush()?;
            drop(writer);
            Ok(s)
        };
        match stage() {
            Ok(s) => self.staged = Some(s),
            Err(e) => eprintln!("Wasm closure cache write failed: {e}"),
        }
        self.saved = Vec::new();
        self.steps = Vec::new();
    }

    pub(super) fn keep(&mut self, keep: &HashSet<u32>) {
        keep.iter().copied().collect::<Vec<_>>().put(&mut self.steps);
    }
}

// Keep the exact versions offered to this caller, including negative
// lookups. A higher-level caller can depend on multiple inline levels.
pub(super) fn step(id: u32, before: &[u8], after: &Func, reads: &[(u32, Option<u8>)],
    nodes: &[Option<graph::Node>], sites: usize) -> Vec<u8> {
    let mut out = vec![1];
    id.put(&mut out);
    write_bytes(&mut out, before);
    (sites as u32).put(&mut out);
    shape(id, after).put(&mut out);
    let mut seen = HashSet::new();
    for &(c, available) in reads {
        if !seen.insert(c) { continue; }
        true.put(&mut out);
        c.put(&mut out);
        available.is_some().put(&mut out);
        if let Some(attr) = available {
            attr.put(&mut out);
            write_bytes(&mut out, &nodes[c as usize].as_ref().unwrap().bytes);
        }
    }
    false.put(&mut out);
    out
}

fn replay_steps(p: &mut &[u8], options: &crate::options::Options, opts: &StaticWasmOptions, changed: &mut HashMap<u32, Func>, ro: RoReader) -> Option<()> {
    loop {
        match u8::get(p)? {
            0 => {
                let dest = Vec::<(u32, u32)>::get(p)?.into_iter().collect();
                for f in changed.values_mut() { graph::redirect(f, &dest); }
            }
            1 => {
                let id = u32::get(p)?;
                let input = read_bytes(p)?;
                let sites = u32::get(p)?;
                let expected = u128::get(p)?;
                let mut dirty = changed.contains_key(&id);
                let mut answers = HashMap::new();
                while bool::get(p)? {
                    let c = u32::get(p)?;
                    let value = if bool::get(p)? {
                        dirty |= changed.contains_key(&c);
                        Some((u8::get(p)?, read_bytes(p)?))
                    } else { None };
                    answers.insert(c, value);
                }
                if !dirty { continue; }
                let mut f = match changed.remove(&id) { Some(f) => f, None => Func::get(&mut &*input)? };
                let mut bodies = HashMap::new();
                for (&c, &v) in &answers {
                    if let Some((_, mut data)) = v {
                        if !changed.contains_key(&c) { bodies.insert(c, Func::get(&mut data)?); }
                    }
                }
                let missed = std::cell::Cell::new(false);
                let get = |c: u32| {
                    let Some(&answer) = answers.get(&c) else { missed.set(true); return None };
                    let (attr, _) = answer?;
                    Some((changed.get(&c).or_else(|| bodies.get(&c))? as *const Func, attr))
                };
                let n = relax_codegen::opt::inline_calls_with_objective(options, &mut f, id, &get, &|_| true,
                    &graph::limits(), OptObjective::SizeCompressed).len();
                if missed.get() || n != sites as usize { return None; }
                if n != 0 { optimize_static_body(options, ro, &mut f, opts); }
                if shape(id, &f) != expected { return None; }
                changed.insert(id, f);
            }
            2 => return Some(()),
            _ => return None,
        }
    }
}

fn layout(order: &[u32], funcs: &BTreeMap<u32, Box<Func>>) -> u128 {
    let mut h = Sip128::new();
    for id in order {
        let f = &funcs[id];
        for i in f.blocks.iter().flat_map(|b| b.insts) {
            match i {
                Inst::Addr(_, s) => (0u8, s.id).hash(&mut h),
                Inst::TlsAddr(_, s) => (1u8, s.id).hash(&mut h),
                Inst::TlsStatic(_, s) => (2u8, s.id).hash(&mut h),
                _ if let Some(CallRef { callee: Callee::Host(s) | Callee::CHost(s, _), .. }) = f.ops.as_call(i) => (3u8, s.id).hash(&mut h),
                _ => {}
            }
        }
    }
    h.finish128()
}

impl Cache {
    // Capture only target addresses. Follow the original symbolic relocation
    // records to recover table slots, never guess from initializer words.
    pub(super) fn placement(&mut self, u: &Unit, module: &wasm::Module<'_>, p: &Placement,
        order: &[u32], funcs: &BTreeMap<u32, Box<Func>>) -> Option<()> {
        use crate::syms::SymKind;
        let mut table = BTreeMap::new();
        let mut bounds = false;
        for (&id, &v) in &p.link.vals {
            match u.syms.kind_ref(id) {
                Some(SymKind::Thunk(t)) => { table.insert(v as u32, *t); }
                Some(SymKind::Foreign(name)) if matches!(name.as_str(), "__stack_low" | "__stack_high") => bounds = true,
                _ => {}
            }
        }
        let mut tls = u.tls_next as u64;
        let mut align = 8;
        if module.threaded() {
            for id in order {
                for inst in funcs[id].blocks.iter().flat_map(|b| b.insts) {
                    let Inst::TlsStatic(_, s) = inst else { continue };
                    let SymKind::ThreadLocal(d) = u.syms.kind(s.id)? else { return None };
                    let l = u.layout_of(u.tcx.const_ty(&u.prog, d)?);
                    let flag = u.tls_places.get(&d).is_some_and(|p| p.init.is_some());
                    tls = tls.max(p.link.vals[&s.id] + u64::from(l.size.max(1)) + u64::from(flag));
                    align = align.max(l.align as u64);
                }
            }
        }
        for (id, placed) in &p.images {
            let (bytes, _, _) = super::super::data_of(u, *id)?;
            for (at, s) in super::super::relocations(u, *id, &bytes).ok()? {
                if let Some(SymKind::Thunk(t)) = u.syms.kind_ref(s.id) {
                    table.insert(u32::from_le_bytes(placed.get(at..at + 4)?.try_into().ok()?), *t);
                }
            }
        }
        if table.keys().enumerate().any(|(i, k)| *k as usize != i + 1) { return None; }
        let keys = bounds && p.link.host.values().any(|b| matches!(b,
            HostBind::Builtin(Builtin::KeyCreate | Builtin::KeyGet | Builtin::KeySet)));
        layout(order, funcs).put(&mut self.steps);
        (tls, align, module.data_end(), keys).put(&mut self.steps);
        table.into_values().collect::<Vec<_>>().put(&mut self.steps);
        p.link.vals.iter().map(|(&s, &n)| (s, n)).collect::<Vec<_>>().put(&mut self.steps);
        p.link.host.iter().map(|(&s, b)| (s, b.clone())).collect::<Vec<_>>().put(&mut self.steps);
        (p.images.len() as u32).put(&mut self.steps);
        Some(())
    }

    pub(super) fn image(&mut self, addr: u64, bytes: &[u8]) {
        addr.put(&mut self.steps);
        write_bytes(&mut self.steps, bytes);
    }

    pub(super) fn publish(mut self) {
        let Some(mut s) = self.staged.take() else { return };
        let Some(reads) = self.witness.take().and_then(Witness::finish) else { return };
        if !crate::sip::late_moved().is_empty() { return; }
        let mut header = Vec::new();
        self.key.put(&mut header);
        self.files.put(&mut header);
        crate::sip::late_inputs().put(&mut header);
        self.seeds.put(&mut header);
        reads.into_iter().collect::<Vec<_>>().put(&mut header);
        let mut write = || -> std::io::Result<u64> {
            s.file.write_all(&self.steps)?;
            s.hash.write(&self.steps);
            (header.len() as u64).put(&mut header);
            s.hash.write(&header);
            s.hash.clone().finish128().put(&mut header);
            s.file.write_all(&header)?;
            let len = s.file.metadata()?.len();
            fs::rename(&s.path, &self.path)?;
            Ok(len)
        };
        match write() {
            Err(e) => eprintln!("Wasm closure cache publish failed: {e}"),
            Ok(n) if self.trace => eprintln!("wasm saved {} editable bodies, {} MiB closure cache", self.seeds.len(), n >> 20),
            _ => {}
        }
    }
}

fn restore(module: &mut wasm::Module<'_>, p: &mut &[u8]) -> Option<Linked> {
    let (tls, align, end, keys) = <(u64, u64, u64, bool)>::get(p)?;
    if module.threaded() {
        let base = module.place(tls.max(1), align.max(64));
        module.set_tls_layout(base, tls, align);
    }
    for id in Vec::<u32>::get(p)? { module.table_index(id); }
    let vals = Vec::<(u32, u64)>::get(p)?.into_iter().collect();
    let host = Vec::<(u32, HostBind)>::get(p)?.into_iter().collect();
    let before_keys = end.checked_sub(if keys { 2048 } else { 0 })?;
    module.place(before_keys.checked_sub(module.data_end())?, 1);
    if keys { module.reserve_keys(); }
    for _ in 0..u32::get(p)? {
        let addr = u64::get(p)?;
        module.data_at(addr, read_bytes(p)?.to_vec());
    }
    if !p.is_empty() || module.data_end() != end { return None; }
    Some(Linked { vals, host })
}

impl Cache {
    pub(super) fn try_link(&self, u: &mut Unit, opts: &StaticWasmOptions, diagnostics: Option<&CompactDiagnostics>,
        phase: impl Fn(&str)) -> Option<wasm::Output> {
        let bytes = std::fs::read(&self.path).ok()?;
        phase("cache read");
        let (data, trailer) = bytes.split_at_checked(bytes.len().checked_sub(24)?)?;
        let mut trailer = trailer;
        let size = usize::try_from(u64::get(&mut trailer)?).ok()?;
        let stamp = u128::get(&mut trailer)?;
        let (payload, mut p) = data.split_at_checked(data.len().checked_sub(size)?)?;
        if digest(&bytes[..bytes.len() - 16]) != stamp { return None; }
        phase("cache integrity");
        if u128::get(&mut p)? != self.key { return None; }
        phase("cache configuration");
        let old = Vec::<u128>::get(&mut p)?;
        if old.len() != self.files.len() { return None; }
        let mut changed_files = old.iter().zip(&self.files).enumerate().filter(|(_, (a, b))| a != b);
        let file = changed_files.next().map(|(i, _)| i as u32);
        if changed_files.next().is_some() { return None; }
        phase("cache key");
        for (c, k, name, hash) in Vec::<(String, u8, String, u128)>::get(&mut p)? {
            let value = if k == 0 && name == crate::pmhost::UNTRACKED_CALL {
                Some(crate::pmhost::UNTRACKED_MARK.to_vec())
            } else {
                crate::crates::late_value_now(&c, k, &name)
            };
            if crate::sip::late_hash(value.as_deref()) != hash {
                if self.trace { eprintln!("wasm changed {} input of {c}", crate::sip::late_kind_name(k)); }
                return None;
            }
        }
        let seeds = Vec::<(u32, u32, u32, Vec<u128>)>::get(&mut p)?;
        let answers = Vec::<(Query, Answer)>::get(&mut p)?;
        if !p.is_empty() { return None; }
        let mut p = payload;
        phase("cache inputs");
        let mut changed = HashMap::new();
        for (id, def, source, keys) in seeds {
            let refs = Vec::<(u32, u128)>::get(&mut p)?;
            let mut data = read_bytes(&mut p)?;
            if Some(source) != file || !changed.is_empty() { continue; }
            let d = DefId(def);
            if u.prog.defs.get(def as usize)?.file != source { return None; }
            let body = crate::typeck::try_codegen_body(&u.prog, &u.tcx, d, &[])?;
            if !body.errors.is_empty() { return None; }
            if !sites(u, &body, self.compact).iter().any(|k| keys.contains(k)) { continue; }
            phase("cache edit");
            let original = Func::get(&mut data)?;
            let slot = u.fn_id(FnKey::Inst(d, Vec::new()));
            let mut pending = Pending { id: slot, body: Some(body), lowered: None, retry: false };
            lower_checked(u, &mut pending, opts, diagnostics);
            let mut f = pending.lowered?.ok()?;
            optimize_static_body(&u.prog.session.options, super::super::ro_reader(u), &mut f, opts);
            remap(u, &mut f, &refs)?;
            phase("cache references");
            if shape(id, &original) != shape(id, &f) { return None; }
            changed.insert(id, f);
        }
        if file.is_some() && changed.is_empty() {
            if self.trace { eprintln!("wasm no editable expression in file {file:?}"); }
            return None;
        }
        let witness = Witness::start(answers.into_iter().collect())?;
        let ro = RoReader::new(replay, 0);
        let options = &u.prog.session.options;
        replay_steps(&mut p, options, opts, &mut changed, ro)?;
        if self.trace { eprintln!("wasm replayed {} changed bodies including inliners", changed.len()); }
        phase("cache inline");
        let exports = Vec::<(String, u32)>::get(&mut p)?;
        let order = Vec::<u32>::get(&mut p)?;
        let mut bodies = Vec::with_capacity(order.len());
        for &id in &order { bodies.push((id, read_bytes(&mut p)?, None)); }
        let ticker = Ticker::new("reuse", order.len());
        wasm::parallel_mut(&mut bodies, wasm::jobs(), |_, (_, data, body)| {
            *body = Func::get(data).map(Box::new);
            ticker.tick();
        });
        let config = loop_opt::Config::new(u);
        let mut funcs: BTreeMap<u32, Box<Func>> = bodies.into_iter().map(|(id, _, f)| {
            let old = f?;
            let Some(mut edited) = changed.remove(&id) else { return Some((id, old)) };
            if graph::classify(id, &edited).0.optimize { config.apply(options, &mut edited, ro); }
            // Loop folding may change the symbol or callback set after the inline replay.
            if shape(id, &edited) != shape(id, &old) { return None; }
            Some((id, Box::new(edited)))
        }).collect::<Option<_>>()?;
        let keep = Vec::<u32>::get(&mut p)?.into_iter().collect();
        phase("cache bodies");
        promote(options, opts, &mut funcs, &keep, ro);
        phase("cache abi");
        if u128::get(&mut p)? != layout(&order, &funcs) { return None; }
        let mut module = new_module(opts);
        if opts.custom_sections { super::super::sections::emit(u, &mut module).ok()?; }
        u.flush_query_errors(true);
        if !u.errors.is_empty() { return None; }
        let ticker = Ticker::new("cached-link", order.len());
        for &id in &order {
            funcs[&id].verify().ok()?;
            module.reserve_func(id);
            ticker.tick();
        }
        for (name, id) in exports { module.export_func(id, &name); }
        phase("cache data");
        let link = restore(&mut module, &mut p)?;
        drop(bytes);
        loop_opt::lower_copies(&mut funcs, &link).ok()?;
        for (id, f) in funcs { module.add_owned_func(id, *f); }
        phase("cache place");
        let mut out = module.finish_with_ro(&u.prog.session.options, &link, Some(ro));
        witness.finish()?;
        phase("cache emit");
        validate(&out, 0, true, opts.web, |id| format!("slot {id}")).ok()?;
        host_exports(&mut out, opts).ok()?;
        Some(out)
    }
}
