//! RIR -> WebAssembly module, size first.
//!
//! A [`Module`] is built from a CHOSEN set of RIR functions (the link step drives it from a
//! trace); every call to a function outside the set goes to one shared "untraced" stub. The
//! output is a complete module: deduplicated function types sorted by use, imports for the host
//! symbols the [`Link`] binds, one funcref table for function pointers, one linear memory (a
//! downward-growing shadow stack, then the data the link step placed, then the heap), active or
//! passive data segments, and an exception tag for unwinding.
//!
//! Per function:
//! - Structured control flow from the CFG by the dominator-tree method (Ramsey, "Beyond
//!   Relooper"): merge nodes become `block`s, loop headers `loop`s, other dominator children are
//!   placed inline at their one forward in-edge; switches become `br_table`. An irreducible CFG
//!   runs as a dispatch loop over a label local.
//! - Expression trees: a value defined once and used once by the next instruction that reads it
//!   stays on the operand stack (no reordering is ever done, so effects keep their order);
//!   compares feed `br_if`/`select` as i32 without the widening, and frame and constant-offset
//!   addresses fold into the memory instruction's offset.
//! - Locals: vregs of one wasm type that are never live at once share a local (greedy colouring
//!   over liveness, moves coalesced where possible); the most used locals get the 1-byte indices.
//! - Slots live in linear memory below the shadow stack pointer (global 0); traps are
//!   `unreachable`; `Term::Resume` throws the module's tag and `Term::Invoke` is a `try_table`.
//! Integers follow RIR: 64-bit registers holding narrow values re-extended after each op.

#![forbid(unsafe_code)]

use crate::rir::*;
use relax_base::fxhash::{HashMap as FxHashMap, HashSet as FxHashSet};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};

mod cache;

/// A batch build shares the process CPU grant. RELAX_JOBS may reduce it.
pub fn jobs() -> usize {
    let grant = relax_session::options::default_parse_jobs();
    std::env::var("RELAX_JOBS").ok().and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0).map_or(grant, |n| n.min(grant))
}

/// Each task owns disjoint slots. A short lock hands out slices, never held
/// during compilation. The calling thread works alongside the pool.
pub fn parallel_mut<T: Send>(items: &mut [T], workers: usize, visit: impl Fn(usize, &mut T) + Sync) {
    let workers = workers.min(items.len());
    if workers <= 1 {
        for (i, item) in items.iter_mut().enumerate() { visit(i, item); }
        return;
    }
    let stride = (items.len() / workers).clamp(1, 8);
    let chunks = std::sync::Mutex::new(items.chunks_mut(stride).enumerate());
    let drain = || loop {
        let next = chunks.lock().unwrap_or_else(|e| e.into_inner()).next();
        let Some((i, chunk)) = next else { break };
        for (j, item) in chunk.iter_mut().enumerate() { visit(i * stride + j, item); }
    };
    relax_base::pool::scope(|scope| {
        for _ in 1..workers { scope.spawn(&drain); }
        drain();
    });
}

// ------------------------------------------------------------ encoding

pub use crate::leb128::{sleb, uleb};

/// The bytes of `v` as an unsigned LEB128.
fn uleb_len(v: u64) -> usize {
    (64 - (v | 1).leading_zeros() as usize).div_ceil(7)
}

/// The bytes of `v` as a signed LEB128.
fn sleb_len(v: i64) -> i64 {
    (65 - (v ^ (v >> 63)).leading_zeros()).div_ceil(7) as i64
}

fn name(out: &mut Vec<u8>, s: &str) {
    uleb(out, s.len() as u64);
    out.extend_from_slice(s.as_bytes());
}

fn section(out: &mut Vec<u8>, id: u8, body: &[u8]) {
    out.push(id);
    uleb(out, body.len() as u64);
    out.extend_from_slice(body);
}

/// wasm value types (the byte is the encoding)
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub enum Val {
    I32 = 0x7F,
    I64 = 0x7E,
    F32 = 0x7D,
    F64 = 0x7C,
    V128 = 0x7B,
}

fn val_of(c: Cls) -> Result<Val, String> {
    Ok(match c {
        Cls::I => Val::I64,
        Cls::F32 => Val::F32,
        Cls::F64 => Val::F64,
        Cls::V128 => Val::V128,
        Cls::V256 | Cls::V512 => return Err("256- and 512-bit vectors have no wasm form".into()),
    })
}

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct FnType {
    pub params: Vec<Val>,
    pub results: Vec<Val>,
}

/// The external C ABI has wasm value widths, independent of RIR's i64 integer
/// registers. Aggregates already use CSig's private-copy/sret pointer convention;
/// trivial scalar aggregates are classified as Scalar by the frontend.
fn boundary_type(sig: &CSig, internal: &FnType, memory64: bool) -> Result<FnType, String> {
    let pointer = if memory64 { Val::I64 } else { Val::I32 };
    let mut params = Vec::new();
    if sig.ret.is_some() { params.push(pointer); }
    for arg in &sig.args {
        params.push(match arg {
            CArg::Scalar(Mem::Int(n, _)) => if *n <= 4 { Val::I32 } else { Val::I64 },
            CArg::Scalar(Mem::F32) => Val::F32,
            CArg::Scalar(Mem::F64) => Val::F64,
            CArg::Agg(_) => pointer,
        });
    }
    if params.len() != internal.params.len() {
        return Err("C boundary parameter count differs from its RIR signature".into());
    }
    for (p, r) in params.iter().zip(&internal.params) {
        if p != r && !(*p == Val::I32 && *r == Val::I64) {
            return Err("C boundary parameter class differs from its RIR signature".into());
        }
    }
    let mut results = internal.results.clone();
    if sig.ret_narrow.is_some() && results == [Val::I64] { results[0] = Val::I32; }
    Ok(FnType { params, results })
}

fn boundary_signed(sig: &CSig, index: usize) -> bool {
    index.checked_sub(usize::from(sig.ret.is_some()))
        .and_then(|i| sig.args.get(i))
        .is_some_and(|a| matches!(a, CArg::Scalar(Mem::Int(_, true))))
}

// ------------------------------------------------------------ link interface

/// How a host symbol (`Callee::Host` / `Callee::CHost`) is bound in the module.
#[derive(Clone, PartialEq, Eq, Debug, Hash)]
pub enum HostBind {
    /// an imported function (module, field); its type is the first call site's
    Import(String, String),
    /// a routine the module carries itself
    Builtin(Builtin),
    /// the call traps (a path the export never takes)
    Trap,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Builtin {
    /// (memory_index) -> pages, using the module's address width.
    MemorySize,
    /// (memory_index, delta_pages) -> previous pages, or usize::MAX.
    MemoryGrow,
    /// (address, expected, timeout_ns) -> wait status. Unshared memory traps on equality.
    AtomicWait32,
    /// The same with a 64-bit expected value.
    AtomicWait64,
    /// (address, count) -> number woken (zero for unshared memory).
    AtomicNotify,
    /// (dst, src, n) -> [dst]: memory.copy
    Memcpy,
    /// (dst, src, n) -> [dst]: memory.copy (overlap-safe)
    Memmove,
    /// (dst, byte, n) -> [dst]: memory.fill
    Memset,
    /// (f, data, caught) -> u64: calls `f(data)` and returns 0 if it returned or 1 if it unwound.
    /// Both kinds of catch use the same Wasm handler.
    CatchPanic,
    /// does nothing; its results are zero (single-threaded waits and wakes)
    Nop,
    /// does nothing; its integer results are 1: the one thread's id (never 0, the "no owner"
    /// of locks), "is the main thread"
    One,
    /// thread-local keys of a single-threaded program: (dtor) -> key, (key) -> value,
    /// (key, value); a table in linear memory
    KeyCreate,
    KeyGet,
    KeySet,
}

/// What the link step tells the backend about the symbols code names.
pub trait Link: Sync {
    /// the value of symbol `id` as `Inst::Addr`, `Inst::TlsAddr` or `Inst::TlsStatic` use it (a linear-memory
    /// address or a plain number; the backend adds `Sym::off`)
    fn sym(&self, id: u32) -> u64;
    /// how a call to host symbol `id` is bound
    fn host(&self, id: u32) -> HostBind;
}

#[derive(Clone, Debug, Hash)]
pub struct Options {
    /// 64-bit linear memory (memory64: addresses are i64, no wraps); the wasm64 target. Default:
    /// 32-bit memory (wasm32)
    pub memory64: bool,
    /// A shared memory requires a maximum in pages. None is the single-thread page profile.
    /// A shared module has per-thread TLS (`__tls_base`, `__wasm_init_tls`) and passive data
    /// that its start function copies in once, on the first instantiation only.
    pub shared_max_pages: Option<u64>,
    /// Memory 0 is the import `env.memory` instead of a definition (the web runtime creates a
    /// shared memory only for an imported one, as rustc's `--import-memory`).
    pub import_memory: bool,
    /// bytes of shadow stack (at the bottom of memory, growing down)
    pub stack_size: u32,
    /// pages (64 KiB) of heap after the data, in the initial memory size
    pub heap_pages: u32,
    /// untraced calls call the import `env.u(id: i32)` before trapping (for a message);
    /// false: they are a bare `unreachable`
    pub untraced_import: bool,
    /// emit a `name` section with function names
    pub names: bool,
    /// export the tag as "t" (for host code that throws into the module)
    pub export_tag: bool,
    /// exceptions as `try_table` (exnref); default: the legacy `try`/`catch_all` every engine
    /// runs (and 5 bytes smaller per invoke)
    pub exnref: bool,
    /// data at the bottom of memory (small addresses: short constants and offsets), the stack
    /// above it; false: the stack at the bottom (an overflow traps instead of reaching data)
    pub data_first: bool,
    /// `local.set x; local.get x` becomes `local.tee x`, or stays on the stack for a single use
    pub tee: bool,
    /// cheap single-definition constants are recomputed at each use instead of living in a local
    pub remat: bool,
    /// single-use values move down to their reader (`sink_trees`): pushed there, not via a local
    pub sink: bool,
    /// parameters of a declared narrow integer or pointer type (`Param::int`) are i32
    /// whatever their callers pass (else only when every direct call passes a narrow value)
    pub narrow_declared: bool,
    /// the same for frame addresses used mostly as memory bases (the frame offset folds into
    /// the access)
    pub remat_slots: bool,
    /// a function with a frame and several returns keeps the caller's stack pointer in a local
    pub sp0: bool,
    /// panics abort: an invoke is a plain call, a resume traps, cleanup pads and the exception
    /// tag go away (rustc panic=abort)
    pub panic_abort: bool,
    /// function order: false = by use count (the most called get 1-byte indices); true = by
    /// name (a crate's and a generic's functions adjacent: similar code compresses together)
    pub order_by_name: bool,
    /// identical function bodies are emitted once
    pub fold_identical: bool,
    /// functions ordered by their body bytes (similar bodies adjacent for the compressor)
    pub order_by_bytes: bool,
    /// Keep similar bodies together within each function-index LEB width.
    pub hot_calls: bool,
    /// Prioritise frequently used locals at LEB width boundaries.
    pub compact_locals: bool,
    /// Fold comparisons used only for control flow and omit redundant control instructions.
    pub compact_branches: bool,
    /// Use br_table's own bounds check for proven narrow cases.
    pub compact_switch: bool,
    /// Short frame-relative addresses and stack pointer saves.
    pub compact_frames: bool,
    /// Combine address arithmetic and use memarg offsets within proven ranges.
    pub fold_offsets: bool,
    /// Keep short runs of zeroes in the compressor's input in place of
    /// segment headers and another absolute address.
    pub compressed_data: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options { memory64: false, shared_max_pages: None, import_memory: false, stack_size: 1 << 20, heap_pages: 16, untraced_import: true, names: false, export_tag: true, exnref: false, data_first: false, tee: true, remat: true, sink: true, narrow_declared: true, remat_slots: true, sp0: false, panic_abort: false, order_by_name: true, fold_identical: true, order_by_bytes: true,
            hot_calls: true, compact_locals: true, compact_branches: true, compact_switch: true, compact_frames: true, fold_offsets: true, compressed_data: false }
    }
}

/// Bytes per part of the output (for size work).
#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub total: usize,
    pub types: usize,
    pub imports: usize,
    pub funcs: usize,
    pub code: usize,
    pub data: usize,
    pub elems: usize,
    pub names: usize,
    pub other: usize,
    pub n_funcs: usize,
    pub n_types: usize,
    pub n_imports: usize,
    /// User functions restored from the relocatable body cache.
    pub cached_functions: usize,
    /// functions whose body could not be lowered (id, why): they trap
    pub failed: Vec<(u32, String)>,
    pub untraced_sites: usize,
    /// (caller slot, target slot) for each untraced call encountered while lowering.
    pub untraced_calls: Vec<(u32, u32)>,
    /// Slots reserved by function addresses or data relocations without a linked body.
    pub unresolved_table: Vec<u32>,
    /// function bodies folded into an identical one
    pub n_folded: usize,
    /// (slot id, function name, body bytes) of every chosen function
    pub fn_sizes: Vec<(u32, String, usize)>,
    /// RELAX_WASM_EXPORT_FNLIST: (slot id, [(inline context, code bytes)]) of every chosen body
    pub fn_ctx_bytes: Vec<(u32, Vec<(u64, i64)>)>,
    /// (slot id, absolute module offset, encoded body length), including final
    /// relocation encodings. Folded aliases own no bytes: (slot, 0, 0).
    pub fn_ranges: Vec<(u32, usize, usize)>,
    /// Folded slots' shared implementation ranges. These bytes are already
    /// accounted for by the canonical body; aliases do not own another copy.
    pub fn_alias_ranges: Vec<(u32, usize, usize)>,
}

pub struct Output {
    pub bytes: Vec<u8>,
    pub stats: Stats,
    /// Actual function imports, including those requested by generated helpers.
    pub imports: Vec<(String, String)>,
}

// ------------------------------------------------------------ module

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Helper {
    FMinNum(bool),
    FMaxNum(bool),
    FMinLt(bool),
    FMaxGt(bool),
    RoundAway(bool),
    MulHi(bool),
    Bswap,
    Rev,
    Fma64,
    Builtin(Builtin, u32),
    Untraced,
    /// `__wasm_init_tls(base)` of a shared module: this thread's TLS block, zeroed
    InitTls,
    /// a shared module's start function: the passive data, copied once
    InitMemory,
}

/// A function reference resolved when the module is assembled.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum FRef {
    Import(u32),
    User(u32),
    Helper(u32),
}

#[derive(Clone, Copy, Debug)]
enum Fix {
    Func(FRef),
    Type(u32),
    BlockType(u32),
    /// Function slot until the ordered merge, then its table index.
    Table32(u32),
    Table64(u32),
}

struct Body {
    bytes: Vec<u8>,
    fix: Vec<(u32, Fix)>,
    ty: u32,
    /// (inline context, code bytes) when ctx_bytes_on
    ctx: Vec<(u64, i64)>,
}

/// Resolve one-to-one call chains once. Leave recursive chains alone.
pub fn resolve_forwarders(mut edges: HashMap<u32, u32>) -> HashMap<u32, u32> {
    let mut resolved = HashMap::new();
    let mut recursive = FxHashSet::default();
    let mut path = Vec::new();
    for start in edges.keys().copied().collect::<Vec<_>>() {
        let mut dest = start;
        while let Some(next) = edges.remove(&dest) {
            path.push(dest);
            dest = next;
        }
        // A later walk can join an already visited cycle. Preserve the
        // whole incoming chain regardless of the map's traversal order.
        if recursive.contains(&dest) || path.contains(&dest) {
            recursive.extend(path.iter().copied());
        } else {
            let target = resolved.get(&dest).copied().unwrap_or(dest);
            for &id in &path { resolved.insert(id, target); }
        }
        path.clear();
    }
    resolved
}

// Signature narrowing can remove the last conversions in a wrapper.
// Check the complete encoding, including the empty local declaration.
fn byte_forwarders(bodies: &[Body], types: &[FnType]) -> HashMap<u32, u32> {
    let mut edges = HashMap::new();
    let mut pattern = Vec::new();
    for (id, body) in bodies.iter().enumerate() {
        let [(at, Fix::Func(FRef::User(dest)))] = &body.fix[..] else { continue };
        if *dest as usize == id || bodies[*dest as usize].ty != body.ty { continue; }
        pattern.clear();
        pattern.push(0);
        for i in 0..types[body.ty as usize].params.len() {
            pattern.push(LGET);
            uleb(&mut pattern, i as u64);
        }
        pattern.extend([CALL, END]);
        if *at as usize == pattern.len() - 1 && body.bytes == pattern {
            edges.insert(id as u32, *dest);
        }
    }
    resolve_forwarders(edges)
}

struct DataSeg {
    addr: Option<u64>,
    bytes: Vec<u8>,
}

#[derive(Default)]
struct Shared {
    types: Vec<FnType>,
    type_ix: FxHashMap<FnType, u32>,
    imports: Vec<(String, String, u32)>,
    import_ix: FxHashMap<(String, String), u32>,
    helpers: Vec<Helper>,
    helper_ix: FxHashMap<Helper, u32>,
    helper_bodies: Vec<Option<Body>>,
    table: Vec<Option<FRef>>,
    table_ix: FxHashMap<u32, u32>,
    untraced_entry: Option<u32>,
    untraced_targets: Vec<u32>,
    uses_tag: bool,
    uses_table: bool,
    /// the thread-local key table (Builtin::Key*)
    keys_base: u64,
    /// a shared module's thread-local block: the main thread's address, the bytes and the
    /// alignment of each thread's block (thread-local symbols are offsets in it)
    tls: (u64, u64, u64),
    /// a shared module's initialisation state word: 0 fresh, 1 copying, 2 copied
    init_flag: u64,
    /// (passive segment, address, bytes) the start function copies
    init_copies: Vec<(u32, u64, u32)>,
}

impl Shared {
    fn ty(&mut self, t: FnType) -> u32 {
        if let Some(&i) = self.type_ix.get(&t) {
            return i;
        }
        let i = self.types.len() as u32;
        self.types.push(t.clone());
        self.type_ix.insert(t, i);
        i
    }
    fn import(&mut self, m: &str, f: &str, ty: u32) -> u32 {
        let k = (m.to_string(), f.to_string());
        if let Some(&i) = self.import_ix.get(&k) {
            return i;
        }
        let i = self.imports.len() as u32;
        self.imports.push((k.0.clone(), k.1.clone(), ty));
        self.import_ix.insert(k, i);
        i
    }
    fn helper(&mut self, h: Helper) -> u32 {
        if let Some(&i) = self.helper_ix.get(&h) {
            return i;
        }
        let i = self.helpers.len() as u32;
        self.helpers.push(h);
        self.helper_bodies.push(None);
        self.helper_ix.insert(h, i);
        i
    }

    /// Intern each shard's symbols in module order. Only bodies that actually
    /// emitted a function address claim a table slot, in instruction order.
    fn merge(&mut self, part: Shared, bodies: &mut [Result<Body, String>], fn_ix: &FnIx) {
        self.uses_tag |= part.uses_tag;
        self.uses_table |= part.uses_table;
        let types: Vec<_> = part.types.into_iter().map(|t| self.ty(t)).collect();
        let helpers: Vec<_> = part.helpers.into_iter().map(|h| self.helper(match h {
            Helper::Builtin(b, ty) => Helper::Builtin(b, types[ty as usize]),
            _ => h,
        })).collect();
        let imports: Vec<_> = part.imports.into_iter().map(|(m, f, ty)| {
            let ty = types[ty as usize];
            let i = self.import(&m, &f, ty);
            if self.imports[i as usize].2 != ty {
                Err(format!("import {m}.{f} called with conflicting boundary signatures"))
            } else {
                Ok(i)
            }
        }).collect();
        for result in bodies {
            let Ok(body) = result else { continue };
            body.ty = types[body.ty as usize];
            for (_, fix) in &mut body.fix {
                match fix {
                    Fix::Func(FRef::User(_)) => {}
                    Fix::Func(FRef::Helper(h)) => *h = helpers[*h as usize],
                    Fix::Func(FRef::Import(i)) => match &imports[*i as usize] {
                        Ok(index) => *i = *index,
                        Err(e) => { *result = Err(e.clone()); break; }
                    },
                    Fix::Type(t) | Fix::BlockType(t) => *t = types[*t as usize],
                    Fix::Table32(id) | Fix::Table64(id) => *id = table_index(self, fn_ix, *id),
                }
            }
        }
    }
}

#[derive(Default)]
struct Shard {
    sh: Shared,
    results: Vec<Result<Body, String>>,
    unresolved: Vec<(u32, u32)>,
    key: Option<u128>,
    hit: bool,
}

/// Function id -> its index in the module. Ids are the unit's function slots, so a table by id;
/// every call instruction looks its callee up. Sparse high ids spill to `overflow`.
#[derive(Default)]
struct FnIx {
    /// `NONE`: not in the module
    by_id: Vec<u32>,
    overflow: FxHashMap<u32, u32>,
    len: u32,
}

impl FnIx {
    const NONE: u32 = u32::MAX;
    const DENSE_LIMIT: usize = 1 << 20;

    fn get(&self, id: u32) -> Option<u32> {
        let at = id as usize;
        if at < Self::DENSE_LIMIT {
            self.by_id.get(at).copied().filter(|&i| i != Self::NONE)
        } else if self.overflow.is_empty() {
            None
        } else {
            self.overflow.get(&id).copied()
        }
    }
    fn contains(&self, id: u32) -> bool { self.get(id).is_some() }
    fn index(&self, id: u32) -> u32 { self.get(id).expect("a function of the module") }
    fn len(&self) -> usize { self.len as usize }
    /// Gives `id` the next index unless it has one.
    fn reserve(&mut self, id: u32) {
        let at = id as usize;
        if at < Self::DENSE_LIMIT {
            if at >= self.by_id.len() { self.by_id.resize(at + 1, Self::NONE); }
            if self.by_id[at] == Self::NONE {
                self.by_id[at] = self.len;
                self.len += 1;
            }
        } else {
            self.overflow.entry(id).or_insert_with(|| {
                let ix = self.len;
                self.len += 1;
                ix
            });
        }
    }
}

pub struct Module<'a> {
    opts: Options,
    cache_path: Option<std::path::PathBuf>,
    funcs: Vec<(u32, Option<Cow<'a, Func>>)>,
    fn_ix: FnIx,
    exports: Vec<(String, u32)>,
    data: Vec<DataSeg>,
    custom: BTreeMap<String, Vec<u8>>,
    data_end: u64,
    sh: Shared,
}

impl<'a> Module<'a> {
    pub fn new(opts: Options) -> Self {
        let stack = (opts.stack_size as u64 + 15) & !15;
        let data_end = if opts.data_first { 16 } else { stack.max(16) };
        let mut m = Module {
            opts,
            cache_path: None,
            funcs: Vec::new(),
            fn_ix: FnIx::default(),
            exports: Vec::new(),
            data: Vec::new(),
            custom: BTreeMap::new(),
            data_end,
            sh: Shared {
                table: vec![None],
                tls: (0, 0, 1),
                ..Default::default()
            },
        };
        if m.opts.shared_max_pages.is_some() {
            // before any data: the stack bounds the link step reads stay the module's
            m.sh.init_flag = m.place(4, 4);
        }
        m
    }

    /// Reuse relocatable bodies across compilations in this trusted local file.
    pub fn set_cache_path(&mut self, path: impl Into<std::path::PathBuf>) {
        self.cache_path = Some(path.into());
    }

    /// A shared memory (threads): thread-local symbols are offsets in each thread's block.
    pub fn threaded(&self) -> bool {
        self.opts.shared_max_pages.is_some()
    }

    /// A shared module's thread-local block: the main thread's copy at `base` (zeroed memory
    /// the link step placed), `size` bytes per thread, aligned to `align`. Thread-local
    /// symbols are offsets in the block (`__tls_base` + offset).
    pub fn set_tls_layout(&mut self, base: u64, size: u64, align: u64) {
        self.sh.tls = (base, size, align.max(1));
    }

    /// Reserve an index before data placement. Supply the body before finish.
    pub fn reserve_func(&mut self, id: u32) {
        self.fn_ix.reserve(id);
    }

    fn insert_func(&mut self, id: u32, f: Cow<'a, Func>) {
        self.reserve_func(id);
        let i = self.fn_ix.index(id) as usize;
        // The driver can reserve every id before draining its map. Commit
        // body storage as ownership transfers, without growing a second map.
        if i >= self.funcs.len() {
            self.funcs.reserve(self.fn_ix.len() - self.funcs.len());
            self.funcs.resize_with(i + 1, || (0, None));
        }
        if self.funcs[i].1.is_none() { self.funcs[i] = (id, Some(f)); }
    }

    /// Adds function slot `id` with body `f` to the chosen set.
    pub fn add_func(&mut self, id: u32, f: &'a Func) {
        self.insert_func(id, Cow::Borrowed(f));
    }

    /// A closed-world build can release each original as it prepares its body.
    pub fn add_owned_func(&mut self, id: u32, f: Func) {
        self.insert_func(id, Cow::Owned(f));
    }

    /// Exports function `id` (in the chosen set) as `name`.
    pub fn export_func(&mut self, id: u32, name: &str) {
        self.exports.push((name.to_string(), id));
    }

    /// The table index that is function `id`'s pointer value (`Inst::FnAddr`, and what the link
    /// step writes for a function pointer in data). A function outside the chosen set gets the
    /// one shared trapping entry. 0 is the null pointer. Call after the set is complete.
    pub fn table_index(&mut self, id: u32) -> u32 {
        table_index(&mut self.sh, &self.fn_ix, id)
    }

    /// Reserves `size` bytes (aligned) of zero-initialised linear memory in the data area.
    pub fn place(&mut self, size: u64, align: u64) -> u64 {
        let al = align.max(1);
        let at = (self.data_end + al - 1) / al * al;
        self.data_end = at + size;
        at
    }

    /// Initial bytes at linear-memory address `addr` (placed with `place`). Zero runs are not
    /// stored.
    pub fn data_at(&mut self, addr: u64, bytes: Vec<u8>) {
        self.data_end = self.data_end.max(addr + bytes.len() as u64);
        self.data.push(DataSeg { addr: Some(addr), bytes });
    }

    /// Append to a custom section in link order. Its payload occupies no linear memory.
    pub fn add_custom_section(&mut self, label: &str, bytes: &[u8]) -> Result<(), String> {
        let body = self.custom.entry(label.to_owned()).or_insert_with(|| {
            let mut body = Vec::new();
            name(&mut body, label);
            body
        });
        if body.len().saturating_add(bytes.len()) > u32::MAX as usize {
            return Err(format!("Wasm custom section {label:?} exceeds the u32 section size"));
        }
        body.extend_from_slice(bytes);
        Ok(())
    }

    /// The reserved stack range, after placing the module's data.
    pub fn stack_bounds(&self) -> (u64, u64) {
        let low = if self.opts.data_first { (self.data_end + 15) & !15 } else { 0 };
        (low, low + ((self.opts.stack_size as u64 + 15) & !15))
    }

    pub fn reserve_keys(&mut self) {
        if self.sh.keys_base == 0 { self.sh.keys_base = self.place(8 * 256, 8); }
    }

    /// End of the placed data (the heap starts at the next 16 bytes).
    pub fn data_end(&self) -> u64 {
        self.data_end
    }

    /// Every function's signature facts. Table entries, exports and C ABI
    /// boundaries keep their public signatures. Internal calls pass a reference
    /// parameter (an address in the 4 GB memory) and a parameter the body reads only the low
    /// half of as an i32. Propagate extension facts first, then determine
    /// which remaining single results have no caller demanding the high half.
    fn signatures(&self, funcs: &[(u32, &Func)], link: &dyn Link, workers: usize) -> Vec<Sig> {
        let n = funcs.len();
        let mut sigs: Vec<Sig> = funcs.iter().map(|(_, f)| Sig { params: vec![0; f.params.len()], ret: vec![0; f.rets().len()] }).collect();
        if self.opts.memory64 {
            return sigs;
        }
        let mut fixed = vec![false; n];
        for (&id, _) in &self.sh.table_ix {
            if let Some(u) = self.fn_ix.get(id) {
                fixed[u as usize] = true;
            }
        }
        for (_, id) in &self.exports {
            if let Some(u) = self.fn_ix.get(*id) {
                fixed[u as usize] = true;
            }
        }
        let mut callers = vec![Vec::new(); n];
        let mut calls = vec![Vec::new(); n];
        for u in 0..n {
            let f = funcs[u].1;
            if funcs[u].1.aux().cabi.is_some() {
                fixed[u] = true;
            }
            for b in &f.blocks {
                for i in b.insts {
                    if let Inst::FnAddr(_, t) = i {
                        if let Some(c) = self.fn_ix.get(*t) {
                            fixed[c as usize] = true;
                        }
                    }
                    if let Some(CallRef { callee: Callee::Fn(id) | Callee::CFn(id, _), args, rets: results, .. }) = f.ops.as_call(i) {
                        if let Some(v) = self.fn_ix.get(id) {
                            callers[v as usize].push((u, args));
                            calls[u].push((v as usize, args, results));
                        }
                    }
                }
            }
        }
        // Even a single direct edge can narrow the body behind a table
        // adapter. Indirect callers retain the original wide signature.
        let dual: Vec<_> = funcs.iter().enumerate().map(|(u, (id, f))| {
            self.opts.compressed_data && fixed[u] && !callers[u].is_empty()
                && f.aux().cabi.is_none() && f.rets().len() <= 1 && !self.exports.iter().any(|(_, t)| t == id)
        }).collect();
        // A signature change can affect callers. A change to an actual argument can
        // affect the callee. Keep the previous wave's facts, including those from
        // unchanged callers, so a deep chain never forces a whole-module rescan.
        let mut facts = vec![Vec::<u8>::new(); n];
        let mut active: Vec<_> = (0..n).collect();
        let mut queued = vec![false; n];
        while !active.is_empty() {
            let csig = |id: u32| self.fn_ix.get(id).map(|u| &sigs[u as usize]);
            let mut next = vec![Vec::new(); active.len()];
            parallel_mut(&mut next, workers, |index, result| {
                let u = active[index];
                let f = funcs[u].1;
                let seeds: Vec<u8> = f.params.iter().enumerate().map(|(i, p)| {
                    if fixed[u] && !dual[u] || f.cls(p.vreg) != Cls::I {
                        0
                    } else if f.has(p.vreg, NONNULL | HAS_DEREF) {
                        KZ
                    } else if let Some((_, signed)) = p.int().filter(|x| x.0 <= 4 && self.opts.narrow_declared) {
                        // a declared integer or pointer of at most 32 bits (a wasm32 usize, u32,
                        // i32, bool, pointer): an i32 as rustc's wasm32 ABI passes it, whatever the
                        // callers computed it from (a wide value is wrapped at the call)
                        if signed { KS } else { KZ }
                    } else {
                        // Only the extension bits common to every call survive.
                        let mut bits = KZ | KS;
                        if fixed[u] || callers[u].is_empty() { return KL; }
                        for &(caller, args) in &callers[u] {
                            let Some(a) = args.get(i) else { return KL };
                            bits &= facts[caller].get(a.0 as usize).copied().unwrap_or(0);
                            if bits == 0 { return KL; }
                        }
                        bits
                    }
                }).collect();
                *result = narrow_kinds(f, &self.opts, link, &seeds, &[], &csig);
            });
            let mut wake = Vec::new();
            let mut enqueue = |v: usize| {
                if !queued[v] { queued[v] = true; wake.push(v); }
            };
            for (u, k) in active.into_iter().zip(next) {
                let f = funcs[u].1;
                if facts[u] != k {
                    for &(v, args, _) in &calls[u] {
                        if !fixed[v] && args.iter().any(|arg| {
                            let i = arg.0 as usize;
                            (facts[u].get(i).copied().unwrap_or(0) ^ k[i]) & (KZ | KS) != 0
                        }) { enqueue(v); }
                    }
                    facts[u] = k;
                }
                if fixed[u] && !dual[u] { continue; }
                let k = &facts[u];
                let params: Vec<u8> = f.params.iter().map(|p| k[p.vreg.0 as usize]).collect();
                let mut ret: Vec<u8> = f.rets().iter().map(|c| if *c == Cls::I { KZ | KS } else { 0 }).collect();
                for b in &f.blocks {
                    if let Some(vs) = f.ops.as_ret(&b.term) {
                        for (r, v) in ret.iter_mut().zip(vs) {
                            *r &= k[v.0 as usize] & (KZ | KS);
                        }
                    }
                }
                let sig = Sig { params, ret };
                if sig != sigs[u] {
                    sigs[u] = sig;
                    for &(caller, _) in &callers[u] { enqueue(caller); }
                }
            }
            active = wake;
            for &u in &active { queued[u] = false; }
        }
        drop(facts);

        // Try a low-only result for internal functions. Withdraw it on
        // the first wide use. Revisit callers when a callee changes back to
        // i64 and the callee itself when its returns become wide uses.
        let mut work = Vec::new();
        for u in 0..n {
            let f = funcs[u].1;
            if !fixed[u] && (self.opts.compressed_data || f.rets().len() == 1) {
                for (kind, &cls) in sigs[u].ret.iter_mut().zip(f.rets()) {
                    if cls == Cls::I && *kind == 0 { *kind = KL; }
                }
            }
            if !sigs[u].ret.contains(&KL) { continue; }
            for &(caller, _) in &callers[u] {
                if !queued[caller] { work.push(caller); queued[caller] = true; }
            }
        }
        while let Some(u) = work.pop() {
            queued[u] = false;
            let f = funcs[u].1;
            let csig = |id: u32| self.fn_ix.get(id).map(|v| &sigs[v as usize]);
            let k = narrow_kinds(f, &self.opts, link, &sigs[u].params, &sigs[u].ret, &csig);
            for &(v, _, results) in &calls[u] {
                let mut changed = false;
                for (j, kind) in sigs[v].ret.iter_mut().enumerate() {
                    if *kind == KL && !results.get(j).is_some_and(|r| k[r.0 as usize] == KL) {
                        *kind = 0;
                        changed = true;
                    }
                }
                if !changed { continue; }
                for w in callers[v].iter().map(|c| c.0).chain([v]) {
                    if !queued[w] { work.push(w); queued[w] = true; }
                }
            }
        }
        sigs
    }

    /// Lowers every function and assembles the module.
    pub fn finish(self, options: &relax_session::Options, link: &dyn Link) -> Output {
        self.finish_with_ro(options, link, None)
    }

    /// Use the same immutable symbol ranges that constant folding used.
    pub fn finish_with_ro(self, options: &relax_session::Options, link: &dyn Link, ro: Option<crate::passes::RoReader>) -> Output {
        self.finish_jobs(options, link, ro, jobs())
    }

    fn finish_jobs(mut self, options: &relax_session::Options, link: &dyn Link, ro: Option<crate::passes::RoReader>, workers: usize) -> Output {
        let opts = self.opts.clone();
        // user function types first (their indices are needed by every call)
        let mut bodies: Vec<Body> = Vec::with_capacity(self.funcs.len());
        let mut failed = Vec::new();
        let mut untraced_calls = Vec::new();
        let mut slots = std::mem::take(&mut self.funcs);
        assert_eq!(slots.len(), self.fn_ix.len(), "reserved Wasm function has no body");
        parallel_mut(&mut slots, workers, |_, (_, slot)| {
            let body = slot.as_mut().expect("reserved Wasm function has no body");
            prepare(&opts, options, body, &self.fn_ix, link, ro);
        });
        let funcs: Vec<_> = slots.iter().map(|(id, f)| (*id, f.as_deref().unwrap())).collect();
        let sigs = self.signatures(&funcs, link, workers);
        // Contiguous shards amortise local interning without sharing mutable
        // tables. Neither shard boundaries nor merging depend on worker count.
        const SHARD: usize = 32;
        let cache = self.cache_path.as_deref().filter(|_| !ctx_bytes_on())
            .map(|path| cache::Cache::open(path, &opts, self.sh.tls));
        let cache_ix: HashMap<u32, u32> = if cache.is_some() { funcs.iter().enumerate().map(|(u, f)| (f.0, u as u32)).collect() } else { HashMap::new() };
        let mut parts: Vec<_> = funcs.chunks(SHARD).map(|_| Shard::default()).collect();
        parallel_mut(&mut parts, workers, |part, shard| {
            let start = part * SHARD;
            let range = start..(start + SHARD).min(funcs.len());
            if cache.as_ref().is_some_and(|c| c.lookup(shard, range.clone(), &funcs, &cache_ix, &sigs, link)) { return; }
            let Shard { sh, results, unresolved, .. } = shard;
            sh.tls = self.sh.tls;
            results.reserve(range.len());
            for u in range {
                let (id, f) = funcs[u];
                results.push(lower_func(&opts, f, u, &self.fn_ix, &funcs, &sigs, link, sh));
                unresolved.extend(sh.untraced_targets.drain(..).map(|target| (id, target)));
            }
        });
        let cached_functions = cache.map_or(0, |c| c.publish(&parts, &cache_ix));
        for Shard { sh, mut results, unresolved, .. } in parts {
            self.sh.merge(sh, &mut results, &self.fn_ix);
            untraced_calls.extend(unresolved);
            for result in results {
                match result {
                    Ok(b) => bodies.push(b),
                    Err(e) => {
                        let u = bodies.len();
                        let (id, f) = funcs[u];
                        failed.push((id, e));
                        let ty = func_type_sig(f, &sigs[u]).map(|t| self.sh.ty(t)).unwrap_or_else(|_| self.sh.ty(FnType { params: vec![], results: vec![] }));
                        bodies.push(Body { bytes: vec![0, 0x00, 0x0B], fix: vec![], ty, ctx: vec![] });
                    }
                }
            }
        }
        // Indirect Rust calls use the full i64 ABI even if a direct call
        // uses i32. Only a proven extension may recreate the high half.
        for (u, (id, f)) in funcs.iter().enumerate() {
            let Some(&slot) = self.sh.table_ix.get(id) else { continue };
            if f.aux().cabi.is_some() { continue; }
            let Ok(t) = func_type(f) else { continue };
            if t == self.sh.types[bodies[u].ty as usize] { continue; }
            let mut bytes = vec![0];
            for (j, &kind) in sigs[u].params.iter().enumerate() {
                bytes.push(LGET);
                uleb(&mut bytes, j as u64);
                if kind != 0 { bytes.push(WRAP); }
            }
            bytes.push(CALL);
            let fix = vec![(bytes.len() as u32, Fix::Func(FRef::User(u as u32)))];
            if let Some(&kind) = sigs[u].ret.first().filter(|&&k| k != 0) {
                debug_assert_ne!(kind, KL);
                bytes.push(if kind & KZ != 0 { EXT_U } else { EXT_S });
            }
            bytes.push(END);
            self.sh.table[slot as usize] = Some(FRef::User(bodies.len() as u32));
            bodies.push(Body { bytes, fix, ty: self.sh.ty(t), ctx: vec![] });
        }
        // C exports and table entries share one ABI. FnAddr and data relocations
        // have reserved their slots by now. Direct calls still name the RIR body.
        let mut export_ix: FxHashMap<_, _> = self.exports.iter().map(|(_, id)| (*id, self.fn_ix.index(*id))).collect();
        for (u, (id, f)) in funcs.iter().enumerate() {
            let Some(sig) = &f.aux().cabi else { continue };
            let slot = self.sh.table_ix.get(id).copied();
            if slot.is_none() && !export_ix.contains_key(id) { continue; }
            let internal = &self.sh.types[bodies[u].ty as usize];
            let external = boundary_type(sig, internal, opts.memory64);
            match external {
                Ok(t) if t == *internal => continue,
                Ok(t) => {
                    let mut bytes = vec![0]; // no locals
                    for (i, p) in t.params.iter().enumerate() {
                        bytes.push(0x20);
                        uleb(&mut bytes, i as u64);
                        if *p == Val::I32 {
                            bytes.push(if boundary_signed(sig, i) { 0xAC } else { 0xAD });
                            if let Some(CArg::Scalar(Mem::Int(n, signed))) = i.checked_sub(usize::from(sig.ret.is_some())).and_then(|i| sig.args.get(i)) {
                                if *n < 4 {
                                    if *signed {
                                        bytes.push(if *n == 1 { 0xC2 } else { 0xC3 });
                                    } else {
                                        bytes.push(0x42);
                                        sleb(&mut bytes, (1i64 << (*n * 8)) - 1);
                                        bytes.push(0x83);
                                    }
                                }
                            }
                        }
                    }
                    bytes.push(0x10);
                    let fix = vec![(bytes.len() as u32, Fix::Func(FRef::User(u as u32)))];
                    if t.results == [Val::I32] { bytes.push(0xA7); }
                    bytes.push(0x0B);
                    let wrapper = bodies.len() as u32;
                    if let Some(ix) = export_ix.get_mut(id) { *ix = wrapper; }
                    if let Some(slot) = slot { self.sh.table[slot as usize] = Some(FRef::User(wrapper)); }
                    bodies.push(Body { bytes, fix, ty: self.sh.ty(t), ctx: vec![] });
                }
                Err(e) => failed.push((*id, e)),
            }
        }
        // Only names and slot numbers survive assembly of the adapters.
        drop(funcs);
        drop(sigs);
        let mut funcs: Vec<_> = slots.into_iter().map(|(id, slot)| (id, match slot.unwrap() {
            Cow::Borrowed(f) => f.name.clone(),
            Cow::Owned(f) => f.name,
        })).collect();
        // helpers (bodies made on demand; a helper may ask for another)
        if self.sh.helpers.iter().any(|h| matches!(h, Helper::Builtin(Builtin::KeyCreate | Builtin::KeyGet | Builtin::KeySet, _))) {
            self.reserve_keys();
        }
        // data segments: compacted (zero runs dropped, near neighbours merged)
        let mut segs = compact_data(std::mem::take(&mut self.data), opts.compressed_data);
        // A shared memory outlives each instance: every thread instantiates the module, and an
        // active segment would overwrite the live data each time. The data is passive and the
        // start function copies it once; `__wasm_init_tls` sets up each further thread's block.
        let threaded = opts.shared_max_pages.is_some();
        let init_tls = threaded.then(|| self.sh.helper(Helper::InitTls));
        let mut init_memory = None;
        if threaded {
            self.sh.init_copies = segs.iter_mut().enumerate()
                .filter_map(|(k, d)| d.addr.take().map(|at| (k as u32, at, d.bytes.len() as u32))).collect();
            if !self.sh.init_copies.is_empty() {
                init_memory = Some(self.sh.helper(Helper::InitMemory));
            }
        }
        let mut k = 0;
        while k < self.sh.helpers.len() {
            if self.sh.helper_bodies[k].is_none() {
                let h = self.sh.helpers[k];
                let b = helper_body(&opts, h, &mut self.sh, &self.fn_ix);
                self.sh.helper_bodies[k] = Some(b);
            }
            k += 1;
        }
        let tag_ty = if self.sh.uses_tag { Some(self.sh.ty(FnType { params: vec![], results: vec![] })) } else { None };

        // ---- final orders: types and functions by use count (1-byte indices for the most used)
        let n_user = bodies.len();
        let helper_bodies: Vec<Body> = self.sh.helper_bodies.drain(..).map(|b| b.unwrap()).collect();
        let n_help = helper_bodies.len();
        let ni = self.sh.imports.len();
        let mut fuse = vec![0u64; ni + n_user + n_help];
        let mut tuse = vec![0u64; self.sh.types.len()];
        let gidx0 = |r: FRef| -> usize {
            match r {
                FRef::Import(i) => i as usize,
                FRef::User(i) => ni + i as usize,
                FRef::Helper(i) => ni + n_user + i as usize,
            }
        };
        // identical functions (type, code and call targets, the targets compared after folding)
        // become one: monomorphic copies of generic code that lower to the same wasm
        let mut canon: Vec<usize> = (0..ni + n_user + n_help).collect();
        if opts.fold_identical {
            if opts.compressed_data {
                for (id, dest) in byte_forwarders(&bodies, &self.sh.types) {
                    canon[ni + id as usize] = ni + dest as usize;
                }
            }
            let all_b: Vec<&Body> = bodies.iter().chain(helper_bodies.iter()).collect();
            // Only relocation targets change as aliases collapse. Compare the
            // immutable instruction bytes once and revisit just the collisions.
            let mut group = vec![usize::MAX; all_b.len()];
            let mut first = FxHashMap::with_capacity_and_hasher(all_b.len(), Default::default());
            for (k, b) in all_b.iter().enumerate() {
                if canon[ni + k] != ni + k { continue; }
                let leader = *first.entry((b.ty, &b.bytes[..])).or_insert(k);
                if leader != k {
                    group[leader] = leader;
                    group[k] = leader;
                }
            }
            drop(first);
            let candidates: Vec<_> = group.into_iter().enumerate().filter(|(_, g)| *g != usize::MAX).collect();
            // A forwarder's destination may itself fold in a later round.
            // Compare callers using the entire chain, even before flattening.
            let root = |canon: &[usize], mut g: usize| {
                while canon[g] != g { g = canon[g]; }
                g
            };
            loop {
                let mut seen = FxHashMap::with_capacity_and_hasher(candidates.len(), Default::default());
                let mut changed = false;
                for &(k, group) in &candidates {
                    let g = ni + k;
                    if canon[g] != g {
                        continue;
                    }
                    let b = all_b[k];
                    let fx: Vec<_> = b.fix.iter().map(|(p, f)| match f {
                        Fix::Func(r) => (*p, 0, root(&canon, gidx0(*r)) as u64),
                        Fix::Type(t) => (*p, 1, *t as u64),
                        Fix::BlockType(t) => (*p, 2, *t as u64),
                        Fix::Table32(t) => (*p, 3, *t as u64),
                        Fix::Table64(t) => (*p, 4, *t as u64),
                    }).collect();
                    match seen.entry((group, fx)) {
                        std::collections::hash_map::Entry::Occupied(e) => {
                            canon[g] = *e.get();
                            changed = true;
                        }
                        std::collections::hash_map::Entry::Vacant(e) => {
                            e.insert(g);
                        }
                    }
                }
                if !changed {
                    break;
                }
            }
            for g in 0..canon.len() {
                canon[g] = root(&canon, g);
            }
        }
        let gidx = |r: FRef| -> usize { canon[gidx0(r)] };
        for (k, b) in bodies.iter().chain(helper_bodies.iter()).enumerate() {
            if canon[ni + k] != ni + k {
                continue;
            }
            tuse[b.ty as usize] += 1;
            for (_, fx) in &b.fix {
                match fx {
                    Fix::Func(r) => fuse[gidx(*r)] += 1,
                    Fix::Type(t) | Fix::BlockType(t) => tuse[*t as usize] += 1,
                    Fix::Table32(_) | Fix::Table64(_) => {}
                }
            }
        }
        for (_, _, t) in &self.sh.imports {
            tuse[*t as usize] += 1;
        }
        if let Some(t) = tag_ty {
            tuse[t as usize] += 1;
        }
        // types: by use, ties by first appearance
        let mut tord: Vec<u32> = (0..self.sh.types.len() as u32).collect();
        tord.sort_by(|a, b| tuse[*b as usize].cmp(&tuse[*a as usize]).then(a.cmp(b)));
        let mut tmap = vec![0u32; tord.len()];
        for (n, t) in tord.iter().enumerate() {
            tmap[*t as usize] = n as u32;
        }
        // imports: by use; defined functions: by use (exports and table entries count too)
        for (_, id) in &self.exports {
            if let Some(&u) = export_ix.get(id) {
                fuse[canon[ni + u as usize]] += 1;
            }
        }
        for h in init_tls.iter().chain(&init_memory) {
            fuse[gidx(FRef::Helper(*h))] += 1;
        }
        for e in self.sh.table.iter().flatten() {
            fuse[gidx(*e)] += 1;
        }
        let mut iord: Vec<usize> = (0..ni).collect();
        iord.sort_by(|a, b| fuse[*b].cmp(&fuse[*a]).then(a.cmp(b)));
        let mut dord: Vec<usize> = (ni..ni + n_user + n_help).filter(|g| canon[*g] == *g).collect();
        if opts.order_by_bytes {
            // similar bodies next to each other (the compressor's window): by their bytes
            let body = |g: usize| -> &[u8] { if g < ni + n_user { &bodies[g - ni].bytes } else { &helper_bodies[g - ni - n_user].bytes } };
            if opts.hot_calls {
                sort_by_leb_width(&mut dord, ni, |g| fuse[*g], |a, b| body(*a).cmp(body(*b)));
            } else {
                dord.sort_by(|a, b| body(*a).cmp(body(*b)).then(a.cmp(b)));
            }
        } else if opts.order_by_name {
            let key = |g: usize| if g < ni + funcs.len() { funcs[g - ni].1.as_deref().unwrap_or_default() } else { "\u{10FFFF}" };
            dord.sort_by(|a, b| key(*a).cmp(key(*b)).then(a.cmp(b)));
        } else {
            dord.sort_by(|a, b| fuse[*b].cmp(&fuse[*a]).then(a.cmp(b)));
        }
        let mut fmap = vec![0u32; ni + n_user + n_help];
        for (n, g) in iord.iter().chain(dord.iter()).enumerate() {
            fmap[*g] = n as u32;
        }
        for g in 0..fmap.len() {
            fmap[g] = fmap[canon[g]];
        }

        let mut out = vec![0x00, 0x61, 0x73, 0x6D, 0x01, 0x00, 0x00, 0x00];
        let mut st = Stats { cached_functions, ..Default::default() };
        if let Some(trap) = self.sh.untraced_entry {
            st.unresolved_table = self.sh.table_ix.iter().filter_map(|(&id, &ix)| (ix == trap).then_some(id)).collect();
            st.unresolved_table.sort_unstable();
        }
        let sz = |st: &mut Stats, out: &Vec<u8>, before: usize, which: u8| {
            let n = out.len() - before;
            match which {
                1 => st.types += n,
                2 => st.imports += n,
                3 => st.funcs += n,
                10 => st.code += n,
                11 => st.data += n,
                9 => st.elems += n,
                0 => st.names += n,
                _ => st.other += n,
            }
        };
        // type section
        let mut s = Vec::new();
        uleb(&mut s, tord.len() as u64);
        for t in &tord {
            let t = &self.sh.types[*t as usize];
            s.push(0x60);
            uleb(&mut s, t.params.len() as u64);
            s.extend(t.params.iter().map(|v| *v as u8));
            uleb(&mut s, t.results.len() as u64);
            s.extend(t.results.iter().map(|v| *v as u8));
        }
        let b0 = out.len();
        section(&mut out, 1, &s);
        sz(&mut st, &out, b0, 1);
        // memory: [16, data_end) data, then the stack (growing down from stack_top), then the heap
        // (data_first); else the stack from 0, then data, then heap
        let (_, stack_top) = self.stack_bounds();
        let heap_base = stack_top.max((self.data_end + 15) & !15);
        let pages = (heap_base + 0xFFFF) / 0x10000 + opts.heap_pages as u64;
        // limits flags: 0x04 = 64-bit addresses, 0x03 = shared with a maximum
        let mut limits = vec![(if opts.memory64 { 0x04 } else { 0x00 }) | if threaded { 3 } else { 0 }];
        uleb(&mut limits, pages);
        if let Some(max) = opts.shared_max_pages {
            uleb(&mut limits, max);
        }
        // imports: the functions (indices 0..ni), then the memory
        if ni > 0 || opts.import_memory {
            let mut s = Vec::new();
            uleb(&mut s, (ni + usize::from(opts.import_memory)) as u64);
            for i in &iord {
                let (m, f, t) = &self.sh.imports[*i];
                name(&mut s, m);
                name(&mut s, f);
                s.push(0);
                uleb(&mut s, tmap[*t as usize] as u64);
            }
            if opts.import_memory {
                name(&mut s, "env");
                name(&mut s, "memory");
                s.push(2);
                s.extend_from_slice(&limits);
            }
            let b0 = out.len();
            section(&mut out, 2, &s);
            sz(&mut st, &out, b0, 2);
        }
        // function section
        let all: Vec<&Body> = bodies.iter().chain(helper_bodies.iter()).collect();
        let mut s = Vec::new();
        uleb(&mut s, dord.len() as u64);
        for g in &dord {
            uleb(&mut s, tmap[all[*g - ni].ty as usize] as u64);
        }
        let b0 = out.len();
        section(&mut out, 3, &s);
        sz(&mut st, &out, b0, 3);
        // table
        let tlen = self.sh.table.len() as u64;
        if tlen > 1 || self.sh.uses_table {
            let mut s = vec![1, 0x70, 0];
            uleb(&mut s, tlen);
            let b0 = out.len();
            section(&mut out, 4, &s);
            sz(&mut st, &out, b0, 4);
        }
        if !opts.import_memory {
            let mut s = vec![1];
            s.extend_from_slice(&limits);
            let b0 = out.len();
            section(&mut out, 5, &s);
            sz(&mut st, &out, b0, 5);
        }
        // tag
        if let Some(t) = tag_ty {
            let mut s = vec![1, 0];
            uleb(&mut s, tmap[t as usize] as u64);
            let b0 = out.len();
            section(&mut out, 13, &s);
            sz(&mut st, &out, b0, 13);
        }
        // globals (the address type): 0 = shadow stack pointer, 1 = heap base (immutable); a
        // shared module's 2 = this thread's TLS block (the main thread's to start with), 3 and
        // 4 = its size and alignment (immutable), as rustc's wasm-ld names them
        let mut s = vec![if threaded { 5 } else { 2 }];
        let (aty, acst) = if opts.memory64 { (0x7E, 0x42) } else { (0x7F, 0x41) };
        let (tls_base, tls_size, tls_align) = self.sh.tls;
        let mut global = |mutable: u8, v: u64| {
            s.extend_from_slice(&[aty, mutable, acst]);
            sleb(&mut s, if opts.memory64 { v as i64 } else { v as u32 as i32 as i64 });
            s.push(0x0B);
        };
        global(1, stack_top);
        global(0, heap_base);
        if threaded {
            global(1, tls_base);
            global(0, tls_size);
            global(0, tls_align);
        }
        let b0 = out.len();
        section(&mut out, 6, &s);
        sz(&mut st, &out, b0, 6);
        // exports: memory "memory" (the name the web runtime and rustc's wasm modules use), heap
        // base "h", tag "t", then the functions
        let mut s = Vec::new();
        let mut n = 2u64 + self.exports.len() as u64;
        if tlen > 1 || self.sh.uses_table { n += 1; }
        if tag_ty.is_some() && opts.export_tag {
            n += 1;
        }
        if threaded { n += 4; }
        uleb(&mut s, n);
        name(&mut s, "memory");
        s.extend_from_slice(&[2, 0]);
        name(&mut s, "h");
        s.extend_from_slice(&[3, 1]);
        if let Some(h) = init_tls {
            for (nm, g) in [("__tls_base", GLOBAL_TLS_BASE), ("__tls_size", GLOBAL_TLS_SIZE), ("__tls_align", GLOBAL_TLS_ALIGN)] {
                name(&mut s, nm);
                s.extend_from_slice(&[3, g]);
            }
            name(&mut s, "__wasm_init_tls");
            s.push(0);
            uleb(&mut s, fmap[gidx(FRef::Helper(h))] as u64);
        }
        if tlen > 1 || self.sh.uses_table {
            name(&mut s, "__indirect_function_table");
            s.extend_from_slice(&[1, 0]);
        }
        if tag_ty.is_some() && opts.export_tag {
            name(&mut s, "t");
            s.extend_from_slice(&[4, 0]);
        }
        for (nm, id) in &self.exports {
            name(&mut s, nm);
            s.push(0);
            let u = export_ix[id];
            uleb(&mut s, fmap[ni + u as usize] as u64);
        }
        let b0 = out.len();
        section(&mut out, 7, &s);
        sz(&mut st, &out, b0, 7);
        if let Some(h) = init_memory {
            let mut s = Vec::new();
            uleb(&mut s, fmap[gidx(FRef::Helper(h))] as u64);
            let b0 = out.len();
            section(&mut out, 8, &s);
            sz(&mut st, &out, b0, 8);
        }
        // element segment: the table from index 1
        if tlen > 1 {
            let mut s = vec![1, 0, 0x41, 1, 0x0B];
            uleb(&mut s, tlen - 1);
            for e in &self.sh.table[1..] {
                uleb(&mut s, fmap[gidx(e.unwrap())] as u64);
            }
            let b0 = out.len();
            section(&mut out, 9, &s);
            sz(&mut st, &out, b0, 9);
        }
        let passive = segs.iter().any(|d| d.addr.is_none());
        if passive {
            let mut s = Vec::new();
            uleb(&mut s, segs.len() as u64);
            let b0 = out.len();
            section(&mut out, 12, &s);
            sz(&mut st, &out, b0, 12);
        }
        // code
        let mut s = Vec::new();
        uleb(&mut s, dord.len() as u64);
        let mut fb = Vec::new();
        let mut body_ranges = vec![(0, 0); ni + all.len()];
        for g in &dord {
            let b = all[*g - ni];
            fb.clear();
            let mut at = 0usize;
            for (pos, fx) in &b.fix {
                fb.extend_from_slice(&b.bytes[at..*pos as usize]);
                match fx {
                    Fix::Func(r) => uleb(&mut fb, fmap[gidx(*r)] as u64),
                    Fix::Type(t) => uleb(&mut fb, tmap[*t as usize] as u64),
                    Fix::BlockType(t) => sleb(&mut fb, tmap[*t as usize] as i64),
                    Fix::Table32(t) => sleb(&mut fb, *t as i32 as i64),
                    Fix::Table64(t) => sleb(&mut fb, *t as i64),
                }
                at = *pos as usize;
            }
            fb.extend_from_slice(&b.bytes[at..]);
            uleb(&mut s, fb.len() as u64);
            body_ranges[*g] = (s.len(), fb.len());
            s.extend_from_slice(&fb);
        }
        let b0 = out.len();
        section(&mut out, 10, &s);
        let code_start = out.len() - s.len();
        st.fn_ranges = funcs.iter().enumerate().map(|(k, (id, _))| {
            if canon[ni + k] != ni + k { return (*id, 0, 0); }
            let (offset, len) = body_ranges[ni + k];
            (*id, code_start + offset, len)
        }).collect();
        st.fn_alias_ranges = funcs.iter().enumerate().filter_map(|(k, (id, _))| {
            let canonical = canon[ni + k];
            if canonical == ni + k { return None; }
            let (offset, len) = body_ranges[canonical];
            Some((*id, code_start + offset, len))
        }).collect();
        sz(&mut st, &out, b0, 10);
        if !segs.is_empty() {
            let mut s = Vec::new();
            uleb(&mut s, segs.len() as u64);
            for d in &segs {
                match d.addr {
                    Some(a) => {
                        s.push(0);
                        if opts.memory64 {
                            s.push(0x42);
                            sleb(&mut s, a as i64);
                        } else {
                            s.push(0x41);
                            sleb(&mut s, a as u32 as i32 as i64);
                        }
                        s.push(0x0B);
                    }
                    None => s.push(1),
                }
                uleb(&mut s, d.bytes.len() as u64);
                s.extend_from_slice(&d.bytes);
            }
            let b0 = out.len();
            section(&mut out, 11, &s);
            sz(&mut st, &out, b0, 11);
        }
        for body in self.custom.into_values() {
            let before = out.len();
            section(&mut out, 0, &body);
            st.other += out.len() - before;
        }
        if opts.names {
            let mut sub = Vec::new();
            let mut named: Vec<(u32, &str)> = funcs.iter().enumerate().filter(|(u, _)| canon[ni + u] == ni + u).map(|(u, (_, name))| (fmap[ni + u], name.as_deref().unwrap_or_default())).collect();
            named.extend(init_tls.map(|h| (fmap[gidx(FRef::Helper(h))], "__wasm_init_tls")));
            named.extend(init_memory.map(|h| (fmap[gidx(FRef::Helper(h))], "__wasm_init_memory")));
            named.sort();
            named.dedup_by_key(|x| x.0);
            uleb(&mut sub, named.len() as u64);
            for (i, nm) in named {
                uleb(&mut sub, i as u64);
                name(&mut sub, nm);
            }
            let mut s = Vec::new();
            name(&mut s, "name");
            s.push(1);
            uleb(&mut s, sub.len() as u64);
            s.extend_from_slice(&sub);
            let b0 = out.len();
            section(&mut out, 0, &s);
            sz(&mut st, &out, b0, 0);
        }
        st.total = out.len();
        st.n_funcs = dord.len();
        st.n_folded = (ni..ni + n_user + n_help).filter(|g| canon[*g] != *g).count();
        st.n_types = tord.len();
        st.n_imports = ni;
        st.failed = failed;
        st.untraced_sites = untraced_calls.len();
        st.untraced_calls = untraced_calls;
        // a folded copy emits no body: 0 bytes
        st.fn_sizes = funcs.iter_mut().zip(bodies.iter()).enumerate().map(|(k, ((id, name), b))| (*id, name.take().map_or_else(String::new, |n| n.to_string()), if canon[ni + k] == ni + k { b.bytes.len() } else { 0 })).collect();
        if ctx_bytes_on() {
            st.fn_ctx_bytes = funcs.iter().zip(bodies.iter_mut()).enumerate().filter(|(k, _)| canon[ni + k] == ni + k).map(|(_, ((id, _), b))| (*id, std::mem::take(&mut b.ctx))).collect();
        }
        let imports = self.sh.imports.iter().map(|(module, name, _)| (module.clone(), name.clone())).collect();
        Output { bytes: out, stats: st, imports }
    }
}

/// Spend short indices on the most references. Within a band every reference
/// costs the same, so the secondary order can group local types or similar code.
fn sort_by_leb_width<T: Ord>(items: &mut [T], start: usize, uses: impl Fn(&T) -> u64, group: impl Fn(&T, &T) -> std::cmp::Ordering) {
    if items.is_empty() { return; }
    if uleb_len(start as u64) != uleb_len((start + items.len() - 1) as u64) {
        items.sort_unstable_by(|a, b| uses(b).cmp(&uses(a)).then(a.cmp(b)));
    }
    let mut at = 0;
    while at < items.len() {
        let width = uleb_len((start + at) as u64);
        let mut end = at + 1;
        while end < items.len() && uleb_len((start + end) as u64) == width {
            end += 1;
        }
        items[at..end].sort_unstable_by(|a, b| group(a, b).then(a.cmp(b)));
        at = end;
    }
}

fn table_index(sh: &mut Shared, fn_ix: &FnIx, id: u32) -> u32 {
    if let Some(&t) = sh.table_ix.get(&id) {
        return t;
    }
    let t = match fn_ix.get(id) {
        Some(u) => {
            sh.table.push(Some(FRef::User(u)));
            sh.table.len() as u32 - 1
        }
        None => match sh.untraced_entry {
            Some(t) => t,
            None => {
                let h = sh.helper(Helper::Untraced);
                sh.table.push(Some(FRef::Helper(h)));
                let t = sh.table.len() as u32 - 1;
                sh.untraced_entry = Some(t);
                t
            }
        },
    };
    sh.table_ix.insert(id, t);
    t
}

/// A raw segment header costs about eight bytes. With compression a run of
/// zeroes is cheap, so split only at longer runs, as in the web packer.
fn compact_data(segs: Vec<DataSeg>, compressed: bool) -> Vec<DataSeg> {
    let gap = if compressed { 64 } else { 8 };
    // Only gaps in fresh memory are known zero. Overlays must execute in
    // insertion order, including any zero bytes overwriting earlier data.
    let mut spans: Vec<_> = segs.iter().filter_map(|s| s.addr.map(|a| (a, a + s.bytes.len() as u64))).collect();
    spans.sort_unstable();
    if spans.windows(2).any(|w| w[0].1 > w[1].0) {
        return segs;
    }
    let mut active: Vec<DataSeg> = Vec::new();
    let mut passive = Vec::new();
    for d in segs {
        if d.addr.is_none() {
            passive.push(d);
            continue;
        }
        let a = d.addr.unwrap();
        // split at zero runs
        let b = &d.bytes;
        let mut i = 0;
        while i < b.len() {
            while i < b.len() && b[i] == 0 {
                i += 1;
            }
            if i >= b.len() {
                break;
            }
            let start = i;
            let mut end = i;
            let mut zeros = 0;
            while i < b.len() {
                if b[i] == 0 {
                    zeros += 1;
                    if zeros >= gap {
                        break;
                    }
                } else {
                    zeros = 0;
                    end = i + 1;
                }
                i += 1;
            }
            active.push(DataSeg { addr: Some(a + start as u64), bytes: b[start..end].to_vec() });
        }
    }
    active.sort_by_key(|d| d.addr.unwrap());
    let mut merged: Vec<DataSeg> = Vec::new();
    for d in active {
        if let Some(last) = merged.last_mut() {
            let le = last.addr.unwrap() + last.bytes.len() as u64;
            let da = d.addr.unwrap();
            if da - le < gap {
                last.bytes.resize((da - last.addr.unwrap()) as usize, 0);
                last.bytes.extend_from_slice(&d.bytes);
                continue;
            }
        }
        merged.push(d);
    }
    merged.extend(passive);
    merged
}

fn func_type(f: &Func) -> Result<FnType, String> {
    let mut params = Vec::with_capacity(f.params.len());
    for p in &f.params {
        params.push(val_of(f.cls(p.vreg))?);
    }
    let mut results = Vec::with_capacity(f.rets().len());
    for r in f.rets() {
        results.push(val_of(*r)?);
    }
    Ok(FnType { params, results })
}

// ------------------------------------------------------------ opcodes

/// a shared module's globals: this thread's TLS block, its size and alignment
const GLOBAL_TLS_BASE: u8 = 2;
const GLOBAL_TLS_SIZE: u8 = 3;
const GLOBAL_TLS_ALIGN: u8 = 4;

const BLOCK: u8 = 0x02;
const LOOP: u8 = 0x03;
const IF: u8 = 0x04;
const ELSE: u8 = 0x05;
const THROW: u8 = 0x08;
const END: u8 = 0x0B;
const BR: u8 = 0x0C;
const BR_IF: u8 = 0x0D;
const BR_TABLE: u8 = 0x0E;
const RETURN: u8 = 0x0F;
const CALL: u8 = 0x10;
const CALL_INDIRECT: u8 = 0x11;
const DROP: u8 = 0x1A;
const SELECT: u8 = 0x1B;
const TRY_TABLE: u8 = 0x1F;
const TRY: u8 = 0x06;
const CATCH_ALL: u8 = 0x19;
const LGET: u8 = 0x20;
const LSET: u8 = 0x21;
const LTEE: u8 = 0x22;
const GGET: u8 = 0x23;
const GSET: u8 = 0x24;
const I32C: u8 = 0x41;
const I64C: u8 = 0x42;
const F32C: u8 = 0x43;
const F64C: u8 = 0x44;
const I32_EQZ: u8 = 0x45;
const I64_EQZ: u8 = 0x50;
const I32_ADD: u8 = 0x6A;
const I32_SUB: u8 = 0x6B;
const I32_AND: u8 = 0x71;
const I64_AND: u8 = 0x83;
const I64_ADD: u8 = 0x7C;
const I64_SUB: u8 = 0x7D;
const I64_MUL: u8 = 0x7E;
const I64_OR: u8 = 0x84;
const I64_XOR: u8 = 0x85;
const I64_SHL: u8 = 0x86;
const I64_SHR_S: u8 = 0x87;
const I64_SHR_U: u8 = 0x88;
const WRAP: u8 = 0xA7;
const EXT_S: u8 = 0xAC;
const EXT_U: u8 = 0xAD;
const F64_PROMOTE: u8 = 0xBB;
const F32_DEMOTE: u8 = 0xB6;

// ------------------------------------------------------------ CFG analysis

struct Cfg {
    rpo: Vec<u32>,
    ix: Vec<u32>,
    kids: Vec<Vec<u32>>,
    loop_hdr: Vec<bool>,
    merge: Vec<bool>,
    reducible: bool,
}

fn analyse(f: &Func) -> Cfg {
    let n = f.blocks.len();
    let mut seen = vec![false; n];
    let mut post = Vec::with_capacity(n);
    let mut stack: Vec<(u32, Vec<u32>, usize)> = Vec::new();
    seen[0] = true;
    stack.push((0, f.blocks[0].term.succs(&f.ops).collect(), 0));
    while let Some(top) = stack.last_mut() {
        if top.2 < top.1.len() {
            let s = top.1[top.2];
            top.2 += 1;
            if !seen[s as usize] {
                seen[s as usize] = true;
                let ss = f.blocks[s as usize].term.succs(&f.ops).collect();
                stack.push((s, ss, 0));
            }
        } else {
            post.push(top.0);
            stack.pop();
        }
    }
    post.reverse();
    let rpo = post;
    let mut ix = vec![u32::MAX; n];
    for (i, b) in rpo.iter().enumerate() {
        ix[*b as usize] = i as u32;
    }
    let mut preds: Vec<Vec<u32>> = vec![Vec::new(); n];
    for &b in &rpo {
        for s in f.blocks[b as usize].term.succs(&f.ops) {
            preds[s as usize].push(b);
        }
    }
    // dominators (Cooper/Harvey/Kennedy)
    let mut idom = vec![u32::MAX; n];
    idom[0] = 0;
    let mut changed = true;
    while changed {
        changed = false;
        for &b in rpo.iter().skip(1) {
            let mut new = u32::MAX;
            for &p in &preds[b as usize] {
                if idom[p as usize] == u32::MAX {
                    continue;
                }
                if new == u32::MAX {
                    new = p;
                } else {
                    let (mut x, mut y) = (p, new);
                    while x != y {
                        while ix[x as usize] > ix[y as usize] {
                            x = idom[x as usize];
                        }
                        while ix[y as usize] > ix[x as usize] {
                            y = idom[y as usize];
                        }
                    }
                    new = x;
                }
            }
            if idom[b as usize] != new {
                idom[b as usize] = new;
                changed = true;
            }
        }
    }
    let mut kids = vec![Vec::new(); n];
    for &b in rpo.iter().skip(1) {
        kids[idom[b as usize] as usize].push(b);
    }
    let dominates = |a: u32, mut b: u32| -> bool {
        loop {
            if a == b {
                return true;
            }
            if b == 0 {
                return false;
            }
            b = idom[b as usize];
        }
    };
    let mut loop_hdr = vec![false; n];
    let mut merge = vec![false; n];
    let mut reducible = true;
    for &b in &rpo {
        let mut fwd = 0;
        for &p in &preds[b as usize] {
            if ix[p as usize] >= ix[b as usize] {
                loop_hdr[b as usize] = true;
                if !dominates(b, p) {
                    reducible = false;
                }
            } else {
                fwd += 1;
            }
        }
        merge[b as usize] = fwd >= 2;
    }
    Cfg { rpo, ix, kids, loop_hdr, merge, reducible }
}

// ------------------------------------------------------------ per-function lowering

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Ctx {
    If,
    Loop(u32),
    Block(u32),
    Plain,
    /// the function's shared exit (Fx::exit): returns branch here, its end restores the stack
    /// pointer once
    Exit,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Want {
    Nat,
    /// i32, nonzero iff the value is nonzero
    Truthy,
    /// i32, nonzero iff the value is zero
    Inverted,
    /// the address type, with this much added (the result is the memarg offset)
    Addr(i64),
    /// i32: the value's low 32 bits (wasm32 narrow values: `Fx::nk`)
    Low,
}

/// narrow kinds of an integer vreg (`narrow_kinds`): its 64-bit value is the zero- (KZ) or
/// sign-extension (KS) of its low 32 bits, so it lives in an i32 local
const KZ: u8 = 1;
const KS: u8 = 2;
/// narrow by demand: every use reads only the low 32 bits (addresses, narrow stores, the
/// operands of narrow add / sub / mul / bitwise ops); the upper bits are unknown
const KL: u8 = 4;

fn const_kind(v: i64) -> u8 {
    (if (0..1i64 << 32).contains(&v) { KZ } else { 0 }) | (if (-(1i64 << 31)..1i64 << 31).contains(&v) { KS } else { 0 })
}

// Subtraction modulo 2^32 is injective within one extension domain.
// Clip unreachable cases first so e.g. -1 cannot alias u32::MAX.
fn narrow_switch(kind: u8, tab: &SwitchTable, clip: bool) -> Option<(i64, &[u32])> {
    let last = tab.min.checked_add(tab.targets.len() as i64 - 1)?;
    if kind & const_kind(tab.min) & const_kind(last) != 0 {
        return Some((tab.min, &tab.targets));
    }
    if !clip || kind & (KS | KZ) == 0 { return None; }
    let (lo, hi) = if kind & KZ != 0 { (0, u32::MAX as i64) } else { (i32::MIN as i64, i32::MAX as i64) };
    let first = lo.max(tab.min);
    let end = hi.min(last);
    if end < first { return None; }
    Some((first, &tab.targets[(first - tab.min) as usize..=(end - tab.min) as usize]))
}

fn ty_kind(it: IntTy) -> u8 {
    match (it.bits, it.signed) {
        (b, false) if b < 32 => KZ | KS,
        (32, false) => KZ,
        (b, true) if b <= 32 => KS,
        _ => 0,
    }
}

/// Per vreg: the narrow kind of every definition's value (0: none, a wide i64). wasm32 only.
/// Copies, selects and bitwise ops take their operands' kinds (optimistic over cycles: a loop
/// variable enters its cycle from a definition outside it).
/// `pk`: per parameter its signature kind (0 wide; KZ; KL: a candidate the body's uses decide);
/// `csig`: a direct callee's signature (its narrow parameters read only the low half of an
/// argument; its narrow result defines a narrow value).
fn narrow_kinds<'s>(f: &Func, o: &Options, link: &dyn Link, pk: &[u8], ret: &[u8], csig: &dyn Fn(u32) -> Option<&'s Sig>) -> Vec<u8> {
    let nv = f.vregs.len();
    if o.memory64 {
        return vec![0; nv];
    }
    // Meet all definitions, including writes on different incoming edges. Start
    // with both extension facts and only remove bits. Each change wakes just
    // the instructions that read that kind, at most twice per operand.
    let mut k = vec![KZ | KS; nv];
    // Both propagation directions use short per-register instruction lists.
    // Reuse a single edge buffer instead of allocating each list separately.
    let mut heads = vec![usize::MAX; nv];
    let mut edges = Vec::new();
    let mut work = Vec::new();
    let mut has_def = vec![false; nv];
    let mut defs_ok = vec![true; nv];
    let mut put = |d: VReg, bits: u8| k[d.0 as usize] &= bits;
    for b in &f.blocks {
        for i in b.insts {
            // Only expression definitions can later be narrowed by demand.
            if let Some(CallRef { callee: Callee::Fn(id), rets: results, .. }) = f.ops.as_call(i) {
                let sig = csig(id);
                for (j, d) in results.iter().enumerate() {
                    has_def[d.0 as usize] = true;
                    defs_ok[d.0 as usize] &= sig.is_some_and(|s| s.ret.get(j) == Some(&KL));
                }
            } else {
                let expr = !matches!(i, any_call!()) && tree_def(&f.ops, i).is_some();
                i.defs(&f.ops, |d| {
                    has_def[d.0 as usize] = true;
                    defs_ok[d.0 as usize] &= expr;
                });
            }
            match *i {
                Inst::Iconst(d, v) => put(d, const_kind(v)),
                Inst::Load(m, d, ..) | Inst::LoadX(m, d, ..) | Inst::AtomicLoad(m, _, d, _) => put(d, match m {
                    Mem::Int(1 | 2, false) => KZ | KS,
                    Mem::Int(1 | 2 | 4, true) => KS,
                    Mem::Int(4, false) => KZ,
                    _ => 0,
                }),
                Inst::Conv(Conv::IntToInt(it), d, _) if it.bits < 64 => put(d, ty_kind(it)),
                Inst::IBin(IOp::And | IOp::Or | IOp::Xor, ..)
                | Inst::IBinI(IOp::And | IOp::Or | IOp::Xor, ..)
                | Inst::Conv(Conv::IntToInt(_), ..) | Inst::Sel(..) | Inst::Mov(..) => {
                    i.for_uses(&f.ops, |v| {
                        let head = &mut heads[v.0 as usize];
                        edges.push((i, *head));
                        *head = edges.len() - 1;
                    });
                    work.push(i);
                }
                Inst::IBin(op, it, d, ..) | Inst::IBinI(op, it, d, ..) => put(d, match op {
                    IOp::MulHi | IOp::Bzhi => 0,
                    _ => ty_kind(it),
                }),
                Inst::INeg(it, d, _) | Inst::INot(it, d, _) => put(d, ty_kind(it)),
                Inst::ICmp(_, _, d, ..) | Inst::ICmpI(_, _, d, ..) | Inst::FCmp(_, _, d, ..) => put(d, KZ | KS),
                Inst::Conv(Conv::FToInt(_, it), d, _) => put(d, ty_kind(it)),
                Inst::Conv(Conv::FToBits(false), d, _) | Inst::SlotAddr(d, _) | Inst::FnAddr(d, _) => put(d, KZ),
                Inst::TlsAddr(d, _) | Inst::TlsStatic(d, _) if o.shared_max_pages.is_some() => put(d, KZ),
                Inst::Addr(d, s) | Inst::TlsAddr(d, s) | Inst::TlsStatic(d, s) => put(d, const_kind(link.sym(s.id).wrapping_add(s.off as u64) as i64) & KZ),
                Inst::VExtract(d, _, _) if f.cls(d) == Cls::I => put(d, KS),
                _ if let Some(CallRef { callee: Callee::Fn(id) | Callee::CFn(id, _), rets, .. }) = f.ops.as_call(i) => {
                    let sig = csig(id);
                    for (j, r) in rets.iter().enumerate() {
                        put(*r, sig.and_then(|s| s.ret.get(j)).copied().unwrap_or(0));
                    }
                }
                _ => i.defs(&f.ops, |d| put(d, 0)),
            }
        }
    }
    for (i, p) in f.params.iter().enumerate() {
        let v = p.vreg.0 as usize;
        let seed = pk.get(i).copied().unwrap_or(0);
        k[v] &= seed & (KZ | KS);
        defs_ok[v] = !has_def[v] && seed == KL;
        has_def[v] = true;
    }
    for v in 0..nv {
        if !has_def[v] || f.vregs[v].cls() != Cls::I {
            k[v] = 0;
            defs_ok[v] = false;
        }
    }
    while let Some(i) = work.pop() {
        let kind = |v: VReg| k[v.0 as usize];
        let bitwise = |op, a, x| if op == IOp::And { (a | x) & KZ | a & x & KS } else { a & x };
        let (d, bits) = match *i {
            Inst::Mov(d, a) | Inst::Conv(_, d, a) => (d, kind(a)),
            Inst::Sel(d, _, a, x) => (d, kind(a) & kind(x)),
            Inst::IBin(op, _, d, a, x) => (d, bitwise(op, kind(a), kind(x))),
            Inst::IBinI(op, _, d, a, imm) => (d, bitwise(op, kind(a), const_kind(imm))),
            _ => unreachable!(),
        };
        let d = d.0 as usize;
        if k[d] & bits != k[d] {
            k[d] &= bits;
            let mut at = heads[d];
            while at != usize::MAX {
                work.push(edges[at].0);
                at = edges[at].1;
            }
        }
    }
    // Now propagate demand backwards. When a result loses KL, only its
    // defining instructions may start reading more than their inputs' low bits.
    edges.clear();
    heads.fill(usize::MAX);
    for v in 0..nv {
        if k[v] == 0 && defs_ok[v] {
            k[v] = KL;
        }
    }
    let mut wide = Vec::new();
    let mut low = Vec::new();
    let mut check_uses = |i: &Inst, k: &[u8], wide: &mut Vec<VReg>| {
        low.clear();
        low_uses(&f.ops, i, k, &mut low);
        if let Some(CallRef { callee: Callee::Fn(id) | Callee::CFn(id, _), args, .. }) = f.ops.as_call(i) {
            if let Some(s) = csig(id) {
                for (a, p) in args.iter().zip(&s.params) {
                    if *p != 0 {
                        low.push(*a);
                    }
                }
            }
        }
        i.for_uses(&f.ops, |u| {
            if k[u.0 as usize] == KL {
                if let Some(p) = low.iter().position(|l| *l == u) {
                    low.swap_remove(p);
                } else {
                    wide.push(u);
                }
            }
        });
    };
    for b in &f.blocks {
        for i in b.insts {
            if let Some(d) = tree_def(&f.ops, i) {
                if k[d.0 as usize] == KL {
                    let head = &mut heads[d.0 as usize];
                    edges.push((i, *head));
                    *head = edges.len() - 1;
                }
            }
            check_uses(i, &k, &mut wide);
        }
        match &b.term {
            Term::Branch(c, ..) | Term::Switch(c, _) => wide.push(*c),
            Term::BranchCmp(c, ..) => f.ops.cmp(*c).uses(|v| wide.push(v)),
            _ if let Some(v) = f.ops.as_ret(&b.term) => for (j, &r) in v.iter().enumerate() {
                if ret.get(j) != Some(&KL) { wide.push(r); }
            },
            _ => {}
        }
    }
    while let Some(v) = wide.pop() {
        let v = v.0 as usize;
        if k[v] == KL {
            k[v] = 0;
            let mut at = heads[v];
            while at != usize::MAX {
                check_uses(edges[at].0, &k, &mut wide);
                at = edges[at].1;
            }
        }
    }
    k
}

/// The operands instruction `i` reads as their low 32 bits (wasm32 addresses, narrow stores and
/// vector lanes, and the operands `Fx::expr32` reads for a narrow result), given the narrow kinds.
fn low_uses(ops: &OpPool, i: &Inst, k: &[u8], out: &mut Vec<VReg>) {
    let narrow = |d: VReg| k[d.0 as usize] != 0;
    let small = |m: Mem| matches!(m, Mem::Int(1 | 2 | 4, _));
    match *i {
        Inst::Load(_, d, base, _) => {
            out.push(base);
            let _ = d;
        }
        Inst::VLoad(_, base, _) | Inst::AtomicLoad(_, _, _, base) | Inst::AtomicRmw(_, _, _, _, base, _) | Inst::AtomicCas(_, _, _, _, base, _, _) | Inst::VStore(base, _, _) => out.push(base),
        Inst::LoadX(_, _, base, idx, _, _) | Inst::VLoadX(_, base, idx, _, _) | Inst::VStoreX(base, idx, _, _, _) => out.extend([base, idx]),
        Inst::Store(m, base, _, src) | Inst::AtomicStore(m, _, base, src) => {
            out.push(base);
            if small(m) {
                out.push(src);
            }
        }
        Inst::StoreX(m, base, idx, _, _, src) => {
            out.extend([base, idx]);
            if small(m) {
                out.push(src);
            }
        }
        Inst::Copy(dst, src, _) => out.extend([dst, src]),
        Inst::VSplat(_, x) | Inst::VInsert(_, _, _, x) => out.push(x),
        Inst::VX(VX::Splat(w), _, x, _) if w != VW::D => out.push(x),
        Inst::VX(VX::Insert(w, _), _, _, y) if w != VW::D => out.push(y),
        Inst::Conv(Conv::BitsToF(false), _, x) => out.push(x),
        _ if let Some(CallRef { callee: Callee::Indirect(x) | Callee::CIndirect(x, _), .. }) = ops.as_call(i) => out.push(x),
        _ => {}
    }
    let Some(d) = tree_def(ops, i) else { return };
    if !narrow(d) {
        return;
    }
    let low_op = |op: IOp| matches!(op, IOp::Add | IOp::Sub | IOp::Mul | IOp::And | IOp::Or | IOp::Xor);
    match *i {
        Inst::Mov(_, a) | Inst::INeg(_, _, a) | Inst::INot(_, _, a) | Inst::Conv(Conv::IntToInt(_), _, a) => out.push(a),
        Inst::IBin(op, it, _, a, x) if low_op(op) || (it.bits == 32 && !it.signed && matches!(op, IOp::Shl | IOp::Shr | IOp::Rotl)) => out.extend([a, x]),
        Inst::IBinI(op, it, _, a, imm) if low_op(op) || (it.bits == 32 && !it.signed && matches!(op, IOp::Shl | IOp::Shr | IOp::Rotl)) || (op == IOp::Shl && (0..32).contains(&imm)) => out.push(a),
        Inst::Sel(_, _, x, y) => out.extend([x, y]),
        _ => {}
    }
}

const NONE: u32 = u32::MAX;
const DISPATCH: u32 = u32::MAX - 1;

struct Fx<'a> {
    o: &'a Options,
    f: &'a Func,
    fn_ix: &'a FnIx,
    funcs: &'a [(u32, &'a Func)],
    link: &'a dyn Link,
    sh: &'a mut Shared,
    out: Vec<u8>,
    fix: Vec<(u32, Fix)>,
    cfg: Cfg,
    ctx: Vec<Ctx>,
    /// local per vreg (NONE: folded or never touched)
    loc: Vec<u32>,
    /// per block: per inst, folded into its user
    folded: Vec<Vec<bool>>,
    /// per vreg: (block, inst) of its folded definition
    fold_def: Vec<(u32, u32)>,
    uses: Vec<u32>,
    slot_at: Vec<i64>,
    frame: u32,
    publish_sp: bool,
    fp: u32,
    tmp64: u32,
    lbl: u32,
    dispatch: bool,
    /// returns branch to one exit block that restores the shadow stack pointer (a frame and two
    /// or more returns): `br` instead of each return's `global.set` + `return`
    exit: bool,
    /// ... and its branches carry the function's result
    exit_vals: bool,
    last_br0: usize,
    /// (start, end, depth) of the last unconditional `br`
    last_br: (usize, usize, u32),
    /// Number of emitted instructions which reference structured labels.
    branches: usize,
    /// per vreg: the slot whose SlotAddr is its one definition
    slot_addr: Vec<Option<u32>>,
    /// Accessible prefix of a reference parameter or a stack slot with one definition.
    deref: Vec<u32>,
    last_transfer: usize,
    last_ret: usize,
    /// (end, opcode position, local, vreg) of the last `local.set`
    last_set: (usize, usize, u32, u32),
    sp0: u32,
    /// per vreg: its narrow kind (KZ / KS; 0: a wide i64): narrow values live in i32 locals
    nk: Vec<u8>,
    /// every function's signature facts (by function index), and this function's index
    sigs: &'a [Sig],
    me: usize,
    /// per vreg: every definition is below 32 (a 5-bit mask or such a constant): a shift count
    small5: Vec<bool>,
    /// RELAX_WASM_EXPORT_FNLIST: code bytes per inline context (rir::pos_ctx of the
    /// statement's position; a block's terminator counts with its last statement)
    ctx_bytes: Option<FxHashMap<u64, i64>>,
    /// bytes attributed so far (a terminator emits its nested blocks: they claim their own)
    ctx_claimed: i64,
}

/// Whether bodies attribute their bytes to inline contexts (size analysis only).
fn ctx_bytes_on() -> bool {
    static T: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    relax_session::phase::env_once(&T, "RELAX_WASM_EXPORT_FNLIST").is_some()
}

/// Whether a call's arguments are pushed for the call itself (a direct call of a module
/// function, a bound host symbol, an indirect call): only then may they be expression trees.
fn direct_callee(c: Callee, fn_ix: &FnIx, link: &dyn Link) -> bool {
    match c {
        Callee::Fn(id) | Callee::CFn(id, _) => fn_ix.contains(id),
        Callee::Host(s) | Callee::CHost(s, _) => !matches!(link.host(s.id), HostBind::Trap),
        Callee::Indirect(_) | Callee::CIndirect(..) => true,
        Callee::Part(_) | Callee::Asm(_) => false,
    }
}

/// Both scheduling and folding walk every operand list. Only call and
/// return instructions have variable arity.
enum Operands {
    Empty,
    One([VReg; 1]),
    Two([VReg; 2]),
    Three([VReg; 3]),
    // A thin pointer leaves room for three inline registers beside the discriminant.
    List(Box<Vec<VReg>>),
}

const _: () = assert!(std::mem::size_of::<Operands>() <= 16);

impl Operands {
    /// `args`, then `last` (an indirect call's target): inline up to three.
    fn list(args: &[VReg], last: Option<VReg>) -> Self {
        match (args, last) {
            (&[], None) => Self::Empty,
            (&[a], None) | (&[], Some(a)) => Self::One([a]),
            (&[a, b], None) | (&[a], Some(b)) => Self::Two([a, b]),
            (&[a, b, c], None) | (&[a, b], Some(c)) => Self::Three([a, b, c]),
            _ => Self::List(Box::new(args.iter().copied().chain(last).collect())),
        }
    }
}

impl std::ops::Deref for Operands {
    type Target = [VReg];
    fn deref(&self) -> &[VReg] {
        match self {
            Self::Empty => &[],
            Self::One(a) => a,
            Self::Two(a) => a,
            Self::Three(a) => a,
            Self::List(a) => a,
        }
    }
}

/// An instruction's operands in wasm push order, for the ones an expression tree may supply
/// (`invoke_call`: the call an invoke block ends with, whose arguments are not trees).
fn push_operands(ops: &OpPool, i: &Inst, invoke_call: bool, direct: &dyn Fn(Callee) -> bool) -> Operands {
    match i {
        Inst::Mov(_, a) | Inst::INeg(_, _, a) | Inst::INot(_, _, a) | Inst::IBit(_, _, a) | Inst::IBinI(_, _, _, a, _) | Inst::ICmpI(_, _, _, a, _) | Inst::FUnary(_, _, _, a) | Inst::Conv(_, _, a) | Inst::Load(_, _, a, _) | Inst::AtomicLoad(_, _, _, a) => Operands::One([*a]),
        Inst::IBin(_, _, _, a, b) | Inst::ICmp(_, _, _, a, b) | Inst::FBin(_, _, _, a, b) | Inst::FCmp(_, _, _, a, b) => Operands::Two([*a, *b]),
        Inst::Store(_, a, _, s) | Inst::AtomicStore(_, _, a, s) => Operands::Two([*a, *s]),
        // A zero-byte copy emits neither address. Keep their effects as statements.
        Inst::Copy(_, _, 0) => Operands::Empty,
        Inst::Copy(d, s, _) => Operands::Two([*d, *s]),
        Inst::LoadX(_, _, a, x, _, _) => Operands::Two([*a, *x]),
        Inst::StoreX(_, a, x, _, _, s) => Operands::Three([*a, *x, *s]),
        Inst::Sel(_, c, a, b) => Operands::Three([*b, *a, *c]),
        // The f32 path multiplies in reverse order for NaN propagation.
        Inst::FMulAdd(_, _, false, _, a, b, c) => Operands::Three([*b, *a, *c]),
        Inst::FMulAdd(_, _, true, _, a, b, c) => Operands::Three([*a, *b, *c]),
        Inst::VSplat(_, a) | Inst::VExtract(_, a, _) | Inst::VLoad(_, a, _) | Inst::VAny(_, a) => Operands::One([*a]),
        Inst::VInsert(_, v, _, s) => Operands::Two([*v, *s]),
        Inst::VStore(a, _, s) => Operands::Two([*a, *s]),
        Inst::VLoadX(_, a, x, _, _) => Operands::Two([*a, *x]),
        Inst::VStoreX(a, x, _, _, s) => Operands::Three([*a, *x, *s]),
        Inst::VSel(_, m, a, b) => Operands::Three([*a, *b, *m]),
        Inst::VShuffle(_, a, b, _) => Operands::Two([*a, *b]),
        Inst::VX(op, _, a, b) => match op {
            _ if op.arity() == 1 => Operands::One([*a]),
            _ if vx_native(*op) => Operands::Two([*a, *b]),
            _ => Operands::Empty,
        },
        _ if let Some(CallRef { callee: c, args, .. }) = ops.as_call(i) && !invoke_call => {
            if !direct(c) {
                return Operands::Empty;
            }
            let target = match c {
                Callee::Indirect(x) | Callee::CIndirect(x, _) => Some(x),
                _ => None,
            };
            Operands::list(args, target)
        }
        _ => Operands::Empty,
    }
}

/// The terminator operands an expression tree may supply.
fn term_operands(ops: &OpPool, t: &Term) -> Operands {
    match t {
        Term::Branch(c, ..) | Term::Switch(c, _) => Operands::One([*c]),
        _ if let Some(v) = ops.as_ret(t) => Operands::list(v, None),
        _ => Operands::Empty,
    }
}

/// How far back (instructions) `sink_trees` looks for an operand's definition.
const SINK_WINDOW: usize = 256;

/// Expression-tree scheduling (the stackifier's step before `plan_folds`, as LLVM's
/// WebAssemblyRegStackify): in each block, a value defined once and read once -- by a later
/// instruction of the same block -- moves down to just before its reader's other tree operands,
/// so it is pushed where it is read instead of going through a local. Readers are taken from the
/// block's end, operands in reverse push order (the tree's last operand sits right before its
/// reader). A definition moves past an instruction only when that one writes none of its
/// operands. Only in-bounds loads from immutable data and private slots may pass unrelated
/// stores. Calls, TLS addresses and memory effects never move.
fn sink_trees(body: &mut Cow<'_, Func>, direct: &dyn Fn(Callee) -> bool, compact: bool, ro: Option<crate::passes::RoReader>) {
    let f = body.as_ref();
    let nv = f.vregs.len();
    let mut defs = vec![0u32; nv];
    let mut uses = vec![0u32; nv];
    for p in &f.params {
        defs[p.vreg.0 as usize] += 2;
    }
    for b in &f.blocks {
        for i in b.insts {
            i.for_uses(&f.ops, |v| uses[v.0 as usize] += 1);
            i.defs(&f.ops, |d| defs[d.0 as usize] += 1);
        }
        match &b.term {
            Term::Branch(c, ..) | Term::Switch(c, _) => uses[c.0 as usize] += 1,
            _ if let Some(v) = f.ops.as_ret(&b.term) => v.iter().for_each(|r| uses[r.0 as usize] += 1),
            _ => {}
        }
    }
    // Build these only for functions where an ordinary store actually
    // blocks a scalar load. A symbol address alone says nothing about mutability.
    let slots = std::cell::OnceCell::new();
    let symbols = std::cell::OnceCell::new();
    let blocked = |load: &Inst, effect: &Inst| {
        if !crate::passes::is_mem_effect(effect) { return false; }
        let (Inst::Load(m, _, a, off), Inst::Store(_, dst, ..)) = (load, effect) else { return true };
        if !compact { return true; }
        let size = i64::from(crate::passes::mem_size(*m));
        if !f.slots.is_empty() {
            let sc = slots.get_or_init(|| crate::passes::slot_scan(f));
            let (s, offset) = sc.vs[a.0 as usize];
            if s != NONE {
                let at = offset.saturating_add(i64::from(*off));
                return sc.esc[s as usize] || s == sc.vs[dst.0 as usize].0
                    || at < 0 || at > i64::from(f.slots[s as usize].size) - size;
            }
        }
        let Some(ro) = ro else { return true };
        let sym = symbols.get_or_init(|| {
            let mut addrs = vec![None; nv];
            for i in f.blocks.iter().flat_map(|b| b.insts) {
                if let Inst::Addr(d, s) = *i {
                    if defs[d.0 as usize] == 1 { addrs[d.0 as usize] = Some(s); }
                }
            }
            addrs
        });
        let Some(s) = sym[a.0 as usize] else { return true };
        let Some(off) = s.off.checked_add(i64::from(*off)) else { return true };
        !matches!(ro.read(Sym { off, ..s }, 0), crate::passes::RoRead::Range(n) if n >= size as u64)
    };
    let movable = |i: &Inst| -> Option<bool> {
        // Some(barrier-sensitive): may move; true: not past a memory effect
        match i {
            any_call!() | Inst::TlsAddr(..) | Inst::TlsStatic(..) | Inst::AtomicLoad(..) | Inst::Coverage(_) | Inst::StorageDead(..) => None,
            _ if crate::passes::is_mem_effect(i) => None,
            Inst::Load(..) | Inst::LoadX(..) | Inst::VLoad(..) | Inst::VLoadX(..) | Inst::VGather(..) => Some(true),
            Inst::IBin(IOp::Div | IOp::Rem, ..) | Inst::IBinI(IOp::Div | IOp::Rem, ..) => Some(true),
            _ => Some(false),
        }
    };
    let mut schedules = Vec::new();
    let mut order = Vec::new();
    for bi in 0..f.blocks.len() {
        let blk = f.blocks.at(bi);
        let n = blk.insts.len();
        if n < 2 {
            continue;
        }
        let invoke = matches!(blk.term, Term::Invoke(..));
        order.clear();
        order.extend(0..n);
        let mut moved = false;
        struct S<'a> {
            ops: &'a OpPool,
            insts: &'a [Inst],
            order: &'a mut [usize],
            defs: &'a [u32],
            uses: &'a [u32],
            blocked: &'a dyn Fn(&Inst, &Inst) -> bool,
            n: usize,
            invoke: bool,
            moved: &'a mut bool,
        }
        /// `first`: op is the first value the root statement pushes (the first operand of a
        /// chain of first operands): a value read again later moves right before the statement,
        /// so its `local.set` and this read become one `local.tee`
        fn place(s: &mut S, op: VReg, first: bool, ip: &mut usize, direct: &dyn Fn(Callee) -> bool, movable: &dyn Fn(&Inst) -> Option<bool>) {
            let multi = s.uses[op.0 as usize] > 1;
            if s.defs[op.0 as usize] != 1 || (multi && !first) || *ip == 0 {
                return;
            }
            let lo = ip.saturating_sub(SINK_WINDOW);
            let Some(j) = (lo..*ip).rev().find(|&k| tree_def(s.ops, &s.insts[s.order[k]]) == Some(op)) else { return };
            if j + 1 != *ip {
                let inst = &s.insts[s.order[j]];
                let Some(barrier) = movable(inst) else { return };
                for &k in &s.order[j + 1..*ip] {
                    let x = &s.insts[k];
                    if barrier && (s.blocked)(inst, x) { return; }
                    let mut clash = false;
                    x.defs(s.ops, |d| inst.for_uses(s.ops, |v| clash |= d == v));
                    if multi { x.for_uses(s.ops, |v| clash |= op == v); }
                    if clash { return; }
                }
                s.order[j..*ip].rotate_left(1);
                *s.moved = true;
            }
            // A multi-use value stays a statement, never part of the tree.
            if multi { return; }
            *ip -= 1;
            let at = *ip;
            let sub = push_operands(s.ops, &s.insts[s.order[at]], s.invoke && at + 1 == s.n, direct);
            let mut ip2 = at;
            for (k, o) in sub.iter().enumerate().rev() {
                place(s, *o, first && k == 0, &mut ip2, direct, movable);
            }
            *ip = ip2;
        }
        let mut s = S { ops: &f.ops, insts: blk.insts, order: &mut order, defs: &defs, uses: &uses, blocked: &blocked, n, invoke, moved: &mut moved };
        let mut ip = n;
        if !invoke {
            for (k, op) in term_operands(&f.ops, &blk.term).iter().enumerate().rev() {
                place(&mut s, *op, k == 0, &mut ip, direct, &movable);
            }
        }
        while ip > 0 {
            let c = ip - 1;
            let ops = push_operands(&f.ops, &s.insts[s.order[c]], invoke && c + 1 == n, direct);
            let mut ip2 = c;
            for (k, op) in ops.iter().enumerate().rev() {
                place(&mut s, *op, k == 0, &mut ip2, direct, &movable);
            }
            ip = ip2;
        }
        if moved { schedules.push((bi, std::mem::take(&mut order))); }
    }
    // The slot and symbol scans above see an immutable function. Apply each
    // permutation in place now, taking source positions along for every swap.
    for (bi, mut order) in schedules {
        let mut block = body.to_mut().blocks.at_mut(bi);
        for start in 0..order.len() {
            let mut i = start;
            while order[i] != start {
                let from = std::mem::replace(&mut order[i], i);
                block.swap(i, from);
                i = from;
            }
            order[i] = i;
        }
    }
}

/// The body a function is emitted from: untraced/trap calls end their blocks, vector ops wasm has
/// no instruction for become per-lane scalar code, switches br_table forms.
fn prepare(o: &Options, options: &relax_session::Options, f: &mut Cow<'_, Func>, fn_ix: &FnIx, link: &dyn Link, ro: Option<crate::passes::RoReader>) {
    let native = |op: VX| vx_native(op);
    if let Some(pruned) = prune(o, f, fn_ix, link) { *f = Cow::Owned(pruned); }
    let wide = f.vregs.iter().any(|c| matches!(c.cls(), Cls::V256 | Cls::V512));
    if wide || crate::legal::needed(f, &native, true) || crate::legal::lowers_vmask(f, &|_| false) {
        let g = f.to_mut();
        // the x64 vectoriser's 512-bit vectors as 256-bit halves, masked vector accesses (x64
        // AVX-512's) as per-lane code, and 256-bit vectors as 128-bit halves
        crate::legal::split_v512(g);
        crate::legal::lower_vmask(g, &|_| false);
        crate::legal::split_v256(g);
        crate::legal::legalize(g, &native, true);
    }
    // shipping O1 (`full`: the code outside a wasm export's hot set) keeps sparse chains: their
    // binary search is more compares than the chain
    let switches = if o.compressed_data {
        crate::switch::lower_wasm(options, f)
    } else {
        crate::switch::lower_switches_sized(options, f, crate::switch::MIN_TABLE_CLUSTERS, f.full())
    };
    if let Some(s) = switches { *f = Cow::Owned(s.0); }
    if o.sink {
        sink_trees(f, &|c| direct_callee(c, fn_ix, link), o.compressed_data, ro);
    }
}

/// A function's wasm signature facts: per parameter its narrow kind (0: i64; KZ: an i32 the
/// value zero-extends from; KL: an i32 of the low half, all the body reads), and its single
/// integer result's (0: i64, KZ / KS: an i32 that extends to the value,
/// KL: every caller reads at most its low half).
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
struct Sig {
    params: Vec<u8>,
    ret: Vec<u8>,
}

fn func_type_sig(f: &Func, sig: &Sig) -> Result<FnType, String> {
    let mut t = func_type(f)?;
    for (k, p) in t.params.iter_mut().enumerate() {
        if sig.params.get(k).is_some_and(|x| *x != 0) {
            *p = Val::I32;
        }
    }
    for (r, k) in t.results.iter_mut().zip(&sig.ret) {
        if *k != 0 {
            *r = Val::I32;
        }
    }
    Ok(t)
}

fn lower_func(o: &Options, f: &Func, me: usize, fn_ix: &FnIx, funcs: &[(u32, &Func)], sigs: &[Sig], link: &dyn Link, sh: &mut Shared) -> Result<Body, String> {
    let ft = func_type_sig(f, &sigs[me])?;
    let ty = sh.ty(ft.clone());
    let cfg = analyse(f);
    let nv = f.vregs.len();
    let mut fx = Fx {
        o,
        f,
        fn_ix,
        funcs,
        link,
        sh,
        out: Vec::with_capacity(64),
        fix: Vec::new(),
        dispatch: !cfg.reducible,
        cfg,
        ctx: Vec::new(),
        loc: vec![NONE; nv],
        folded: Vec::new(),
        fold_def: vec![(NONE, NONE); nv],
        uses: vec![0; nv],
        slot_at: Vec::new(),
        frame: 0,
        publish_sp: false,
        fp: NONE,
        tmp64: NONE,
        lbl: NONE,
        exit: false,
        exit_vals: false,
        last_br0: usize::MAX,
        last_br: (usize::MAX, usize::MAX, 0),
        branches: 0,
        deref: vec![0; nv],
        slot_addr: {
            let mut n = vec![0u32; f.vregs.len()];
            let mut sa = vec![None; f.vregs.len()];
            for p in &f.params { n[p.vreg.0 as usize] += 1; }
            for b in &f.blocks {
                for i in b.insts {
                    i.defs(&f.ops, |d| n[d.0 as usize] += 1);
                    if let Inst::SlotAddr(d, sl) = i { sa[d.0 as usize] = Some(*sl); }
                }
            }
            sa.iter().zip(&n).map(|(s, n)| if *n == 1 { *s } else { None }).collect()
        },
        last_transfer: usize::MAX,
        last_ret: usize::MAX,
        last_set: (usize::MAX, 0, 0, 0),
        sp0: NONE,
        nk: Vec::new(),
        sigs,
        me,
        small5: Vec::new(),
        ctx_bytes: ctx_bytes_on().then(FxHashMap::default),
        ctx_claimed: 0,
    };
    fx.check()?;
    {
        let mut sm = vec![true; nv];
        let mut seen = vec![false; nv];
        for p in &f.params {
            sm[p.vreg.0 as usize] = false;
        }
        for b in &f.blocks {
            for i in b.insts {
                let ok = matches!(i, Inst::IBinI(IOp::And, _, _, _, m) if (0..32).contains(m)) || matches!(i, Inst::Iconst(_, k) if (0..32).contains(k));
                i.defs(&f.ops, |d| {
                    seen[d.0 as usize] = true;
                    sm[d.0 as usize] &= ok;
                });
            }
        }
        fx.small5 = (0..nv).map(|v| sm[v] && seen[v]).collect();
    }
    {
        let csig = |id: u32| fn_ix.get(id).map(|u| &sigs[u as usize]);
        fx.nk = narrow_kinds(f, o, link, &sigs[me].params, &sigs[me].ret, &csig);
    }
    for (k, p) in f.params.iter().enumerate() {
        if fx.nk[p.vreg.0 as usize] != sigs[me].params[k] {
            return Err(format!("parameter {} narrowed to {} in the body, {} in the signature", k, fx.nk[p.vreg.0 as usize], sigs[me].params[k]));
        }
    }
    // the frame first: rematerialising a slot address prices its offset (plan_remat)
    // (a slot aligned above 16: the frame pointer is aligned to the largest such alignment, the
    // caller's stack pointer kept in a local to restore it, and the frame a multiple of it)
    let min_share = if o.compressed_data && o.compact_frames { 32 } else { crate::frame::SLOT_SHARE_MIN_BYTES };
    let (mut slot_at, end, over) = crate::frame::slot_layout_min(f, 0, true, false, min_share);
    let realign = over.iter().copied().max().unwrap_or(0) as i64;
    let to = realign.max(16);
    let frame = ((end + to - 1) / to * to) as u32;
    // A slot at offset zero needs just local.get fp even as a call argument.
    // Slide the entire layout together to preserve sharing and relative offsets.
    if o.compact_frames && end < frame as i64 {
        let align = f.slots.iter().map(|s| s.align()).max().unwrap_or(1).max(1) as i64;
        let shift = (frame as i64 - end) / align * align;
        for at in &mut slot_at { *at += shift; }
    }
    fx.slot_at = slot_at;
    fx.frame = frame;
    fx.plan_folds();
    let has_invoke = fx.cfg.rpo.iter().any(|&b| matches!(f.blocks[b as usize].term, Term::Invoke(..)));
    // A leaf's shadow frame is private. Only a call (including an import)
    // can start another frame before this one returns.
    fx.publish_sp = frame > 0 && (!o.compact_frames || fx.cfg.rpo.iter().any(|&b|
        f.blocks.insts(b as usize).iter().any(|i| matches!(i, any_call!()))));
    let n_ret = fx.cfg.rpo.iter().filter(|b| matches!(f.blocks[**b as usize].term, any_ret!())).count();
    let want_sp0 = fx.publish_sp && (o.compact_frames && n_ret == 1 || o.sp0 && n_ret >= 2 || realign > 0);
    let locals = fx.colour(frame > 0 || has_invoke, want_sp0)?;
    // locals declaration
    let mut body = Vec::new();
    let mut runs: Vec<(u32, Val)> = Vec::new();
    for v in &locals {
        match runs.last_mut() {
            Some((n, t)) if t == v => *n += 1,
            _ => runs.push((1, *v)),
        }
    }
    uleb(&mut body, runs.len() as u64);
    for (n, t) in &runs {
        uleb(&mut body, *n as u64);
        body.push(*t as u8);
    }
    let hdr = body.len() as u32;
    // prologue
    if frame > 0 {
        fx.out.extend_from_slice(&[GGET, 0]);
        if fx.sp0 != NONE {
            fx.out.push(LTEE);
            let l = fx.sp0;
            uleb(&mut fx.out, l as u64);
        }
        fx.aconst(frame as i64);
        fx.a_op(I32_SUB, I64_SUB);
        if realign > 0 {
            fx.aconst(-realign);
            fx.a_op(I32_AND, I64_AND);
        }
        fx.op(if fx.publish_sp { LTEE } else { LSET });
        fx.u(fx.fp as u64);
        if fx.publish_sp { fx.out.extend_from_slice(&[GSET, 0]); }
    } else if has_invoke {
        fx.out.extend_from_slice(&[GGET, 0, LSET]);
        let fp = fx.fp;
        uleb(&mut fx.out, fp as u64);
    }
    // Share the restore across returns. A multi-result block takes a signed
    // type index, resolved after the module orders its signatures.
    fx.exit = fx.publish_sp && fx.sp0 == NONE && n_ret >= 2 && (o.compressed_data || ft.results.len() <= 1);
    if fx.exit {
        fx.exit_vals = !ft.results.is_empty();
        fx.op(BLOCK);
        if ft.results.len() > 1 {
            let ty = fx.sh.ty(FnType { params: Vec::new(), results: ft.results.clone() });
            fx.fix.push((fx.out.len() as u32, Fix::BlockType(ty)));
        } else {
            fx.op(ft.results.first().map_or(0x40, |v| *v as u8));
        }
        fx.ctx.push(Ctx::Exit);
    }
    if fx.dispatch {
        fx.emit_dispatch()?;
    } else {
        fx.do_tree(0)?;
    }
    if !ft.results.is_empty() && fx.last_transfer != fx.out.len() {
        fx.out.push(0x00);
    }
    if fx.exit {
        // the last return's branch is the fallthrough
        if fx.last_br0 == fx.out.len() {
            fx.out.truncate(fx.out.len() - 2);
        }
        fx.ctx.pop();
        fx.op(END);
        fx.restore_sp();
    }
    // a trailing `return` is the function's end
    if fx.last_ret == fx.out.len() && fx.ctx.is_empty() {
        fx.out.pop();
    }
    fx.out.push(END);
    body.extend_from_slice(&fx.out);
    let fix = fx.fix.iter().map(|(p, x)| (p + hdr, *x)).collect();
    let mut ctx: Vec<(u64, i64)> = fx.ctx_bytes.take().map_or_else(Vec::new, |m| m.into_iter().collect());
    ctx.sort();
    Ok(Body { bytes: body, fix, ty, ctx })
}

/// A call that never returns here (untraced, or bound to a trap) ends its block; with
/// `panic_abort` an invoke is a plain call and a resume traps. None: nothing to change.
fn prune(o: &Options, f: &Func, fn_ix: &FnIx, link: &dyn Link) -> Option<Func> {
    let traps = |i: &Inst| match i {
        _ if let Some(CallRef { callee: Callee::Fn(id) | Callee::CFn(id, _), .. }) = f.ops.as_call(i) => !fn_ix.contains(id),
        _ if let Some(CallRef { callee: Callee::Host(s) | Callee::CHost(s, _), .. }) = f.ops.as_call(i) => link.host(s.id) == HostBind::Trap,
        _ => false,
    };
    let cut = |b: BlockRef| b.insts.iter().position(|i| traps(i)).map(|k| k + 1 < b.insts.len() || !matches!(b.term, Term::Unreachable)).unwrap_or(false);
    let abort = |b: BlockRef| o.panic_abort && matches!(b.term, Term::Invoke(..) | Term::Resume);
    if !f.blocks.iter().any(|b| cut(b) || abort(b)) {
        return None;
    }
    let mut g = f.clone();
    for bi in 0..g.blocks.len() {
        let mut b = g.blocks.at_mut(bi);
        if let Some(k) = b.insts().iter().position(|i| traps(i)) {
            b.truncate(k + 1);
            b.term = Term::Unreachable;
        }
        if o.panic_abort {
            match b.term {
                Term::Invoke(n, _) => b.term = Term::Jump(n),
                Term::Resume => b.term = Term::Unreachable,
                _ => {}
            }
        }
    }
    Some(g)
}

/// Lane-typed vector ops with a SIMD128 instruction here.
fn vx_native(op: VX) -> bool {
    matches!(op, VX::Splat(_) | VX::Extract(..) | VX::Insert(..) | VX::FromLo64 | VX::ZipLo(_) | VX::ZipHi(_)) || simd_op(op).is_some()
}

fn simd_op(op: VX) -> Option<u32> {
    use VW::*;
    // The integer arithmetic groups are spaced 32 subopcodes apart.
    let group = |w| match w { B => 0, H => 32, S => 64, D => 96 };
    Some(match op {
        VX::Abs(w) => 96 + group(w),
        VX::Neg(w) => 97 + group(w),
        VX::MoveMaskB => 100,
        VX::MoveMask(w) => 100 + group(w),
        // Wasm reduces counts modulo lane width. Leave larger shifts to
        // legalization for RIR's zero or sign fill.
        VX::ShlI(w, n) if u32::from(n) < w.bits() => 107 + group(w),
        VX::ShrSI(w, n) if u32::from(n) < w.bits() => 108 + group(w),
        VX::ShrUI(w, n) if u32::from(n) < w.bits() => 109 + group(w),
        VX::Add(w) => 110 + group(w),
        VX::Sub(w) => 113 + group(w),
        VX::MulLo(w @ (H | S | D)) => 117 + group(w),
        VX::AddSatS(w @ (B | H)) => 111 + group(w),
        VX::AddSatU(w @ (B | H)) => 112 + group(w),
        VX::SubSatS(w @ (B | H)) => 114 + group(w),
        VX::SubSatU(w @ (B | H)) => 115 + group(w),
        VX::AvgU(w @ (B | H)) => 123 + group(w),
        VX::MinS(w @ (B | H | S)) => 118 + group(w),
        VX::MinU(w @ (B | H | S)) => 119 + group(w),
        VX::MaxS(w @ (B | H | S)) => 120 + group(w),
        VX::MaxU(w @ (B | H | S)) => 121 + group(w),
        VX::WidenLoS(w @ (B | H | S)) => 135 + group(w),
        VX::WidenHiS(w @ (B | H | S)) => 136 + group(w),
        VX::WidenLoU(w @ (B | H | S)) => 137 + group(w),
        VX::WidenHiU(w @ (B | H | S)) => 138 + group(w),
        VX::PairAddLongU(B) => 125,
        VX::PairAddLongU(H) => 127,
        VX::MaddH => 186,
        VX::PackSsH => 101,
        VX::PackUsH => 102,
        VX::PackSsS => 133,
        VX::PackUsS => 134,
        // The comparison order matches the scalar opcodes, except i64x2
        // has no unsigned ordering and uses the six-condition order.
        VX::CmpEq(w) => return simd_op(VX::ICmp(Cond::Eq, w)),
        VX::CmpGtS(w) => return simd_op(VX::ICmp(Cond::Gt, w)),
        VX::UCmp(Cond::Lt | Cond::Gt | Cond::Le | Cond::Ge, D) => return None,
        VX::ICmp(c, D) | VX::UCmp(c, D) => 214 + u32::from(fcmp_op(c, false) - 0x5b),
        VX::ICmp(c, w) | VX::UCmp(c, w) => {
            let base = match w { B => 35, H => 45, S => 55, D => unreachable!() };
            base + u32::from(icmp_op(c, matches!(op, VX::ICmp(..))) - 0x51)
        }
        VX::FCmp(c, w @ (S | D)) => 65 + u32::from(fcmp_op(c, w == D) - 0x5b),
        VX::And => 78,
        VX::AndNot => 79,
        VX::Or => 80,
        VX::Xor => 81,
        VX::FAbs(S) => 224,
        VX::FNeg(S) => 225,
        VX::FSqrt(S, NanBits::Host) => 227,
        VX::FAdd(S, _) => 228,
        VX::FSub(S, _) => 229,
        VX::FMul(S, _) => 230,
        VX::FDiv(S, _) => 231,
        VX::FAbs(D) => 236,
        VX::FNeg(D) => 237,
        VX::FSqrt(D, NanBits::Host) => 239,
        VX::FAdd(D, _) => 240,
        VX::FSub(D, _) => 241,
        VX::FMul(D, _) => 242,
        VX::FDiv(D, _) => 243,
        VX::FToI(S) => 248,
        VX::IToF(S) => 250,
        _ => return None,
    })
}

/// i32 load of an n-byte integer (n <= 4): (opcode, alignment exponent)
fn load32_op(n: u8, signed: bool) -> (u8, u32) {
    match (n, signed) {
        (1, true) => (0x2C, 0),
        (1, false) => (0x2D, 0),
        (2, true) => (0x2E, 1),
        (2, false) => (0x2F, 1),
        _ => (0x28, 2),
    }
}

fn icmp_op(c: Cond, signed: bool) -> u8 {
    match (c, signed) {
        (Cond::Eq, _) => 0x51,
        (Cond::Ne, _) => 0x52,
        (Cond::Lt, true) => 0x53,
        (Cond::Lt, false) => 0x54,
        (Cond::Gt, true) => 0x55,
        (Cond::Gt, false) => 0x56,
        (Cond::Le, true) => 0x57,
        (Cond::Le, false) => 0x58,
        (Cond::Ge, true) => 0x59,
        (Cond::Ge, false) => 0x5A,
    }
}

fn fcmp_op(c: Cond, d64: bool) -> u8 {
    let b = match c {
        Cond::Eq => 0,
        Cond::Ne => 1,
        Cond::Lt => 2,
        Cond::Gt => 3,
        Cond::Le => 4,
        Cond::Ge => 5,
    };
    if d64 { 0x61 + b } else { 0x5B + b }
}

/// The single vreg an instruction defines when it may be an expression-tree node.
fn tree_def(ops: &OpPool, i: &Inst) -> Option<VReg> {
    match i {
        Inst::Iconst(d, _) | Inst::Fconst(d, _, _) | Inst::Mov(d, _) | Inst::IBin(_, _, d, _, _) | Inst::IBinI(_, _, d, _, _) | Inst::INeg(_, d, _) | Inst::INot(_, d, _) | Inst::IBit(_, d, _) | Inst::ICmp(_, _, d, _, _) | Inst::ICmpI(_, _, d, _, _) => Some(*d),
        Inst::FBin(_, _, d, _, _) | Inst::FUnary(_, _, d, _) | Inst::FCmp(_, _, d, _, _) | Inst::Conv(_, d, _) | Inst::Load(_, d, _, _) | Inst::LoadX(_, d, _, _, _, _) | Inst::SlotAddr(d, _) | Inst::Addr(d, _) | Inst::FnAddr(d, _) | Inst::TlsAddr(d, _) | Inst::TlsStatic(d, _) => Some(*d),
        Inst::Sel(d, _, _, _) | Inst::FMulAdd(_, _, _, d, _, _, _) | Inst::AtomicLoad(_, _, d, _) => Some(*d),
        Inst::VConst(d, _) | Inst::VSplat(d, _) | Inst::VExtract(d, _, _) | Inst::VInsert(d, _, _, _) | Inst::VLoad(d, _, _) | Inst::VLoadX(d, _, _, _, _) | Inst::VAny(d, _) | Inst::VSel(d, _, _, _) | Inst::VShuffle(d, _, _, _) => Some(*d),
        Inst::VX(op, d, _, _) if vx_native(*op) => Some(*d),
        _ if let Some(CallRef { rets: r, .. }) = ops.as_call(i) && r.len() == 1 => Some(r[0]),
        _ => None,
    }
}

fn pure(i: &Inst) -> bool {
    !matches!(i, any_call!() | Inst::Load(..) | Inst::LoadX(..) | Inst::AtomicLoad(..) | Inst::VLoad(..) | Inst::VLoadX(..)
        | Inst::IBin(IOp::Div | IOp::Rem, ..) | Inst::IBinI(IOp::Div | IOp::Rem, ..))
}

impl<'a> Fx<'a> {
    fn check(&self) -> Result<(), String> {
        for c in &self.f.vregs {
            val_of(c.cls())?;
        }
        Ok(())
    }

    /// Operands in wasm push order, for the ones an expression tree may supply.
    fn push_order(&self, b: u32, i: &Inst, last: bool) -> Operands {
        let invoke_call = last && matches!(self.f.blocks[b as usize].term, Term::Invoke(..));
        push_operands(&self.f.ops, i, invoke_call, &|c| direct_callee(c, self.fn_ix, self.link))
    }

    fn plan_folds(&mut self) {
        let f = self.f;
        let nv = f.vregs.len();
        let mut defs = vec![0u32; nv];
        for p in &f.params {
            defs[p.vreg.0 as usize] += 2;
        }
        for &b in &self.cfg.rpo {
            let blk = f.blocks.at(b as usize);
            for i in blk.insts {
                i.defs(&f.ops, |d| defs[d.0 as usize] += 1);
                i.for_uses(&f.ops, |v| self.uses[v.0 as usize] += 1);
            }
            match &blk.term {
                Term::Branch(c, ..) | Term::Switch(c, _) => self.uses[c.0 as usize] += 1,
                _ if let Some(v) = f.ops.as_ret(&blk.term) => v.iter().for_each(|r| self.uses[r.0 as usize] += 1),
                _ => {}
            }
        }
        self.folded = f.blocks.iter().map(|b| vec![false; b.insts.len()]).collect();
        for (p, bytes) in f.derefs() {
            if defs[p.0 as usize] == 2 && f.params.iter().any(|x| x.vreg == p) {
                self.deref[p.0 as usize] = bytes;
            }
        }
        for (i, slot) in self.slot_addr.iter().enumerate() {
            if let Some(slot) = slot { self.deref[i] = f.slots[*slot as usize].size; }
        }
        if self.o.compressed_data && self.o.fold_offsets {
            // A non-negative displacement within one allocation leaves a
            // contiguous suffix. Narrower arithmetic could wrap inside it.
            for &b in &self.cfg.rpo {
                for i in f.blocks.insts(b as usize) {
                    let (d, a, k) = match *i {
                        Inst::Mov(d, a) => (d, a, 0),
                        Inst::IBinI(IOp::Add, ty, d, a, k) if ty.bits == 64 || !self.o.memory64 && ty.bits == 32 => (d, a, k),
                        _ => continue,
                    };
                    let bytes = self.deref[a.0 as usize];
                    if defs[d.0 as usize] == 1 && (0..i64::from(bytes)).contains(&k) {
                        self.deref[d.0 as usize] = bytes - k as u32;
                    }
                }
            }
        }
        // Discard dead arithmetic before folding. A call or trapping load
        // feeding a discarded expression must still execute at its own site.
        for &b in self.cfg.rpo.iter().rev() {
            for (i, inst) in f.blocks.insts(b as usize).iter().enumerate().rev() {
                let discard = match *inst {
                    // Colouring can place the last read of one slot and the
                    // first write of another at the same physical address.
                    Inst::Copy(dst, src, n) => n == 0 || dst == src
                        || self.slot_addr[dst.0 as usize].zip(self.slot_addr[src.0 as usize])
                            .is_some_and(|(d, s)| self.slot_off(d) == self.slot_off(s)
                                && n <= f.slots[d as usize].size && n <= f.slots[s as usize].size),
                    _ => tree_def(&f.ops, inst).is_some_and(|d| self.uses[d.0 as usize] == 0) && pure(inst),
                };
                if discard {
                    self.folded[b as usize][i] = true;
                    inst.for_uses(&f.ops, |v| self.uses[v.0 as usize] -= 1);
                }
            }
        }
        // Schedule rematerialization first. A constant or frame address
        // between a definition and its reader no longer breaks the tree.
        if self.o.remat || self.o.remat_slots {
            self.plan_remat(&defs);
        }
        for bi in 0..self.cfg.rpo.len() {
            let b = self.cfg.rpo[bi];
            let blk = f.blocks.at(b as usize);
            let n = blk.insts.len();
            let mut cur = n as isize - 1;
            // the terminator is the last root
            let ops = term_operands(&f.ops, &blk.term);
            if !matches!(blk.term, Term::Invoke(..)) {
                self.fold_ops(b, &ops, &mut cur, &defs);
            }
            while cur >= 0 {
                let i = cur as usize;
                cur -= 1;
                if self.folded[b as usize][i] { continue; }
                let ops = self.push_order(b, &blk.insts[i], i + 1 == n);
                self.fold_ops(b, &ops, &mut cur, &defs);
            }
        }
    }

    /// Single-definition values cheaper to recompute at each use than to keep in a local.
    fn plan_remat(&mut self, defs: &[u32]) {
        let f = self.f;
        // uses as a memory base (an address operand folds the frame offset into the access)
        let mut base_uses = vec![0u32; f.vregs.len()];
        for &b in &self.cfg.rpo {
            for i in f.blocks.insts(b as usize) {
                match i {
                    Inst::Load(_, _, a, _) | Inst::Store(_, a, _, _) | Inst::VLoad(_, a, _) | Inst::VStore(a, _, _) | Inst::LoadX(_, _, a, _, _, _) | Inst::StoreX(_, a, _, _, _, _) => base_uses[a.0 as usize] += 1,
                    _ => {}
                }
            }
        }
        let cheap = |d: VReg, k: i64| self.uses[d.0 as usize] == 1 || (-8192..8192).contains(&k);
        for &b in &self.cfg.rpo {
            for (i, x) in f.blocks.insts(b as usize).iter().enumerate() {
                if self.folded[b as usize][i] {
                    continue;
                }
                let d = match x {
                    Inst::Iconst(d, k) if self.o.remat && cheap(*d, *k) => *d,
                    Inst::Fconst(d, ..) | Inst::VConst(d, _) if self.o.remat && self.uses[d.0 as usize] == 1 => *d,
                    Inst::TlsAddr(..) | Inst::TlsStatic(..) if self.shared() => continue,
                    Inst::Addr(d, s) | Inst::TlsAddr(d, s) | Inst::TlsStatic(d, s) if self.o.remat && cheap(*d, self.sym_val(*s)) => *d,
                    // a frame address (merge_slot_addr_defs puts one definition at the entry, for
                    // the native allocators to rematerialise): recomputed at each use when that is
                    // no bigger than a local -- at a memory access it is the frame pointer and the
                    // access's offset, elsewhere `fp + offset`, against its definition, local.set
                    // and a local.get per use
                    Inst::SlotAddr(d, sl) if self.o.remat_slots && defs[d.0 as usize] == 1 => {
                        let so = self.slot_off(*sl);
                        let add = if so == 0 { 0 } else { 1 + sleb_len(so) };
                        let (uses, base) = (self.uses[d.0 as usize] as i64, base_uses[d.0 as usize] as i64);
                        let local = 2 + add + 2 + 2 * uses;
                        let remat = 2 * uses + (uses - base) * add;
                        if remat > local {
                            continue;
                        }
                        *d
                    }
                    _ => continue,
                };
                if defs[d.0 as usize] != 1 {
                    continue;
                }
                self.folded[b as usize][i] = true;
                self.fold_def[d.0 as usize] = (b, i as u32);
            }
        }
    }

    fn fold_ops(&mut self, b: u32, ops: &[VReg], cur: &mut isize, defs: &[u32]) {
        let blk = self.f.blocks.at(b as usize);
        let n = blk.insts.len();
        for op in ops.iter().rev() {
            while *cur >= 0 && self.folded[b as usize][*cur as usize] { *cur -= 1; }
            if *cur < 0 {
                return;
            }
            let j = *cur as usize;
            let p = &blk.insts[j];
            let ok = tree_def(&self.f.ops, p) == Some(*op) && self.uses[op.0 as usize] == 1 && defs[op.0 as usize] == 1 && !(j + 1 == n && matches!(blk.term, Term::Invoke(..)));
            if !ok {
                // a later operand read from a local: earlier ones may still be trees
                continue;
            }
            self.folded[b as usize][j] = true;
            self.fold_def[op.0 as usize] = (b, j as u32);
            *cur -= 1;
            let sub = self.push_order(b, p, false);
            self.fold_ops(b, &sub, cur, defs);
        }
    }

    /// Liveness, interference and greedy colouring: a local per non-folded vreg; returns the
    /// declared (non-param) locals' types in index order.
    fn colour(&mut self, want_fp: bool, want_sp0: bool) -> Result<Vec<Val>, String> {
        let f = self.f;
        let nv = f.vregs.len();
        // A folded result lives on the operand stack, never across blocks.
        // Number only local candidates in the per-block liveness sets.
        let mut regs = Vec::new();
        let mut bit = vec![NONE; nv];
        for (i, &(b, _)) in self.fold_def.iter().enumerate() {
            if b == NONE {
                bit[i] = regs.len() as u32;
                regs.push(i as u32);
            }
        }
        let words = regs.len().div_ceil(64);
        let len = words * f.blocks.len();
        let row = |b: u32| b as usize * words..(b as usize + 1) * words;
        let set = |bs: &mut [u64], v: u32| bs[v as usize / 64] |= 1 << (v % 64);
        let term_uses = |b: u32| -> &[VReg] {
            match &f.blocks[b as usize].term {
                Term::Branch(c, ..) | Term::Switch(c, _) => std::slice::from_ref(c),
                _ if let Some(v) = f.ops.as_ret(&f.blocks[b as usize].term) => v,
                _ => &[],
            }
        };
        let mut gen = vec![0u64; len];
        let mut kill = vec![0u64; len];
        for &b in &self.cfg.rpo {
            let (g, k) = (&mut gen[row(b)], &mut kill[row(b)]);
            let mut read = |u: VReg, k: &[u64]| {
                let v = bit[u.0 as usize];
                if v != NONE && k[v as usize / 64] >> (v % 64) & 1 == 0 {
                    set(g, v);
                }
            };
            for i in f.blocks.insts(b as usize) {
                i.for_uses(&f.ops, |u| read(u, k));
                i.for_defs(&f.ops, |d| {
                    let v = bit[d.0 as usize];
                    if v != NONE { set(k, v); }
                });
            }
            for &u in term_uses(b) { read(u, k); }
        }
        let mut live_in = vec![0u64; len];
        let mut live = vec![0u64; words];
        let live_out = |b: u32, live_in: &[u64], live: &mut [u64]| {
            live.fill(0);
            for s in f.blocks[b as usize].term.succs(&f.ops) {
                for (word, &incoming) in live.iter_mut().zip(&live_in[row(s)]) {
                    *word |= incoming;
                }
            }
        };
        loop {
            let mut changed = false;
            for &b in self.cfg.rpo.iter().rev() {
                live_out(b, &live_in, &mut live);
                for (i, &out) in row(b).zip(&live) {
                    let incoming = gen[i] | (out & !kill[i]);
                    changed |= incoming != live_in[i];
                    live_in[i] = incoming;
                }
            }
            if !changed { break; }
        }
        drop(gen);
        drop(kill);
        // interference
        let mut adj: Vec<Vec<u32>> = vec![Vec::new(); nv];
        let mut pref: Vec<Vec<u32>> = vec![Vec::new(); nv];
        let mut ucount = vec![0u32; nv];
        let nk = &self.nk;
        let vty = |v: usize| -> Result<Val, String> { if nk[v] != 0 { Ok(Val::I32) } else { val_of(f.vregs[v].cls()) } };
        let add_edge = |adj: &mut Vec<Vec<u32>>, a: u32, b: u32| {
            if a != b && f.vregs[a as usize].cls() == f.vregs[b as usize].cls() && (nk[a as usize] != 0) == (nk[b as usize] != 0) {
                adj[a as usize].push(b);
                adj[b as usize].push(a);
            }
        };
        let interfere = |adj: &mut Vec<Vec<u32>>, d: VReg, live: &[u64], omit: Option<VReg>| {
            for (w, &word) in live.iter().enumerate() {
                let mut x = word;
                while x != 0 {
                    let v = regs[w * 64 + x.trailing_zeros() as usize];
                    x &= x - 1;
                    if Some(VReg(v)) != omit { add_edge(adj, d.0, v); }
                }
            }
        };
        for &b in &self.cfg.rpo {
            live_out(b, &live_in, &mut live);
            let read = |u: VReg, live: &mut [u64], ucount: &mut [u32]| {
                let v = bit[u.0 as usize];
                if v != NONE {
                    set(live, v);
                    ucount[u.0 as usize] += 1;
                }
            };
            for &u in term_uses(b) { read(u, &mut live, &mut ucount); }
            for i in f.blocks.insts(b as usize).iter().rev() {
                let mov_src = if let Inst::Mov(_, a) = i { Some(*a) } else { None };
                i.for_defs(&f.ops, |d| {
                    if bit[d.0 as usize] == NONE { return; }
                    ucount[d.0 as usize] += 1;
                    interfere(&mut adj, d, &live, mov_src);
                    // Results defined together interfere.
                    i.for_defs(&f.ops, |other| {
                        if other.0 > d.0 && bit[other.0 as usize] != NONE {
                            add_edge(&mut adj, d.0, other.0);
                        }
                    });
                });
                i.for_defs(&f.ops, |d| {
                    let v = bit[d.0 as usize];
                    if v != NONE { live[v as usize / 64] &= !(1 << (v % 64)); }
                });
                if let Inst::Mov(d, s) = i {
                    if bit[d.0 as usize] != NONE && bit[s.0 as usize] != NONE {
                        pref[d.0 as usize].push(s.0);
                        pref[s.0 as usize].push(d.0);
                    }
                }
                i.for_uses(&f.ops, |u| read(u, &mut live, &mut ucount));
            }
        }
        // Parameters own distinct locals and interfere with everything live at entry.
        for &p in &f.params {
            interfere(&mut adj, p.vreg, &live_in[row(0)], None);
        }
        // colours: params are colours 0..np (their own types)
        let np = f.params.len();
        let mut colour = vec![NONE; nv];
        let mut ctype: Vec<Val> = Vec::new();
        let mut cuse: Vec<u64> = Vec::new();
        for (k, p) in f.params.iter().enumerate() {
            if colour[p.vreg.0 as usize] != NONE {
                return Err("a vreg is two parameters".into());
            }
            colour[p.vreg.0 as usize] = k as u32;
            ctype.push(vty(p.vreg.0 as usize)?);
            cuse.push(ucount[p.vreg.0 as usize] as u64);
        }
        let mut order: Vec<u32> = regs.into_iter().filter(|v| ucount[*v as usize] != 0 && colour[*v as usize] == NONE
            && (!self.o.compact_locals || self.uses[*v as usize] != 0)).collect();
        order.sort_unstable_by(|a, b| ucount[*b as usize].cmp(&ucount[*a as usize]).then(a.cmp(b)));
        let mut busy: Vec<bool> = Vec::new();
        for v in order {
            let t = vty(v as usize)?;
            busy.clear();
            busy.resize(ctype.len(), false);
            for n in &adj[v as usize] {
                let c = colour[*n as usize];
                if c != NONE {
                    busy[c as usize] = true;
                }
            }
            let mut pick = NONE;
            for p in &pref[v as usize] {
                let c = colour[*p as usize];
                if c != NONE && !busy[c as usize] && ctype[c as usize] == t {
                    pick = c;
                    break;
                }
            }
            if pick == NONE {
                pick = (0..ctype.len() as u32).find(|c| !busy[*c as usize] && ctype[*c as usize] == t).unwrap_or(NONE);
            }
            if pick == NONE {
                pick = ctype.len() as u32;
                ctype.push(t);
                cuse.push(0);
            }
            colour[v as usize] = pick;
            cuse[pick as usize] += ucount[v as usize] as u64;
        }
        // extra locals
        let extra = |ty: Val, uses: u64, ctype: &mut Vec<Val>, cuse: &mut Vec<u64>| -> u32 {
            ctype.push(ty);
            cuse.push(uses);
            ctype.len() as u32 - 1
        };
        let aty = if self.o.memory64 { Val::I64 } else { Val::I32 };
        let fpc = if want_fp { extra(aty, 1 << 20, &mut ctype, &mut cuse) } else { NONE };
        let sp0c = if want_sp0 { extra(aty, 1 << 19, &mut ctype, &mut cuse) } else { NONE };
        let needs_tmp = self.cfg.rpo.iter().any(|&b| {
            let block = f.blocks.at(b as usize);
            let switch = match &block.term {
                Term::Switch(v, tab) => {
                    let tab = f.ops.switch(*tab);
                    self.narrow_switch(*v, tab).is_none() && self.switch_temp(*v, tab)
                }
                _ => false,
            };
            switch || block.insts.iter().any(|i| match i {
                Inst::AtomicRmw(op, ..) if self.shared() => cas_loop(*op),
                Inst::AtomicRmw(..) | Inst::AtomicCas(..) => !self.shared(),
                _ => false,
            })
        });
        let tmpc = if needs_tmp { extra(Val::I64, 1, &mut ctype, &mut cuse) } else { NONE };
        let lblc = if self.dispatch { extra(Val::I32, 1 << 10, &mut ctype, &mut cuse) } else { NONE };
        // final indices: params keep 0..np; the rest grouped by type, groups and members by use
        let nc = ctype.len();
        let mut rest: Vec<u32> = (np as u32..nc as u32).collect();
        let group = |v: Val| Val::I32 as usize - v as usize;
        let mut gmax = [0; Val::I32 as usize - Val::V128 as usize + 1];
        for c in &rest {
            let e = &mut gmax[group(ctype[*c as usize])];
            *e = (*e).max(cuse[*c as usize]);
        }
        let by_type = |a: &u32, b: &u32| {
            let (ta, tb) = (ctype[*a as usize], ctype[*b as usize]);
            gmax[group(tb)].cmp(&gmax[group(ta)]).then(ta.cmp(&tb)).then(cuse[*b as usize].cmp(&cuse[*a as usize])).then(a.cmp(b))
        };
        if self.o.compact_locals {
            sort_by_leb_width(&mut rest, np, |v| cuse[*v as usize], by_type);
        } else {
            rest.sort_by(by_type);
        }
        let mut cmap = vec![0u32; nc];
        for c in 0..np {
            cmap[c] = c as u32;
        }
        for (k, c) in rest.iter().enumerate() {
            cmap[*c as usize] = (np + k) as u32;
        }
        for v in 0..nv {
            if colour[v] != NONE {
                self.loc[v] = cmap[colour[v] as usize];
            }
        }
        self.fp = if fpc != NONE { cmap[fpc as usize] } else { NONE };
        self.sp0 = if sp0c != NONE { cmap[sp0c as usize] } else { NONE };
        self.tmp64 = if tmpc != NONE { cmap[tmpc as usize] } else { NONE };
        self.lbl = if lblc != NONE { cmap[lblc as usize] } else { NONE };
        Ok(rest.iter().map(|c| ctype[*c as usize]).collect())
    }

    // ---- small emitters

    fn op(&mut self, b: u8) {
        self.out.push(b);
    }
    fn u(&mut self, v: u64) {
        uleb(&mut self.out, v);
    }
    fn fc(&mut self, sub: u32) {
        self.out.push(0xFC);
        uleb(&mut self.out, sub as u64);
    }
    /// A threads-proposal op (all of them one-byte LEBs).
    fn atomic(&mut self, sub: u8) {
        self.out.push(0xFE);
        self.out.push(sub);
    }
    /// A shared memory: threads, atomic accesses, per-thread TLS blocks.
    fn shared(&self) -> bool {
        self.o.shared_max_pages.is_some()
    }
    /// An access the threads proposal's atomic ops carry (a volatile one stays plain: it may be
    /// a float or unaligned).
    fn atomic_access(&self, ord: AtomOrd, m: Mem) -> bool {
        self.shared() && ord != AtomOrd::Volatile && matches!(m, Mem::Int(1 | 2 | 4 | 8, _))
    }
    /// The i64 on the stack sign-extended from its low `n` bytes (n < 8).
    fn sext64(&mut self, n: u8) {
        self.op(match n { 1 => 0xC2, 2 => 0xC3, _ => 0xC4 });
    }
    /// A shared module's TLS block address plus `off` (a TLS symbol's offset): the memarg offset
    /// when it lies in the block.
    fn tls_addr(&mut self, off: i64, fold: bool) -> Result<u64, String> {
        self.op(GGET);
        self.op(GLOBAL_TLS_BASE);
        if fold && self.o.fold_offsets && (0..self.sh.tls.1 as i64).contains(&off) {
            return Ok(off as u64);
        }
        self.add_offset(off)
    }
    fn simd(&mut self, sub: u32) {
        self.out.push(0xFD);
        uleb(&mut self.out, sub as u64);
    }
    fn i64c(&mut self, v: i64) {
        self.out.push(I64C);
        sleb(&mut self.out, v);
    }
    fn i32c(&mut self, v: i32) {
        self.out.push(I32C);
        sleb(&mut self.out, v as i64);
    }
    /// A constant of the address type (i32: wasm32, i64: memory64).
    fn aconst(&mut self, v: i64) {
        if self.o.memory64 { self.i64c(v) } else { self.i32c(v as i32) }
    }
    /// The address type's form of a two-operand op (`I32_ADD` / `I64_ADD`).
    fn a_op(&mut self, op32: u8, op64: u8) {
        self.op(if self.o.memory64 { op64 } else { op32 });
    }
    /// The i64 on the stack as an address (wasm32: wrapped to i32).
    fn a_wrap(&mut self) {
        if !self.o.memory64 {
            self.op(WRAP);
        }
    }
    /// The address on the stack as an i64 (wasm32: zero-extended).
    fn a_ext(&mut self) {
        if !self.o.memory64 {
            self.op(EXT_U);
        }
    }
    fn lget(&mut self, l: u32) {
        self.out.push(LGET);
        uleb(&mut self.out, l as u64);
    }
    fn lset(&mut self, l: u32) {
        self.out.push(LSET);
        uleb(&mut self.out, l as u64);
    }
    fn call(&mut self, r: FRef) {
        self.out.push(CALL);
        self.fix.push((self.out.len() as u32, Fix::Func(r)));
    }
    fn helper(&mut self, h: Helper) {
        let i = self.sh.helper(h);
        self.call(FRef::Helper(i));
    }
    fn transfer(&mut self) {
        self.last_transfer = self.out.len();
    }
    fn depth(&self, c: Ctx) -> Option<u32> {
        self.ctx.iter().rev().position(|x| *x == c).map(|p| p as u32)
    }
    fn br_if(&mut self, d: u32) {
        self.branches += 1;
        self.op(BR_IF);
        self.u(d as u64);
    }
    fn br(&mut self, d: u32) {
        self.branches += 1;
        let start = self.out.len();
        self.op(BR);
        self.u(d as u64);
        self.last_br = (start, self.out.len(), d);
        if d == 0 {
            self.last_br0 = self.out.len();
        }
        self.transfer();
    }

    /// The unconditional `br` the code emitted so far ends with: (start, depth).
    fn tail_br(&self) -> Option<(usize, u32)> {
        (self.last_br.1 == self.out.len()).then_some((self.last_br.0, self.last_br.2))
    }

    /// Removes the emitted bytes `start..end` (an instruction that turned out redundant), keeping
    /// the call fixups and the end markers of what follows in place.
    fn cut(&mut self, start: usize, end: usize) {
        let n = end - start;
        self.out.drain(start..end);
        for (p, _) in &mut self.fix {
            if *p as usize >= end {
                *p -= n as u32;
            }
        }
        let shift = |m: &mut usize| {
            if *m != usize::MAX && *m >= end {
                *m -= n;
            } else if *m != usize::MAX && *m > start {
                *m = usize::MAX;
            }
        };
        shift(&mut self.last_br0);
        shift(&mut self.last_transfer);
        shift(&mut self.last_ret);
        shift(&mut self.last_set.0);
        shift(&mut self.last_set.1);
        shift(&mut self.last_br.0);
        shift(&mut self.last_br.1);
    }

    fn open(&mut self, op: u8, c: Ctx) {
        self.op(op);
        self.op(0x40);
        self.ctx.push(c);
    }
    fn close(&mut self) {
        let c = self.ctx.pop();
        // `br 0` right before the end of the block it leaves is a fallthrough
        if matches!(c, Some(Ctx::Block(_)) | Some(Ctx::Plain)) && self.last_br0 == self.out.len() {
            self.out.truncate(self.out.len() - 2);
            self.last_br0 = usize::MAX;
            self.last_br = (usize::MAX, usize::MAX, 0);
            self.last_transfer = usize::MAX;
            self.branches -= 1;
        }
        self.op(END);
    }

    /// Re-extends the i64 on the stack to integer type `it`.
    fn ext(&mut self, it: IntTy) {
        match (it.bits, it.signed) {
            (64, _) => {}
            (8, true) => self.op(0xC2),
            (16, true) => self.op(0xC3),
            (32, true) => self.op(0xC4),
            (32, false) => {
                self.op(WRAP);
                self.op(EXT_U);
            }
            (b, false) => {
                self.i64c(((1u64 << b) - 1) as i64);
                self.op(I64_AND);
            }
            (b, true) => {
                self.i64c(64 - b as i64);
                self.op(I64_SHL);
                self.i64c(64 - b as i64);
                self.op(I64_SHR_S);
            }
        }
    }

    fn just_set(&self, v: VReg) -> bool {
        let l = self.loc[v.0 as usize];
        self.o.tee && l != NONE && self.last_set.0 == self.out.len() && self.last_set.2 == l
    }

    /// A right operand already on the stack can be read first. It is
    /// necessarily a local, so no two expression trees exchange effects.
    fn bin_operands(&self, op: IOp, a: VReg, x: VReg) -> (VReg, VReg) {
        if self.just_set(x) && matches!(op, IOp::Add | IOp::Mul | IOp::And | IOp::Or | IOp::Xor) {
            (x, a)
        } else {
            (a, x)
        }
    }

    /// Pushes vreg `v` (from its tree or its local) in the form `want`; Addr returns the memarg
    /// offset.
    fn value(&mut self, b: u32, v: VReg, want: Want) -> Result<u64, String> {
        if let Want::Addr(off) = want {
            if self.o.fold_offsets && off > 0 && off < self.deref[v.0 as usize] as i64 && self.fold_def[v.0 as usize].0 == NONE {
                self.value(b, v, if self.o.memory64 { Want::Nat } else { Want::Low })?;
                return Ok(off as u64);
            }
        }
        let (fb, fi) = self.fold_def[v.0 as usize];
        if fb != NONE {
            return self.expr(fb, fi as usize, want);
        }
        let l = self.loc[v.0 as usize];
        if self.just_set(v) {
            // A coalesced move can change the vreg without changing the
            // local. Preserve its write unless this is the same single use.
            let at = self.last_set.1;
            if self.last_set.3 == v.0 && self.uses[v.0 as usize] == 1 {
                self.out.truncate(at);
            } else {
                self.out[at] = LTEE;
            }
            self.last_set.0 = usize::MAX;
            return self.from_kind(self.nk[v.0 as usize], want);
        }
        if l != NONE && self.nk[v.0 as usize] != 0 {
            self.lget(l);
            return self.from_kind(self.nk[v.0 as usize], want);
        }
        if l == NONE {
            // never written: zero of its class
            match self.f.cls(v) {
                Cls::I => self.i64c(0),
                Cls::F32 => {
                    self.op(F32C);
                    self.out.extend_from_slice(&[0; 4]);
                }
                Cls::F64 => {
                    self.op(F64C);
                    self.out.extend_from_slice(&[0; 8]);
                }
                _ => {
                    self.i32c(0);
                    self.simd(17);
                }
            }
        } else {
            self.lget(l);
        }
        self.from_nat(want)
    }

    /// Converts the value on the stack to `want`: an i32 of narrow kind `k` (its low 32 bits), or
    /// a natural i64 (k = 0).
    fn from_kind(&mut self, k: u8, want: Want) -> Result<u64, String> {
        if k == 0 {
            return self.from_nat(want);
        }
        if k == KL && matches!(want, Want::Nat | Want::Truthy | Want::Inverted) {
            return Err(format!("a narrow-by-demand value read as {:?}", want));
        }
        match want {
            Want::Low | Want::Truthy => Ok(0),
            Want::Nat => {
                self.op(if k & KZ != 0 { EXT_U } else { EXT_S });
                Ok(0)
            }
            Want::Inverted => {
                self.op(I32_EQZ);
                Ok(0)
            }
            Want::Addr(off) => {
                // Both extension facts imply a value in 0..=i32::MAX.
                if self.o.fold_offsets && k == (KZ | KS) && (0..=1i64 << 31).contains(&off) {
                    Ok(off as u64)
                } else {
                    self.add_offset(off)
                }
            }
        }
    }

    /// Converts a natural i64 on the stack to `want`.
    fn from_nat(&mut self, want: Want) -> Result<u64, String> {
        match want {
            Want::Nat => Ok(0),
            Want::Low => {
                self.op(WRAP);
                Ok(0)
            }
            Want::Truthy => {
                self.op(I64_EQZ);
                self.op(I32_EQZ);
                Ok(0)
            }
            Want::Inverted => {
                self.op(I64_EQZ);
                Ok(0)
            }
            Want::Addr(off) => {
                self.a_wrap();
                self.add_offset(off)
            }
        }
    }

    /// A memarg adds in an extra bit of precision. Without a range proof
    /// the address calculation must wrap at the target's pointer width.
    fn add_offset(&mut self, off: i64) -> Result<u64, String> {
        if off != 0 {
            self.aconst(off);
            self.a_op(I32_ADD, I64_ADD);
        }
        Ok(0)
    }

    fn slot_off(&self, s: u32) -> i64 {
        self.frame as i64 - self.slot_at[s as usize]
    }

    fn sym_val(&self, s: Sym) -> i64 {
        self.link.sym(s.id).wrapping_add(s.off as u64) as i64
    }

    fn memarg(&mut self, align: u32, off: u64) {
        self.u(align as u64);
        self.u(off);
    }

    /// Pushes the address `base + (idx << sh)` and returns the offset (`off` added).
    fn addr_x(&mut self, b: u32, base: VReg, idx: VReg, sh: u8, off: i32) -> Result<u64, String> {
        if !self.o.memory64 && (self.nk[base.0 as usize] != 0 || self.nk[idx.0 as usize] != 0) {
            // wasm32: the address is the low 32 bits of base + (idx << sh)
            self.value(b, base, Want::Low)?;
            self.value(b, idx, Want::Low)?;
            if sh > 0 {
                self.i32c(sh as i32);
                self.op(0x74);
            }
            self.op(I32_ADD);
            return self.from_kind(KZ, Want::Addr(off as i64));
        }
        self.value(b, base, Want::Nat)?;
        self.value(b, idx, Want::Nat)?;
        if sh > 0 {
            self.i64c(sh as i64);
            self.op(I64_SHL);
        }
        self.op(I64_ADD);
        self.from_nat(Want::Addr(off as i64))
    }

    fn load_op(&mut self, m: Mem) -> Result<(u8, u32), String> {
        Ok(match m {
            Mem::Int(1, s) => (if s { 0x30 } else { 0x31 }, 0),
            Mem::Int(2, s) => (if s { 0x32 } else { 0x33 }, 1),
            Mem::Int(4, s) => (if s { 0x34 } else { 0x35 }, 2),
            Mem::Int(8, _) => (0x29, 3),
            Mem::F32 => (0x2A, 2),
            Mem::F64 => (0x2B, 3),
            Mem::Int(n, _) => return Err(format!("{}-byte integer access", n)),
        })
    }

    /// Pushes a store's source and returns the store (opcode, alignment): a narrow source of an
    /// integer of at most 4 bytes is stored by an i32 store.
    fn store_src(&mut self, b: u32, m: Mem, mut src: VReg) -> Result<(u8, u32), String> {
        if let Mem::Int(n @ (1 | 2 | 4), _) = m {
            let narrow = match n { 1 => (0x3A, 0), 2 => (0x3B, 1), _ => (0x36, 2) };
            // A truncating store already discards every bit above its width.
            loop {
                let (block, i) = self.fold_def[src.0 as usize];
                if block == NONE { break; }
                match self.f.blocks.insts(block as usize)[i as usize] {
                    Inst::Conv(Conv::IntToInt(it), _, a) if it.bits >= n * 8 => src = a,
                    Inst::IBinI(IOp::And, _, _, a, mask) if mask.trailing_ones() >= u32::from(n * 8) => src = a,
                    Inst::Iconst(_, value) => {
                        self.i32c(match n { 1 => value as i8 as i32, 2 => value as i16 as i32, _ => value as i32 });
                        return Ok(narrow);
                    }
                    _ => break,
                }
            }
            if self.nk[src.0 as usize] != 0 {
                self.value(b, src, Want::Low)?;
                return Ok(narrow);
            }
        }
        self.value(b, src, Want::Nat)?;
        self.store_op(m)
    }

    fn store_op(&mut self, m: Mem) -> Result<(u8, u32), String> {
        Ok(match m {
            Mem::Int(1, _) => (0x3C, 0),
            Mem::Int(2, _) => (0x3D, 1),
            Mem::Int(4, _) => (0x3E, 2),
            Mem::Int(8, _) => (0x37, 3),
            Mem::F32 => (0x38, 2),
            Mem::F64 => (0x39, 3),
            Mem::Int(n, _) => return Err(format!("{}-byte integer access", n)),
        })
    }

    fn fconst(&mut self, bits: u64, d64: bool) {
        if d64 {
            let x = f64::from_bits(bits);
            if x.fract() == 0.0 && x.abs() < (1u64 << 31) as f64 && !(x == 0.0 && x.is_sign_negative()) {
                self.i32c(x as i32);
                self.op(0xB7);
            } else if !x.is_nan() && (x as f32) as f64 == x {
                self.op(F32C);
                self.out.extend_from_slice(&(x as f32).to_bits().to_le_bytes());
                self.op(F64_PROMOTE);
            } else {
                self.op(F64C);
                self.out.extend_from_slice(&bits.to_le_bytes());
            }
        } else {
            let x = f32::from_bits(bits as u32);
            if x.fract() == 0.0 && x.abs() < 64.0 && !(x == 0.0 && x.is_sign_negative()) {
                self.i32c(x as i32);
                self.op(0xB2);
            } else {
                self.op(F32C);
                self.out.extend_from_slice(&(bits as u32).to_le_bytes());
            }
        }
    }

    /// Emits instruction (b, i) leaving its single result on the stack as `want`.
    fn expr(&mut self, b: u32, i: usize, want: Want) -> Result<u64, String> {
        let f = self.f;
        let inst = &f.blocks.insts(b as usize)[i];
        if let Some(d) = tree_def(&self.f.ops, inst) {
            let k = self.nk[d.0 as usize];
            if let Want::Addr(off) = want {
                match *inst {
                    Inst::Mov(_, a) => return self.value(b, a, want),
                    Inst::Conv(Conv::IntToInt(it), _, a) if !self.o.memory64 && it.bits == 32 => return self.value(b, a, want),
                    Inst::IBinI(IOp::Add, it, _, a, imm) if self.o.fold_offsets && (it.bits == 64 || !self.o.memory64 && it.bits == 32) => {
                        return self.value(b, a, Want::Addr(off.wrapping_add(imm)));
                    }
                    Inst::SlotAddr(_, sl) => {
                        let t = self.slot_off(sl).wrapping_add(off);
                        self.lget(self.fp);
                        if self.o.fold_offsets && (0..self.frame as i64).contains(&t) {
                            return Ok(t as u64);
                        }
                        return self.add_offset(t);
                    }
                    Inst::Iconst(_, v) => {
                        self.aconst(v.wrapping_add(off));
                        return Ok(0);
                    }
                    Inst::TlsAddr(_, s) | Inst::TlsStatic(_, s) if self.shared() => {
                        return self.tls_addr(self.sym_val(s).wrapping_add(off), true);
                    }
                    Inst::Addr(_, s) | Inst::TlsAddr(_, s) | Inst::TlsStatic(_, s) => {
                        self.aconst(self.sym_val(s).wrapping_add(off));
                        return Ok(0);
                    }
                    _ => {}
                }
            }
            if k != 0 {
                // a compare's i32 is its narrow value; branch forms keep their inverted compares
                if matches!(inst, Inst::ICmp(..) | Inst::ICmpI(..) | Inst::FCmp(..)) && matches!(want, Want::Truthy | Want::Inverted) {
                    return self.expr_wide(b, i, want);
                }
                // a narrow constant wanted whole: its i64 form directly, not an i32 extended
                if let (Inst::Iconst(..), Want::Nat) = (inst, want) {
                    return self.expr_wide(b, i, want);
                }
                self.expr32(b, i)?;
                return self.from_kind(k, want);
            }
        }
        self.expr_wide(b, i, want)
    }

    /// Re-extends the low 32 bits on the stack (i32) to integer type `it` (8 / 16 bits; 32 and
    /// 64 need nothing in the low half).
    fn ext32(&mut self, it: IntTy) {
        match (it.bits, it.signed) {
            (8, true) => self.op(0xC0),
            (16, true) => self.op(0xC1),
            (b, false) if b < 32 => {
                self.i32c(((1u64 << b) - 1) as i32);
                self.op(0x71);
            }
            _ => {}
        }
    }

    /// A compare of `a` with `x` (or `imm`) leaving i32 0/1: in 32 bits when both operands
    /// extend the same way from their low halves (the order of zero- or sign-extended values
    /// is their low halves' unsigned order; sign-extended ones also keep the signed order).
    fn icmp(&mut self, b: u32, c: Cond, signed: bool, a: VReg, x: Option<VReg>, imm: i64, want: Want) -> Result<(), String> {
        let c = if want == Want::Inverted { c.not() } else { c };
        let (c, a, x) = match x {
            Some(r) if self.just_set(r) => (crate::passes::swap_cond(c), r, Some(a)),
            _ => (c, a, x),
        };
        let x = x.filter(|v| {
            let (block, i) = self.fold_def[v.0 as usize];
            !self.o.compact_branches || block == NONE || !matches!(self.f.blocks.insts(block as usize)[i as usize], Inst::Iconst(_, 0))
        });
        if self.o.compact_branches && x.is_none() && imm == 0 && matches!(want, Want::Truthy | Want::Inverted) && matches!(c, Cond::Eq | Cond::Ne) {
            self.value(b, a, if c == Cond::Eq { Want::Inverted } else { Want::Truthy })?;
            return Ok(());
        }
        let ka = self.nk[a.0 as usize] & (KZ | KS);
        let kx = match x {
            Some(x) => self.nk[x.0 as usize] & (KZ | KS),
            None => const_kind(imm),
        };
        let k = ka & kx;
        if k != 0 {
            self.value(b, a, Want::Low)?;
            match x {
                Some(x) => {
                    self.value(b, x, Want::Low)?;
                }
                None if imm == 0 && c == Cond::Eq => {
                    self.op(I32_EQZ);
                    return Ok(());
                }
                None => self.i32c(imm as i32),
            }
            // Both zero-extended operands are nonnegative in i64. Their
            // signed i64 comparison is an unsigned comparison of low halves.
            self.op(icmp_op(c, signed && k & KS != 0) - 11);
            return Ok(());
        }
        self.value(b, a, Want::Nat)?;
        match x {
            Some(x) => {
                self.value(b, x, Want::Nat)?;
            }
            None if imm == 0 && c == Cond::Eq => {
                self.op(I64_EQZ);
                return Ok(());
            }
            None => self.i64c(imm),
        }
        self.op(icmp_op(c, signed));
        Ok(())
    }

    /// `x` is a shift count below 32: every definition masks it to 5 bits or is such a constant.
    fn small_count(&self, x: VReg) -> bool {
        self.small5[x.0 as usize]
    }

    /// Emits instruction (b, i), whose result is a narrow vreg, leaving its low 32 bits (i32).
    fn expr32(&mut self, b: u32, i: usize) -> Result<(), String> {
        let inst = &self.f.blocks.insts(b as usize)[i];
        let kz = |s: &Self, v: VReg| s.nk[v.0 as usize] & KZ != 0;
        let ks = |s: &Self, v: VReg| s.nk[v.0 as usize] & KS != 0;
        // add, sub, mul and the bitwise ops: the result's low half is the op of the low halves
        let low_op = |op: IOp| -> Option<u8> {
            Some(match op {
                IOp::Add => 0x6A,
                IOp::Sub => 0x6B,
                IOp::Mul => 0x6C,
                IOp::And => 0x71,
                IOp::Or => 0x72,
                IOp::Xor => 0x73,
                _ => return None,
            })
        };
        let bitwise = |op: IOp| matches!(op, IOp::And | IOp::Or | IOp::Xor);
        match inst {
            Inst::Iconst(_, v) => self.i32c(*v as i32),
            Inst::Mov(_, a) => {
                self.value(b, *a, Want::Low)?;
            }
            Inst::IBin(op, it, _, a, x) if low_op(*op).is_some() => {
                let (a, x) = self.bin_operands(*op, *a, *x);
                self.value(b, a, Want::Low)?;
                self.value(b, x, Want::Low)?;
                self.op(low_op(*op).unwrap());
                if !bitwise(*op) {
                    self.ext32(*it);
                }
            }
            Inst::IBinI(op, it, _, a, imm) if low_op(*op).is_some() => {
                self.value(b, *a, Want::Low)?;
                if !matches!((*op, *imm as i32), (IOp::And, -1) | (IOp::Or | IOp::Xor | IOp::Add | IOp::Sub, 0) | (IOp::Mul, 1)) {
                    self.i32c(*imm as i32);
                    self.op(low_op(*op).unwrap());
                }
                if !bitwise(*op) {
                    self.ext32(*it);
                }
            }
            // unsigned 32-bit shifts and rotates: i32 ops (the count mod 32), as the wide form
            Inst::IBin(op @ (IOp::Shl | IOp::Shr | IOp::Rotl), it, _, a, x) if it.bits == 32 && !it.signed => {
                self.value(b, *a, Want::Low)?;
                self.value(b, *x, Want::Low)?;
                self.op(match op { IOp::Shl => 0x74, IOp::Shr => 0x76, _ => 0x77 });
            }
            Inst::IBinI(op @ (IOp::Shl | IOp::Shr | IOp::Rotl), it, _, a, imm) if it.bits == 32 && !it.signed => {
                self.value(b, *a, Want::Low)?;
                self.i32c(*imm as i32);
                self.op(match op { IOp::Shl => 0x74, IOp::Shr => 0x76, _ => 0x77 });
            }
            // a count known below 32 (masked by the front end): the i32 shift's
            Inst::IBin(op @ (IOp::Shl | IOp::Shr), it, _, a, x) if self.small_count(*x) && (*op == IOp::Shl || it.signed && it.bits == 32 && ks(self, *a)) => {
                self.value(b, *a, Want::Low)?;
                self.value(b, *x, Want::Low)?;
                self.op(if *op == IOp::Shl { 0x74 } else { 0x75 });
                if *op == IOp::Shl {
                    self.ext32(*it);
                }
            }
            Inst::IBinI(IOp::Shl, it, _, a, imm) if (0..32).contains(imm) => {
                self.value(b, *a, Want::Low)?;
                self.i32c(*imm as i32);
                self.op(0x74);
                self.ext32(*it);
            }
            Inst::IBinI(IOp::Shr, it, _, a, imm) if it.signed && it.bits == 32 && (0..32).contains(imm) && ks(self, *a) => {
                self.value(b, *a, Want::Low)?;
                self.i32c(*imm as i32);
                self.op(0x75);
            }
            Inst::IBin(op @ (IOp::Div | IOp::Rem), it, _, a, x) if it.bits == 32 && !it.signed && kz(self, *a) && kz(self, *x) => {
                self.value(b, *a, Want::Low)?;
                self.value(b, *x, Want::Low)?;
                self.op(if *op == IOp::Div { 0x6E } else { 0x70 });
            }
            Inst::IBinI(op @ (IOp::Div | IOp::Rem), it, _, a, imm) if it.bits == 32 && !it.signed && kz(self, *a) && (1..1i64 << 32).contains(imm) => {
                self.value(b, *a, Want::Low)?;
                self.i32c(*imm as i32);
                self.op(if *op == IOp::Div { 0x6E } else { 0x70 });
            }
            Inst::INeg(it, _, a) => {
                self.i32c(0);
                self.value(b, *a, Want::Low)?;
                self.op(I32_SUB);
                self.ext32(*it);
            }
            Inst::INot(it, _, a) => {
                self.value(b, *a, Want::Low)?;
                self.i32c(-1);
                self.op(0x73);
                self.ext32(*it);
            }
            Inst::ICmp(c, sg, _, a, x) => self.icmp(b, *c, *sg, *a, Some(*x), 0, Want::Low)?,
            Inst::ICmpI(c, sg, _, a, imm) => self.icmp(b, *c, *sg, *a, None, *imm, Want::Low)?,
            Inst::Load(Mem::Int(n, sg), _, base, off) if *n <= 4 => {
                let o = self.value(b, *base, Want::Addr(*off as i64))?;
                let (op, al) = load32_op(*n, *sg);
                self.op(op);
                self.memarg(al, o);
            }
            Inst::LoadX(Mem::Int(n, sg), _, base, idx, sh, off) if *n <= 4 => {
                let o = self.addr_x(b, *base, *idx, *sh, *off)?;
                let (op, al) = load32_op(*n, *sg);
                self.op(op);
                self.memarg(al, o);
            }
            Inst::SlotAddr(_, sl) => {
                let so = self.slot_off(*sl);
                self.lget(self.fp);
                if so != 0 {
                    self.i32c(so as i32);
                    self.op(I32_ADD);
                }
            }
            Inst::TlsAddr(_, sy) | Inst::TlsStatic(_, sy) if self.shared() => {
                self.tls_addr(self.sym_val(*sy), false)?;
                if self.o.memory64 {
                    self.op(WRAP);
                }
            }
            Inst::Addr(_, sy) | Inst::TlsAddr(_, sy) | Inst::TlsStatic(_, sy) => {
                let v = self.sym_val(*sy);
                self.i32c(v as i32);
            }
            Inst::AtomicLoad(m @ Mem::Int(n, sg), ord, _, base) if *n <= 4 => {
                let o = self.value(b, *base, Want::Addr(0))?;
                if self.atomic_access(*ord, *m) {
                    let (op, al) = match n { 1 => (0x12, 0), 2 => (0x13, 1), _ => (0x10, 2) };
                    self.atomic(op);
                    self.memarg(al, o);
                    if *sg && *n < 4 {
                        self.op(if *n == 1 { 0xC0 } else { 0xC1 });
                    }
                } else {
                    let (op, al) = load32_op(*n, *sg);
                    self.op(op);
                    self.memarg(al, o);
                }
            }
            Inst::FnAddr(_, id) => {
                self.op(I32C);
                self.fix.push((self.out.len() as u32, Fix::Table32(*id)));
            }
            Inst::Sel(_, c, x, y) => {
                self.value(b, *y, Want::Low)?;
                self.value(b, *x, Want::Low)?;
                self.value(b, *c, Want::Inverted)?;
                self.op(SELECT);
            }
            Inst::Conv(Conv::IntToInt(it), _, x) => {
                self.value(b, *x, Want::Low)?;
                self.ext32(*it);
            }
            Inst::Conv(Conv::FToInt(from64, it), _, x) if it.bits == 32 => {
                self.value(b, *x, Want::Nat)?;
                self.fc(if *from64 { if it.signed { 2 } else { 3 } } else if it.signed { 0 } else { 1 });
            }
            Inst::Conv(Conv::FToBits(false), _, x) => {
                self.value(b, *x, Want::Nat)?;
                self.op(0xBC);
            }
            // a narrow call result is a callee's narrow return (call_inst leaves the i32)
            any_call!() => {
                let last = i + 1 == self.f.blocks.insts(b as usize).len();
                self.call_inst(b, inst, last)?;
            }
            _ => { self.expr_wide(b, i, Want::Low)?; }
        }
        Ok(())
    }

    /// Emits instruction (b, i) leaving its single result on the stack as `want` (a wide result;
    /// narrow operands are extended where an op needs the whole value).
    fn expr_wide(&mut self, b: u32, i: usize, want: Want) -> Result<u64, String> {
        let inst = &self.f.blocks.insts(b as usize)[i];
        let last = i + 1 == self.f.blocks.insts(b as usize).len();
        let d64 = |f: &Self, v: VReg| f.f.cls(v) == Cls::F64;
        match inst {
            Inst::Iconst(_, v) => {
                self.i64c(*v);
                self.from_nat(want)
            }
            Inst::Fconst(_, bits, d) => {
                self.fconst(*bits, *d);
                Ok(0)
            }
            Inst::Mov(_, a) => self.value(b, *a, want),
            Inst::IBin(op, it, _, a, x) => {
                let (a, x) = self.bin_operands(*op, *a, *x);
                self.ibin(b, *op, *it, a, Some(x), 0)?;
                self.from_nat(want)
            }
            Inst::IBinI(op, it, _, a, imm) => {
                self.ibin(b, *op, *it, *a, None, *imm)?;
                self.from_nat(want)
            }
            Inst::INeg(it, _, a) => {
                self.i64c(0);
                self.value(b, *a, Want::Nat)?;
                self.op(I64_SUB);
                self.ext(*it);
                self.from_nat(want)
            }
            Inst::INot(it, _, a) => {
                self.value(b, *a, Want::Nat)?;
                self.i64c(-1);
                self.op(I64_XOR);
                self.ext(*it);
                self.from_nat(want)
            }
            Inst::IBit(op, _, a) => {
                self.value(b, *a, Want::Nat)?;
                match op {
                    BitOp::Clz => self.op(0x79),
                    BitOp::Ctz => self.op(0x7A),
                    BitOp::Popcnt => self.op(0x7B),
                    BitOp::Bswap => self.helper(Helper::Bswap),
                    BitOp::Rev => self.helper(Helper::Rev),
                }
                self.from_nat(want)
            }
            Inst::ICmp(c, s, _, a, x) => {
                self.icmp(b, *c, *s, *a, Some(*x), 0, want)?;
                self.cmp_result(want)
            }
            Inst::ICmpI(c, s, _, a, imm) => {
                self.icmp(b, *c, *s, *a, None, *imm, want)?;
                self.cmp_result(want)
            }
            Inst::FCmp(c, d, _, a, x) => {
                self.value(b, *a, Want::Nat)?;
                self.value(b, *x, Want::Nat)?;
                // Only equality and inequality remain complements for NaNs.
                if want == Want::Inverted && matches!(c, Cond::Eq | Cond::Ne) {
                    self.op(fcmp_op(c.not(), *d));
                } else {
                    self.op(fcmp_op(*c, *d));
                    if want == Want::Inverted { self.op(I32_EQZ); }
                }
                self.cmp_result(want)
            }
            Inst::FBin(op, d, _, a, x) => {
                self.value(b, *a, Want::Nat)?;
                self.value(b, *x, Want::Nat)?;
                let k: u8 = if *d { 0xA0 } else { 0x92 };
                match op {
                    FOp::Add => self.op(k),
                    FOp::Sub => self.op(k + 1),
                    FOp::Mul => self.op(k + 2),
                    FOp::Div => self.op(k + 3),
                    FOp::Min => self.helper(Helper::FMinNum(*d)),
                    FOp::Max => self.helper(Helper::FMaxNum(*d)),
                    FOp::MinLt => self.helper(Helper::FMinLt(*d)),
                    FOp::MaxGt => self.helper(Helper::FMaxGt(*d)),
                }
                Ok(0)
            }
            Inst::FUnary(op, d, _, a) => {
                self.value(b, *a, Want::Nat)?;
                let k: u8 = if *d { 0x99 } else { 0x8B };
                match op {
                    FUn::Abs => self.op(k),
                    FUn::Neg => self.op(k + 1),
                    FUn::Ceil => self.op(k + 2),
                    FUn::Floor => self.op(k + 3),
                    FUn::Trunc => self.op(k + 4),
                    FUn::RoundEven => self.op(k + 5),
                    FUn::Sqrt => self.op(k + 6),
                    FUn::RoundAway => self.helper(Helper::RoundAway(*d)),
                }
                Ok(0)
            }
            Inst::FMulAdd(np, na, d, _, a, x, c) => {
                if *d {
                    self.value(b, *a, Want::Nat)?;
                    if *np {
                        self.op(0x9A);
                    }
                    self.value(b, *x, Want::Nat)?;
                    self.value(b, *c, Want::Nat)?;
                    if *na {
                        self.op(0x9A);
                    }
                    self.helper(Helper::Fma64);
                } else {
                    // the f32 product is exact in f64; one more rounding of the sum. x * a' then
                    // + c': a NaN operand comes out as the engine's f64 ops pass it on (the first
                    // NaN of x, a', c' on x86-64 hosts, as the native fused op; rir::fma_nan_f32)
                    self.value(b, *x, Want::Nat)?;
                    self.op(F64_PROMOTE);
                    self.value(b, *a, Want::Nat)?;
                    self.op(F64_PROMOTE);
                    if *np {
                        self.op(0x9A);
                    }
                    self.op(0xA2);
                    self.value(b, *c, Want::Nat)?;
                    self.op(F64_PROMOTE);
                    if *na {
                        self.op(0x9A);
                    }
                    self.op(0xA0);
                    self.op(F32_DEMOTE);
                }
                Ok(0)
            }
            // a narrow source's low half: i32 conversions
            Inst::Conv(Conv::IntToF(from, to64), _, s) if from.bits <= 32 && self.nk[s.0 as usize] & (KZ | KS) != 0 => {
                self.value(b, *s, Want::Low)?;
                self.op(match (to64, from.signed) {
                    (true, true) => 0xB7,
                    (true, false) => 0xB8,
                    (false, true) => 0xB2,
                    (false, false) => 0xB3,
                });
                Ok(0)
            }
            Inst::Conv(Conv::BitsToF(false), _, s) if self.nk[s.0 as usize] != 0 => {
                self.value(b, *s, Want::Low)?;
                self.op(0xBE);
                Ok(0)
            }
            Inst::Conv(cv, _, s) => {
                let sd = d64(self, *s);
                self.value(b, *s, Want::Nat)?;
                match cv {
                    Conv::IntToInt(it) => {
                        self.ext(*it);
                        return self.from_nat(want);
                    }
                    Conv::IntToF(from, to64) => {
                        let u = from.bits == 64 && !from.signed;
                        self.op(match (to64, u) {
                            (true, false) => 0xB9,
                            (true, true) => 0xBA,
                            (false, false) => 0xB4,
                            (false, true) => 0xB5,
                        });
                    }
                    Conv::FToInt(from64, to) => {
                        let _ = sd;
                        match (to.bits, to.signed) {
                            (64, s) => self.fc(if *from64 { if s { 6 } else { 7 } } else if s { 4 } else { 5 }),
                            (32, s) => {
                                self.fc(if *from64 { if s { 2 } else { 3 } } else if s { 0 } else { 1 });
                                self.op(if s { EXT_S } else { EXT_U });
                            }
                            (bits @ (8 | 16), s) => {
                                let (lo, hi) = if s { (-(1i64 << (bits - 1)), (1i64 << (bits - 1)) - 1) } else { (0, (1i64 << bits) - 1) };
                                if *from64 {
                                    self.fconst((hi as f64).to_bits(), true);
                                    self.op(0xA4);
                                    if s {
                                        self.fconst((lo as f64).to_bits(), true);
                                        self.op(0xA5);
                                    }
                                    self.fc(if s { 2 } else { 3 });
                                } else {
                                    self.op(F32C);
                                    self.out.extend_from_slice(&(hi as f32).to_bits().to_le_bytes());
                                    self.op(0x96);
                                    if s {
                                        self.op(F32C);
                                        self.out.extend_from_slice(&(lo as f32).to_bits().to_le_bytes());
                                        self.op(0x97);
                                    }
                                    self.fc(if s { 0 } else { 1 });
                                }
                                self.op(if s { EXT_S } else { EXT_U });
                            }
                            _ => return Err(format!("float to {}-bit integer", to.bits)),
                        }
                        return self.from_nat(want);
                    }
                    Conv::F32ToF64 => self.op(F64_PROMOTE),
                    Conv::F64ToF32 => self.op(F32_DEMOTE),
                    Conv::BitsToF(true) => self.op(0xBF),
                    Conv::BitsToF(false) => {
                        self.op(WRAP);
                        self.op(0xBE);
                    }
                    Conv::FToBits(true) => {
                        self.op(0xBD);
                        return self.from_nat(want);
                    }
                    Conv::FToBits(false) => {
                        self.op(0xBC);
                        self.op(EXT_U);
                        return self.from_nat(want);
                    }
                }
                Ok(0)
            }
            Inst::Load(m, _, base, off) => {
                let o = self.value(b, *base, Want::Addr(*off as i64))?;
                let (op, al) = self.load_op(*m)?;
                self.op(op);
                self.memarg(al, o);
                if matches!(m, Mem::Int(..)) { self.from_nat(want) } else { Ok(0) }
            }
            Inst::AtomicLoad(m, ord, _, base) => {
                let o = self.value(b, *base, Want::Addr(0))?;
                if let (Mem::Int(n, sg), true) = (*m, self.atomic_access(*ord, *m)) {
                    let (load, _, _, al) = atomic_i64(n);
                    self.atomic(load);
                    self.memarg(al, o);
                    if sg && n < 8 {
                        self.sext64(n);
                    }
                    return self.from_nat(want);
                }
                let (op, al) = self.load_op(*m)?;
                self.op(op);
                self.memarg(al, o);
                if matches!(m, Mem::Int(..)) { self.from_nat(want) } else { Ok(0) }
            }
            Inst::LoadX(m, _, base, idx, sh, off) => {
                let o = self.addr_x(b, *base, *idx, *sh, *off)?;
                let (op, al) = self.load_op(*m)?;
                self.op(op);
                self.memarg(al, o);
                if matches!(m, Mem::Int(..)) { self.from_nat(want) } else { Ok(0) }
            }
            Inst::SlotAddr(_, s) => {
                let so = self.slot_off(*s);
                self.lget(self.fp);
                self.a_ext();
                if so != 0 {
                    self.i64c(so);
                    self.op(I64_ADD);
                }
                self.from_nat(want)
            }
            Inst::TlsAddr(_, s) | Inst::TlsStatic(_, s) if self.shared() => {
                if let Want::Addr(off) = want {
                    return self.tls_addr(self.sym_val(*s).wrapping_add(off), true);
                }
                self.tls_addr(self.sym_val(*s), false)?;
                self.a_ext();
                self.from_nat(want)
            }
            Inst::Addr(_, s) | Inst::TlsAddr(_, s) | Inst::TlsStatic(_, s) => {
                let v = self.sym_val(*s);
                self.i64c(v);
                self.from_nat(want)
            }
            Inst::FnAddr(_, id) => {
                self.op(I64C);
                self.fix.push((self.out.len() as u32, Fix::Table64(*id)));
                self.from_nat(want)
            }
            Inst::Sel(_, c, x, y) => {
                self.value(b, *y, Want::Nat)?;
                self.value(b, *x, Want::Nat)?;
                self.value(b, *c, Want::Inverted)?;
                self.op(SELECT);
                if self.f.cls(*x) == Cls::I { self.from_nat(want) } else { Ok(0) }
            }
            any_call!() => {
                self.call_inst(b, inst, last)?;
                if let Some(CallRef { rets: r, .. }) = self.f.ops.as_call(inst) {
                    if self.f.cls(r[0]) == Cls::I {
                        return self.from_nat(want);
                    }
                }
                Ok(0)
            }
            Inst::VConst(_, k) => {
                self.i32c(*k as i32);
                self.simd(17);
                Ok(0)
            }
            Inst::VSplat(_, s) => {
                let i = self.f.cls(*s) == Cls::I;
                self.value(b, *s, if i { Want::Low } else { Want::Nat })?;
                if i {
                    self.simd(17);
                } else {
                    self.simd(19);
                }
                Ok(0)
            }
            Inst::VExtract(d, v, lane) => {
                let i = self.f.cls(*d) == Cls::I;
                self.value(b, *v, Want::Nat)?;
                if i {
                    self.simd(27);
                    self.op(*lane);
                    if want == Want::Low { return Ok(0); }
                    self.op(EXT_S);
                    return self.from_nat(want);
                }
                self.simd(31);
                self.op(*lane);
                Ok(0)
            }
            Inst::VInsert(_, v, lane, s) => {
                let i = self.f.cls(*s) == Cls::I;
                self.value(b, *v, Want::Nat)?;
                self.value(b, *s, if i { Want::Low } else { Want::Nat })?;
                if i {
                    self.simd(28);
                } else {
                    self.simd(32);
                }
                self.op(*lane);
                Ok(0)
            }
            Inst::VLoad(_, base, off) => {
                let o = self.value(b, *base, Want::Addr(*off as i64))?;
                self.simd(0);
                self.memarg(0, o);
                Ok(0)
            }
            Inst::VLoadX(_, base, idx, sh, off) => {
                let o = self.addr_x(b, *base, *idx, *sh, *off)?;
                self.simd(0);
                self.memarg(0, o);
                Ok(0)
            }
            Inst::VAny(_, v) => {
                self.value(b, *v, Want::Nat)?;
                self.simd(83);
                if want == Want::Inverted { self.op(I32_EQZ); }
                self.cmp_result(want)
            }
            Inst::VSel(_, m, x, y) => {
                self.value(b, *x, Want::Nat)?;
                self.value(b, *y, Want::Nat)?;
                self.value(b, *m, Want::Nat)?;
                self.simd(82);
                Ok(0)
            }
            Inst::VShuffle(_, x, y, idx) => {
                let idx = self.f.ops.shuffle(*idx);
                self.value(b, *x, Want::Nat)?;
                self.value(b, *y, Want::Nat)?;
                self.simd(13);
                let mut zero = false;
                for k in idx {
                    if *k >= 32 {
                        zero = true;
                        self.op(0);
                    } else {
                        self.op(*k);
                    }
                }
                if zero {
                    self.simd(12);
                    for k in idx {
                        self.op(if *k >= 32 { 0 } else { 0xFF });
                    }
                    self.simd(78);
                }
                Ok(0)
            }
            Inst::VX(op, d, x, y) => {
                match op {
                    VX::ZipLo(w) | VX::ZipHi(w) => {
                        self.value(b, *x, Want::Nat)?;
                        let high = matches!(op, VX::ZipHi(_));
                        // Interleaving with zero is unsigned widening.
                        let (fb, fi) = self.fold_def[y.0 as usize];
                        if *w != VW::D && fb != NONE && matches!(self.f.blocks.insts(fb as usize)[fi as usize], Inst::VConst(_, 0)) {
                            let widen = if high { VX::WidenHiU(*w) } else { VX::WidenLoU(*w) };
                            self.simd(simd_op(widen).unwrap());
                            return Ok(0);
                        }
                        self.value(b, *y, Want::Nat)?;
                        self.simd(13);
                        let bytes = (w.bits() / 8) as u8;
                        for lane in 0..8 / bytes {
                            let i = lane * bytes + if high { 8 } else { 0 };
                            self.out.extend(i..i + bytes);
                            self.out.extend(16 + i..16 + i + bytes);
                        }
                        Ok(0)
                    }
                    VX::Splat(w) => {
                        self.value(b, *x, if *w == VW::D { Want::Nat } else { Want::Low })?;
                        if *w == VW::D {
                            self.simd(18);
                        } else {
                            self.simd(match w { VW::B => 15, VW::H => 16, _ => 17 });
                        }
                        Ok(0)
                    }
                    VX::FromLo64 => {
                        // the scalar in lane 0 of i64x2, lane 1 zero
                        self.value(b, *x, Want::Nat)?;
                        self.simd(18);
                        self.i64c(0);
                        self.simd(30);
                        self.op(1);
                        Ok(0)
                    }
                    VX::Extract(w, k) => {
                        self.value(b, *x, Want::Nat)?;
                        match w {
                            VW::B => self.simd(22),
                            VW::H => self.simd(25),
                            VW::S => self.simd(27),
                            VW::D => self.simd(29),
                        }
                        self.op(*k);
                        if *w != VW::D {
                            if want == Want::Low { return Ok(0); }
                            self.op(EXT_U);
                        }
                        let _ = d;
                        self.from_nat(want)
                    }
                    VX::Insert(w, k) => {
                        self.value(b, *x, Want::Nat)?;
                        self.value(b, *y, if *w == VW::D { Want::Nat } else { Want::Low })?;
                        match w {
                            VW::D => self.simd(30),
                            _ => {
                                self.simd(match w { VW::B => 23, VW::H => 26, _ => 28 });
                            }
                        }
                        self.op(*k);
                        Ok(0)
                    }
                    _ => {
                        let s = simd_op(*op).ok_or_else(|| format!("vector op {:?}", op))?;
                        self.value(b, *x, Want::Nat)?;
                        if let VX::ShlI(_, n) | VX::ShrSI(_, n) | VX::ShrUI(_, n) = *op {
                            self.i32c(i32::from(n));
                        } else if op.arity() == 2 {
                            self.value(b, *y, Want::Nat)?;
                        }
                        self.simd(s);
                        if matches!(op, VX::MoveMaskB | VX::MoveMask(_)) {
                            if want == Want::Inverted { self.op(I32_EQZ); }
                            return self.cmp_result(want);
                        }
                        Ok(0)
                    }
                }
            }
            other => Err(format!("not an expression: {:?}", other)),
        }
    }

    /// The i32 0/1 of a compare on the stack, as `want`.
    fn cmp_result(&mut self, want: Want) -> Result<u64, String> {
        match want {
            Want::Truthy | Want::Inverted | Want::Low => Ok(0),
            _ => {
                self.op(EXT_U);
                self.from_nat(want)
            }
        }
    }

    fn ibin(&mut self, b: u32, op: IOp, it: IntTy, a: VReg, x: Option<VReg>, imm: i64) -> Result<(), String> {
        if op == IOp::Bzhi {
            // a & !(-1 << (x mod 64))
            self.value(b, a, Want::Nat)?;
            self.i64c(-1);
            match x {
                Some(x) => {
                    self.value(b, x, Want::Nat)?;
                }
                None => self.i64c(imm),
            }
            self.op(I64_SHL);
            self.i64c(-1);
            self.op(I64_XOR);
            self.op(I64_AND);
            return Ok(());
        }
        let narrow32 = it.bits == 32 && !it.signed && matches!(op, IOp::Shl | IOp::Shr | IOp::Rotl);
        self.value(b, a, Want::Nat)?;
        if narrow32 {
            self.op(WRAP);
        }
        match x {
            Some(x) => {
                self.value(b, x, Want::Nat)?;
                if narrow32 {
                    self.op(WRAP);
                }
            }
            None => {
                if narrow32 {
                    self.i32c(imm as i32);
                } else {
                    self.i64c(imm);
                }
            }
        }
        if narrow32 {
            self.op(match op {
                IOp::Shl => 0x74,
                IOp::Shr => 0x76,
                _ => 0x77,
            });
            self.op(EXT_U);
            return Ok(());
        }
        match op {
            IOp::Add => self.op(I64_ADD),
            IOp::Sub => self.op(I64_SUB),
            IOp::Mul => self.op(I64_MUL),
            IOp::And => {
                self.op(I64_AND);
                return Ok(());
            }
            IOp::Or => {
                self.op(I64_OR);
                return Ok(());
            }
            IOp::Xor => {
                self.op(I64_XOR);
                return Ok(());
            }
            IOp::Shl => self.op(I64_SHL),
            IOp::Shr => self.op(if it.signed { I64_SHR_S } else { I64_SHR_U }),
            IOp::Div => self.op(if it.signed { 0x7F } else { 0x80 }),
            IOp::Rem => self.op(if it.signed { 0x81 } else { 0x82 }),
            IOp::MulHi => {
                self.helper(Helper::MulHi(it.signed));
                return Ok(());
            }
            IOp::Bzhi => unreachable!("bzhi handled above"),
            IOp::Crc32B | IOp::Crc32H | IOp::Crc32W | IOp::Crc32X => return Err("crc32 is an Arm instruction".into()),
            IOp::Crc32CB | IOp::Crc32CH | IOp::Crc32CW | IOp::Crc32CX => return Err("crc32c is an Arm and x86 instruction".into()),
            IOp::Rotl => {
                if it.bits != 64 {
                    return Err(format!("rotate of {}-bit {}", it.bits, if it.signed { "signed" } else { "unsigned" }));
                }
                self.op(0x89);
                return Ok(());
            }
        }
        self.ext(it);
        Ok(())
    }

    /// A call instruction, leaving its results on the stack (`rets` order).
    fn call_inst(&mut self, b: u32, inst: &Inst, last: bool) -> Result<(), String> {
        let Some(CallRef { callee, args, rets, .. }) = self.f.ops.as_call(inst) else { unreachable!() };
        let invoke_call = last && matches!(self.f.blocks[b as usize].term, Term::Invoke(..));
        let _ = invoke_call;
        let push_args = |s: &mut Self, t: &FnType| -> Result<(), String> {
            for (a, p) in args.iter().zip(&t.params) {
                s.value(b, *a, if *p == Val::I32 { Want::Low } else { Want::Nat })?;
            }
            Ok(())
        };
        let sig = |s: &Self| -> Result<FnType, String> {
            let mut p = Vec::new();
            for a in args {
                p.push(val_of(s.f.cls(*a))?);
            }
            let mut r = Vec::new();
            for a in rets {
                r.push(val_of(s.f.cls(*a))?);
            }
            Ok(FnType { params: p, results: r })
        };
        // A C pointer can name a function linked into the growable table by
        // another module. Rust pointers and vtables use the plain RIR signature.
        let boundary = |s: &Self| -> Result<FnType, String> {
            let internal = sig(s)?;
            match callee {
                Callee::CHost(_, cs) | Callee::CIndirect(_, cs) => boundary_type(s.f.ops.csig(cs), &internal, s.o.memory64),
                _ => Ok(internal),
            }
        };
        let mut result32 = false;
        let narrow = match callee {
            Callee::CHost(_, s) | Callee::CIndirect(_, s) | Callee::CFn(_, s) => self.f.ops.csig(s).ret_narrow,
            _ => None,
        };
        match callee {
            // black_box's block: no instruction to run (the passes kept what it stands for)
            Callee::Asm(a) if self.f.ops.asm(a).is_empty() => return Ok(()),
            Callee::Asm(_) => return Err("inline assembly (asm!) has no wasm form".to_string()),
            Callee::Part(_) => return Err("outlined calls are native only".to_string()),
            Callee::Fn(id) | Callee::CFn(id, _) => match self.fn_ix.get(id) {
                Some(u) => {
                    let callee = self.funcs[u as usize].1;
                    let arg = |v: &VReg| self.f.cls(*v);
                    if !args.iter().map(arg).eq(callee.params.iter().map(|p| callee.cls(p.vreg)))
                        || !rets.iter().map(arg).eq(callee.rets().iter().copied()) {
                        let want = sig(self)?;
                        let have = func_type(callee)?;
                        return Err(format!("call of slot {} ({}) with a signature unlike its body's: call {:?}, body {:?}", id, self.funcs[u as usize].1.name(), want, have));
                    }
                    let cs = &self.sigs[u as usize];
                    for (k, a) in args.iter().enumerate() {
                        let narrow = cs.params.get(k).is_some_and(|x| *x != 0);
                        self.value(b, *a, if narrow { Want::Low } else { Want::Nat })?;
                    }
                    self.call(FRef::User(u));
                    // a narrow result into a wide vreg: extended here (the value's whole form)
                    if rets.len() == 1 && cs.ret[0] != 0 && self.nk[rets[0].0 as usize] == 0 {
                        if cs.ret[0] == KL { return Err("wide use of a low-only return".into()); }
                        self.op(if cs.ret[0] & KZ != 0 { EXT_U } else { EXT_S });
                    }
                }
                None => {
                    self.untraced(id);
                    return Ok(());
                }
            },
            Callee::Host(s) | Callee::CHost(s, _) => match self.link.host(s.id) {
                HostBind::Import(m, f) => {
                    let t = boundary(self)?;
                    result32 = t.results == [Val::I32];
                    let ty = self.sh.ty(t.clone());
                    if let Some(&i) = self.sh.import_ix.get(&(m.clone(), f.clone())) {
                        if self.sh.imports[i as usize].2 != ty {
                            return Err(format!("import {m}.{f} called with conflicting boundary signatures"));
                        }
                    }
                    let i = self.sh.import(&m, &f, ty);
                    push_args(self, &t)?;
                    self.call(FRef::Import(i));
                }
                // a memcpy / memmove / memset whose result goes unused: the bulk instruction at the
                // call (memory.copy / memory.fill), its operands at the address width, instead of a
                // call of the helper taking 64-bit arguments
                HostBind::Builtin(bi @ (Builtin::Memcpy | Builtin::Memmove | Builtin::Memset)) if rets.is_empty() && args.len() == 3 => {
                    let aw = if self.o.memory64 { Want::Nat } else { Want::Low };
                    self.value(b, args[0], aw)?;
                    self.value(b, args[1], if bi == Builtin::Memset { Want::Low } else { aw })?;
                    self.value(b, args[2], aw)?;
                    self.out.push(0xFC);
                    if bi == Builtin::Memset {
                        self.out.extend_from_slice(&[11, 0]);
                    } else {
                        self.out.extend_from_slice(&[10, 0, 0]);
                    }
                }
                HostBind::Builtin(bi) => {
                    let t = sig(self)?;
                    push_args(self, &t)?;
                    let ty = self.sh.ty(t);
                    self.helper(Helper::Builtin(bi, ty));
                }
                HostBind::Trap => {
                    self.op(0x00);
                    self.transfer();
                    return Ok(());
                }
            },
            Callee::Indirect(v) | Callee::CIndirect(v, _) => {
                let t = boundary(self)?;
                result32 = t.results == [Val::I32];
                push_args(self, &t)?;
                let ty = self.sh.ty(t);
                self.value(b, v, Want::Low)?;
                self.op(CALL_INDIRECT);
                self.fix.push((self.out.len() as u32, Fix::Type(ty)));
                self.op(0);
                self.sh.uses_table = true;
            }
        }
        if let (Some(it), 1) = (narrow, rets.len()) {
            if result32 {
                self.ext32(it);
                self.op(if it.signed { EXT_S } else { EXT_U });
            } else if self.f.cls(rets[0]) == Cls::I {
                self.ext(it);
            }
        }
        Ok(())
    }

    fn untraced(&mut self, id: u32) {
        self.sh.untraced_targets.push(id);
        if self.o.untraced_import {
            self.i32c(id as i32);
            self.helper(Helper::Untraced);
        }
        self.op(0x00);
        self.transfer();
    }

    /// Stores the stack top into vreg d (or drops it when d is never read).
    fn set(&mut self, d: VReg) {
        let l = self.loc[d.0 as usize];
        if l == NONE || self.uses[d.0 as usize] == 0 {
            self.op(DROP);
        } else {
            let at = self.out.len();
            self.lset(l);
            self.last_set = (self.out.len(), at, l, d.0);
        }
    }

    /// A root instruction (not folded).
    fn stmt(&mut self, b: u32, i: usize) -> Result<(), String> {
        let inst = &self.f.blocks.insts(b as usize)[i];
        let last = i + 1 == self.f.blocks.insts(b as usize).len();
        if let Some(CallRef { rets, .. }) = self.f.ops.as_call(inst) {
            let before = self.last_transfer;
            self.call_inst(b, inst, last)?;
            if self.last_transfer != before && self.last_transfer == self.out.len() {
                return Ok(()); // a trap
            }
            // a callee's narrow results into wide vregs: extended as each leaves the stack (a single
            // result was extended by call_inst)
            let rk: &[u8] = match inst {
                _ if let Some(CallRef { callee: Callee::Fn(id) | Callee::CFn(id, _), .. }) = self.f.ops.as_call(inst) && rets.len() > 1 => {
                    self.fn_ix.get(id).map_or(&[][..], |u| self.sigs[u as usize].ret.as_slice())
                }
                _ => &[],
            };
            for (k, r) in rets.iter().enumerate().rev() {
                if rk.get(k).is_some_and(|x| *x != 0) && self.nk[r.0 as usize] == 0 {
                    if rk[k] == KL { return Err("wide use of a low-only return".into()); }
                    self.op(if rk[k] & KZ != 0 { EXT_U } else { EXT_S });
                }
                self.set(*r);
            }
            return Ok(());
        }
        if let Some(d) = tree_def(&self.f.ops, inst) {
            if let Inst::Mov(d, a) = inst {
                // through folded moves: `d = a = x` with x in d's local is no code
                let mut src = *a;
                loop {
                    let (fb, fi) = self.fold_def[src.0 as usize];
                    if fb == NONE { break; }
                    match self.f.blocks.insts(fb as usize)[fi as usize] {
                        Inst::Mov(_, x) => src = x,
                        _ => break,
                    }
                }
                if self.fold_def[src.0 as usize].0 == NONE && self.loc[d.0 as usize] == self.loc[src.0 as usize] && self.loc[d.0 as usize] != NONE {
                    return Ok(());
                }
            }
            let w = if self.nk[d.0 as usize] != 0 { Want::Low } else { Want::Nat };
            let at = self.out.len();
            let last_set = self.last_set.0;
            self.expr(b, i, w)?;
            // A coalesced move or conversion may be just a read of its
            // destination. If value() rewound a set, at is no longer a
            // known instruction boundary.
            let l = self.loc[d.0 as usize];
            if l != NONE && self.uses[d.0 as usize] != 0 && last_set == self.last_set.0 && self.out.len() > at && self.out[at] == LGET {
                let operand = &self.out[at + 1..];
                let same = if l < 128 {
                    operand == [l as u8]
                } else {
                    let mut index = Vec::new();
                    uleb(&mut index, l as u64);
                    operand == index
                };
                if same {
                    self.out.truncate(at);
                    return Ok(());
                }
            }
            self.set(d);
            return Ok(());
        }
        match inst {
            Inst::Store(m, base, off, src) => {
                let o = self.value(b, *base, Want::Addr(*off as i64))?;
                let (op, al) = self.store_src(b, *m, *src)?;
                self.op(op);
                self.memarg(al, o);
            }
            Inst::AtomicStore(m, ord, base, src) => {
                let o = self.value(b, *base, Want::Addr(0))?;
                match *m {
                    Mem::Int(n, _) if self.atomic_access(*ord, *m) => {
                        let (_, store, _, al) = atomic_i64(n);
                        if n <= 4 && self.nk[src.0 as usize] != 0 {
                            // a narrow source: the i32 forms
                            self.value(b, *src, Want::Low)?;
                            self.atomic(match n { 1 => 0x19, 2 => 0x1A, _ => 0x17 });
                        } else {
                            self.value(b, *src, Want::Nat)?;
                            self.atomic(store);
                        }
                        self.memarg(al, o);
                    }
                    _ => {
                        let (op, al) = self.store_src(b, *m, *src)?;
                        self.op(op);
                        self.memarg(al, o);
                    }
                }
            }
            Inst::StoreX(m, base, idx, sh, off, src) => {
                let o = self.addr_x(b, *base, *idx, *sh, *off)?;
                let (op, al) = self.store_src(b, *m, *src)?;
                self.op(op);
                self.memarg(al, o);
            }
            Inst::VStore(base, off, src) => {
                let o = self.value(b, *base, Want::Addr(*off as i64))?;
                self.value(b, *src, Want::Nat)?;
                self.simd(11);
                self.memarg(0, o);
            }
            Inst::VStoreX(base, idx, sh, off, src) => {
                let o = self.addr_x(b, *base, *idx, *sh, *off)?;
                self.value(b, *src, Want::Nat)?;
                self.simd(11);
                self.memarg(0, o);
            }
            Inst::Copy(dst, src, n) => {
                if self.o.fold_offsets && matches!(*n, 1 | 2 | 4 | 8) {
                    // Read the whole value before storing, including for
                    // overlapping ranges. Wasm permits unaligned accesses.
                    let d = self.value(b, *dst, Want::Addr(0))?;
                    let s = self.value(b, *src, Want::Addr(0))?;
                    let m = Mem::Int(*n as u8, false);
                    let (load, align) = self.load_op(m)?;
                    let (store, _) = self.store_op(m)?;
                    self.op(load);
                    self.memarg(align, s);
                    self.op(store);
                    self.memarg(align, d);
                } else {
                    self.addr_exact(b, *dst)?;
                    self.addr_exact(b, *src)?;
                    self.aconst(*n as i64);
                    self.fc(10);
                    self.op(0);
                    self.op(0);
                }
            }
            Inst::AtomicRmw(op, Mem::Int(n, sg), _, d, addr, src) if self.shared() => {
                let (n, sg) = (*n, *sg);
                let (load, _, wide, al) = atomic_i64(n);
                if !cas_loop(*op) {
                    let o = self.value(b, *addr, Want::Addr(0))?;
                    self.value(b, *src, Want::Nat)?;
                    let base = match op { RmwOp::Add => 0x1E, RmwOp::Sub => 0x25, RmwOp::And => 0x2C, RmwOp::Or => 0x33, RmwOp::Xor => 0x3A, _ => 0x41 };
                    self.atomic(base + wide);
                    self.memarg(al, o);
                } else {
                    // no single op: a compare-exchange loop on the zero-extended old value t,
                    // retried while another thread changed it in between
                    self.last_set.0 = usize::MAX;
                    let t = self.tmp64;
                    let o = self.value(b, *addr, Want::Addr(0))?;
                    self.atomic(load);
                    self.memarg(al, o);
                    self.lset(t);
                    self.op(LOOP);
                    self.op(0x40);
                    self.ctx.push(Ctx::Plain);
                    self.lget(t);
                    let o = self.value(b, *addr, Want::Addr(0))?;
                    self.lget(t);
                    // the source in the old value's domain: sign-extended for a signed compare,
                    // zero-extended for an unsigned one
                    let operand = |fx: &mut Self, signed: bool| -> Result<(), String> {
                        fx.value(b, *src, Want::Nat)?;
                        if n < 8 {
                            if signed {
                                fx.sext64(n);
                            } else {
                                fx.i64c(((1u64 << (8 * n)) - 1) as i64);
                                fx.op(I64_AND);
                            }
                        }
                        Ok(())
                    };
                    let old = |fx: &mut Self, signed: bool| {
                        fx.lget(t);
                        if signed && n < 8 {
                            fx.sext64(n);
                        }
                    };
                    match op {
                        RmwOp::Nand => {
                            self.lget(t);
                            self.value(b, *src, Want::Nat)?;
                            self.op(I64_AND);
                            self.i64c(-1);
                            self.op(I64_XOR);
                        }
                        _ => {
                            let signed = matches!(op, RmwOp::Max | RmwOp::Min);
                            old(self, signed);
                            operand(self, signed)?;
                            old(self, signed);
                            operand(self, signed)?;
                            self.op(match op {
                                RmwOp::Max => 0x55,
                                RmwOp::Min => 0x53,
                                RmwOp::UMax => 0x56,
                                _ => 0x54,
                            });
                            self.op(SELECT);
                        }
                    }
                    self.atomic(0x48 + wide);
                    self.memarg(al, o);
                    self.op(LTEE);
                    self.u(t as u64);
                    self.op(0x52);
                    self.op(BR_IF);
                    self.op(0);
                    self.ctx.pop();
                    self.op(END);
                    self.lget(t);
                }
                if sg && n < 8 {
                    self.sext64(n);
                }
                self.set(*d);
            }
            Inst::AtomicRmw(op, m, _, d, addr, src) => {
                // the address (and a min/max source) is read twice: a value just set must stay in
                // its local (the tee shortcut would drop the set for a single counted use)
                self.last_set.0 = usize::MAX;
                let t = self.tmp64;
                let (lop, lal) = self.load_op(*m)?;
                let (sop, sal) = self.store_op(*m)?;
                self.addr_exact(b, *addr)?;
                self.op(lop);
                self.memarg(lal, 0);
                self.lset(t);
                self.addr_exact(b, *addr)?;
                match op {
                    RmwOp::Xchg => {
                        self.value(b, *src, Want::Nat)?;
                    }
                    RmwOp::Add | RmwOp::Sub | RmwOp::And | RmwOp::Or | RmwOp::Xor | RmwOp::Nand => {
                        self.lget(t);
                        self.value(b, *src, Want::Nat)?;
                        match op {
                            RmwOp::Add => self.op(I64_ADD),
                            RmwOp::Sub => self.op(I64_SUB),
                            RmwOp::And => self.op(I64_AND),
                            RmwOp::Or => self.op(I64_OR),
                            RmwOp::Xor => self.op(I64_XOR),
                            _ => {
                                self.op(I64_AND);
                                self.i64c(-1);
                                self.op(I64_XOR);
                            }
                        }
                    }
                    RmwOp::Max | RmwOp::Min | RmwOp::UMax | RmwOp::UMin => {
                        self.lget(t);
                        self.value(b, *src, Want::Nat)?;
                        self.lget(t);
                        self.value(b, *src, Want::Nat)?;
                        self.op(match op {
                            RmwOp::Max => 0x55,
                            RmwOp::Min => 0x53,
                            RmwOp::UMax => 0x56,
                            _ => 0x54,
                        });
                        self.op(SELECT);
                    }
                }
                self.op(sop);
                self.memarg(sal, 0);
                self.lget(t);
                self.set(*d);
            }
            Inst::AtomicCas(Mem::Int(n, sg), _, _, d, addr, exp, new) if self.shared() => {
                let (n, sg) = (*n, *sg);
                let (_, _, wide, al) = atomic_i64(n);
                let o = self.value(b, *addr, Want::Addr(0))?;
                self.value(b, *exp, Want::Nat)?;
                if sg && n < 8 {
                    // the zero-extended form the narrow compare reads
                    self.i64c(((1u64 << (8 * n)) - 1) as i64);
                    self.op(I64_AND);
                }
                self.value(b, *new, Want::Nat)?;
                self.atomic(0x48 + wide);
                self.memarg(al, o);
                if sg && n < 8 {
                    self.sext64(n);
                }
                self.set(*d);
            }
            Inst::AtomicCas(m, _, _, d, addr, exp, new) => {
                self.last_set.0 = usize::MAX;
                let t = self.tmp64;
                let (lop, lal) = self.load_op(*m)?;
                let (sop, sal) = self.store_op(*m)?;
                self.addr_exact(b, *addr)?;
                self.op(lop);
                self.memarg(lal, 0);
                self.lset(t);
                self.lget(t);
                self.value(b, *exp, Want::Nat)?;
                self.op(0x51);
                self.op(IF);
                self.op(0x40);
                self.ctx.push(Ctx::If);
                self.addr_exact(b, *addr)?;
                self.value(b, *new, Want::Nat)?;
                self.op(sop);
                self.memarg(sal, 0);
                self.ctx.pop();
                self.op(END);
                self.lget(t);
                self.set(*d);
            }
            Inst::Coverage(_) => return Err("native coverage probe in wasm output".into()),
            // (removed by the coroutine transform before any pass)
            Inst::StorageDead(..) => {}
            Inst::Fence(_, single) => {
                if self.shared() && !*single {
                    self.atomic(0x03);
                    self.op(0);
                }
            }
            Inst::FpEnv(false, d) => {
                self.i64c(0);
                self.set(*d);
            }
            Inst::FpEnv(true, _) => {}
            Inst::Cpuid(ds, ..) => {
                for d in self.f.ops.vregs(*ds) {
                    self.i64c(0);
                    self.set(*d);
                }
            }
            Inst::Xgetbv(d, _) => {
                self.i64c(0);
                self.set(*d);
            }
            other => return Err(format!("instruction without a wasm form: {:?}", other)),
        }
        Ok(())
    }

    /// Pushes `v` as an address with no memarg offset left over.
    fn addr_exact(&mut self, b: u32, v: VReg) -> Result<(), String> {
        let o = self.value(b, v, Want::Addr(0))?;
        if o != 0 {
            self.aconst(o as i64);
            self.a_op(I32_ADD, I64_ADD);
        }
        Ok(())
    }

    fn emit_block(&mut self, b: u32) -> Result<(), String> {
        let n = self.f.blocks.insts(b as usize).len();
        let invoke = matches!(self.f.blocks[b as usize].term, Term::Invoke(..));
        for i in 0..n {
            if invoke && i + 1 == n {
                break;
            }
            if !self.folded[b as usize][i] {
                let at = (self.out.len(), self.ctx_claimed);
                self.stmt(b, i)?;
                self.note_ctx(b, i, at);
            }
        }
        let at = (self.out.len(), self.ctx_claimed);
        let r = self.term(b);
        self.note_ctx(b, n.saturating_sub(1), at);
        r
    }

    /// Attributes the bytes emitted since `at` (output length, bytes claimed then), less what
    /// nested blocks claimed meanwhile, to the inline context of statement `i` of block `b`.
    fn note_ctx(&mut self, b: u32, i: usize, at: (usize, i64)) {
        if let Some(m) = self.ctx_bytes.as_mut() {
            let ctx = self.f.blocks.pos(b as usize).get(i).map_or(0, |p| crate::rir::pos_ctx(p));
            let own = (self.out.len() as i64 - at.0 as i64) - (self.ctx_claimed - at.1);
            *m.entry(ctx).or_insert(0) += own;
            self.ctx_claimed += own;
        }
    }

    fn restore_sp(&mut self) {
        if self.sp0 != NONE {
            self.lget(self.sp0);
            self.out.extend_from_slice(&[GSET, 0]);
        } else if self.publish_sp {
            self.lget(self.fp);
            self.aconst(self.frame as i64);
            self.a_op(I32_ADD, I64_ADD);
            self.out.extend_from_slice(&[GSET, 0]);
        }
    }

    fn term(&mut self, b: u32) -> Result<(), String> {
        match &self.f.blocks[b as usize].term {
            Term::Jump(x) => self.do_branch(b, *x)?,
            Term::Branch(c, x, y) => self.branch(b, *c, *x, *y)?,
            // (made by the native back ends' compares_into_readers only)
            Term::BranchCmp(..) => return Err(format!("{}: b{}: a compare-and-branch reaches the wasm back end", self.f.name(), b)),
            t @ any_ret!() => {
                let vs = self.f.ops.as_ret(t).unwrap();
                for (k, v) in vs.iter().enumerate() {
                    let narrow = self.sigs[self.me].ret.get(k).is_some_and(|x| *x != 0);
                    self.value(b, *v, if narrow { Want::Low } else { Want::Nat })?;
                }
                if self.exit {
                    let d = self.depth(Ctx::Exit).unwrap();
                    self.br(d);
                } else {
                    self.restore_sp();
                    self.op(RETURN);
                    self.transfer();
                    self.last_ret = self.out.len();
                }
            }
            Term::Unreachable => {
                if !self.o.compact_branches || self.last_transfer != self.out.len() {
                    self.op(0x00);
                    self.transfer();
                }
            }
            Term::Resume => {
                self.sh.uses_tag = true;
                self.op(THROW);
                self.op(0);
                self.transfer();
            }
            Term::Invoke(normal, unwind) => {
                self.sh.uses_tag = true;
                let i = self.f.blocks.insts(b as usize).len() - 1;
                if !self.o.exnref {
                    // try { call } catch_all { sp back; unwind path } ; normal path
                    self.open(TRY, Ctx::Plain);
                    self.stmt(b, i)?;
                    self.op(CATCH_ALL);
                    if self.fp != NONE {
                        self.lget(self.fp);
                        self.out.extend_from_slice(&[GSET, 0]);
                    }
                    self.do_branch(b, *unwind)?;
                    self.ctx.pop();
                    self.op(END);
                    return self.do_branch(b, *normal);
                }
                self.open(BLOCK, Ctx::Plain);
                self.branches += 1;
                self.op(TRY_TABLE);
                self.op(0x40);
                self.op(1);
                self.op(2);
                self.op(0);
                self.ctx.push(Ctx::Plain);
                self.stmt(b, i)?;
                self.ctx.pop();
                self.op(END);
                self.do_branch(b, *normal)?;
                self.close();
                if self.fp != NONE {
                    self.lget(self.fp);
                    self.out.extend_from_slice(&[GSET, 0]);
                }
                self.do_branch(b, *unwind)?;
            }
            Term::Switch(v, tab) => self.switch(b, *v, self.f.ops.switch(*tab))?,
        }
        Ok(())
    }

    /// The label depth a branch from `src` to `t` takes, or None when `t`'s code goes inline.
    fn brable(&self, src: u32, t: u32) -> Option<u32> {
        if self.dispatch {
            return None;
        }
        let back = self.cfg.ix[t as usize] <= self.cfg.ix[src as usize];
        if back {
            self.depth(Ctx::Loop(t))
        } else if self.cfg.merge[t as usize] {
            self.depth(Ctx::Block(t))
        } else {
            None
        }
    }

    fn do_branch(&mut self, src: u32, t: u32) -> Result<(), String> {
        if self.dispatch {
            self.i32c(self.cfg.ix[t as usize] as i32);
            self.lset(self.lbl);
            let d = self.depth(Ctx::Loop(DISPATCH)).unwrap();
            self.br(d);
            return Ok(());
        }
        match self.brable(src, t) {
            Some(d) => {
                self.br(d);
                Ok(())
            }
            None => self.do_tree(t),
        }
    }

    fn branch(&mut self, b: u32, c: VReg, t: u32, e: u32) -> Result<(), String> {
        if self.dispatch {
            self.i32c(self.cfg.ix[t as usize] as i32);
            self.i32c(self.cfg.ix[e as usize] as i32);
            self.value(b, c, Want::Truthy)?;
            self.op(SELECT);
            self.lset(self.lbl);
            let d = self.depth(Ctx::Loop(DISPATCH)).unwrap();
            self.br(d);
            return Ok(());
        }
        let (mut bt, mut be) = (self.brable(b, t), self.brable(b, e));
        if self.o.compact_branches && bt.is_none() && be.is_none() && (!self.publish_sp || self.exit) {
            // A conditional void return can target the implicit function
            // label, or the shared epilogue for a published frame.
            let empty_return = |x: u32| {
                let block = self.f.blocks.at(x as usize);
                block.insts.is_empty() && matches!(self.f.ops.as_ret(&block.term), Some(v) if v.is_empty())
            };
            let exit = if self.exit { self.depth(Ctx::Exit) } else { Some(self.ctx.len() as u32) };
            if empty_return(t) { bt = exit; } else if empty_return(e) { be = exit; }
        }
        // a plain local tests cheapest inverted (i64.eqz)
        let tree = self.fold_def[c.0 as usize].0 != NONE;
        match (bt, be) {
            (Some(0), Some(de)) if self.o.compact_branches && matches!(self.ctx.last(), Some(Ctx::Block(_))) => {
                // Leave the fallthrough last so close() can remove it. A
                // loop's depth zero would jump back to its header instead.
                self.value(b, c, Want::Inverted)?;
                self.br_if(de);
                self.br(0);
            }
            (Some(dt), Some(de)) => {
                self.value(b, c, Want::Truthy)?;
                self.br_if(dt);
                self.br(de);
            }
            (None, Some(de)) => {
                self.value(b, c, Want::Inverted)?;
                self.br_if(de);
                self.do_tree(t)?;
            }
            (Some(dt), None) => {
                self.value(b, c, Want::Truthy)?;
                self.br_if(dt);
                self.do_tree(e)?;
            }
            (None, None) => {
                let mut positive = tree || self.o.compact_branches && self.nk[c.0 as usize] != 0;
                if self.o.compact_branches {
                    let traps = |x: u32| matches!(self.f.blocks[x as usize].term, Term::Unreachable | Term::Resume);
                    if traps(t) != traps(e) { positive = traps(t); }
                }
                let (first, second, w) = if positive { (t, e, Want::Truthy) } else { (e, t, Want::Inverted) };
                self.value(b, c, w)?;
                self.open(IF, Ctx::If);
                self.do_tree(first)?;
                let then_br = self.tail_br();
                // A returning or trapping arm has no fallthrough. Emit the
                // other arm outside the if, at its actual label depth.
                if self.o.compact_branches && then_br.is_none() && self.last_transfer == self.out.len() {
                    self.ctx.pop();
                    self.op(END);
                    return self.do_tree(second);
                }
                self.op(ELSE);
                self.do_tree(second)?;
                let else_br = self.tail_br();
                self.ctx.pop();
                // both arms leave for the same label beyond the `if` (a merge): one branch after
                // it instead (a fallthrough when the label's block ends there: `close`)
                // (not a return's branch with its result on the stack)
                let carries = |s: &Self, d: u32| s.exit_vals && s.ctx.len() >= d as usize && s.ctx[s.ctx.len() - d as usize] == Ctx::Exit;
                match (then_br, else_br) {
                    (Some((ts, d)), Some((es, d2))) if d == d2 && d >= 1 && !carries(self, d) => {
                        let te = ts + 1 + uleb_len(d as u64);
                        self.out.truncate(es);
                        self.cut(ts, te);
                        self.branches -= 2;
                        self.op(END);
                        self.br(d - 1);
                    }
                    _ => self.op(END),
                }
            }
        }
        Ok(())
    }

    fn narrow_switch<'t>(&self, v: VReg, tab: &'t SwitchTable) -> Option<(i64, &'t [u32])> {
        if !self.o.compact_switch { return None; }
        narrow_switch(self.nk[v.0 as usize], tab, self.o.compressed_data)
    }

    fn switch_temp(&self, v: VReg, tab: &SwitchTable) -> bool {
        tab.min != 0 || self.fold_def[v.0 as usize].0 != NONE || self.nk[v.0 as usize] != 0
    }

    fn switch(&mut self, b: u32, v: VReg, tab: &SwitchTable) -> Result<(), String> {
        // distinct successors placed inline get a block each (innermost = first)
        let inl: Vec<u32> = tab.succ.iter().copied().filter(|s| self.brable(b, *s).is_none()).collect();
        for _ in &inl {
            self.open(BLOCK, Ctx::Plain);
        }
        let narrow = self.narrow_switch(v, tab);
        let (min, mut targets) = narrow.unwrap_or((tab.min, tab.targets.as_slice()));
        if self.o.compact_switch {
            while targets.last() == Some(&tab.default) {
                targets = &targets[..targets.len() - 1];
            }
        }
        let len = targets.len() as i64;
        if narrow.is_some() {
            self.value(b, v, Want::Low)?;
            if min != 0 {
                self.i32c(min as i32);
                self.op(I32_SUB);
            }
        } else {
            // An out-of-range wide value can alias a case after truncation.
            // Clamp it to the default index before br_table.
            let index = if self.switch_temp(v, tab) {
                self.value(b, v, Want::Nat)?;
                if tab.min != 0 {
                    self.i64c(tab.min);
                    self.op(I64_SUB);
                }
                self.op(LTEE);
                self.u(self.tmp64 as u64);
                self.tmp64
            } else {
                let l = self.loc[v.0 as usize];
                self.lget(l);
                l
            };
            self.op(WRAP);
            self.i32c(len as i32);
            self.lget(index);
            self.i64c(len);
            self.op(0x54);
            self.op(SELECT);
        }
        let depth_of = |s: &Self, t: u32| -> u32 {
            match inl.iter().position(|x| *x == t) {
                Some(k) => k as u32,
                None => s.brable(b, t).unwrap(),
            }
        };
        self.branches += 1;
        self.op(BR_TABLE);
        self.u(targets.len() as u64);
        for &t in targets {
            let d = depth_of(self, t);
            self.u(d as u64);
        }
        let d = depth_of(self, tab.default);
        self.u(d as u64);
        self.transfer();
        for s in inl.clone() {
            self.ctx.pop();
            self.op(END);
            self.do_branch(b, s)?;
        }
        Ok(())
    }

    fn do_tree(&mut self, x: u32) -> Result<(), String> {
        let mut ys: Vec<u32> = self.cfg.kids[x as usize].iter().copied().filter(|k| self.cfg.merge[*k as usize]).collect();
        ys.sort_by_key(|k| self.cfg.ix[*k as usize]);
        if self.cfg.loop_hdr[x as usize] {
            self.open(LOOP, Ctx::Loop(x));
            self.node_within(x, &ys)?;
            self.ctx.pop();
            self.op(END);
        } else {
            self.node_within(x, &ys)?;
        }
        Ok(())
    }

    fn node_within(&mut self, x: u32, ys: &[u32]) -> Result<(), String> {
        match ys.split_last() {
            Some((&yn, rest)) => {
                let start = self.out.len();
                let branches = self.branches;
                self.open(BLOCK, Ctx::Block(yn));
                self.node_within(x, rest)?;
                self.close();
                // No label in or beyond this block is referenced. Removing
                // its delimiters cannot change a relative branch depth.
                if self.o.compact_branches && self.branches == branches {
                    self.out.pop();
                    self.cut(start, start + 2);
                }
                self.do_tree(yn)
            }
            None => self.emit_block(x),
        }
    }

    fn emit_dispatch(&mut self) -> Result<(), String> {
        let rpo = self.cfg.rpo.clone();
        let n = rpo.len();
        self.open(LOOP, Ctx::Loop(DISPATCH));
        for _ in 0..n {
            self.open(BLOCK, Ctx::Plain);
        }
        self.lget(self.lbl);
        self.branches += 1;
        self.op(BR_TABLE);
        self.u(n as u64 - 1);
        for k in 0..n - 1 {
            self.u(k as u64);
        }
        self.u(n as u64 - 1);
        self.transfer();
        for b in rpo {
            self.ctx.pop();
            self.op(END);
            self.emit_block(b)?;
        }
        self.ctx.pop();
        self.op(END);
        Ok(())
    }
}

// ------------------------------------------------------------ helpers

/// A read-modify-write without a single threads-proposal op: a compare-exchange loop.
fn cas_loop(op: RmwOp) -> bool {
    matches!(op, RmwOp::Nand | RmwOp::Max | RmwOp::Min | RmwOp::UMax | RmwOp::UMin)
}

/// The i64 atomic forms of an `n`-byte access: (load, store, the read-modify-write op's
/// distance from its i32 form, alignment).
fn atomic_i64(n: u8) -> (u8, u8, u8, u32) {
    match n {
        1 => (0x14, 0x1B, 4, 0),
        2 => (0x15, 0x1C, 5, 1),
        4 => (0x16, 0x1D, 6, 2),
        _ => (0x11, 0x18, 1, 3),
    }
}

/// An address constant of the memory's address type.
fn addr_const(c: &mut Vec<u8>, o: &Options, v: u64) {
    if o.memory64 {
        c.push(I64C);
        sleb(c, v as i64);
    } else {
        c.push(I32C);
        sleb(c, v as u32 as i32 as i64);
    }
}

fn helper_body(o: &Options, h: Helper, sh: &mut Shared, fn_ix: &FnIx) -> Body {
    let _ = fn_ix;
    use Val::*;
    let fv = |d: bool| if d { F64 } else { F32 };
    let mut c: Vec<u8> = Vec::new();
    let mut locals: Vec<(u32, Val)> = Vec::new();
    let mut fix: Vec<(u32, Fix)> = Vec::new();
    let g = |c: &mut Vec<u8>, l: u8| {
        c.push(LGET);
        c.push(l);
    };
    let (params, results): (Vec<Val>, Vec<Val>) = match h {
        Helper::FMinNum(d) | Helper::FMaxNum(d) => {
            // a NaN operand yields the other one
            let t = fv(d);
            let (ne, mm) = if d { (0x62, if matches!(h, Helper::FMinNum(_)) { 0xA4 } else { 0xA5 }) } else { (0x5C, if matches!(h, Helper::FMinNum(_)) { 0x96 } else { 0x97 }) };
            g(&mut c, 1);
            g(&mut c, 0);
            g(&mut c, 0);
            g(&mut c, 1);
            c.push(mm);
            g(&mut c, 1);
            g(&mut c, 1);
            c.push(ne);
            c.push(SELECT); // b is NaN ? a : min(a, b)
            g(&mut c, 0);
            g(&mut c, 0);
            c.push(ne);
            c.push(SELECT); // a is NaN ? b : that
            (vec![t, t], vec![t])
        }
        Helper::FMinLt(d) | Helper::FMaxGt(d) => {
            let t = fv(d);
            let cmp = match (h, d) {
                (Helper::FMinLt(_), true) => 0x63,
                (Helper::FMinLt(_), false) => 0x5D,
                (_, true) => 0x64,
                _ => 0x5E,
            };
            g(&mut c, 0);
            g(&mut c, 1);
            g(&mut c, 0);
            g(&mut c, 1);
            c.push(cmp);
            c.push(SELECT);
            (vec![t, t], vec![t])
        }
        Helper::RoundAway(d) => {
            let t = fv(d);
            locals.push((1, t));
            let (trunc, sub, abs, ge, add, copysign) = if d { (0x9D, 0xA1, 0x99, 0x66, 0xA0, 0xA6) } else { (0x8F, 0x93, 0x8B, 0x60, 0x92, 0x98) };
            // t = trunc(x)
            g(&mut c, 0);
            c.push(trunc);
            c.push(LSET);
            c.push(1);
            // select(t + copysign(1, x), t, |x - t| >= 0.5)
            g(&mut c, 1);
            c.push(I32C);
            c.push(1);
            c.push(if d { 0xB7 } else { 0xB2 });
            g(&mut c, 0);
            c.push(copysign);
            c.push(add);
            g(&mut c, 1);
            g(&mut c, 0);
            g(&mut c, 1);
            c.push(sub);
            c.push(abs);
            if d {
                c.push(F64C);
                c.extend_from_slice(&0.5f64.to_bits().to_le_bytes());
            } else {
                c.push(F32C);
                c.extend_from_slice(&0.5f32.to_bits().to_le_bytes());
            }
            c.push(ge);
            c.push(SELECT);
            (vec![t], vec![t])
        }
        Helper::MulHi(signed) => {
            // 64x64 -> high 64 from 32-bit halves; locals 2..5: lo*lo>>32, mid parts
            locals.push((4, I64));
            let m32 = |c: &mut Vec<u8>| {
                c.push(I64C);
                sleb(c, 0xFFFF_FFFF);
                c.push(I64_AND);
            };
            let s32 = |c: &mut Vec<u8>| {
                c.push(I64C);
                c.push(32);
                c.push(I64_SHR_U);
            };
            // l2 = a_lo * b_hi ; l3 = a_hi * b_lo
            g(&mut c, 0);
            m32(&mut c);
            g(&mut c, 1);
            s32(&mut c);
            c.push(I64_MUL);
            c.push(LSET);
            c.push(2);
            g(&mut c, 0);
            s32(&mut c);
            g(&mut c, 1);
            m32(&mut c);
            c.push(I64_MUL);
            c.push(LSET);
            c.push(3);
            // l4 = (a_lo*b_lo >> 32) + (l2 & M) + (l3 & M)
            g(&mut c, 0);
            m32(&mut c);
            g(&mut c, 1);
            m32(&mut c);
            c.push(I64_MUL);
            s32(&mut c);
            g(&mut c, 2);
            m32(&mut c);
            c.push(I64_ADD);
            g(&mut c, 3);
            m32(&mut c);
            c.push(I64_ADD);
            c.push(LSET);
            c.push(4);
            // hi = a_hi*b_hi + (l2>>32) + (l3>>32) + (l4>>32)
            g(&mut c, 0);
            s32(&mut c);
            g(&mut c, 1);
            s32(&mut c);
            c.push(I64_MUL);
            g(&mut c, 2);
            s32(&mut c);
            c.push(I64_ADD);
            g(&mut c, 3);
            s32(&mut c);
            c.push(I64_ADD);
            g(&mut c, 4);
            s32(&mut c);
            c.push(I64_ADD);
            if signed {
                // - (a < 0 ? b : 0) - (b < 0 ? a : 0)
                g(&mut c, 1);
                g(&mut c, 0);
                c.push(I64C);
                c.push(63);
                c.push(I64_SHR_S);
                c.push(I64_AND);
                c.push(I64_SUB);
                g(&mut c, 0);
                g(&mut c, 1);
                c.push(I64C);
                c.push(63);
                c.push(I64_SHR_S);
                c.push(I64_AND);
                c.push(I64_SUB);
            }
            (vec![I64, I64], vec![I64])
        }
        Helper::Bswap => {
            // ((x & 0x00ff..) << 8 | (x >> 8) & 0x00ff..), then 16, then rotate 32
            let step = |c: &mut Vec<u8>, mask: u64, sh: i64| {
                c.push(LGET);
                c.push(0);
                c.push(I64C);
                sleb(c, mask as i64);
                c.push(I64_AND);
                c.push(I64C);
                sleb(c, sh);
                c.push(I64_SHL);
                c.push(LGET);
                c.push(0);
                c.push(I64C);
                sleb(c, sh);
                c.push(I64_SHR_U);
                c.push(I64C);
                sleb(c, mask as i64);
                c.push(I64_AND);
                c.push(I64_OR);
                c.push(LSET);
                c.push(0);
            };
            step(&mut c, 0x00FF_00FF_00FF_00FF, 8);
            step(&mut c, 0x0000_FFFF_0000_FFFF, 16);
            g(&mut c, 0);
            c.push(I64C);
            c.push(32);
            c.push(0x89);
            (vec![I64], vec![I64])
        }
        Helper::Rev => {
            let step = |c: &mut Vec<u8>, mask: u64, sh: i64| {
                c.push(LGET);
                c.push(0);
                c.push(I64C);
                sleb(c, mask as i64);
                c.push(I64_AND);
                c.push(I64C);
                sleb(c, sh);
                c.push(I64_SHL);
                c.push(LGET);
                c.push(0);
                c.push(I64C);
                sleb(c, sh);
                c.push(I64_SHR_U);
                c.push(I64C);
                sleb(c, mask as i64);
                c.push(I64_AND);
                c.push(I64_OR);
                c.push(LSET);
                c.push(0);
            };
            step(&mut c, 0x5555_5555_5555_5555, 1);
            step(&mut c, 0x3333_3333_3333_3333, 2);
            step(&mut c, 0x0F0F_0F0F_0F0F_0F0F, 4);
            g(&mut c, 0);
            let i = sh.helper(Helper::Bswap);
            c.push(CALL);
            fix.push((c.len() as u32, Fix::Func(FRef::Helper(i))));
            (vec![I64], vec![I64])
        }
        Helper::Fma64 => {
            // a*b + c with the product's error term (Dekker): exact product split, one sum
            // locals: 3 p, 4 e (product error), 5 s, 6 hi_a, 7 lo_a, 8 hi_b, 9 lo_b
            locals.push((7, F64));
            let split = |c: &mut Vec<u8>, x: u8, hi: u8, lo: u8| {
                // t = x * 134217729; hi = t - (t - x); lo = x - hi
                c.push(LGET);
                c.push(x);
                c.push(F64C);
                c.extend_from_slice(&134217729.0f64.to_bits().to_le_bytes());
                c.push(0xA2);
                c.push(LTEE);
                c.push(hi);
                c.push(LGET);
                c.push(hi);
                c.push(LGET);
                c.push(x);
                c.push(0xA1);
                c.push(0xA1);
                c.push(LTEE);
                c.push(hi);
                c.push(LGET);
                c.push(x);
                c.push(LGET);
                c.push(hi);
                c.push(0xA1);
                c.push(LSET);
                c.push(lo);
                c.push(DROP);
            };
            split(&mut c, 0, 6, 7);
            split(&mut c, 1, 8, 9);
            // p = b * a (a NaN operand: b's, a's, then c's first through the engine's f64 ops on
            // x86-64, as the native fused op; rir::fma_nan_f64)
            g(&mut c, 1);
            g(&mut c, 0);
            c.push(0xA2);
            c.push(LSET);
            c.push(3);
            // e = ((hi_a*hi_b - p) + hi_a*lo_b + lo_a*hi_b) + lo_a*lo_b
            g(&mut c, 6);
            g(&mut c, 8);
            c.push(0xA2);
            g(&mut c, 3);
            c.push(0xA1);
            g(&mut c, 6);
            g(&mut c, 9);
            c.push(0xA2);
            c.push(0xA0);
            g(&mut c, 7);
            g(&mut c, 8);
            c.push(0xA2);
            c.push(0xA0);
            g(&mut c, 7);
            g(&mut c, 9);
            c.push(0xA2);
            c.push(0xA0);
            c.push(LSET);
            c.push(4);
            // s = p + c; err = (p - (s - bb)) + (c - bb), bb = s - p; result = s + (err + e)
            g(&mut c, 3);
            g(&mut c, 2);
            c.push(0xA0);
            c.push(LTEE);
            c.push(5);
            // bb in local 6
            g(&mut c, 5);
            g(&mut c, 3);
            c.push(0xA1);
            c.push(LSET);
            c.push(6);
            g(&mut c, 3);
            g(&mut c, 5);
            g(&mut c, 6);
            c.push(0xA1);
            c.push(0xA1);
            g(&mut c, 2);
            g(&mut c, 6);
            c.push(0xA1);
            c.push(0xA0);
            g(&mut c, 4);
            c.push(0xA0);
            c.push(0xA0);
            // exact when the product is finite, else the plain sum: select(exact, p + c, p - p == p - p)
            g(&mut c, 3);
            g(&mut c, 2);
            c.push(0xA0);
            g(&mut c, 3);
            g(&mut c, 3);
            c.push(0xA1);
            g(&mut c, 3);
            g(&mut c, 3);
            c.push(0xA1);
            c.push(0x61);
            c.push(SELECT);
            (vec![F64, F64, F64], vec![F64])
        }
        Helper::Builtin(bi, ty) => {
            let t = sh.types[ty as usize].clone();
            // an i64 argument as an address
            let aw = |c: &mut Vec<u8>, l: u8| {
                c.push(LGET);
                c.push(l);
                if !o.memory64 {
                    c.push(WRAP);
                }
            };
            let (acst, aty) = if o.memory64 { (I64C, I64) } else { (I32C, I32) };
            match bi {
                Builtin::MemorySize | Builtin::MemoryGrow => {
                    // The std ABI uses i64 RIR registers, including wasm32 usize.
                    if bi == Builtin::MemoryGrow {
                        aw(&mut c, 1);
                    }
                    c.extend_from_slice(&[if bi == Builtin::MemoryGrow { 0x40 } else { 0x3f }, 0]);
                    if !o.memory64 {
                        c.push(0xad); // i64.extend_i32_u (including wasm32 usize::MAX)
                    }
                }
                Builtin::AtomicWait32 | Builtin::AtomicNotify => {
                    if o.shared_max_pages.is_some() {
                        aw(&mut c, 0);
                        g(&mut c, 1);
                        c.push(WRAP);
                        if bi == Builtin::AtomicWait32 { g(&mut c, 2); }
                        c.extend_from_slice(&[0xfe, if bi == Builtin::AtomicWait32 { 1 } else { 0 }, 2, 0]);
                        c.push(0xad);
                    } else if bi == Builtin::AtomicNotify {
                        c.extend_from_slice(&[I64C, 0]);
                    } else {
                        aw(&mut c, 0);
                        c.extend_from_slice(&[0x28, 2, 0]); // i32.load
                        g(&mut c, 1);
                        c.extend_from_slice(&[WRAP, 0x46, 0x04, 0x40, 0x00, 0x0b]);
                        c.extend_from_slice(&[I64C, 1]);
                    }
                }
                Builtin::AtomicWait64 => {
                    aw(&mut c, 0);
                    if o.shared_max_pages.is_some() {
                        g(&mut c, 1);
                        g(&mut c, 2);
                        c.extend_from_slice(&[0xFE, 0x02, 3, 0, EXT_U]);
                    } else {
                        c.extend_from_slice(&[0x29, 3, 0]); // i64.load
                        g(&mut c, 1);
                        c.extend_from_slice(&[0x51, IF, 0x40, 0x00, END, I64C, 1]);
                    }
                }
                Builtin::Memcpy | Builtin::Memmove | Builtin::Memset => {
                    aw(&mut c, 0);
                    if bi == Builtin::Memset {
                        g(&mut c, 1);
                        c.push(WRAP);
                    } else {
                        aw(&mut c, 1);
                    }
                    aw(&mut c, 2);
                    c.push(0xFC);
                    c.push(if bi == Builtin::Memset { 11 } else { 10 });
                    c.push(0);
                    if bi != Builtin::Memset {
                        c.push(0);
                    }
                    if !t.results.is_empty() {
                        g(&mut c, 0);
                    }
                }
                Builtin::Nop | Builtin::One => {
                    let k = (bi == Builtin::One) as u8;
                    for r in &t.results {
                        match r {
                            I32 => c.extend_from_slice(&[I32C, k]),
                            I64 => c.extend_from_slice(&[I64C, k]),
                            F32 => {
                                c.push(F32C);
                                c.extend_from_slice(&[0; 4]);
                            }
                            F64 => {
                                c.push(F64C);
                                c.extend_from_slice(&[0; 8]);
                            }
                            V128 => c.extend_from_slice(&[I32C, 0, 0xFD, 17]),
                        }
                    }
                }
                Builtin::KeyCreate => {
                    // the counter is word 0; key k's value is word k
                    let kb = sh.keys_base as i64;
                    locals.push((1, I64));
                    let l = t.params.len() as u8;
                    c.push(acst);
                    sleb(&mut c, kb);
                    c.push(acst);
                    sleb(&mut c, kb);
                    c.extend_from_slice(&[0x29, 3, 0, I64C, 1, I64_ADD, LTEE, l, 0x37, 3, 0]);
                    g(&mut c, l);
                    if t.results.first() == Some(&I32) {
                        c.push(WRAP);
                    }
                }
                Builtin::KeyGet | Builtin::KeySet => {
                    let kb = sh.keys_base;
                    // the key's word: key << 3 (an address)
                    g(&mut c, 0);
                    if o.memory64 {
                        if t.params[0] == I32 {
                            c.push(EXT_U);
                        }
                        c.extend_from_slice(&[I64C, 3, 0x86]);
                    } else {
                        if t.params[0] == I64 {
                            c.push(WRAP);
                        }
                        c.extend_from_slice(&[I32C, 3, 0x74]);
                    }
                    if bi == Builtin::KeySet {
                        g(&mut c, 1);
                        c.push(0x37);
                    } else {
                        c.push(0x29);
                    }
                    c.push(3);
                    uleb(&mut c, kb);
                }
                Builtin::CatchPanic if o.panic_abort => {
                    g(&mut c, 1);
                    g(&mut c, 0);
                    c.push(WRAP);
                    c.push(CALL_INDIRECT);
                    sh.uses_table = true;
                    let fty = sh.ty(FnType { params: vec![I64], results: vec![] });
                    fix.push((c.len() as u32, Fix::Type(fty)));
                    c.push(0);
                    c.extend_from_slice(&[I64C, 0]);
                }
                Builtin::CatchPanic => {
                    sh.uses_tag = true;
                    let fty = sh.ty(FnType { params: vec![I64], results: vec![] });
                    let saved_sp = t.params.len() as u8;
                    locals.push((1, aty));
                    c.extend_from_slice(&[GGET, 0, LSET, saved_sp]);
                    if o.exnref {
                        c.extend_from_slice(&[BLOCK, 0x40, TRY_TABLE, 0x40, 1, 2, 0]);
                    } else {
                        c.extend_from_slice(&[TRY, 0x40]);
                    }
                    g(&mut c, 1);
                    g(&mut c, 0);
                    c.push(WRAP);
                    c.push(CALL_INDIRECT);
                    sh.uses_table = true;
                    fix.push((c.len() as u32, Fix::Type(fty)));
                    c.push(0);
                    c.push(I64C);
                    c.push(0);
                    c.push(RETURN);
                    if o.exnref {
                        c.push(END);
                    } else {
                        c.push(CATCH_ALL);
                    }
                    c.push(END);
                    c.extend_from_slice(&[LGET, saved_sp, GSET, 0]);
                    c.push(I64C);
                    c.push(1);
                }
            }
            (t.params.clone(), t.results.clone())
        }
        Helper::InitTls => {
            // (base) -> (): this thread's block at `base`, zeroed (a worker's block may be reused)
            let (_, size, _) = sh.tls;
            g(&mut c, 0);
            c.extend_from_slice(&[GSET, GLOBAL_TLS_BASE]);
            if size > 0 {
                g(&mut c, 0);
                c.extend_from_slice(&[I32C, 0]);
                addr_const(&mut c, o, size);
                c.extend_from_slice(&[0xFC, 11, 0]);
            }
            (vec![if o.memory64 { I64 } else { I32 }], vec![])
        }
        Helper::InitMemory => {
            // () -> (): the first instance moves the flag 0 -> 1, copies the passive data in and
            // stores 2; an instance that finds 1 spins until 2 (no blocking wait: the main thread
            // may not block). Every instance drops its own segments.
            let flag = sh.init_flag;
            locals.push((1, I32));
            c.extend_from_slice(&[BLOCK, 0x40, BLOCK, 0x40]);
            addr_const(&mut c, o, flag);
            c.extend_from_slice(&[I32C, 0, I32C, 1, 0xFE, 0x48, 2, 0, LTEE, 0, I32_EQZ, IF, 0x40]);
            for &(k, at, len) in &sh.init_copies {
                // the exact shape wasm_strip reads a passive segment's address from
                addr_const(&mut c, o, at);
                c.extend_from_slice(&[I32C, 0, I32C]);
                sleb(&mut c, len as i32 as i64);
                c.extend_from_slice(&[0xFC, 8]);
                uleb(&mut c, k as u64);
                c.push(0);
            }
            addr_const(&mut c, o, flag);
            c.extend_from_slice(&[I32C, 2, 0xFE, 0x17, 2, 0, BR, 2, END]);
            c.extend_from_slice(&[LGET, 0, I32C, 1, 0x46, BR_IF, 0, BR, 1, END]);
            c.extend_from_slice(&[LOOP, 0x40]);
            addr_const(&mut c, o, flag);
            c.extend_from_slice(&[0xFE, 0x10, 2, 0, I32C, 1, 0x46, BR_IF, 0, END, END]);
            for &(k, _, _) in &sh.init_copies {
                c.extend_from_slice(&[0xFC, 9]);
                uleb(&mut c, k as u64);
            }
            (vec![], vec![])
        }
        Helper::Untraced => {
            // (id: i32) -> (): the import's message, then a trap
            if o.untraced_import {
                let ty = sh.ty(FnType { params: vec![I32], results: vec![] });
                let i = sh.import("env", "u", ty);
                g(&mut c, 0);
                c.push(CALL);
                fix.push((c.len() as u32, Fix::Func(FRef::Import(i))));
            }
            c.push(0x00);
            (vec![I32], vec![])
        }
    };
    c.push(END);
    let ty = sh.ty(FnType { params, results });
    let mut body = Vec::new();
    uleb(&mut body, locals.len() as u64);
    for (n, t) in &locals {
        uleb(&mut body, *n as u64);
        body.push(*t as u8);
    }
    let hdr = body.len() as u32;
    body.extend_from_slice(&c);
    Body { bytes: body, fix: fix.into_iter().map(|(p, x)| (p + hdr, x)).collect(), ty, ctx: vec![] }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NoSymbols;
    impl Link for NoSymbols {
        fn sym(&self, _: u32) -> u64 { unreachable!() }
        fn host(&self, _: u32) -> HostBind { unreachable!() }
    }

    #[test]
    fn parallel_bodies_merge_imports_helpers_and_table_slots_in_order() {
        struct Symbols;
        impl Link for Symbols {
            fn sym(&self, _: u32) -> u64 { unreachable!() }
            fn host(&self, id: u32) -> HostBind {
                if id == 0 { HostBind::Builtin(Builtin::One) }
                else { HostBind::Import("env".into(), format!("callback{id}")) }
            }
        }
        let build = |workers, conflict| {
            let mut m = Module::new(Options { names: true, ..Default::default() });
            for id in 0..97 { m.reserve_func(id); }
            assert_eq!(m.table_index(96), 1);
            for id in (0..97).rev() {
                let mut f = Func::new(format!("f{id}"), 0);
                let p = f.vreg(Cls::I);
                let r = f.vreg(Cls::I);
                f.block();
                f.push_ret(Cls::I);
                let mut args = vec![p];
                if conflict && id == 96 { args.push(p); }
                let call = f.ops.call(Callee::Host(Sym::new(0)), [], [r]);
                f.blocks.at_mut(0).set_insts(vec![
                    Inst::FnAddr(p, id),
                    f.ops.call(Callee::Host(Sym::new(1 + id % 3)), args, []),
                    call,
                ], 0);
                f.blocks[0].term = Term::Ret1(r);
                m.add_owned_func(id, f);
            }
            m.finish_jobs(&relax_session::Options::default(), &Symbols, None, workers)
        };
        let serial = build(1, false);
        let parallel = build(4, false);
        assert!(parallel.stats.failed.is_empty());
        assert_eq!(parallel.bytes, serial.bytes);
        assert_eq!(parallel.stats.fn_ranges, serial.stats.fn_ranges);
        assert_eq!(parallel.stats.n_folded, 0);
        assert_eq!(parallel.stats.n_imports, 3);
        assert_eq!(build(4, true).stats.failed, [(96, "import env.callback1 called with conflicting boundary signatures".into())]);
    }

    fn body(f: &Func, options: Options) -> Vec<u8> {
        f.verify().unwrap();
        let mut m = Module::new(options);
        m.add_func(0, f);
        m.export_func(0, "test");
        let out = m.finish(&relax_session::Options::default(), &NoSymbols);
        assert!(out.stats.failed.is_empty(), "{:?}", out.stats.failed);
        let (_, start, len) = out.stats.fn_ranges[0];
        out.bytes[start..start + len].to_vec()
    }

    #[test]
    fn caller_folding_follows_forwarders_to_merged_bodies() {
        let mut m = Module::new(Options { compressed_data: true, ..Default::default() });
        // Slots 0 and 1 are identical. Slot 2 forwards to 1 before 1 folds
        // into 0, so callers of 0 and 2 have identical final relocations.
        let calls: [&[u32]; 7] = [&[], &[], &[1], &[0, 0], &[2, 0], &[], &[5, 0]];
        for (id, targets) in calls.into_iter().enumerate() {
            let mut f = Func::new(format!("f{id}"), 0);
            f.block();
            for &t in targets {
                let call = f.ops.call(Callee::Fn(t), [], []);
                f.blocks.at_mut(0).push(call, 0);
            }
            f.blocks[0].term = if id == 5 { Term::Unreachable } else { Term::Ret0 };
            m.add_owned_func(id as u32, f);
        }
        let out = m.finish(&relax_session::Options::default(), &NoSymbols);
        assert!(out.stats.failed.is_empty(), "{:?}", out.stats.failed);
        assert_eq!(out.stats.n_folded, 3);
        assert_eq!(out.stats.fn_sizes[4].2, 0);
        assert_ne!(out.stats.fn_sizes[6].2, 0);
    }

    #[test]
    fn copy_disappears_only_when_slots_share_storage() {
        let mut f = Func::new("copy".into(), 0);
        let [src, dst, input, result] = std::array::from_fn(|_| f.vreg(Cls::I));
        let (s, d) = (f.slot(16, 8), f.slot(16, 8));
        f.params.push(input.into());
        f.push_ret(Cls::I);
        f.block();
        let word = Mem::Int(8, false);
        f.blocks.at_mut(0).set_insts(vec![Inst::SlotAddr(src, s), Inst::SlotAddr(dst, d),
            Inst::Store(word, src, 0, input), Inst::Store(word, src, 8, input),
            Inst::Copy(dst, src, 16), Inst::Load(word, result, dst, 0)], 0);
        f.blocks[0].term = Term::Ret1(result);
        let copies = |f: &Func| body(f, Options { compressed_data: true, ..Default::default() })
            .windows(4).any(|w| w == [0xfc, 10, 0, 0]);
        assert!(!copies(&f));
        // A later read keeps the source live across the copy.
        let extra = f.vreg(Cls::I);
        f.blocks.at_mut(0).push(Inst::Load(word, extra, src, 8), 0);
        f.push_ret(Cls::I);
        f.blocks[0].term = Term::Ret2([result, extra]);
        assert!(copies(&f));
    }

    #[test]
    fn folding_preserves_calls_for_reversed_and_elided_operands() {
        struct Symbols;
        impl Link for Symbols {
            fn sym(&self, _: u32) -> u64 { unreachable!() }
            fn host(&self, id: u32) -> HostBind { HostBind::Import("env".into(), format!("read{id}")) }
        }
        for cls in [Cls::F32, Cls::F64, Cls::I] {
            let mut f = Func::new("order".into(), 0);
            let [a, b] = std::array::from_fn(|_| f.vreg(cls));
            f.block();
            let call = f.ops.call(Callee::Host(Sym::new(2)), [], [b]);
            f.blocks.at_mut(0).set_insts(vec![
                f.ops.call(Callee::Host(Sym::new(1)), [], [a]),
                call,
            ], 0);
            if cls == Cls::I {
                f.blocks.at_mut(0).push(Inst::Copy(a, b, 0), 0);
                f.blocks[0].term = Term::Ret0;
            } else {
                let [c, r] = std::array::from_fn(|_| f.vreg(cls));
                f.params.push(c.into());
                f.push_ret(cls);
                f.blocks.at_mut(0).push(Inst::FMulAdd(false, false, cls == Cls::F64, r, a, b, c), 0);
                f.blocks[0].term = Term::Ret1(r);
            }
            f.verify().unwrap();
            let sig = Sig { params: vec![0; f.params.len()], ret: vec![0; f.rets().len()] };
            let mut sh = Shared::default();
            let mut fn_ix = FnIx::default();
            fn_ix.reserve(0);
            let emitted = lower_func(&Options::default(), &f, 0, &fn_ix, &[(0, &f)], &[sig], &Symbols, &mut sh).unwrap();
            let calls: Vec<_> = emitted.fix.iter().filter_map(|&(_, fix)| match fix {
                Fix::Func(FRef::Import(i)) => Some(sh.imports[i as usize].1.as_str()),
                _ => None,
            }).collect();
            assert_eq!(calls, ["read1", "read2"]);
        }
    }

    #[test]
    fn rematerialized_constant_does_not_spill_the_load() {
        let mut f = Func::new("update".into(), 0);
        let [p, x, c, sum] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.params.push(p.into());
        f.push_ret(Cls::I);
        f.block();
        let word = Mem::Int(8, false);
        f.blocks.at_mut(0).set_insts(vec![Inst::Load(word, x, p, 0), Inst::Iconst(c, 42),
            Inst::IBin(IOp::Add, U64, sum, x, c), Inst::Store(word, p, 0, sum)], 0);
        f.blocks[0].term = Term::Ret1(c);
        let emit = |remat| body(&f, Options { sink: false, remat, ..Default::default() });
        let compact = emit(true);
        assert!(!compact.contains(&LSET));
        assert!(compact.windows(3).any(|w| w == [I64C, 42, I64_ADD]));
        assert!(compact.len() < emit(false).len());
    }

    #[test]
    fn void_branch_targets_implicit_function_label() {
        let mut f = Func::new("guard".into(), 0);
        let [p, c] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([p, c]);
        for _ in 0..3 { f.block(); }
        f.blocks[0].term = Term::Branch(c, 1, 2);
        f.blocks[1].term = Term::Ret0;
        f.blocks.at_mut(2).push(Inst::Store(Mem::Int(8, false), p, 0, c), 0);
        f.blocks[2].term = Term::Ret0;
        let compact = body(&f, Options::default());
        assert!(compact.windows(2).any(|w| w == [BR_IF, 0]));
        assert!(compact.len() < body(&f, Options { compact_branches: false, ..Default::default() }).len());
    }

    #[test]
    fn narrow_store_elides_only_bits_it_discards() {
        let mut f = Func::new("bytes".into(), 0);
        let [p, x, masked] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([p, x]);
        f.block();
        f.blocks[0].term = Term::Ret0;
        for n in [1, 2] {
            f.blocks.at_mut(0).set_insts(vec![Inst::IBinI(IOp::And, U64, masked, x, 255),
                Inst::Store(Mem::Int(n, false), p, 0, masked)], 0);
            let code = body(&f, Options::default());
            assert_eq!(code.windows(4).any(|w| w == [I32C, 0xff, 1, 0x71]), n == 2);
        }
    }

    #[test]
    fn signed_compare_of_zero_extended_words_uses_unsigned_i32() {
        let mut f = Func::new("high_bit".into(), 0);
        let [p, word, result] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.params.push(p.into());
        f.push_ret(Cls::I);
        f.block();
        f.blocks.at_mut(0).set_insts(vec![Inst::Load(Mem::Int(4, false), word, p, 0),
            Inst::ICmpI(Cond::Lt, true, result, word, 1 << 31)], 0);
        f.blocks[0].term = Term::Ret1(result);
        let code = body(&f, Options::default());
        assert!(code.ends_with(&[0x49, EXT_U, END]));
    }

    #[test]
    fn compare_can_tee_its_right_operand_without_reversing_the_test() {
        let mut f = Func::new("compare".into(), 0);
        let [p, x, word, result] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([p, x]);
        f.set_rets([Cls::I, Cls::I]);
        f.block();
        f.blocks.at_mut(0).set_insts(vec![Inst::Load(Mem::Int(8, false), word, p, 0),
            Inst::ICmp(Cond::Lt, true, result, x, word)], 0);
        f.blocks[0].term = Term::Ret2([result, word]);
        let emit = |tee| body(&f, Options { tee, ..Default::default() });
        let code = emit(true);
        assert!(code.windows(5).any(|w| w[0] == LTEE && w[2..] == [LGET, 1, 0x55]));
        assert_eq!(code.len() + 2, emit(false).len());
    }

    #[test]
    fn simd_zip_and_shift_preserve_lane_order_and_count_domain() {
        let mut f = Func::new("zip".into(), 0);
        let [a, b, zero, v, r] = std::array::from_fn(|_| f.vreg(Cls::V128));
        f.set_params([a, b]);
        f.push_ret(Cls::V128);
        f.block();
        f.blocks[0].term = Term::Ret1(r);
        f.blocks.at_mut(0).set_insts(vec![Inst::VX(VX::ZipHi(VW::H), v, a, b), Inst::VX(VX::ShrUI(VW::H, 8), r, v, v)], 0);
        let code = body(&f, Options::default());
        assert!(code.ends_with(&[LGET, 0, LGET, 1, 0xfd, 13,
            8, 9, 24, 25, 10, 11, 26, 27, 12, 13, 28, 29, 14, 15, 30, 31,
            I32C, 8, 0xfd, 0x8d, 1, END]));
        f.blocks.at_mut(0).set_insts(vec![Inst::VConst(zero, 0), Inst::VX(VX::ZipLo(VW::B), v, a, zero),
            Inst::VX(VX::ShlI(VW::S, 16), r, v, v)], 0);
        let code = body(&f, Options::default());
        assert!(code.ends_with(&[LGET, 0, 0xfd, 0x89, 1, I32C, 16, 0xfd, 0xab, 1, END]));
        assert_eq!(simd_op(VX::ShrSI(VW::D, 63)), Some(204));
        assert!(!vx_native(VX::ShrSI(VW::D, 64)));
        assert!(!vx_native(VX::ShrUI(VW::H, 16)));
        assert!(!vx_native(VX::ShlI(VW::B, 8)));
    }

    #[test]
    fn simd_widen_compare_and_inverted_any_stay_on_stack() {
        let mut f = Func::new("mask".into(), 0);
        let [p, q, wide, mask] = std::array::from_fn(|_| f.vreg(Cls::V128));
        let [x, y, cond, result] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([p, q, x, y]);
        f.push_ret(Cls::I);
        f.block();
        f.blocks.at_mut(0).set_insts(vec![Inst::VX(VX::WidenLoU(VW::B), wide, p, p),
            Inst::VX(VX::UCmp(Cond::Gt, VW::H), mask, wide, q),
            Inst::VAny(cond, mask), Inst::Sel(result, cond, x, y)], 0);
        f.blocks[0].term = Term::Ret1(result);
        let code = body(&f, Options::default());
        assert!(code.windows(5).any(|w| w == [LGET, 0, 0xfd, 0x89, 1]));
        assert!(code.windows(6).any(|w| w == [0xfd, 50, 0xfd, 83, I32_EQZ, SELECT]));
        assert!(!vx_native(VX::UCmp(Cond::Gt, VW::D)));
        assert!(!vx_native(VX::AddSatS(VW::S)));
    }

    #[test]
    fn narrow_switch_respects_the_extension_domain() {
        let t = SwitchTable::new(-1, vec![1, 2, 3], 4);
        assert_eq!(narrow_switch(KS, &t, true), Some((-1, &[1, 2, 3][..])));
        assert_eq!(narrow_switch(KZ, &t, true), Some((0, &[2, 3][..])));
        assert_eq!(narrow_switch(KL, &t, true), None);
        assert_eq!(narrow_switch(KZ, &t, false), None);
        let t = SwitchTable::new(i32::MAX as i64, vec![1, 2], 3);
        assert_eq!(narrow_switch(KS, &t, true), Some((i32::MAX as i64, &[1][..])));
    }

    #[test]
    fn derived_memarg_requires_remaining_extent() {
        let mut f = Func::new("fields".into(), 0);
        let [p, q, r, value] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.params.push(p.into());
        f.push_ret(Cls::I);
        f.block();
        let word = Mem::Int(4, false);
        f.blocks.at_mut(0).set_insts(vec![Inst::IBinI(IOp::Add, U32, q, p, 4), Inst::Mov(r, q),
            Inst::Store(word, r, 0, p), Inst::Load(word, value, r, 8)], 0);
        f.blocks[0].term = Term::Ret1(value);
        for (extent, compact, folded) in [(16, true, true), (12, true, false), (16, false, false)] {
            f.set_deref(p, extent);
            let mut m = Module::new(Options { compressed_data: compact, ..Default::default() });
            m.add_func(0, &f);
            m.export_func(0, "fields");
            let out = m.finish(&relax_session::Options::default(), &NoSymbols);
            assert!(out.stats.failed.is_empty(), "{:?}", out.stats.failed);
            let (_, start, len) = out.stats.fn_ranges[0];
            assert_eq!(out.bytes[start..start + len].windows(3).any(|w| w == [0x28, 2, 8]), folded);
        }
    }

    #[test]
    fn operand_lists_are_inline_up_to_three() {
        assert!(std::mem::size_of::<Operands>() <= 16);
        let v: Vec<VReg> = [7, 9, 1, 4, 0].map(VReg).to_vec();
        for n in 0..=v.len() {
            let mut pool = OpPool::default();
            let ret = pool.ret(&v[..n]);
            let ret = term_operands(&pool, &ret);
            assert_eq!(&ret[..], &v[..n]);
            assert_eq!(matches!(ret, Operands::List(_)), n > 3);
            let call = pool.call(Callee::Fn(0), &v[..n], []);
            let direct = push_operands(&pool, &call, false, &|_| true);
            assert_eq!(&direct[..], &v[..n]);
            // an indirect call pushes its target last
            let call = pool.call(Callee::Indirect(VReg(5)), &v[..n], []);
            let ops = push_operands(&pool, &call, false, &|_| true);
            assert_eq!(&ops[..], &[&v[..n], &[VReg(5)]].concat()[..]);
            assert_eq!(matches!(ops, Operands::List(_)), n > 2);
            assert!(push_operands(&pool, &call, false, &|_| false).is_empty());
            assert!(push_operands(&pool, &call, true, &|_| true).is_empty());
        }
    }

    #[test]
    fn sink_load_only_past_independent_stores() {
        use crate::passes::{RoRead, RoReader};
        let ro = RoReader::new(|_, s, _| if s.id == 1 { RoRead::Range(4) } else { RoRead::No }, 0);
        let mut f = Func::new("load".into(), 0);
        let [a, b, x, value] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.params.push(x.into());
        f.push_ret(Cls::I);
        let s = f.slot(4, 4);
        let t = f.slot(4, 4);
        f.block();
        let word = Mem::Int(4, false);
        f.blocks[0].term = Term::Ret1(value);
        for (base, dst, can_sink) in [
            (Inst::SlotAddr(a, s), b, true), (Inst::SlotAddr(a, s), a, false),
            (Inst::Addr(a, Sym::new(1)), b, true), (Inst::Addr(a, Sym::new(2)), b, false),
        ] {
            f.blocks.at_mut(0).replace(&vec![base, Inst::SlotAddr(b, t), Inst::Load(word, value, a, 0),
                Inst::Store(word, dst, 0, x)], &vec![1, 2, 3, 4]);
            let mut g = Cow::Borrowed(&f);
            sink_trees(&mut g, &|_| false, true, Some(ro));
            let insts = g.blocks.insts(0);
            assert_eq!(matches!(insts.last(), Some(Inst::Load(..))), can_sink);
            for (i, pos) in insts.iter().zip(g.blocks.pos(0)) {
                assert_eq!(std::mem::discriminant(i), std::mem::discriminant(&f.blocks.insts(0)[pos as usize - 1]));
            }
        }
    }

    #[test]
    fn multi_result_exit_uses_signed_block_type_and_one_restore() {
        let fillers: Vec<_> = (0..63).map(|n| {
            let mut f = Func::new(format!("f{n}"), 0);
            let params: Vec<_> = (0..n).map(|_| f.vreg(Cls::I)).collect();
            f.set_params(params);
            f.block();
            f.blocks[0].term = Term::Ret0;
            f
        }).collect();
        let mut f = Func::new("pair".into(), 0);
        let c = f.vreg(Cls::I);
        let p = f.vreg(Cls::I);
        let slot = f.slot(8, 8);
        f.params.push(c.into());
        f.set_rets([Cls::I, Cls::I]);
        for _ in 0..3 { f.block(); }
        f.blocks.at_mut(0).set_insts(vec![Inst::SlotAddr(p, slot), Inst::Store(Mem::Int(8, false), p, 0, c),
            f.ops.call(Callee::Fn(0), [], [])], 0);
        f.blocks[0].term = Term::Branch(c, 1, 2);
        f.blocks[1].term = Term::Ret2([p, c]);
        f.blocks[2].term = Term::Ret2([c, p]);
        let mut m = Module::new(Options { compressed_data: true, ..Default::default() });
        for (i, body) in fillers.iter().enumerate() { m.add_func(i as u32, body); }
        m.add_func(63, &f);
        m.export_func(63, "pair");
        let out = m.finish(&relax_session::Options::default(), &NoSymbols);
        assert!(out.stats.failed.is_empty(), "{:?}", out.stats.failed);
        let &(_, start, len) = out.stats.fn_ranges.iter().find(|r| r.0 == 63).unwrap();
        let body = &out.bytes[start..start + len];
        assert!(body.windows(3).any(|w| w == [BLOCK, 0xc0, 0]));
        assert_eq!(body.windows(2).filter(|w| *w == [GSET, 0]).count(), 2);
    }

    #[test]
    fn signatures_propagate_through_deep_calls_and_keep_wide_branches() {
        // The value crosses twelve calls before reaching a consumer. A
        // narrow store discards the upper bits, a branch must test them.
        for (constant, branch, expected) in [(7, false, KZ | KS), (1 << 40, false, KL), (1 << 40, true, 0)] {
            let funcs: Vec<_> = (0..=12).map(|id| {
                let mut f = Func::new(format!("f{id}"), 0);
                let v = f.vreg(Cls::I);
                f.block();
                let def = if id == 12 { Inst::Iconst(v, constant) } else { f.ops.call(Callee::Fn(id + 1), [], [v]) };
                f.blocks.at_mut(0).push(def, 0);
                if id != 0 {
                    f.push_ret(Cls::I);
                    f.blocks[0].term = Term::Ret1(v);
                } else if branch {
                    f.block();
                    f.block();
                    f.blocks[0].term = Term::Branch(v, 1, 2);
                    f.blocks[1].term = Term::Ret0;
                    f.blocks[2].term = Term::Unreachable;
                } else {
                    let p = f.vreg(Cls::I);
                    f.params.push(p.into());
                    f.blocks.at_mut(0).push(Inst::Store(Mem::Int(4, false), p, 0, v), 0);
                    f.blocks[0].term = Term::Ret0;
                }
                f.verify().unwrap();
                f
            }).collect();
            let mut module = Module::new(Options::default());
            for (id, f) in funcs.iter().enumerate() { module.add_func(id as u32, f); }
            module.export_func(0, "root");
            let refs: Vec<_> = funcs.iter().enumerate().map(|(i, f)| (i as u32, f)).collect();
            let sigs = module.signatures(&refs, &NoSymbols, 1);
            assert!(sigs[1..].iter().all(|s| s.ret == [expected]), "{sigs:?}");
            let out = module.finish(&relax_session::Options::default(), &NoSymbols);
            assert!(out.stats.failed.is_empty(), "{:?}", out.stats.failed);
        }
    }

    #[test]
    fn compressed_data_keeps_short_padding_and_respects_overlays() {
        let at = |addr, byte| DataSeg { addr: Some(addr), bytes: vec![byte] };
        let data = || vec![at(64, 1), at(81, 2), at(146, 3)];
        assert_eq!(compact_data(data(), false).len(), 3);
        let compact = compact_data(data(), true);
        assert_eq!(compact.len(), 2);
        assert_eq!(compact[0].addr, Some(64));
        assert_eq!(compact[0].bytes, [vec![1], vec![0; 16], vec![2]].concat());
        assert_eq!(compact[1].addr, Some(146));
        let overlay = compact_data(vec![at(64, 1), at(64, 0)], true);
        assert_eq!(overlay.len(), 2);
        assert_eq!(overlay[1].bytes, [0]);
    }

    #[test]
    fn wasm_short_indices_respect_parameters_and_type_runs() {
        let types = [Val::I64, Val::I32, Val::I64, Val::I32, Val::I64];
        let count = [1u64, 25, 30, 20, 2];
        for start in [125, 16381] {
            let mut ids = [0usize, 1, 2, 3, 4];
            sort_by_leb_width(&mut ids, start, |&i| count[i], |&a, &b| types[a].cmp(&types[b]));
            assert_eq!(ids, [2, 1, 3, 0, 4]);
        }
        for n in [0, 1, 127, 128, 16383, 16384, u32::MAX as u64, u64::MAX] {
            let mut bytes = Vec::new();
            uleb(&mut bytes, n);
            assert_eq!(uleb_len(n), bytes.len());
        }
        for n in [i64::MIN, -8193, -8192, -65, -64, -1, 0, 63, 64, 8191, 8192, i64::MAX] {
            let mut bytes = Vec::new();
            sleb(&mut bytes, n);
            assert_eq!(sleb_len(n), bytes.len() as i64);
        }
    }

    #[test]
    fn fn_ix_handles_sparse_high_ids_without_oom() {
        let mut ix = FnIx::default();
        ix.reserve(0);
        ix.reserve(10);
        ix.reserve(u32::MAX - 1);
        ix.reserve(u32::MAX);
        ix.reserve(u32::MAX);
        assert_eq!(ix.len(), 4);
        assert_eq!(ix.get(0), Some(0));
        assert_eq!(ix.get(10), Some(1));
        assert_eq!(ix.get(u32::MAX - 1), Some(2));
        assert_eq!(ix.get(u32::MAX), Some(3));
        assert_eq!(ix.get(u32::MAX - 2), None);
        assert!(ix.by_id.len() <= 11);
    }
}
