//! The disk cache of compiled code (plans/relax-cache.md, step C3).
//!
//! A function's machine code is stored with its relocations described by stable identities
//! (a definition by its stable key, a type by its structure, a string literal by its bytes, a
//! panic site by file + position + message, ...), never by this run's numbers. Linking it in a
//! later run resolves every identity to that run's value and writes the address pool. Keys are
//! content hashes: the Relax build, the codegen configuration, the function instance, the
//! interface fingerprints of every crate the instance can depend on (its definition's crate and
//! the crates of its type arguments, with their dependencies; cache/items.rs), and its own
//! body and position. The interface fingerprints carry the bound crates that crate can reach and
//! the bound crates depending on those (items::apply_bound): code that cannot reach a bound crate
//! (std ...) is shared by programs binding other sets; whatever can reach one is shared only by
//! programs with the same view.
//! Never timestamps. An entry also names the slots whose RIR its code took
//! in (inlined bodies, nounwind answers, transitively) with their keys: it links only while
//! those keys are unchanged. So an edit of one fn body recompiles that fn and the code that
//! inlined it, not its crate and every crate above it. Code entries live in per-crate code
//! stores named by the interface fingerprint; front images in the run image stores
//! (cache/front_run.rs), which the stores named by the crate fingerprint refer to (front.rs).
//!
//! RELAX_CACHE=on (default) | off | verify | readonly;
//! Stores live in `<cargo target dir>/relax/cache` (dirs.rs); RELAX_CACHE_DIR replaces
//! the run dir for tests and measurement. No size caps them: a store goes when no run used it
//! for a week (another Relax build's store: a day), or while its volume has less than a tenth free, least recently used first, never
//! one a running pass uses (prune_root). The `--allow-c` builds beside them (`relax/native`) are
//! kept by reachability: what the last build of each slot uses stays, the rest goes (native.rs,
//! roots).

use crate::borrowck::lazy::StoredVerdict;
use crate::types::AliasTyKind;
use crate::types::{AliasTy};
use crate::jit::{FnKey, Unit};
use crate::pack::{self, NewEntry};
use crate::store::{Payload, Store};
use crate::program::{DefId, DefKind, NO_DEF};
use relax_backend::rir::{Reloc, RelocAt, RelocKind, Sym};
use crate::sip::Sip128;
use crate::syms::{DataKind, SymKind};
use crate::types::{TyId, TyKind};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

mod collected;
pub use collected::{CollectedCache, CollectedDest, CollectedRecord, CollectedWritten};
mod image;
use image::{ManifestImage, IMAGE_MAGIC};
pub(crate) use image::{prelink_unit, PrelinkedSlot};
mod items;
pub(crate) mod seen_bodies;
pub(crate) use items::{check_extra, file_digest, owner_body_hash, places_crates, FileDigest};
mod deps;
pub(crate) use deps::{user_names, CheckNode, Name, UserNames};
mod demand;
mod front_run;
pub use front_run::FrontSink;
#[cfg(test)]
use front_run::commit_runs;

// Store format 4 reserves kinds 1 through 6 for the borrowed check-verdict records.
// Compressed kinds have distinct IDs across both users of the store writer.
pub(super) const KIND_CODE: u32 = 25;
const KIND_DATA: u32 = 26;
pub(super) const KIND_LEDGER: u32 = 27;
/// part of the codegen configuration hash (store format changes invalidate entries)
const STORE_FORMAT: u32 = 5;
/// borrowck lane: a clean borrow-check verdict (empty payload)
const KIND_BORROWCK: u32 = 28;
/// per-crate `#[link]` libraries and `#[global_allocator]` static locations (in each crate's front store)
const KIND_LINK_META: u32 = 29;
/// the checker's own version: bump when its rules change (old verdicts are then ignored)
pub const BORROWCK_VERSION: u32 = 2;
/// the coherence check's own version: bump when its rules change
const COHERENCE_VERSION: u32 = 2;
/// the whole-crate checks' verdicts (crate_check_key, dep_check_key): bump when what a crate's
/// verdict rests on changes (2: a test check's clean verdict means no warnings -- one with
/// warnings stores them, KIND_TEST_WARNINGS)
const CRATE_CHECK_VERSION: u32 = 2;
/// Cache key mode for a run's item verdict (1 and 2 belong to the plain and harness test checks).
pub(crate) const ITEMS_KEY_MODE: u8 = 3;

/// Immutable driver view for Gandalf's generic owner discovery. No Unit/cache
/// callbacks under the front read lock, and no need to construct an instance key
/// (which could itself demand closure capture analysis): owner verdicts are read from the
/// store they are written to (record_borrowck: an owner key names no crate, so crate 0's
/// code store).
pub struct OwnerVerdicts {
    cfg: u128,
    fps: Vec<u128>,
    /// interface fingerprints: they carry which crates the loader binds (items::crate_ifaces)
    ifaces: Vec<u128>,
    epoch: u64,
    store: Option<std::sync::Arc<Store>>,
}

impl OwnerVerdicts {
    fn new(cfg: u128, fps: Vec<u128>, ifaces: Vec<u128>, epoch: u64, store: Option<std::sync::Arc<Store>>) -> Self {
        Self { cfg, fps, ifaces, epoch, store }
    }
    pub fn lookup(&self, prog: &crate::program::Program, def: DefId, epoch: u64) -> (Option<u128>, Option<StoredVerdict>) {
        // Startup fingerprints cannot validate live edits or subsequently loaded modules: a
        // crate that a live edit changed, or that depends on one, is checked again; the others'
        // fingerprints still hold (a runner session edits one app, not every crate).
        if epoch != self.epoch { return (None, None); }
        let krate = prog.def(def).krate;
        let edited = crate::reload::edited_crates();
        if !edited.is_empty() && reaches_edited(prog, krate, &edited) { return (None, None); }
        let (Some(fp), Some(iface)) = (self.fps.get(krate as usize), self.ifaces.get(krate as usize)) else { return (None, None) };
        let mut h = Sip128::new();
        h.str("borrowck-owner");
        // the worktree: payloads still hold its absolute paths (Target B removes this per payload)
        h.u128(crate::dirs::anchors_key());
        h.u32(BORROWCK_VERSION);
        h.u128(self.cfg);
        h.u128(*fp); // includes the crate's transitive dependencies
        h.u128(*iface); // ... and which of them the loader binds
        crate::stable::def_ident(prog, def, &mut h);
        let key = h.finish128();
        let stored = match self.store.as_ref().and_then(|st| st.get(key)) {
            Some((KIND_BORROWCK, p)) => dec_verdict(&p),
            _ => None,
        };
        (Some(key), stored)
    }
}

/// Whether crate `krate` is one of `edited` or depends on one, transitively.
fn reaches_edited(prog: &crate::program::Program, krate: u32, edited: &[u32]) -> bool {
    let mut seen = vec![false; prog.crates.len()];
    let mut todo = vec![krate];
    while let Some(c) = todo.pop() {
        if edited.contains(&c) { return true; }
        let Some(ci) = prog.crates.get(c as usize) else { return true };
        if std::mem::replace(&mut seen[c as usize], true) { continue; }
        todo.extend(ci.deps.iter().map(|(_, d)| *d));
    }
    false
}

/// A stored borrow-check verdict's payload: empty = Clean, 1 + reason = Unchecked.
fn enc_verdict(v: &StoredVerdict) -> Vec<u8> {
    match v {
        StoredVerdict::Clean => Vec::new(),
        StoredVerdict::Unchecked(why) => std::iter::once(1u8).chain(why.bytes()).collect(),
        // the errors, each ended by a 0 byte
        StoredVerdict::Failed(errors) => std::iter::once(2u8).chain(errors.iter().flat_map(|e| e.bytes().chain(std::iter::once(0u8)))).collect(),
    }
}
fn dec_verdict(p: &[u8]) -> Option<StoredVerdict> {
    match p.split_first() {
        None => Some(StoredVerdict::Clean),
        Some((1, why)) => Some(StoredVerdict::Unchecked(String::from_utf8(why.to_vec()).ok()?)),
        Some((2, errors)) => Some(StoredVerdict::Failed(errors.split(|&b| b == 0).filter(|e| !e.is_empty()).map(|e| String::from_utf8(e.to_vec()).ok()).collect::<Option<Vec<String>>>()?)),
        Some(_) => None,
    }
}
/// the slots a program's start installed, in order, with the code entries they linked (startup
/// slot manifest; per program + features)
const KIND_MANIFEST: u32 = 5;
/// a front-end image (front.rs): a file's in a run store (front_run.rs), a demand part's
/// surface or definition in a crate store
const KIND_FRONT: u32 = 6;
/// a crate store's reference to a file's image in a run store (front_run.rs), keyed by the
/// file's path and source (Cache::front_key / front_part_key)
const KIND_FRONT_REF: u32 = 14;
const KIND_FRONT_CRATE: u32 = 7;
const KIND_FRONT_GRAPH: u32 = 8;
const KIND_DEMAND_PART: u32 = 13;
/// a graph store's list of the crate stores its demand parts take images from (prune keeps them)
const KIND_DEMAND_STORES: u32 = 16;
/// the names a fn body's macro expansions produced (cache/deps.rs exp_names), keyed by the code
/// key the fn has without them: a later run keys the fn's code without parsing its body
const KIND_EXP_NAMES: u32 = 17;
/// data_entry's refusal of a data object holding the checkout's folders as text in an entry made
/// from sealed crates alone: its key names no checkout (code_key_bytes), so a moved checkout (its
/// run dir with it) would link the old path -- never recorded (CacheStats::checkout_text)
const WHY_CHECKOUT_TEXT: &str = "data object: the checkout's path";
/// data_key's memo bit of an object encoded for an entry made from sealed crates alone (scanned
/// for the checkout's path: data_entry)
const MEMO_SCANNED: u32 = 1 << 31;
/// the program's item graph (cache/deps.rs Deps::encode), one per program (its root crate's code
/// store, under a key of the program's view: replaced when the program changes)
const KIND_DEPS: u32 = 18;
/// a program's last load order (cache.rs load_order): its crates (name, root, test), keyed by
/// the graph's crate set (GraphRecipe::set)
const KIND_FRONT_ORDER: u32 = 19;
const KIND_CONST: u32 = 9;
const KIND_WARM_OUTCOME: u32 = 10;
/// a slot's tier verdict, keyed by the slot's code key xor a salt: parked (TIER_PARKED_SALT, empty
/// payload: its counted window showed too little work for O3, jit.rs pgo_poll) or queued for O3
/// (TIER_QUEUED_SALT, payload: the cost rate it was queued at, 8 bytes LE: jit.rs tier_drain). A
/// launch that links the entry starts from that decision (jit.rs stored_tier_verdict) instead of
/// making it again from its own start: parked -> final, queued -> it counts as fresh code does
/// (never final at link), no verdict (it counted and never turned hot) -> final
const KIND_TIER: u32 = 20;
/// `makepad test`'s check of its crates under test that passed with warnings (run.rs
/// check_test_subjects): the warnings it printed, under the key of their check keys together
/// (test_warnings_key). The crates' clean verdicts are not stored then: a rerun prints these.
const KIND_TEST_WARNINGS: u32 = 21;
/// The head of a program's real-time set holds its part count under the key of the root crate
/// and the cache configuration, which includes the codegen identity (compiler and std).
const KIND_RT_SET: u32 = 22;
/// Each part holds the slot keys and trait-object types added to the real-time set.
const KIND_RT_SET_PART: u32 = 23;
/// Cache kinds decoded into values at their use. Images whose readers keep a
/// pointer into the mapping and the reference lists read by prune stay raw.
pub(crate) fn compressible_kind(kind: u32) -> bool {
    matches!(kind, KIND_CODE | KIND_DATA | KIND_LEDGER | KIND_BORROWCK | KIND_CONST
        | KIND_FRONT_CRATE | KIND_FRONT_GRAPH | KIND_DEMAND_PART | KIND_FRONT_ORDER
        | KIND_TEST_WARNINGS | KIND_RT_SET | KIND_RT_SET_PART)
}
const TIER_PARKED_SALT: u128 = 0x7469_6572_2d76_6572_6469_6374_2d70_6b64;
const TIER_QUEUED_SALT: u128 = 0x7469_6572_2d71_7565_7565_642d_7261_7465;
/// Root-crate marker (`KIND_TIER`, empty payload) recorded once a `--ahead` run finishes draining
/// its stand-in O3 queue to idle, so subsequent warm `--ahead` launches know the cache already
/// holds a complete stand-in pass.
const TIER_AHEAD_SALT: u128 = 0x6168_6561_642d_6f33_2d73_7461_6e64_696e;
/// stores a front image was mapped from: kept for the rest of the process (the arrays point
/// into their mappings)
static FRONT_STORES: relax_session::sync::Mutex<Vec<std::sync::Arc<Store>>> = relax_session::sync::Mutex::new(Vec::new());

/// Pins a store a front image or collected image was mapped from (FRONT_STORES). What is mapped
/// from it was proven by Store::get_at: a payload of the current epoch needs no check, and one of
/// an earlier boot was checked at that first read (a mismatch was a miss).
fn pin_front(st: &std::sync::Arc<Store>) {
    let mut keep = FRONT_STORES.lock().unwrap_or_else(|x| x.into_inner());
    if !keep.iter().any(|k| std::sync::Arc::ptr_eq(k, st)) {
        keep.push(st.clone());
    }
}

/// The background pass after the start, on a low-priority thread: seals what the stores this run
/// opened hold of an earlier boot's (store.rs seal_suspects), stopping at the quit. The front
/// images and collected images this run mapped need no pass of their own: Store::get_at proved
/// each at its first read, so a warm start of the boot that wrote its cache reads none of their
/// payloads, and a store whose earlier-boot payload fails here is removed (the next run makes it
/// again).
pub fn background_seal() {
    if !crate::store::suspects_pending() {
        return;
    }
    { let _k = crate::zone_alloc::kept();
    let _ = crate::run_threads::spawn("run-cache-verify", move || { let _z = crate::zone_alloc::compiler_thread();
        makepad_cpu_budget::set_thread_class(makepad_cpu_budget::BACKGROUND);
        background_checks();
    });
    }
}

/// `background_seal`'s work, on the calling thread.
fn background_checks() {
    let t = std::time::Instant::now();
    let sealed = crate::store::seal_suspects(&|| crate::jit::QUIT_SEEN.load(std::sync::atomic::Ordering::Relaxed));
    if crate::run::VERBOSE.load(std::sync::atomic::Ordering::Relaxed) {
        eprintln!("relax cache: background checks: an earlier boot's payloads: {} stores sealed ({} bytes), {} removed, in {:.1} ms; epoch reads {}",
            sealed.stores, sealed.bytes, sealed.removed, t.elapsed().as_secs_f64() * 1e3, sealed.epoch_reads);
    }
}
const LEDGER_KEY: u128 = 0;
// N01 types and closure arguments with baseline tiers and closure fingerprints; 26: a writable block
// symbol names which block of its entry it is (its ordinal), so two relocations to different
// offsets of one block link to one block. 29: image symbol and closure-parent key spans (image.rs
// skip_*) follow the encoding again; images written before cut keys short. 30: a code entry ended
// with the trait-object types its code calls through; 31: it no longer does (jit.rs realtime reach
// follows the trait objects its roots are passed, not every one its code calls through). 32: a
// closure is named by its owner's closure ordinal and its text (closure_ordinal), not by its
// file version and position, in slot keys and types alike; a block-scoped item by its fn and
// its ordinal there (stable::block_place), not its offset. 35: a glue kind is a u32 (jit.rs
// FnKey::Glue): one byte below 0xFF, else 0xFF and a u32; that byte used to be a constructor's
// kind (GLUE_CTOR + variant 239), so an older entry is dropped rather than misread.
// 36: a coroutine's closure type has tags of its own (enc_ty 29 for 17's form, 30 for 28's).
// 37: a type its tree has written before is a back-reference (TY_BACKREF) when that is shorter,
// and a callee key the entry's relocation list has written before is one (RELOC_KEY_REF).
// 39: code entries carry call-site notes (relocation kind 9, symbol tag 19 and a stable string).
// A vtable's data name carries its principal keys (syms::vtable_name_keys). 40: no notes (39
// reverted). 41: the notes again, and the real-time set they gate (a 39 set, taken ungated, is
// never read: the configuration key carries the version).
const ENTRY_VERSION: u32 = 42;
/// The real-time set earlier runs recorded (Cache::rt_set_load), by why each slot joined. Nothing
/// announces a missed slot's code (a handoff through a static met once as a counted miss, what an
/// audit's hole reached): the next run walks those slots before the tickets, as roots, so the
/// real-time thread does not miss them again and the walk takes what they call. The rest is what
/// marks reached (the roots, a new vtable, a fn pointer, new code): each such mark walks its own
/// code again, so it is only linked ahead, after the tickets (a warm launch whose set held another
/// launch's late mark, 5.4k slots, linked them all before its first ticket: 382-414 ms against
/// 80-106 ms, 11-19).
#[derive(Default)]
pub struct RtSet {
    pub miss: Vec<Vec<u8>>,
    pub marked: Vec<Vec<u8>>,
    pub notes: Vec<String>,
}

/// The real-time reach's rule (jit::realtime_*): it moves with every change of the rule, so a set
/// a record holds was taken under the rule that reads it (a later rule's set is not read).
/// 2: statics are no crossing source; a type crosses behind a vtable whose method word joined.
/// 3: a marked trait object crosses its own type, not its trait's; a crossing dyn Any opens nothing.
/// 4: the type behind a vtable crosses only when the vtable joined through crossing, not named only.
/// 5: each key says why its slot joined (RtSet): through a counted miss or an audit's hole, it is
/// walked before the tickets; the others are linked after them.
const RT_SET_RULE: u32 = 5;
/// enc_ty's tag for "the n-th type this tree wrote in full" (a u32 n follows): written for a type
/// whose first write was longer than this back-reference.
const TY_BACKREF: u8 = 63;
/// A back-reference's length (its tag and its u32).
const TY_BACKREF_LEN: u32 = 5;
/// A callee relocation's tag (20 slot, 21 thunk, 25 call, 32 body word) plus this: its key is the
/// n-th one the entry's relocation list wrote (a u32 n follows instead of the key's bytes): 26,
/// 27, 31 and 38.
const RELOC_KEY_REF: u8 = 6;
/// The callee tag of a slot's body word (`Reloc::Body`: a hot site of O3 code calls through it)
pub(crate) const RELOC_BODY: u8 = 32;

/// The callee tag (20, 21, 25, 32) of a callee relocation's tag, written in full or as a reference.
pub(crate) fn callee_tag(tag: u8) -> u8 {
    match tag {
        26 | 27 | 31 | 38 => tag - RELOC_KEY_REF,
        t => t,
    }
}

/// Whether `tag` is a callee relocation's tag, in full or as a reference.
pub(crate) fn is_callee_tag(tag: u8) -> bool {
    matches!(callee_tag(tag), 20 | 21 | 25 | RELOC_BODY)
}

/// The callee relocation tag of `r` (None: it names no slot).
fn reloc_callee(r: &Reloc) -> Option<(u8, u32)> {
    match *r {
        Reloc::Slot(x) => Some((20, x)),
        Reloc::Thunk(x) => Some((21, x)),
        Reloc::Call(x) => Some((25, x)),
        Reloc::Body(x) => Some((RELOC_BODY, x)),
        _ => None,
    }
}

/// Writes a callee relocation (tag 20, 21, 25 or 32) to slot `x`: the bytes of its key (`key`) the
/// first time the list names `x`, after that the position of that key (RELOC_KEY_REF). False when
/// the key cannot be encoded.
fn write_callee(e: &mut E, tag: u8, x: u32, keyed: &mut HashMap<u32, u32>, key: impl FnOnce() -> Option<Vec<u8>>) -> bool {
    if let Some(&n) = keyed.get(&x) {
        e.u8(tag + RELOC_KEY_REF);
        e.u32(n);
        return true;
    }
    let Some(b) = key() else { return false };
    e.u8(tag);
    e.bytes(&b);
    let n = keyed.len() as u32;
    keyed.insert(x, n);
    true
}

/// Reads a callee relocation's key after its tag byte `tag` and gives what `first` makes of it:
/// `first` runs once per key, the first time the list writes it, and a later reference (a
/// RELOC_KEY_REF tag) gives that result again from `seen`.
fn read_callee<'a, T: Copy>(d: &mut D<'a>, tag: u8, seen: &mut Vec<T>, first: impl FnOnce(&'a [u8]) -> Option<T>) -> Option<T> {
    if callee_tag(tag) != tag {
        return seen.get(d.u32()? as usize).copied();
    }
    let t = first(d.bytes()?)?;
    seen.push(t);
    Some(t)
}
/// the level of a code entry's code (its tier byte)
const TIER_O1: u8 = 0;
const TIER_O3: u8 = 1;
const TIER_O2: u8 = 2;
/// baseline code (a build before the first present: unoptimised RIR, no inlining of user fns):
/// a run that links it builds it again at O2 after its first present (jit.rs note_base), and
/// that code replaces the entry
const TIER_BASE: u8 = 3;
/// The flag on a tier byte for provisional code: built before one of its inputs was final -- a
/// body without a clean verdict (SPEC-V: calls to unverified-mode twins, its noalias facts
/// withheld), or one whose pending slots (rir::Func::pending) are recorded with it. It ranks
/// below the complete code of its level, which replaces it (a warm launch that links it has it
/// built again: jit.rs o1v_enqueue), and verify compares it only with code built the same way.
const TIER_PROVISIONAL: u8 = 0x80;

/// What an earlier run decided for a slot's code below O3 (KIND_TIER; jit.rs stored_tier_verdict).
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum TierVerdict {
    /// counted, never queued for O3
    None,
    /// queued for O3 at this cost rate (units/s), no parked verdict since
    Queued(u64),
    /// its counted window showed too little work for O3
    Parked,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Mode {
    On,
    Verify,
    ReadOnly,
}

/// A check summary depends on the crate's boot files and on which dependencies
/// define a track_caller const fn. Include immutable image identities for every file
/// that the place scan sees, including files loaded after the boot.
fn check_extras_inputs(prog: &crate::program::Program) -> Option<Vec<u128>> {
    if prog.has_edit_versions() || prog.files.len() != prog.file_paths.len()
        || prog.files.len() != prog.file_crate.len() { return None; }
    let anchors = crate::dirs::anchors_key();
    let mut hashes: Vec<_> = prog.crates.iter().map(|c| {
        let mut h = Sip128::new();
        h.str("dependency-check-extras-v1");
        h.str(prog.syms.str(c.name));
        h.u128(anchors);
        h
    }).collect();
    for (f, pf) in prog.files.iter().enumerate() {
        let h = hashes.get_mut(prog.file_crate[f] as usize)?;
        let image = pf.image.as_ref()?;
        h.str(&image.store);
        h.u128(image.key);
        match pf.part.get() {
            Some(part) => {
                if part.next.get().is_some() { return None; }
                let image = part.image.as_ref()?;
                h.u8(1);
                h.str(&image.store);
                h.u128(image.key);
            }
            None => h.u8(0),
        }
        h.str(&prog.file_paths[f]);
        h.u8((f < prog.boot_files && !prog.front_macro_fragments.contains(&f)) as u8);
        h.u32(pf.src_len);
        h.u8(pf.token_input as u8);
        h.u64(pf.line_origins.0.len() as u64);
        for &(at, line, col) in &pf.line_origins.0 { h.u32(at); h.u32(line); h.u32(col); }
    }
    Some(hashes.into_iter().zip(&prog.crates).map(|(mut h, c)| {
        h.u64(c.deps.len() as u64);
        for &(_, dep) in &c.deps { h.u32(dep); }
        h.finish128()
    }).collect())
}

pub(crate) fn crate_check_extras(prog: &crate::program::Program, want: &[bool]) -> Vec<u128> {
    let n = prog.crates.len();
    if !want.iter().take(n).any(|&v| v) { return vec![0; n]; }
    let Some(inputs) = check_extras_inputs(prog) else { return items::crate_check_extras(prog, want); };
    let saved = prog.boot_check_extras.get();
    let mut dirty: Vec<_> = inputs.iter().enumerate().map(|(c, key)|
        saved.and_then(|rows| rows.get(c)).is_none_or(|(prior, _)| prior != key)).collect();
    // A changed dependency can change the caller-location bit of every dependent.
    // The crate list can include back edges, so propagate to a fixed point.
    if saved.is_some() {
        loop {
            let mut changed = false;
            for (i, c) in prog.crates.iter().enumerate() {
                if !dirty[i] && c.deps.iter().any(|&(_, d)| dirty.get(d as usize).copied().unwrap_or(true)) {
                    dirty[i] = true;
                    changed = true;
                }
            }
            if !changed { break; }
        }
    }
    let mut missing = vec![false; n];
    let mut result = vec![0; n];
    for c in 0..n {
        if want.get(c) != Some(&true) { continue; }
        match saved.and_then(|rows| rows.get(c)).and_then(|row| row.1) {
            Some(value) if !dirty[c] => result[c] = value,
            _ => missing[c] = true,
        }
    }
    if missing.iter().any(|&v| v) {
        let fresh = items::crate_check_extras(prog, &missing);
        for (c, &needed) in missing.iter().enumerate() {
            if needed { result[c] = fresh[c]; }
        }
        prog.boot_check_extras.get_or_init(|| inputs.into_iter().enumerate().map(|(c, key)|
            (key, (want.get(c) == Some(&true)).then_some(result[c]))).collect());
    }
    result
}

/// The interface digest (items.rs: the file's items outside the fn bodies that are holes) and its
/// table by item of each file of `want`, by file (None: not wanted), on several threads: `makepad
/// check`'s verdict keys (check_reuse.rs).
pub(crate) fn file_digests_of(prog: &crate::program::Program, want: &[usize]) -> Vec<Option<std::sync::Arc<FileDigest>>> {
    let mut out: Vec<Option<std::sync::Arc<FileDigest>>> = (0..prog.files.len()).map(|_| None).collect();
    items::file_digests_of(prog, want, &mut out);
    out
}

/// The nodes of files `want` (with their digests `digests`, by file) as a check's verdict reuse
/// compares them (deps.rs check_nodes; `user_macros`: deps.rs user_names), on several
/// threads: by file.
pub(crate) fn check_nodes_of(prog: &crate::program::Program, want: &[usize], digests: &[Option<std::sync::Arc<FileDigest>>], user_macros: &std::collections::HashSet<Name>) -> Vec<Option<Vec<CheckNode>>> {
    let mut out: Vec<Option<Vec<CheckNode>>> = (0..prog.files.len()).map(|_| None).collect();
    if want.is_empty() { return out; }
    deps::parse_interface_parts(prog, &prog.files, want, digests);
    struct Shared<'a>(&'a [std::sync::Arc<crate::parser::ParsedFile>]);
    // read-only: the parses are complete (their lazily built tables are OnceLocks)
    unsafe impl Sync for Shared<'_> {}
    let files = Shared(&prog.files);
    let threads = std::thread::available_parallelism().map_or(4, |x| x.get()).clamp(1, 8);
    let next = std::sync::atomic::AtomicUsize::new(0);
    let parts: Vec<Vec<(usize, Vec<CheckNode>)>> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..threads).map(|_| {
            let (files, next) = (&files, &next);
            s.spawn(move || {
                let mut v = Vec::new();
                loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(&f) = want.get(i) else { break };
                    let (Some(pf), Some(Some(dg))) = (files.0.get(f), digests.get(f)) else { continue };
                    v.push((f, deps::check_nodes(pf, dg, prog.file_paths.get(f).map_or("", |p| p.as_str()), user_macros)));
                }
                v
            })
        }).collect();
        hs.into_iter().map(|h| h.join().unwrap_or_default()).collect()
    });
    for (f, v) in parts.into_iter().flatten() { out[f] = Some(v); }
    out
}

/// The names (deps.rs Name) the text of each list of files of `want` writes, its macro
/// expansions' (its lazily parsed bodies' among them) included, sorted: what a crate's check can
/// have looked up. On several threads: by list.
pub(crate) fn text_names(prog: &crate::program::Program, want: &[Vec<usize>]) -> Vec<Vec<Name>> {
    // the skipped bodies first (their expansions): parsed here, read on the threads
    for &f in want.iter().flatten() {
        if let (Some(pf), Some(&c)) = (prog.files.get(f), prog.file_crate.get(f)) { let _ = pf.part(&prog.crates[c as usize].cfg); }
    }
    struct Shared<'a>(&'a [std::sync::Arc<crate::parser::ParsedFile>]);
    // read-only: the parses are complete (their lazily built tables are OnceLocks)
    unsafe impl Sync for Shared<'_> {}
    let files = Shared(&prog.files);
    let threads = std::thread::available_parallelism().map_or(4, |x| x.get()).clamp(1, 8);
    let next = std::sync::atomic::AtomicUsize::new(0);
    // file by file: one large crate's text is most of a check's after an edit of it
    let each: Vec<(usize, usize)> = want.iter().enumerate().flat_map(|(i, list)| list.iter().map(move |&f| (i, f))).collect();
    let parts: Vec<Vec<(usize, Vec<Name>)>> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..threads).map(|_| {
            let (files, next, each) = (&files, &next, &each);
            s.spawn(move || {
                let mut v: Vec<(usize, Vec<Name>)> = Vec::new();
                loop {
                    let k = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(&(i, f)) = each.get(k) else { break };
                    if v.last().is_none_or(|x| x.0 != i) { v.push((i, Vec::new())); }
                    let names = &mut v.last_mut().expect("the crate's list").1;
                    {
                        let Some(pf) = files.0.get(f) else { continue };
                        let src: &[u8] = &pf.src;
                        deps::scan(src, &[(0, src.len() as u32)], &[], names, &mut Vec::new());
                        for p in pf.parts() {
                            let ext: &[u8] = &p.ext;
                            deps::scan(ext, &[(0, ext.len() as u32)], &[], names, &mut Vec::new());
                        }
                    }
                }
                for x in &mut v {
                    x.1.sort_unstable();
                    x.1.dedup();
                }
                v
            })
        }).collect();
        hs.into_iter().map(|h| h.join().unwrap_or_default()).collect()
    });
    let mut out: Vec<Vec<Name>> = vec![Vec::new(); want.len()];
    for (i, v) in parts.into_iter().flatten() { out[i].extend(v); }
    for names in &mut out {
        names.sort_unstable();
        names.dedup();
    }
    out
}

/// File `f`'s interface text (holes marked `{..}`): check_reuse.rs traces.
pub(crate) fn file_iface_text(prog: &crate::program::Program, f: usize) -> Vec<u8> {
    prog.files.get(f).map_or(Vec::new(), |pf| items::iface_text(pf))
}

/// RELAX_CACHE: unset / `on` = on (the default), `off` / `0`, `verify`, `readonly`.
pub fn mode_from_env(options: &crate::options::Options) -> Option<Mode> {
    // A process-wide optimization budget depends on which functions ran before this one.
    // rustc: rustc_mir_transform/src/pass_manager.rs:298 (MIR optimization bisection).
    if std::env::var_os("RELAX_THREAD_MAX").is_some() {
        if options.verbose {
            eprintln!("relax cache: disabled because RELAX_THREAD_MAX uses a process-wide optimization budget");
        }
        return None;
    }
    // coverage stores name this process's table (coverage.rs): such code is never cached
    if crate::coverage::on() {
        return None;
    }
    match std::env::var("RELAX_CACHE").ok().as_deref() {
        Some("off") | Some("0") => None,
        Some("verify") => Some(Mode::Verify),
        Some("readonly") => Some(Mode::ReadOnly),
        _ => Some(Mode::On),
    }
}

/// Missed lookups after which a start that links little is judged a cold one (cold_linked_start).
const LINKED_START_MISSES: u64 = 512;

/// This process's warm-cache outcomes, readable without the unit (`makepad inspect cache`, flight
/// recordings' `jit.cache` event): code lookups by outcome, the startup image, the stores opened.
pub mod warm_count {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    /// a lookup linked the cached entry
    pub const HIT: usize = 0;
    /// the fn has no storable key (nothing can be cached for it)
    pub const NO_KEY: usize = 1;
    /// no entry under the fn's key: never recorded, recorded under another key (a source or
    /// dependency changed), or not written (the session that compiled it did not flush)
    pub const NO_ENTRY: usize = 2;
    /// an entry, invalidated: a slot its code took in has another key now (certificate)
    pub const INVALIDATED: usize = 3;
    /// an entry that did not decode or link
    pub const LINK_FAIL: usize = 4;
    /// startup image: slots placed, stale (their crate changed or the cache has newer code),
    /// failed (an identity did not resolve / link), had code already
    pub const IMG_PLACED: usize = 5;
    pub const IMG_STALE: usize = 6;
    pub const IMG_FAILED: usize = 7;
    pub const IMG_HAD_CODE: usize = 8;
    /// code stores opened, crate stores rejected (changed include!/env! inputs, a re-parsed crate)
    pub const STORES: usize = 9;
    pub const STORES_REJECTED: usize = 10;
    /// entries recorded this session (written by the batched record writes)
    pub const RECORDED: usize = 11;
    /// strict runs (RELAX_WARM_STRICT=1) split NO_ENTRY by the cold run's ledger: recorded
    /// under another key, recorded but its entry unavailable, never recorded (with a reason)
    pub const KEY_CHANGED: usize = 12;
    pub const ENTRY_GONE: usize = 13;
    pub const NOT_RECORDED: usize = 14;
    /// this session's installed O3 code and its entry: queued for the record batches, or not
    /// stored because it was unverified (SPEC-V), its frame too big, speculative / an inspect build
    pub const O3_QUEUED: usize = 15;
    pub const O3_UNVERIFIED: usize = 16;
    pub const O3_FRAME: usize = 17;
    pub const O3_SPEC: usize = 18;
    /// ... and of the queued: written as the slot's entry, the same bytes as its entry already,
    /// not encodable, dropped (a source changed or the slot was patched since the install)
    pub const O3_WRITTEN: usize = 19;
    pub const O3_SAME: usize = 20;
    pub const O3_UNENCODABLE: usize = 21;
    pub const O3_STALE: usize = 22;
    /// O2 code written as the slot's entry
    pub const O2_WRITTEN: usize = 23;
    /// a warm session: fresh O3 installs by the tier of the slot's
    /// entry in the stores this session opened (none, baseline, O1, O2, O3): what a tier-up rebuilt
    /// over (an O3 entry means the earlier session's O3 code was there but not what the slot ran)
    pub const RETIER_O3_OVER: usize = 24;
    /// ... and fresh O2 builds (the O2 worker's) the same way
    pub const RETIER_O2_OVER: usize = 29;
    /// queued O3 records not stored: the slot was patched / an edit version / it has no key
    pub const O3_DROPPED: usize = 34;
    /// deferred records waiting for the record batches now (set by the batches and the installs)
    pub const RECORDS_WAITING: usize = 35;
    /// (diagnostic) why the last record drain stopped (1 stopped, 2 no unit, 3 cache out, 4 other unit, 5 ran) and its unit's backlog
    pub const DRAIN_WHY: usize = 36;
    pub const DRAIN_LEN: usize = 37;
    /// SPEC-V: code records made from an unverified lowering (baseline, calls to twins), and
    /// compiled slots below O3 whose verdict came clean after their code was built (their code
    /// and entry stay the unverified lowering)
    pub const REC_UNVERIFIED: usize = 38;
    pub const SPECV_LATE: usize = 39;
    /// verified O1 rebuilds (jit.rs o1v): queued because the verdict came late / because O3
    /// inlined a slot with no standalone code; built; written as the slot's entry; dropped
    /// (not verified, O3 meanwhile, entry already O1+, build failed)
    pub const O1V_LATE: usize = 40;
    pub const O1V_INLINED: usize = 41;
    pub const O1V_BUILT: usize = 42;
    pub const O1V_WRITTEN: usize = 43;
    pub const O1V_DROPPED: usize = 44;
    /// SPEC-V: bodies with no entry of their own that linked their twin's stored entry
    pub const TWIN_ENTRY: usize = 45;
    pub static N: [AtomicU64; 46] = [const { AtomicU64::new(0) }; 46];
    #[inline]
    pub fn add(k: usize, n: u64) {
        N[k].fetch_add(n, Relaxed);
    }
    pub fn get(k: usize) -> u64 {
        N[k].load(Relaxed)
    }

    /// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
    pub(crate) unsafe fn reset_statics() {
        use relax_session::reset_static as reset;
        reset(&N, [const { AtomicU64::new(0) }; 46]);
    }
}

/// The warm cache this session in one paragraph (answer first: hits vs misses by reason).
pub fn warm_summary() -> String {
    use warm_count::*;
    let g = |k| get(k);
    let k = |n: u64| if n >= 10_000 { format!("{:.1}k", n as f64 / 1e3) } else { n.to_string() };
    let miss = g(NO_KEY) + g(NO_ENTRY) + g(INVALIDATED) + g(LINK_FAIL);
    let mut s = if g(STORES) == 0 && g(HIT) == 0 {
        "warm cache: no code store opened for this build (the first run of this loader build, the cache off, or another cache home): every fn compiled fresh".to_string()
    } else {
        format!("warm cache: {} lookups linked cached code, {} missed", k(g(HIT)), k(miss))
    };
    if miss > 0 {
        let mut why = vec![format!("no entry for the key {}", k(g(NO_ENTRY)))];
        if g(KEY_CHANGED) + g(ENTRY_GONE) + g(NOT_RECORDED) > 0 {
            why.push(format!("of them (strict ledger) recorded under another key {}, recorded but gone {}, never recorded {}", k(g(KEY_CHANGED)), k(g(ENTRY_GONE)), k(g(NOT_RECORDED))));
        }
        why.push(format!("invalidated (a slot its code took in changed) {}", k(g(INVALIDATED))));
        why.push(format!("did not decode/link {}", k(g(LINK_FAIL))));
        why.push(format!("fn not storable {}", k(g(NO_KEY))));
        s.push_str(&format!(" ({})", why.join(", ")));
    }
    if g(TWIN_ENTRY) > 0 {
        s.push_str(&format!("; {} bodies without an entry of their own ran their twin's stored code", k(g(TWIN_ENTRY))));
    }
    if g(IMG_PLACED) + g(IMG_STALE) + g(IMG_FAILED) > 0 {
        s.push_str(&format!("; startup image: {} slots placed, {} stale, {} failed, {} had code", k(g(IMG_PLACED)), k(g(IMG_STALE)), k(g(IMG_FAILED)), k(g(IMG_HAD_CODE))));
    }
    s.push_str(&format!("; {} code stores opened, {} crate stores rejected; {} entries recorded this session", g(STORES), g(STORES_REJECTED), k(g(RECORDED))));
    let over = |b: usize| (0..5).map(|i| k(g(b + i))).collect::<Vec<_>>().join("/");
    if (0..10).any(|i| g(RETIER_O3_OVER + i) > 0) {
        s.push_str(&format!("; fresh builds over the stored entry (none/baseline/O1/O2/O3): O3 {}, O2 {}", over(RETIER_O3_OVER), over(RETIER_O2_OVER)));
    }
    if g(REC_UNVERIFIED) + g(SPECV_LATE) > 0 {
        s.push_str(&format!("; SPEC-V: {} records of unverified lowerings, {} compiled slots below O3 verified after their build, {} base slots ran their twins' code until their own build (none compiled on a program thread for it), {} of them have their own code now, {} callees built ahead of a replacement's install, {} calls of linked code sent to a twin's base, {} bases of twins built for their own entry ({} asked at a link of the twin's stored code)", k(g(REC_UNVERIFIED)), k(g(SPECV_LATE)), k(crate::jit::SPECV_BORROWS.load(std::sync::atomic::Ordering::Relaxed)), k(crate::jit::SPECV_BORROWS_OWN.load(std::sync::atomic::Ordering::Relaxed)), k(crate::jit::SPECV_PREBUILT.load(std::sync::atomic::Ordering::Relaxed)), k(crate::jit::TWIN_RETARGETS.load(std::sync::atomic::Ordering::Relaxed)), k(crate::jit::TWIN_BASE_BUILDS.load(std::sync::atomic::Ordering::Relaxed)), k(crate::jit::TWIN_BASE_STORED.load(std::sync::atomic::Ordering::Relaxed))));
    }
    if let Some(kept) = crate::jit::twin_kept_summary() {
        s.push_str(&format!("; {kept}"));
    }
    if g(O3_QUEUED) + g(O3_UNVERIFIED) + g(O3_FRAME) + g(O3_SPEC) > 0 {
        s.push_str(&format!("; O3 installs kept as entries: {} queued (written {}, same as stored {}, not encodable {}, stale {}, dropped {}; {} deferred records waiting, last drain {} with {}), not kept: unverified {}, frame too big {}, speculative/inspect {}; O2 entries written {}",
            k(g(O3_QUEUED)), k(g(O3_WRITTEN)), k(g(O3_SAME)), k(g(O3_UNENCODABLE)), k(g(O3_STALE)), k(g(O3_DROPPED)), k(g(RECORDS_WAITING)), g(DRAIN_WHY), k(g(DRAIN_LEN)), k(g(O3_UNVERIFIED)), k(g(O3_FRAME)), k(g(O3_SPEC)), k(g(O2_WRITTEN))));
    }
    if g(O1V_LATE) + g(O1V_INLINED) > 0 {
        s.push_str(&format!("; verified O1 rebuilds: queued {} (verdict late) + {} (inlined-only), built {}, written {}, dropped {}",
            k(g(O1V_LATE)), k(g(O1V_INLINED)), k(g(O1V_BUILT)), k(g(O1V_WRITTEN)), k(g(O1V_DROPPED))));
    }
    if g(NO_ENTRY) > 0 && g(KEY_CHANGED) + g(ENTRY_GONE) + g(NOT_RECORDED) == 0 {
        s.push_str(" (why an entry is missing -- key changed, never recorded, not flushed -- needs a RELAX_WARM_STRICT=1 cold run then warm run)");
    }
    s
}

#[derive(Default, Debug, Clone)]
pub struct CacheStats {
    /// replacing records: [without a stored entry (the startup image is written again), moving the
    /// slot's tier up (counted like stale image slots)]
    pub rewrite_why: [u64; 2],
    pub hits: u64,
    pub misses: u64,
    pub link_fail: u64,
    pub recorded: u64,
    /// of those, kept in the store of a crate deeper than their deepest crate (store_crate)
    pub wider_store: u64,
    /// of those, made from sealed crates only (key and certificate: sealed_crates), and the
    /// program's sealed crates: what a store no checkout owns could share (Target B)
    pub sealed_records: u64,
    pub sealed_crates: u64,
    /// records written to the shared stores, lookups linked from them, and records a late input
    /// in their scope kept in the checkout's store instead (a shared store's ledger stays empty)
    pub shared_records: u64,
    pub shared_hits: u64,
    pub shared_kept_out: u64,
    /// code made from sealed crates alone not recorded: a data object it names holds the
    /// checkout's path (WHY_CHECKOUT_TEXT)
    pub checkout_text: u64,
    pub unencodable: u64,
    /// entries rejected because a closure they name is another expression in this parse
    pub closure_mismatch: u64,
    pub link_ns: u64,
    pub verify_same: u64,
    pub verify_diff: u64,
    /// of verify_diff: the cached entry's recorded inputs (inlined slots, nounwind answers,
    /// dependency keys) differ from the fresh build's; the same inputs gave other code; the same
    /// inputs and code, a relocation differs
    pub verify_diff_inputs: u64,
    pub verify_diff_code: u64,
    pub verify_diff_reloc: u64,
    /// cached entries of another tier than the verifying build's, both at O1 or below and
    /// complete: not compared
    pub verify_other_tier: u64,
    /// entries one side built as provisional code (TIER_PROVISIONAL) and the other otherwise, or
    /// with other pending inputs, both at O1 or below: not compared
    pub verify_provisional: u64,
    /// cached entries outside the purity rule, O2 and O3 code (a rebuild replaced the first
    /// build's entry; the verifying build is base or O1): not compared
    pub verify_outside: [u64; 2],
    /// (verify) purity breaches: complete records at O1 or below that name an inlined slot whose
    /// inline body is provisional (encode_inputs)
    pub purity_breaches: u64,
    pub packs: u64,
    pub packs_rejected: u64,
    pub index_entries: u64,
    pub open_ns: u64,
    pub def_collisions: u64,
    /// hits linked by speculative workers (off the program's threads) and their link cpu
    pub spec_hits: u64,
    pub spec_link_ns: u64,
    /// entries not linked because a slot their code took in changed (its key differs)
    pub cert_rejects: u64,
    /// code stores opened (the front stores are `packs`)
    pub code_stores: u64,
    /// ms computing file digests and interface fingerprints at open
    pub iface_ns: u64,
    /// File digests materialized after item fingerprint misses.
    pub item_file_digests: u64,
    /// cpu of the per-item work: definition body/position digests (code keys), certificates
    /// written (record) and checked (lookup)
    pub body_ns: u64,
    pub cert_write_ns: u64,
    pub cert_check_ns: u64,
    /// the startup image (`prelink`): slots installed from it, slots left lazy because their code
    /// is stale (a crate it is made from changed, or the cache has tier-1 code for it by now),
    /// because an identity did not resolve (or the code did not link), or because they had code
    /// already; wall ns of the whole prelink
    pub prelinked: u64,
    pub prelink_changed: u64,
    /// image slots naming a changed crate prelinked after all (their key and certificate as
    /// recorded), and the ns their check took
    pub prelink_rekeyed: u64,
    pub prelink_check_ns: u64,
    pub prelink_failed: u64,
    pub prelink_had_code: u64,
    pub prelink_ns: u64,
    /// ... of it: reading the image, making the slots its keys name, resolving its symbols
    pub prelink_parse_ns: u64,
    pub prelink_keys_ns: u64,
    pub prelink_syms_ns: u64,
    /// data objects placed from the image (place_data)
    pub prelink_data: u64,
    /// the image slots' identities decoded in the prelink (`decode_identities`): decoded, of them
    /// a key an earlier slot already had (the slot stays, unmapped), keys that did not decode
    /// (what names them stays lazy), and the wall ns it took
    pub ids_decoded: u64,
    pub ids_dup: u64,
    pub ids_failed: u64,
    pub ids_ns: u64,
}

pub(crate) const OFF_OWNER_CACHE_MSG: &str =
    "relax: off-owner lowering accessed Unit::cache (violates CacheCell Sync invariant)";

pub(crate) fn is_off_owner_cache_panic(p: &(dyn std::any::Any + Send)) -> bool {
    p.downcast_ref::<&str>().is_some_and(|s| *s == OFF_OWNER_CACHE_MSG)
        || p.downcast_ref::<String>().is_some_and(|s| s == OFF_OWNER_CACHE_MSG)
}

/// Interior storage for the cache installed in a Unit. The owner thread protects
/// every access. Linker borrows one operation at a time and holds only this cell's
/// raw pointer across callbacks, which may recursively access the same cell.
pub struct CacheCell(std::cell::UnsafeCell<Cache>);
// All cache reads and writes are serialized by the owner thread. Off-unit compiler
// work can share a Unit, but does not access its cache.
unsafe impl Sync for CacheCell {}
impl CacheCell {
    pub fn new(cache: Cache) -> Self { Self(std::cell::UnsafeCell::new(cache)) }
    pub(crate) fn get(&self) -> *mut Cache {
        if cfg!(debug_assertions) && crate::jit::lowering_ahead_active() {
            eprintln!("{OFF_OWNER_CACHE_MSG}\n{}", std::backtrace::Backtrace::force_capture());
            panic!("{OFF_OWNER_CACHE_MSG}");
        }
        self.0.get()
    }
    pub(crate) fn into_inner(self) -> Cache { self.0.into_inner() }
}
impl std::ops::Deref for CacheCell {
    type Target = Cache;
    fn deref(&self) -> &Cache { unsafe { &*self.get() } }
}
impl std::ops::DerefMut for CacheCell {
    fn deref_mut(&mut self) -> &mut Cache { unsafe { &mut *self.get() } }
}

/// The install-time inputs of a code entry that cannot be recovered later (`Cache::defer_record`).
impl PendingRecord {
    /// O3 code (defer_record_o3): the callees the build kept as calls for lack of a body (an
    /// incomplete build's), stored with the entry; the launch that links it registers them (jit.rs
    /// cached_tier1), so the code is built again once they come
    pub(crate) fn with_kept(mut self, kept: Vec<u32>) -> Self {
        self.pending = kept;
        self
    }
}

pub(crate) struct PendingRecord {
    id: u32,
    code: Vec<u8>,
    relocs: Vec<RelocAt>,
    pc_map: Vec<(u32, u64)>,
    nounwind: Vec<(u32, bool)>,
    baseline: bool,
    /// built without a clean verdict (TIER_PROVISIONAL)
    unverified: bool,
    deps: Vec<u32>,
    inlined: Vec<u32>,
    /// the body's pending slots (rir::Func::pending; TIER_PROVISIONAL); O3 code: the callees it
    /// kept as calls for lack of a body (defer_record_o3)
    pending: Vec<u32>,
    /// jit::patch_epoch() at the install: a record is encoded only against the sources it was built from
    epoch: u64,
    /// O3 code: its inlined slots and nounwind inputs (`record_o3`)
    o3: Option<(Vec<u32>, Vec<(u32, bool)>)>,
    /// provisional `--ahead` stand-in O3 build (encoded as `TIER_O3 | TIER_PROVISIONAL`, never
    /// overwrites an existing entry, keeps its call counter armed on warm link so hot calls
    /// still promote to full PGO O3)
    standin: bool,
    /// what the code was built from (gate.rs), taken at the install
    digest: Option<std::sync::Arc<crate::gate::CodeDigest>>,
    /// the code's place among the slot's entries: a first record, O2 code, verified O1 code
    kind: RecKind,
    /// its pc map section, when its back end made it (pc_section)
    pc: Option<PcSection>,
}

/// Is a deferred record still describing the sources its code was built from?
fn pending_current(u: &Unit, p: &PendingRecord) -> bool {
    let f = &u.fns[p.id as usize];
    p.epoch == crate::jit::patch_epoch() && f.patch_gen == 0 && !u.prog.is_edit_version(f.file)
}

/// The slots whose RIR the code of `id` took in (`Unit::body_deps` from `id` and `extra`,
/// transitively), without `id` itself.
/// What code addressing a `#[thread_local]` static depends on of its place.
fn tls_shape(pl: &crate::jit::TlsPlace) -> u8 {
    pl.fixed as u8 | (pl.init.is_some() as u8) << 1
}

fn record_deps(u: &Unit, id: u32, extra: &[u32]) -> Vec<u32> {
    // a sandboxed twin's code is its base's lowered body transformed: the base's inputs are its own
    let src = match u.fns[id as usize].key {
        FnKey::Sandbox(b) | FnKey::Ctfe(b) if (b as usize) < u.fns.len() => b,
        _ => id,
    };
    let mut stack: Vec<u32> = extra.iter().copied().chain(u.body_deps.get(&src).into_iter().flatten().copied()).collect();
    let mut deps = Vec::new();
    if stack.is_empty() { return deps; }
    let mut seen = HashSet::new();
    seen.insert(id);
    seen.insert(src);
    while let Some(c) = stack.pop() {
        if !seen.insert(c) || c as usize >= u.fns.len() { continue; }
        if let Some(v) = u.body_deps.get(&c) { stack.extend(v.iter().copied()); }
        deps.push(c);
    }
    deps
}

/// Inline reach is body provenance, recorded for normal and live sessions alike. Keep the
/// transitive inputs even when an inlinee never gets a standalone code entry of its own.
fn record_inlined(u: &Unit, id: u32, extra: &[u32]) -> Vec<u32> {
    let mut inlined = record_deps(u, id, extra);
    if let Some(f) = &u.fns[id as usize].rir { inlined.extend_from_slice(&f.inl_slots); }
    inlined.retain(|&c| c != id);
    inlined.sort_unstable();
    inlined.dedup();
    inlined
}

/// The digest gate's identities (gate.rs): a slot by its key identity bytes, a definition by its
/// crate and key, as the entries name them (they hold across runs).
impl crate::gate::Ids for Cache {
    fn slot(&mut self, u: &Unit, x: u32) -> Option<u128> {
        let b = self.slot_bytes(u, x)?;
        Some(relax_session::sip::hash_bytes(&b))
    }
    fn def(&mut self, u: &Unit, d: DefId) -> Option<u128> {
        if self.crate_ident.get(u.prog.def(d).krate as usize).is_none() {
            return None;
        }
        // (not one of an entry's named definitions: enc_defs collects a key's)
        let named = self.enc_defs.take();
        let mut e = E::default();
        let mut cr = Vec::new();
        self.enc_def(u, d, &mut e, &mut cr);
        self.enc_defs = named;
        Some(relax_session::sip::hash_bytes(&e.0))
    }
    fn slot_bytes_from(&mut self, u: &Unit, x: u32) -> (&'static str, Option<Vec<u8>>) {
        if let Some(b) = self.fnkey_bytes.get(&x) {
            return ("memo", b.clone());
        }
        if let Some(b) = self.image_ids.as_ref().and_then(|i| i.bytes_of(x)) {
            return ("startup image", Some(b.to_vec()));
        }
        ("fresh encode", self.slot_bytes(u, x))
    }
}

pub struct Cache {
    pub mode: Mode,
    verbose: bool,
    /// the `<relax dir>/cache` folder: one store file per crate version (store.rs)
    dir: PathBuf,
    /// the opened store files
    stores: Vec<std::sync::Arc<Store>>,
    has_stored_code: bool,
    /// whether this cache opened at startup with existing code entries from an earlier session
    /// (stays false across mid-run spills during a cold run; preserved across settle rebuilds)
    pub(crate) warm_code_boot: bool,
    /// whether this cache opened at startup with a completed `--ahead` stand-in pass marker for
    /// this program (`record_ahead_persisted`)
    pub(crate) warm_ahead_boot: bool,
    /// per crate: its store file's path, and whether that file's contents are stale (a late
    /// input changed: the next write replaces it whole)
    crate_path: Vec<PathBuf>,
    stale: Vec<bool>,
    /// per crate: dependency depth (an entry goes to the deepest crate its key names)
    depth: Vec<u32>,
    /// key -> the crate whose store file the entry goes to
    key_crate: HashMap<u128, u32>,
    /// the crate of the entry being recorded (its data objects go to the same file)
    cur_crate: u32,
    /// key -> (store, its index entry)
    index: KeyMap<(u32, u32)>,
    mapped_index: Option<collected::MappedIndexes>,
    /// crate fingerprints (stable.rs), per crate index
    fps: Vec<u128>,
    /// crate names, and per crate its dependency closure (itself included; a bitset over crate
    /// indices): a code store's late-input ledger lists the include!/env! inputs of its whole
    /// closure (`code_ledger`), so a changed input makes the code of every crate that can have
    /// folded it (a const, an inlined body) stale with the crate that read it
    crate_names: Vec<String>,
    crate_closure: Vec<Vec<u64>>,
    /// the key of the anchors this cache was opened against (OpenFrom::anchors): the checkout's
    /// identity in the code, const and data keys and the code store names
    anchors_key: u128,
    /// per crate: whether no checkout owns its code (sealed_crates)
    sealed: Vec<bool>,
    /// what a sealed slot's code key takes in place of anchors_key: the places no checkout owns
    /// (Anchors::machine_key) and the target, the same in every checkout over them
    sealed_key: u128,
    /// the code keys made with the sealed key, and the verdict keys over them: a borrowck or tier
    /// verdict of such a key goes to the shared store of its store crate with the code
    sealed_keys: HashSet<u128>,
    /// the places no checkout owns (Anchors::machine_dirs): a shared store's ledger names files
    /// under them only (SharedMerge)
    machine_dirs: Vec<String>,
    /// the shared code stores (OpenFrom::shared): per crate the path of its store there (sealed
    /// crates only) and whether it is stale (a late input changed: never written by this run);
    /// a pending entry for crate c's shared store is filed under c + the crate count
    shared: Option<SharedCode>,
    shared_path: Vec<Option<PathBuf>>,
    shared_stale: Vec<bool>,
    /// the code keys this run recorded to a shared store
    shared_keys: HashSet<u128>,
    /// the checkout's folders in every spelling a data object could hold them (CheckoutText): no
    /// entry made from sealed crates alone holds one
    checkout_text: CheckoutText,
    /// the entry being encoded is made from sealed crates alone (its data objects are scanned for
    /// the checkout's path), and goes to the shared store of cur_crate (its data objects too)
    cur_sealed: bool,
    cur_shared: bool,
    /// interface fingerprints (cache/items.rs), per crate index: what code keys name; the bound
    /// crates of this program folded in (items::apply_bound)
    iface: Vec<u128>,
    /// Interfaces paired with the boot fingerprints for stored owner verdicts. A live edit
    /// can rekey `iface` until after the front write that publishes the reverted collection.
    boot_iface: Vec<u128>,
    /// the same without the bound crates: what a collected image stores (run, check and
    /// check --boundary of one program bind different sets, the image is shared by all)
    iface_plain: Vec<u128>,
    /// per crate: its view (items.rs crate_views, bound crates folded in): what code keys and
    /// store names take from the crate besides its items
    view: Vec<u128>,
    /// per crate: the text of its files the boot's selection skipped (items.rs late_texts), and
    /// that of it and its dependencies (late_views: what its code keys take in); 0: none
    late: Vec<u128>,
    late_view: Vec<u128>,
    /// the hash of each file version late_texts took in
    late_memo: HashMap<u32, u128>,
    /// the program's item graph (cache/deps.rs), built on the first key that needs it
    deps: Option<std::sync::Arc<deps::Deps>>,
    /// the crates the loader binds, as they went into `iface` and `view`
    bound: Vec<(u32, u64)>,
    /// how many const edits moved the keys to the edited text (`keys_follow_text`): none means
    /// the keys describe the sources this run started from
    keys_moved: u32,
    /// per crate: a const edit reached it, so its startup fingerprint no longer vouches for its
    /// keys (`cert_fps`)
    keys_moved_crates: Vec<bool>,
    /// the crates that can see a type a live edit changed. Values of it may have a layout no new
    /// run gives them (an enum's running tags kept), so no key says what such code is made for:
    /// these crates' slots neither link stored code nor store their own
    layout_edited: Vec<bool>,
    /// (crate, name) -> what the name finds from the crate (deps.rs name_closure)
    name_memo: HashMap<(u32, deps::Name), u128>,
    /// per definition: its body's names, as one closure hash (code keys)
    body_names: HashMap<DefId, u128>,
    /// per file: its interface hash and the fn bodies outside it
    digests: Vec<Option<std::sync::Arc<items::FileDigest>>>,
    /// per definition: its body (when a hole) and position digest, hashed (code keys)
    def_bodies: HashMap<DefId, u128>,
    /// per definition: its key in the seen-bodies index ([`seen_bodies::key`]; None: no body text)
    seen_body_keys: HashMap<DefId, Option<u128>>,
    /// the bodies earlier runs of this program checked clean (opened on the first need)
    seen_bodies: Option<seen_bodies::SeenBodies>,
    /// a verdict key's body in the seen-bodies index: marked seen when its clean verdict is recorded
    seen_of: HashMap<u128, u128>,
    /// per crate: its code store (named by the interface fingerprint), and whether that file's
    /// contents are stale (a late input changed)
    code_path: Vec<PathBuf>,
    code_stale: Vec<bool>,
    /// code keys whose entry this run rejected (a dependency's key changed): recorded again
    cert_rejected: HashSet<u128>,
    /// code keys of bodies the borrow checker rejected this run (reject_verdict): never recorded
    verdict_rejected: HashSet<u128>,
    /// per slot: the crates its key names (a certificate's fast path)
    slot_crates: HashMap<u32, Vec<u32>>,
    /// value entries (record_const) whose stored certificate no longer holds: recorded again
    const_stale: HashSet<u128>,
    /// value entries this run validated or recorded: the startup image takes only these
    const_live: HashSet<u128>,
    /// the code keys of the bodies value certificates name (code_key_bytes by identity)
    const_body_keys: HashMap<FnKey, Option<(u128, Vec<u32>, Vec<u8>)>>,
    /// per crate: the indexes of its opened crate stores (has_front_key_in_crate)
    front_stores_of: Vec<Vec<u32>>,
    front_stores_n: usize,
    /// while a key is encoded: the definitions it names (their local bodies join the key)
    enc_defs: Option<Vec<DefId>>,
    /// while a code key is encoded: the items whose closures its types name (their bodies join
    /// the key: enc_ty_tree's closure case)
    enc_closure_items: Option<Vec<DefId>>,
    /// crate identity hash -> crate index
    crate_by_ident: HashMap<u128, u32>,
    crate_ident: Vec<u128>,
    /// codegen identity (codegen_id.rs) + codegen configuration
    cfg: u128,
    pending: Vec<(u32, NewEntry)>,
    /// payload bytes in `pending` (spill_take: written out during the run past a threshold)
    pending_bytes: usize,
    pending_keys: HashSet<u128>,
    /// Exit refuses new key queries (slot_key); a deferred record's keys are still wanted while
    /// the exit drains them (record_pending sets this for its own encoding)
    recording_pending: bool,
    /// front images (crate, key) reserved this run: an image is local to its crate's store
    front_reserved: HashSet<(u32, u128)>,
    /// per program file: which of its images (1 the file's, 2 its part's) push_front_refs took
    /// already, so a mid-run write passes over them without making their keys again
    front_files: Vec<u8>,
    /// link name -> canonical foreign declaration (canon_foreign; built on first use)
    foreign_canon: Option<HashMap<String, DefId>>,
    /// per crate: definition key -> DefId (built on the first decode in that crate)
    def_maps: HashMap<u32, HashMap<u128, DefId>>,
    /// every definition by crate (built once, on the first decode)
    crate_defs: Vec<Vec<DefId>>,
    /// `crate_defs` being made in steps (`map_crate_defs`): the lists so far, and the definition
    /// the scan goes on from
    crate_defs_scan: Option<(Vec<Vec<DefId>>, usize)>,
    /// a crate's definition map being built in steps (`map_crate_defs`): the crate, its
    /// definitions, how many are keyed, the map so far, and the keys found twice
    def_map_partial: Option<(u32, Vec<DefId>, usize, HashMap<u128, DefId>, HashSet<u128>)>,
    /// (test) the crates whose maps an append of definitions made go (`defs_appended`)
    #[cfg(test)]
    def_maps_appended: Vec<u32>,
    crate_defs_n: usize,
    /// definitions from `crate_defs_n` to here are run-time modules' (`defs_mapped`); 0: none seen
    module_defs_n: usize,
    /// per def: its key (memo, hierarchical)
    def_keys: HashMap<DefId, u128>,
    mapped_definitions: Option<collected::MappedDefinitions>,
    /// Frozen before the first run-time crate mutates the boot's front end.
    collected_boot: Option<collected::CollectedBoot<'static>>,
    /// Boot-time `Tcx` snapshot for cold `makepad run`, preventing post-boot interned types from
    /// bloating `collected_graph`.
    collected_boot_types: Option<collected::CollectedBootTypes>,
    collected_committed: bool,
    file_ids: HashMap<u128, u32>,
    file_ids_n: usize,
    file_hash: HashMap<u32, u128>,
    /// per session file: its ident as enc_file last wrote it, with what it hashed (enc_file)
    file_idents: Vec<Option<FileIdent>>,
    /// data entry key -> address in this run
    data_addr: HashMap<u128, u64>,
    /// data object key -> its per-domain copy this run (link_symbol tag 10)
    const_copy: HashMap<u128, u64>,
    /// (data object index, the crate whose store the entry naming it goes to) -> its entry key
    /// (None: cannot be stored). Per crate: the data entry goes where that crate's readers find it
    /// (`data_reaches`), and its pointer words' objects with it
    data_key: HashMap<(u32, u32), Option<u128>>,
    /// data entry key -> the crates whose stores this run recorded it to
    data_crates: HashMap<u128, Vec<u32>>,
    /// why a data object cannot be stored (memo of data_entry's reason)
    data_why: HashMap<u32, &'static str>,
    /// slots whose code came from the cache this run (not recorded again)
    linked: HashSet<u32>,
    /// slots looked up without a usable entry this run (the index does not change in a run)
    missed: HashSet<u32>,
    linking: HashSet<u32>,
    linking_data: HashSet<u128>,
    /// the slots the last linked entry calls (speculative linking follows them)
    pub last_callees: Vec<u32>,
    /// the hit just linked is O3 code; the slots its body inlined (live patches of those
    /// rebuild it)
    pub last_tier1: Option<Vec<u32>>,
    /// ... and the callees that build kept as calls for lack of a body (jit.rs cached_tier1)
    pub last_kept: Vec<u32>,
    /// ... and the digests its entry recorded (gate.rs), noted with its code at the install
    pub(crate) last_digest: Option<std::sync::Arc<crate::gate::CodeDigest>>,
    /// the entry being encoded: its inlined slots in the order their keys were written (the
    /// digest gate's contexts name them by position)
    cur_inl: Vec<u32>,
    /// the hit just linked is O2 code (a `#[relax(O2)]` slot's, or a slot an earlier run found
    /// hot): no O2 build for it this run
    pub last_o2: bool,
    /// the entry just decoded is provisional code (TIER_PROVISIONAL): its level (baseline 0, O1 1,
    /// O2 2), for the run summary's count of builds started for such slots (jit.rs
    /// linked_provisional): it starts none
    pub last_provisional: Option<u8>,
    /// the entry just decoded is baseline code (TIER_BASE): lookup moves it to `base_linked`
    pub last_base: bool,
    /// slots linked from TIER_BASE entries and not installed yet (jit.rs install_compiled)
    pub base_linked: HashSet<u32>,
    /// the entry just decoded is provisional `--ahead` stand-in O3 (`TIER_O3 | TIER_PROVISIONAL`):
    /// lookup moves it to `standin_o3_linked`
    pub last_standin_o3: bool,
    /// slots linked from provisional `--ahead` stand-in O3 entries this run
    pub standin_o3_linked: HashSet<u32>,
    /// the previous run's startup manifest (slot key encodings in install order)
    pub manifest: Vec<Vec<u8>>,
    /// how many of `manifest`'s slots were installed before the first present
    pub manifest_present: usize,
    /// the manifest's slots whose recorded code entry is no longer in the index (any: the
    /// manifest does not describe this cache, and the start is not warm)
    pub manifest_missing: usize,
    /// the manifest's slots that had no code entry when it was recorded (they compile)
    pub manifest_uncached: usize,
    /// of the slots before the first present: how many had a code entry when it was recorded
    manifest_present_cached: usize,
    /// the loaded manifest's code keys by the hash of their slot's identity bytes: a slot's code
    /// key is taken as recorded instead of hashing the bodies it is made from again
    /// (code_key_bytes) when every crate its identity names is as the manifest was recorded
    /// from (`manifest_key_crates`). Empty without a manifest whose entries are all here.
    manifest_keys: HashMap<u128, u128>,
    /// per crate: unchanged since the manifest was recorded (its fingerprint, which covers its
    /// dependencies, is the one in the manifest's startup image); None: every crate (the manifest
    /// was recorded from exactly this run's sources, manifest_sources_key). A slot whose crates
    /// are all unchanged has its recorded key -- the startup image's rule for prelinking its code.
    manifest_key_crates: Option<Vec<bool>>,
    /// the loaded manifest's code keys, in `manifest`'s order (0: none): a slot whose key this
    /// run's manifest changes had its old entry superseded (record_manifest removes it)
    manifest_old_keys: Vec<u128>,
    /// the manifest's prelinked startup image (the code of its slots before the first present,
    /// stored once relocatable against a table of this run's identities: `prelink`)
    image: Option<ManifestImage>,
    /// the slots the prelinked startup image's keys name in this run (image.rs)
    image_ids: Option<image::ImageIds>,
    /// the manifest is written again at exit even when this run's start matches it: it has no
    /// image, or one this run could not use
    image_rewrite: bool,
    /// record_manifest ran this run (the mid-run write): the exit writes the manifest again only
    /// if `image_rewrite` was set since (an O2/O3 entry replaced code the image may hold)
    manifest_done: bool,
    /// the slot count of the order this run's manifest was last made from: a longer one (the
    /// session's later installs) is recorded again
    manifest_len: usize,
    /// the loaded image's slots, and how many of them this run found stale (left lazy: a crate
    /// changed, an identity did not resolve) -- past 2% (as for the manifest) the next manifest
    /// carries a fresh image
    image_slots: usize,
    image_stale: usize,
    /// Slots kept after re-keying against changed crates. Refresh the loaded image once
    /// so the next start can use the current crate fingerprints.
    image_rekeyed: usize,
    /// how many of `manifest`'s slots are the startup manifest's own: the rest are its session tail
    /// (the slots the last quit's run installed past them, record_tail)
    manifest_main: usize,
    /// the identities (identity_hash) of the startup manifest this run wrote: the quit's session
    /// tail is the install order past them
    written_ids: Option<HashSet<u128>>,
    /// this run's startup image: `replaced`'s length when it was built, its slots, and its slots
    /// as a bit per slot id: an in-session rebuild is due once 5% of them were replaced since
    /// (image_refresh_due)
    image_built: Option<(usize, usize, Vec<u64>)>,
    /// the slots whose code this run replaced (record: an entry without a recorded tier, and one
    /// moved to a higher tier), in order: an image's stale slots are its own among them
    /// (image_replaced; the replacements of every slot counted code that no image holds)
    replaced: Vec<u32>,
    /// the loaded image's slots, a bit per slot id (made at the first ask: image_ids)
    loaded_bits: std::sync::OnceLock<Vec<u64>>,
    /// the identities (identity_hash) of the loaded manifest's slots before its first present,
    /// made at the first ask (cache/image.rs was_startup_slot)
    startup_ids: std::sync::OnceLock<HashSet<u128>>,
    /// a startup image built for a manifest whose later steps gave way (record_manifest): its
    /// bytes and slots, `replaced`'s length when it was built, the crates edited live by then and
    /// its slots' bits; the retry takes it while at most 1% of its slots were replaced since
    image_kept: Option<(Vec<u8>, u32, usize, usize, Vec<u64>)>,
    /// Work and cursor of a startup image build that gave way during record_manifest.
    image_resume: Option<image::ImageResume>,
    #[cfg(test)]
    image_reads: std::sync::atomic::AtomicUsize,
    /// (test) image builds that gave way and then started over (cache/image.rs refresh_resume)
    #[cfg(test)]
    image_starts_over: usize,
    /// the tier of each code entry this run recorded (by key), pending or written: a verified O1
    /// rebuild replaces only an entry below O1
    rec_tier: HashMap<u128, u8>,
    /// Taken while linking, so a recursive initializer has independent decode storage.
    code_scratch: Vec<u8>,
    /// the root crate whose manifest load_manifest read
    manifest_root: Option<u32>,
    /// Generation of the store from which this run loaded the manifest.
    manifest_store_gen: u64,
    /// Held from the re-key refresh decision through the write of the manifest and its sources:
    /// paired with `manifest_sources_key(key)` so `spill_take` transfers the lock only with the
    /// spill that carries the refreshed manifest.
    refresh_claim: Option<(u128, std::fs::File)>,
    /// slot -> the code entry its code was linked from this run (lazily or prelinked): the next
    /// manifest's image takes that entry
    linked_key: HashMap<u32, u128>,
    /// Verified prelinks whose keys were never computed here. An exit refresh needs their
    /// original crate dependencies to place them safely in the new image.
    linked_crates: HashMap<u32, Vec<u32>>,
    /// slot keys by slot (fixed for a run)
    slot_keys: HashMap<u32, Option<u128>>,
    /// An unnamed image slot must not cache a failed key before its identity is decoded.
    key_waits: bool,
    /// The re-key's comparison (linked_readers): a closure of a file version a live edit committed
    /// takes its ordinal form, as the boot's text names the same closure (its owner, its ordinal
    /// among the owner's closures, its text), so a slot over a closure the edit left alone keeps
    /// its key. Such a key is only compared: it is never remembered (key_waits) nor stored.
    ordinal_in_edits: bool,
    /// a slot's encoded key (None: not encodable), and encoded keys already decoded to slots
    fnkey_bytes: HashMap<u32, Option<Vec<u8>>>,
    /// borrow-check verdicts recorded by this run (not flushed yet)
    pending_verdicts: HashMap<u128, StoredVerdict>,
    slot_by_bytes: crate::fxhash::HashMap<Box<[u8]>, u32>,
    /// (file, closure expr) -> the identity (closure_text_fp) a decoded key or entry said the
    /// expression has, for expressions this run has not parsed yet: checked when one is
    /// decoded again and when the closure is built (jit: closure_identity_ok)
    closure_fps: HashMap<(u32, u32), u64>,
    /// The type trees being encoded (enc_ty), innermost last (a tree in progress can start one in
    /// another buffer, a callee's key), and spare tables for the next ones.
    ty_written: Vec<TyTree>,
    ty_written_spare: Vec<TyTree>,
    /// The type trees being decoded (dec_ty): the input's address and the types read in full so
    /// far, in order (TY_BACKREF names one); and spare lists.
    ty_read: Vec<(usize, Vec<TyId>)>,
    ty_read_spare: Vec<Vec<TyId>>,
    /// (item, its file) -> the item's closures in order (program::closure_exprs): what an
    /// owner-local closure identity's ordinal counts (closure_ordinal, closure_at)
    closure_ords: HashMap<(DefId, u32), std::sync::Arc<[u32]>>,
    pub stats: CacheStats,
    pub why_unencodable: HashMap<&'static str, u64>,
    last_why: &'static str,
}

type LinkedCode = (Vec<u8>, Vec<(u32, u64)>, Vec<RelocAt>);

// ------------------------------------------------------------ byte encoding

#[derive(Default)]
struct E(Vec<u8>);

/// One type tree being encoded (enc_ty): its output buffer's address, how many types it has
/// written in full (what dec_ty counts), and each type's first write: its position in that count
/// and its length.
#[derive(Default)]
struct TyTree {
    buf: usize,
    written: u32,
    first: HashMap<TyId, (u32, u32)>,
}

impl E {
    fn u8(&mut self, x: u8) {
        self.0.push(x);
    }
    fn u32(&mut self, x: u32) {
        self.0.extend_from_slice(&x.to_le_bytes());
    }
    fn u64(&mut self, x: u64) {
        self.0.extend_from_slice(&x.to_le_bytes());
    }
    fn u128(&mut self, x: u128) {
        self.0.extend_from_slice(&x.to_le_bytes());
    }
    fn bytes(&mut self, b: &[u8]) {
        self.u32(b.len() as u32);
        self.0.extend_from_slice(b);
    }
    fn str(&mut self, s: &str) {
        self.bytes(s.as_bytes());
    }
}

struct D<'a> {
    b: &'a [u8],
    p: usize,
}

impl<'a> D<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let s = self.b.get(self.p..self.p.checked_add(n)?)?;
        self.p += n;
        Some(s)
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    /// the u32 at the current position, without advancing
    fn clone_u32_at_rest(&self) -> u32 {
        self.b.get(self.p..self.p + 4).map_or(0, |x| u32::from_le_bytes(x.try_into().unwrap()))
    }

    fn u128(&mut self) -> Option<u128> {
        Some(u128::from_le_bytes(self.take(16)?.try_into().ok()?))
    }
    fn bytes(&mut self) -> Option<&'a [u8]> {
        let n = self.u32()? as usize;
        self.take(n)
    }
    fn str(&mut self) -> Option<&'a str> {
        std::str::from_utf8(self.bytes()?).ok()
    }
}

fn hash_bytes(b: &[u8]) -> u128 {
    crate::sip::hash_bytes(b)
}

/// What opening a cache reads of a unit: its program and types, and the settings the cache is
/// keyed by (OpenFrom::of)
pub struct OpenFrom<'a> {
    pub prog: &'a crate::program::Program,
    pub tcx: &'a crate::tcx::Tcx,
    pub opt: relax_codegen::opt::OptCfg,
    pub tier1: bool,
    pub global_allocator: Option<DefId>,
    pub provided: Vec<(u32, u64)>,
    /// the anchors the cache's keys and sealed crates are made against (None: this process's)
    pub anchors: Option<crate::dirs::Anchors>,
    /// the code store folder a user's checkouts share (Target B), None: none
    pub shared: Option<SharedCode>,
}

/// The folder whose code stores a user's checkouts share: per sealed crate (sealed_crates) one
/// store of the entries made from sealed crates alone, keyed the same in every checkout. A run that
/// has it reads and writes it (shared_code says which runs have it). `stale`: stores this process
/// found stale or that refused a batch, neither read nor written (a settle rebuild's new cache
/// keeps its run's findings).
#[derive(Clone, Debug)]
pub struct SharedCode {
    pub dir: PathBuf,
    pub stale: Vec<PathBuf>,
}

/// The shared code stores of a run (None: it has none). Only a run whose third-party compile-time
/// code is confined (Policy::Sandboxed, `makepad`) has them: a confined registry macro reaches
/// nothing a key or a ledger does not hold (its tokens, the lexer, the invoking crate's cargo
/// environment and `[env]`: LATE_CONFIG_ENV). Under Open (bare `relax`) such a macro runs as host
/// code and may read the process environment or any file, so its code is not a function of its
/// key, and code made confined is not what it would make: it neither writes nor reads them. None
/// too under RELAX_CACHE_DIR (`own_cache_dir`: tests and measurement keep every store in their own
/// folder), and when `home` (the folder, made private: shared_code_root) is refused.
pub fn shared_code(policy: crate::sandbox::Policy, own_cache_dir: bool, home: impl FnOnce() -> Result<PathBuf, String>) -> Option<SharedCode> {
    if policy != crate::sandbox::Policy::Sandboxed || own_cache_dir {
        return None;
    }
    home().ok().map(|dir| SharedCode { dir, stale: Vec::new() })
}

/// The shared code folder this process's caches open (OpenFrom::with): set by the run's entry
/// (run.rs cmd_run_inner), so a test or a tool that opens a cache shares nothing unless it says so.
static SHARED_CODE: relax_session::sync::Mutex<Option<SharedCode>> = relax_session::sync::Mutex::new(None);

/// Sets the shared code stores of this process's caches (shared_code; None: none).
pub fn set_shared_code(s: Option<SharedCode>) {
    *SHARED_CODE.lock().unwrap_or_else(|e| e.into_inner()) = crate::zone_alloc::kept_with(|| s.clone());
}

fn process_shared_code() -> Option<SharedCode> {
    SHARED_CODE.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// The user's shared code folder: `<relax home>/code` (its stores in `cache/`, their builds' live
/// locks in `cache/live/`).
pub fn shared_code_root() -> PathBuf {
    crate::gitstore::relax_home().join("code")
}

impl<'a> OpenFrom<'a> {
    pub fn of(u: &'a Unit) -> Self {
        Self::with(u, &u.prog, &u.tcx)
    }
    /// `u`'s settings with program `prog` and types `tcx` (the same program: a settle rebuild's
    /// new state)
    pub fn with(u: &Unit, prog: &'a crate::program::Program, tcx: &'a crate::tcx::Tcx) -> Self {
        Self::with_collected(u, prog, tcx, None)
    }
    /// `with`, consulting cached `KIND_LINK_META` (via `collected` front stores and the in-process
    /// memo) to resolve `global_allocator` without faulting in AST/token/attr pages across all files.
    pub fn with_collected(u: &Unit, prog: &'a crate::program::Program, tcx: &'a crate::tcx::Tcx, collected: Option<&CollectedCache>) -> Self {
        let global_allocator = if u.aux { None } else { cached_global_allocator(prog, crate::layout::root_crate(), collected) };
        OpenFrom { prog, tcx, opt: u.opt.clone(), tier1: u.tier1.is_some(), global_allocator,
            provided: u.provided.iter().map(|(k, pc)| (*k, pc.binding)).collect(), anchors: None, shared: process_shared_code() }
    }
}

impl Cache {
    /// Opens the cache for this unit: the directory for this Relax build and target, every
    /// pack's index (packs whose recorded late macro inputs changed are skipped).
    pub fn open(u: &Unit, mode: Mode) -> Result<Cache, String> {
        Self::open_collected(u, mode, None)
    }

    /// `open` under cache root `root` (tests pass their own root; nothing reads it from the
    /// environment afterwards).
    pub fn open_in(u: &Unit, mode: Mode, root: PathBuf) -> Result<Cache, String> {
        Self::open_in_collected(u, mode, root, None)
    }

    pub fn open_collected(u: &Unit, mode: Mode, collected: Option<&CollectedCache>) -> Result<Cache, String> {
        Self::open_in_collected(u, mode, crate::dirs::relax_dir(), collected)
    }

    /// The one opener: cache root `root`, optionally with the restored collected graph.
    pub fn open_in_collected(u: &Unit, mode: Mode, root: PathBuf, collected: Option<&CollectedCache>) -> Result<Cache, String> {
        Self::open_from(&OpenFrom::with_collected(u, &u.prog, &u.tcx, collected), mode, root, collected)
    }

    /// The one opener, from what it reads of a unit (`from`): also off the owner thread, for a
    /// program no other thread reaches (settle_rebuild opens the new state's cache before its
    /// replace).
    pub fn open_from(from: &OpenFrom<'_>, mode: Mode, root: PathBuf, collected: Option<&CollectedCache>) -> Result<Cache, String> {
        let options = &from.prog.session.clone().options;
        let verbose = options.verbose;
        let t0 = std::time::Instant::now();
        pack::ensure_private_dir(&root)?;
        let dir = root.join("cache");
        pack::ensure_private_dir(&dir)?;
        let prog = &from.prog;
        // a partial restore's (an edited start): the kept crates' definition tables
        let kept = collected.filter(|c| c.kept.is_some_and(|(k, _)| k <= prog.crates.len() && k <= c.fps.len()));
        let collected = collected.filter(|c| c.kept.is_none() && c.fps.len() <= prog.crates.len()
            && c.defs == prog.defs.len() && c.files == prog.files.len());
        // a partial restore's kept crates: the fingerprints and interfaces of the image (their
        // inputs are the certified ones); only the crates loaded after them are hashed
        let kept_n = kept.and_then(|c| c.kept).map_or(0, |(k, _)| k);
        let fps = match collected {
            Some(c) => c.fps.clone(),
            None => crate::stable::crate_fingerprints_from(prog, kept.map_or(&[][..], |c| &c.fps[..kept_n])),
        };
        // A swap preserves the original cache prefix; runtime crates stay outside boot stores.
        let ncr = fps.len();
        let t_fp = t0.elapsed();
        let mut crate_ident = Vec::with_capacity(ncr);
        let mut crate_by_ident = HashMap::new();
        for c in 0..ncr {
            let mut h = Sip128::new();
            h.str("crate-ident");
            h.str(prog.syms.str(prog.crates[c].name));
            let root_file = prog.mods.get(prog.crates[c].root_mod as usize).map(|m| m.file);
            h.str(&crate::dirs::anchored(root_file.and_then(|f| prog.file_paths.get(f as usize)).map_or("", |p| p.as_str())));
            h.u8(prog.crates[c].cfg.holds("test") as u8);
            let id = h.finish128();
            crate_ident.push(id);
            crate_by_ident.insert(id, c as u32);
        }
        let mut cfgh = Sip128::new();
        cfgh.str("relax-cache-cfg");
        cfgh.u32(ENTRY_VERSION);
        cfgh.u32(STORE_FORMAT);
        cfgh.u128(crate::codegen_id::id());
        let o = &from.opt;
        for b in [o.inline, o.inline_all, o.fold, o.cse, o.sroa, o.licm, o.imm, o.layout] {
            cfgh.u8(b as u8);
        }
        cfgh.u8(from.tier1 as u8);
        // which crates are bound to the loader's rustc build (provided.rs) is in the interface
        // fingerprints (items::apply_bound), so only the code that can reach a bound crate is keyed by it
        cfgh.u128(from.prog.session.options.fingerprint());
        // the policy for third-party compile-time code (sandbox.rs Policy): `relax` and `makepad`
        // of one tree share the codegen identity, and a registry proc macro expands from other
        // inputs under each (crate_image::parse_options holds it for the front's stores)
        cfgh.u8((relax_base::compile_time::policy() == crate::sandbox::Policy::Sandboxed) as u8);
        // the static a #[global_allocator] program's allocator shim calls: code inlining a shim
        // caller (core::heap::alloc & co) is certified by crate fingerprints, which do not show
        // whether or which allocator the program has (the static's type is in the shim callers'
        // own keys, code_key_bytes)
        match from.global_allocator {
            Some(s) => {
                cfgh.u8(1);
                cfgh.u128(crate_ident.get(prog.def(s).krate as usize).copied().unwrap_or(0));
                cfgh.str(&prog.def_path(s));
            }
            None => cfgh.u8(0),
        }
        let crate_closure = dep_closures(prog, ncr);
        // the checkout's anchors (a test's two checkouts in one process: two values), and which
        // crates no checkout owns
        let anchors = from.anchors.clone().unwrap_or_else(|| crate::dirs::Anchors::current(&crate::std_dir()));
        // (a checkout whose folders have no reliable spelling list seals nothing: every key names it)
        let checkout_text = CheckoutText::of(&anchors);
        let sealed = if checkout_text.is_some() { sealed_crates(prog, ncr, &anchors, &crate_closure) } else { vec![false; ncr] };
        let sealed_key = {
            let mut h = Sip128::new();
            h.str("relax-sealed-key");
            h.u128(anchors.machine_key());
            h.str(&crate::codegen_id::target_tag());
            h.finish128()
        };
        let shared = from.shared.clone();
        let shared_path: Vec<Option<PathBuf>> = (0..ncr).map(|_| None).collect();
        let mut c = Cache {
            verbose,
            mode,
            dir: dir.clone(),
            stores: Vec::new(),
            has_stored_code: false,
            warm_code_boot: false,
            warm_ahead_boot: false,
            crate_path: Vec::new(),
            stale: Vec::new(),
            depth: Vec::new(),
            key_crate: HashMap::new(),
            cur_crate: 0,
            index: KeyMap::default(),
            mapped_index: None,
            fps,
            crate_names: (0..ncr).map(|ci| prog.syms.str(prog.crates[ci].name).to_string()).collect(),
            crate_closure,
            anchors_key: anchors.key(),
            sealed,
            sealed_key,
            sealed_keys: HashSet::new(),
            machine_dirs: anchors.machine_dirs().map(String::from).collect(),
            shared,
            shared_path,
            shared_stale: vec![false; ncr],
            shared_keys: HashSet::new(),
            checkout_text: checkout_text.unwrap_or_default(),
            cur_sealed: false,
            cur_shared: false,
            iface: Vec::new(),
            boot_iface: Vec::new(),
            iface_plain: Vec::new(),
            view: Vec::new(),
            late: Vec::new(),
            late_view: Vec::new(),
            late_memo: HashMap::new(),
            deps: None,
            bound: Vec::new(),
            keys_moved: 0,
            keys_moved_crates: Vec::new(),
            layout_edited: Vec::new(),
            name_memo: HashMap::new(),
            body_names: HashMap::new(),
            digests: Vec::new(),
            def_bodies: HashMap::new(),
            seen_body_keys: HashMap::new(),
            seen_bodies: None,
            seen_of: HashMap::new(),
            code_path: Vec::new(),
            code_stale: Vec::new(),
            cert_rejected: HashSet::new(),
            verdict_rejected: HashSet::new(),
            slot_crates: HashMap::new(),
            const_stale: HashSet::new(),
            const_live: HashSet::new(),
            const_body_keys: HashMap::new(),
            front_stores_of: Vec::new(),
            front_stores_n: 0,
            enc_defs: None,
            enc_closure_items: None,
            crate_by_ident,
            crate_ident,
            cfg: cfgh.finish128(),
            pending: Vec::new(),
            pending_bytes: 0,
            pending_keys: HashSet::new(),
            recording_pending: false,
            front_reserved: HashSet::new(),
            front_files: Vec::new(),
            foreign_canon: None,
            def_maps: HashMap::new(),
            crate_defs: Vec::new(),
            crate_defs_scan: None,
            def_map_partial: None,
            #[cfg(test)]
            def_maps_appended: Vec::new(),
            crate_defs_n: 0,
            module_defs_n: 0,
            def_keys: HashMap::new(),
            mapped_definitions: None,
            collected_boot: None,
            collected_boot_types: None,
            collected_committed: false,
            file_ids: HashMap::new(),
            file_ids_n: 0,
            file_hash: HashMap::new(),
            file_idents: Vec::new(),
            data_addr: HashMap::new(),
            const_copy: HashMap::new(),
            data_key: HashMap::new(),
            data_crates: HashMap::new(),
            data_why: HashMap::new(),
            linked: HashSet::new(),
            missed: HashSet::new(),
            linking: HashSet::new(),
            linking_data: HashSet::new(),
            manifest: Vec::new(),
            manifest_present: 0,
            manifest_missing: 0,
            manifest_uncached: 0,
            manifest_keys: HashMap::new(),
            manifest_key_crates: None,
            manifest_old_keys: Vec::new(),
            manifest_present_cached: 0,
            image: None,
            image_ids: None,
            image_rewrite: true,
            manifest_done: false,
            manifest_len: 0,
            image_slots: 0,
            image_stale: 0,
            image_rekeyed: 0,
            manifest_main: 0,
            written_ids: None,
            image_built: None,
            replaced: Vec::new(),
            loaded_bits: std::sync::OnceLock::new(),
            startup_ids: std::sync::OnceLock::new(),
            image_kept: None,
            image_resume: None,
            #[cfg(test)]
            image_reads: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            image_starts_over: 0,
            rec_tier: HashMap::new(),
            code_scratch: Vec::new(),
            manifest_root: None,
            manifest_store_gen: 0,
            refresh_claim: None,
            linked_key: HashMap::new(),
            linked_crates: HashMap::new(),
            slot_keys: HashMap::new(),
            key_waits: false,
            ordinal_in_edits: false,
            last_callees: Vec::new(),
            last_tier1: None,
            last_kept: Vec::new(),
            last_digest: None,
            cur_inl: Vec::new(),
            last_o2: false,
            last_provisional: None,
            last_base: false,
            base_linked: HashSet::new(),
            last_standin_o3: false,
            standin_o3_linked: HashSet::new(),
            fnkey_bytes: HashMap::new(),
            pending_verdicts: HashMap::new(),
            slot_by_bytes: Default::default(),
            closure_fps: HashMap::new(),
            ty_written: Vec::new(),
            ty_written_spare: Vec::new(),
            ty_read: Vec::new(),
            ty_read_spare: Vec::new(),
            closure_ords: HashMap::new(),
            stats: CacheStats::default(),
            why_unencodable: HashMap::new(),
            last_why: "",
        };
        // late inputs of crates this program does not have cannot matter to its entries (every
        // entry's key names the crates it depends on)
        let present: HashSet<String> = prog.crates.iter().map(|ci| prog.syms.str(ci.name).to_string()).collect();
        // each crate's store file: <crate>-<hash of Relax build, target, crate fingerprint>.rcs
        for ci in 0..ncr {
            let name = front_store_name(options, prog.syms.str(prog.crates[ci].name), c.fps[ci]);
            c.crate_path.push(dir.join(name));
        }
        // and its code store: the same name over the interface fingerprint
        let t_if = std::time::Instant::now();
        // a restored collected program: the interfaces its recording run keyed code with (the
        // certified inputs are unchanged); file digests are made when a key needs one (def_body)
        match collected.filter(|c| c.ifaces.len() == ncr && std::env::var_os("RELAX_CACHE_IFACE").is_none()) {
            Some(cc) => {
                c.digests = vec![None; prog.files.len()];
                c.iface_plain = cc.ifaces.clone();
            }
            None => match kept.filter(|k| k.ifaces.len() >= kept_n && std::env::var_os("RELAX_CACHE_IFACE").is_none()) {
                // the crates loaded after the kept ones: their files, on several threads (a kept
                // file is digested when a key needs it, def_body)
                Some(kc) => {
                    c.digests = vec![None; prog.files.len()];
                    let want: Vec<usize> = (0..prog.files.len()).filter(|&f| prog.file_crate.get(f).is_some_and(|&k| k as usize >= kept_n)).collect();
                    items::file_digests_of(prog, &want, &mut c.digests);
                    c.iface_plain = items::crate_ifaces_from(prog, &c.fps, &c.digests, &kc.ifaces[..kept_n]);
                    c.iface_plain.truncate(ncr);
                }
                None => {
                    // (every file, on several threads)
                    c.digests = items::file_digests(prog);
                    c.iface_plain = items::crate_ifaces(prog, &c.fps, &c.digests);
                    c.iface_plain.truncate(ncr);
                }
            },
        }
        let provided: Vec<(u32, u64)> = from.provided.clone();
        c.bound = provided.clone();
        c.iface = items::apply_bound(prog, &c.iface_plain, &provided);
        c.boot_iface = c.iface.clone();
        // the views (a restored collected program digests no file: its interfaces are restored)
        let mut view = items::crate_views(prog, &c.iface_plain, &deps::atomic_crates(prog, ncr));
        view.truncate(ncr);
        c.view = items::apply_bound(prog, &view, &provided);
        // and the text the boot's selection skipped (a restored image's files past its boot's)
        c.late = items::late_texts(prog, &mut c.late_memo);
        c.late.truncate(ncr);
        c.late_view = items::late_views(prog, &c.late);
        c.late_view.truncate(ncr);
        c.stats.iface_ns = t_if.elapsed().as_nanos() as u64;
        // RELAX_CACHE_IFACE=<file>: every file's interface hash and crate's interface
        // fingerprint (which file made an edit's crate recompile)
        if let Ok(path) = std::env::var("RELAX_CACHE_IFACE") {
            let mut out = String::new();
            for (ci, v) in c.iface.iter().enumerate() {
                out.push_str(&format!("crate\t{}\t{:032x}\t{:032x}\n", prog.syms.str(prog.crates[ci].name), v, c.view.get(ci).copied().unwrap_or(0)));
            }
            for (i, d) in c.digests.iter().enumerate() {
                if let Some(d) = d {
                    out.push_str(&format!("file\t{}\t{:032x}\n", prog.file_paths.get(i).map_or("", |p| p.as_str()), d.iface));
                }
            }
            let _ = std::fs::write(&path, out);
            // RELAX_CACHE_IFACE_FILE=<path suffix>: that file's interface text too
            if let Ok(want) = std::env::var("RELAX_CACHE_IFACE_FILE") {
                for (i, p) in prog.file_paths.iter().enumerate() {
                    if p.ends_with(&want) {
                        let _ = std::fs::write(format!("{}.{}.txt", path, i), items::iface_text(&prog.files[i]));
                    }
                }
            }
        }
        // named by the view: an edit of the crate's items keeps its store (the entries' keys say
        // which code still holds)
        for ci in 0..ncr {
            c.code_path.push(dir.join(code_store_name(options, prog.syms.str(prog.crates[ci].name), c.view[ci], c.anchors_key)));
        }
        // a sealed crate's shared code store, named by the sealed key (the same in every checkout)
        if let Some(sh) = c.shared.clone() {
            let sdir = sh.dir.join("cache");
            if pack::ensure_private_dir(&sh.dir).is_ok() && pack::ensure_private_dir(&sdir).is_ok() {
                for ci in (0..ncr).filter(|&ci| c.sealed[ci]) {
                    let p = sdir.join(code_store_name(options, prog.syms.str(prog.crates[ci].name), c.view[ci], c.sealed_key));
                    // found stale, or refusing a batch, by this process before (a settle rebuild's cache)
                    c.shared_stale[ci] = sh.stale.contains(&p);
                    c.shared_path[ci] = Some(p);
                }
            } else {
                c.shared = None;
            }
        }
        c.depth = crate_depths(prog);
        c.stats.sealed_crates = c.sealed.iter().filter(|s| **s).count() as u64;
        c.stale = vec![false; ncr];
        c.code_stale = vec![false; ncr];
        // open them (in parallel: ~80 files of each kind, each a header + an index copy)
        let opened: Vec<Option<std::sync::Arc<Store>>> = {
            let all: Vec<PathBuf> = c.crate_path.iter().chain(c.code_path.iter()).chain(c.shared_path.iter().flatten()).cloned().collect();
            let paths = &all;
            let n = std::thread::available_parallelism().map_or(4, |x| x.get()).clamp(1, 8);
            let next = std::sync::atomic::AtomicUsize::new(0);
            let mut out: Vec<Option<std::sync::Arc<Store>>> = (0..paths.len()).map(|_| None).collect();
            let parts: Vec<Vec<(usize, Option<std::sync::Arc<Store>>)>> = crate::pool::scope(|sc| {
                let hs: Vec<_> = (0..n)
                    .map(|_| {
                        let next = &next;
                        sc.spawn(move || {
                            let mut v = Vec::new();
                            loop {
                                let k = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                let Some(p) = paths.get(k) else { break };
                                let saved = collected.and_then(|g| g.indexes.as_ref()).and_then(|ix| ix.stores.get(k))
                                    .filter(|s| s.path == *p).cloned();
                                v.push((k, saved.or_else(|| Store::open(p).map(std::sync::Arc::new))));
                            }
                            v
                        })
                    })
                    .collect();
                hs.into_iter().map(|h| h.join().unwrap_or_default()).collect()
            });
            for (k, s) in parts.into_iter().flatten() {
                out[k] = s;
            }
            out
        };
        let mut late = HashMap::new();
        let total: usize = opened.iter().flatten().map(|s| s.index.len()).sum();
        let mapped_index = collected.and_then(|g| g.indexes.as_ref());
        if mapped_index.is_none() { c.index.reserve(total); }
        let mut opened = opened;
        let mut code_opened = opened.split_off(ncr);
        let shared_opened = code_opened.split_off(ncr);
        for (ci, st) in opened.into_iter().enumerate() {
            let Some(st) = st else { continue };
            // A whole-crate image rejected on its own account (its dependencies were restored:
            // module probes or the image itself no longer valid under the same fingerprint) must
            // be replaced, including obsolete part images (their front keys would keep the
            // fallback parse from repairing them); its code goes too (the parse can differ). A
            // crate parsed only because a dependency was keeps its store: same sources, same
            // parser options (both in the store name), same parse.
            let restored = |k: usize| prog.front_restored.get(k).copied().unwrap_or(false);
            let deps_restored = prog.crates[ci].deps.iter().all(|&(_, k)| restored(k as usize))
                && (0..prog.crates.len()).filter(|&k| matches!(prog.syms.str(prog.crates[k].name), "core" | "alloc" | "std") && k != ci).all(restored);
            if prog.record_front && !restored(ci) && deps_restored && st.index.iter().any(|e| e.logical_kind() == KIND_FRONT_CRATE) {
                c.stale[ci] = true;
                c.stats.packs_rejected += 1;
                warm_count::add(warm_count::STORES_REJECTED, 1);
                continue;
            }
            // a changed include!/env! input: the crate's whole file is stale
            if !ledger_current(&st, &present, &mut late) {
                c.stale[ci] = true;
                c.stats.packs_rejected += 1;
                warm_count::add(warm_count::STORES_REJECTED, 1);
                continue;
            }
            replay_store_ledger(&st, &present, &late);
            let si = c.stores.len() as u32;
            if mapped_index.is_none() { for (e, ix) in st.index.iter().enumerate() {
                if matches!(ix.logical_kind(), KIND_FRONT | KIND_FRONT_REF | KIND_FRONT_CRATE | KIND_LINK_META) {
                    c.index.insert(ix.key, (si, e as u32));
                }
            }
            }
            c.add_store(st);
        }
        // the program's stores by role (its store set, write_sets): keyed by its root crate (the
        // last one loaded)
        if let Some(root) = c.crate_ident.last() {
            let mut roles = std::collections::BTreeMap::new();
            let name = |p: &PathBuf| p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            for (ci, id) in c.crate_ident.iter().enumerate() {
                if let Some(p) = c.crate_path.get(ci) { roles.insert(format!("front {id:032x}"), name(p)); }
                if let Some(p) = c.code_path.get(ci) { roles.insert(format!("code {id:032x}"), name(p)); }
            }
            if let Some(g) = prog.front_graph.as_ref() {
                roles.insert("graph".to_string(), name(&front_graph_path(&dir, g.identity)));
                roles.insert("collected".to_string(), name(&collected::path(&dir, g.identity)));
            }
            let features = prog.crates.iter().zip(&c.crate_ident).flat_map(|(krate, &id)| {
                krate.cfg.set.iter().filter_map(move |cfg| cfg.strip_prefix("feature=").map(|feature| (id, feature)))
            }).collect();
            let set = program_store_set(*root, crate::crate_image::parse_options(options), crate::parser::lazy_auto(), features);
            crate::store::note_program(set, &roles);
        }
        // replaced and unused stores, and room on the volume: pruned off the start's critical
        // path, after this run's stores are open (so marked live: store::live)
        if mode != Mode::ReadOnly {
            let r = root.clone();
            // the shared code folder too (by size alone: prune_shared)
            let shared = c.shared.as_ref().map(|s| s.dir.clone());
            { let _k = crate::zone_alloc::kept();
            let _ = crate::run_threads::spawn("run-cache-prune", move || { let _z = crate::zone_alloc::compiler_thread();
                makepad_cpu_budget::set_thread_class(makepad_cpu_budget::BACKGROUND);
                let (b, a) = prune_root(&r);
                if verbose && std::env::var_os("RELAX_CACHE_TRACE").is_some() && b != a {
                    eprintln!("relax cache: pruned {} -> {} MB", b >> 20, a >> 20);
                }
                if let Some(d) = shared {
                    let (b, a) = prune_shared(&d);
                    if verbose && std::env::var_os("RELAX_CACHE_TRACE").is_some() && b != a {
                        eprintln!("relax cache: pruned the shared code folder {} -> {} MB", b >> 20, a >> 20);
                    }
                }
            });
            }
        }
        // A rejected store changes ordinal positions: use the ordinary index in that case.
        // (front stores only: they come first in `stores`, as the mapped table numbers them)
        if let Some(mapped) = mapped_index {
            if c.stores.len() == mapped.stores.len() {
                c.mapped_index = Some(mapped.clone());
            } else {
                for (si, st) in c.stores.iter().enumerate() {
                    for (ei, e) in st.index.iter().enumerate() {
                        if matches!(e.logical_kind(), KIND_FRONT | KIND_FRONT_REF | KIND_FRONT_CRATE | KIND_LINK_META) { c.index.insert(e.key, (si as u32, ei as u32)); }
                    }
                }
            }
        }
        c.stats.packs = c.stores.len() as u64;
        // the code stores, after the front stores: the ordinary index
        for (ci, st) in code_opened.into_iter().enumerate() {
            let Some(st) = st else { continue };
            // a changed include!/env! input: the crate's code is stale
            if !ledger_current(&st, &present, &mut late) {
                c.code_stale[ci] = true;
                continue;
            }
            replay_store_ledger(&st, &present, &late);
            let si = c.stores.len() as u32;
            for (e, ix) in st.index.iter().enumerate() {
                if !matches!(ix.logical_kind(), KIND_LEDGER | KIND_MANIFEST | KIND_FRONT | KIND_FRONT_REF | KIND_FRONT_CRATE | KIND_LINK_META) {
                    c.index.insert(ix.key, (si, e as u32));
                }
            }
            c.add_store(st);
            c.stats.code_stores += 1;
            warm_count::add(warm_count::STORES, 1);
        }
        // the shared code stores: a stale one (a late input of its scope changed) is neither read
        // nor written; under a key a checkout store has too, the entry of the higher tier
        let shared_crates: Vec<usize> = (0..ncr).filter(|&ci| c.shared_path[ci].is_some()).collect();
        let ident_names: HashMap<String, String> = if shared_crates.is_empty() { HashMap::new() } else {
            c.crate_ident.iter().zip(&c.crate_names).map(|(id, n)| (ident_hex(*id), n.clone())).collect()
        };
        let name_of = |id: &str| ident_names.get(id).cloned();
        for (ci, st) in shared_crates.into_iter().zip(shared_opened) {
            let Some(st) = st else { continue };
            if c.shared_stale[ci] { continue; }
            if !ledger_current_named(&st, &name_of, &mut late) {
                c.shared_stale[ci] = true;
                continue;
            }
            replay_store_ledger_named(&st, &name_of, &late);
            let si = c.stores.len() as u32;
            for (e, ix) in st.index.iter().enumerate() {
                if matches!(ix.logical_kind(), KIND_LEDGER | KIND_MANIFEST | KIND_FRONT | KIND_FRONT_REF | KIND_FRONT_CRATE | KIND_LINK_META) { continue; }
                let key = ix.key;
                if c.index.contains_key(&key) {
                    let shared_tier = stored_tier(&st, e, key);
                    if !shared_tier.zip(c.entry_tier(key)).is_some_and(|(n, o)| tier_rank(n) > tier_rank(o)) { continue; }
                }
                c.index.insert(key, (si, e as u32));
            }
            c.add_store(st);
            c.stats.code_stores += 1;
        }
        c.warm_code_boot = c.has_stored_code;
        let root_c = crate::layout::root_crate();
        let root_c = if (root_c as usize) < c.fps.len() { root_c } else { c.fps.len().saturating_sub(1) as u32 };
        c.warm_ahead_boot = c.warm_code_boot
            && c.ahead_persisted_key(root_c).is_some_and(|k| matches!(c.get(k), Some((KIND_TIER, _))));
        c.stats.index_entries = (c.index.len() + c.mapped_index.as_ref().map_or(0, |m| m.len())) as u64;
        let t_packs = t0.elapsed();
        // Load-time front writes make a cold cache nonempty, but need no code definition maps.
        if c.has_code_entries() && !collected.is_some_and(|graph| c.restore_collected_definitions(&from.prog, graph.definitions)) {
            match kept.and_then(|cc| cc.kept.map(|(k, d)| (cc, k, d))) {
                // the kept crates' tables mapped, the others' maps built
                Some((cc, k, d)) if c.restore_kept_definitions(&from.prog, cc.definitions, cc.defs, cc.fps.len(), k, d) => c.build_def_maps_from(from.prog, from.tcx, k),
                _ => c.build_def_maps(from.prog, from.tcx),
            }
        }
        c.stats.open_ns = t0.elapsed().as_nanos() as u64;
        if crate::preload::trace() {
            if let Some(index) = &c.mapped_index {
                eprintln!("relax collected: mapped cache tables: {} stores, {} entries; definition tables {}",
                    index.stores.len(), index.len(), if c.mapped_definitions.is_some() { "mapped" } else { "rebuilt" });
            }
        }
        if verbose && std::env::var_os("RELAX_CACHE_TRACE").is_some() {
            eprintln!("relax cache: open phases: fingerprints {:.1} ms (interfaces {:.1} ms), stores+index {:.1} ms ({} code stores), def maps {:.1} ms", t_fp.as_secs_f64() * 1e3, c.stats.iface_ns as f64 / 1e6, (t_packs - t_fp).as_secs_f64() * 1e3 - c.stats.iface_ns as f64 / 1e6, c.stats.code_stores, (t0.elapsed() - t_packs).as_secs_f64() * 1e3);
        }
        Ok(c)
    }

    /// The persisted parsed-file key, including its anchored path and current worktree.
    fn front_key(path: &str, source_hash: u128) -> u128 {
        let mut h = Sip128::new();
        h.str("front");
        // the worktree: payloads still hold its absolute paths (Target B removes this per payload)
        h.u128(crate::dirs::anchors_key());
        h.u32(crate::image::VERSION);
        h.u128(crate::codegen_id::front_id());
        h.str(&crate::dirs::anchored(path));
        h.u128(source_hash);
        h.finish128()
    }

    /// The persisted expansion-part key, including its anchored path and current worktree.
    fn front_part_key(path: &str, source_hash: u128) -> u128 {
        let mut h = Sip128::new();
        h.str("front-part");
        // the worktree: payloads still hold its absolute paths (Target B removes this per payload)
        h.u128(crate::dirs::anchors_key());
        h.u32(crate::image::VERSION);
        h.u128(crate::codegen_id::front_id());
        h.str(&crate::dirs::anchored(path));
        h.u128(source_hash);
        h.finish128()
    }

    /// Store indexes are immutable, and new generations are appended to this list.
    /// Remember the first code entry so checking a single slot never walks every store.
    fn add_store(&mut self, store: std::sync::Arc<Store>) {
        if !self.has_stored_code {
            self.has_stored_code = store.index.iter().any(|e| e.logical_kind() == KIND_CODE);
        }
        self.stores.push(store);
    }

    pub fn has_code_entries(&self) -> bool { self.has_stored_code }

    /// Image availability is local to the crate's store, even when another world already
    /// mapped the same source (the process-wide key index may point at that other store).
    fn has_front_key_in_crate(&mut self, krate: u32, key: u128) -> bool {
        // (the crate's opened stores, found once: every mid-run write asks for every file)
        if self.front_stores_of.len() != self.crate_path.len() || self.front_stores_n != self.stores.len() {
            self.front_stores_n = self.stores.len();
            let mut of = vec![Vec::new(); self.crate_path.len()];
            for (si, st) in self.stores.iter().enumerate() {
                if let Some(k) = self.crate_path.iter().position(|p| *p == st.path) { of[k].push(si as u32); }
            }
            self.front_stores_of = of;
        }
        let stored = self.front_stores_of.get(krate as usize).is_some_and(|v| v.iter().any(|&si| {
            let st = &self.stores[si as usize];
            st.index.binary_search_by_key(&key, |e| e.key).ok().is_some_and(|i| st.index[i].kind == KIND_FRONT_REF)
        }));
        stored || self.pending_keys.contains(&key) && self.pending.iter().any(|(c, e)| *c == krate && e.key == key && e.kind == KIND_FRONT_REF)
    }

    /// Queues references to file `path`'s images (`main`, `part`: where they are) for crate
    /// `krate`'s store unless it has them or they are queued; the number queued. Per crate, as
    /// record_front_crates and the crate images read them: a file two crates load (a lib's and
    /// its bin's `mod x;`) needs a reference in each store, also when the lazy selection loaded
    /// one copy after boot (restore_collected reads the file's own crate's store). Only the
    /// program's crates as the cache opened: run-time modules (sandboxed or not) never write
    /// into the program's stores.
    pub fn push_front_refs(&mut self, krate: u32, path: &str, source_hash: u128, main: Option<&crate::parser::ImageLoc>, part: Option<&crate::parser::ImageLoc>) -> usize {
        if self.mode == Mode::ReadOnly || krate as usize >= self.crate_path.len() {
            return 0;
        }
        let mut n = 0;
        for (key, loc) in [(Self::front_key(path, source_hash), main), (Self::front_part_key(path, source_hash), part)] {
            let Some(loc) = loc else { continue };
            if self.front_reserved.contains(&(krate, key)) { continue; }
            // (found or queued now: the next write's scan takes the memo)
            self.front_reserved.insert((krate, key));
            if self.has_front_key_in_crate(krate, key) { continue; }
            self.pending_keys.insert(key);
            self.push_pending(krate, NewEntry { key, kind: KIND_FRONT_REF, payload: front_run::encode_ref(loc) });
            n += 1;
        }
        n
    }

    /// Which images of program file `file` push_front_refs took (`front_files`).
    pub fn front_file_taken(&self, file: usize) -> u8 {
        self.front_files.get(file).copied().unwrap_or(0)
    }

    pub fn set_front_file_taken(&mut self, file: usize, images: u8) {
        if self.front_files.len() <= file {
            self.front_files.resize(file + 1, 0);
        }
        self.front_files[file] |= images;
    }

    /// Warm-session diagnostics (`makepad inspect cache`): counts a fresh build of slot `id` (`base`: one of
    /// warm_count's RETIER_*_OVER) by the tier of its entry in the opened stores.
    pub(crate) fn note_retier_over(&mut self, u: &Unit, id: u32, base: usize) {
        if !self.has_code_entries() { return; }
        let key = self.slot_key(u, id);
        let rank = key.and_then(|k| self.entry_tier(k)).map_or(0, |t| tier_level(t) as usize + 1);
        warm_count::add(base + rank, 1);
        if trace_on() { trace_keyed(u, id, &format!("fresh-{}-over:{}", if base == warm_count::RETIER_O3_OVER { "O3" } else { "O2" }, ["none", "base", "O1", "O2", "O3"][rank]), key); }
    }

    fn index_at(&self, key: u128) -> Option<(u32, u32)> {
        self.index.get(&key).copied().or_else(|| self.mapped_index.as_ref()?.get(key))
    }
    fn has_index(&self, key: &u128) -> bool { self.index_at(*key).is_some() }

    /// Whether slot `id` has a stored code entry (any tier, including provisional stand-in O3).
    pub(crate) fn has_stored_entry(&mut self, u: &Unit, id: u32) -> bool {
        if !self.has_code_entries() { return false; }
        self.slot_key(u, id).is_some_and(|key| {
            let Some((p, e)) = self.index_at(key) else { return false };
            self.stores[p as usize].index.get(e as usize).is_some_and(|ix|
                ix.key == key && ix.logical_kind() == KIND_CODE && ix.len != 0)
        })
    }

    /// Whether slot `id` has a stored code entry from an earlier session that actually ran
    /// (excludes provisional `--ahead` stand-in O3 entries, which were compiled speculatively
    /// without executing).
    pub(crate) fn has_run_entry(&mut self, u: &Unit, id: u32) -> bool {
        if !self.has_code_entries() { return false; }
        self.slot_key(u, id).is_some_and(|key| {
            let Some((p, e)) = self.index_at(key) else { return false };
            let store = &self.stores[p as usize];
            store.index.get(e as usize).is_some_and(|ix|
                ix.key == key && ix.logical_kind() == KIND_CODE && ix.len != 0)
                && stored_tier(store, e as usize, key) != Some(TIER_O3 | TIER_PROVISIONAL)
        })
    }

    /// The tier of code entry `key` as stored (its payload's tier byte).
    fn entry_tier(&self, key: u128) -> Option<u8> {
        let (p, e) = self.index_at(key)?;
        stored_tier(&self.stores[p as usize], e as usize, key)
    }

    fn get(&self, key: u128) -> Option<(u32, Payload<'_>)> {
        let (p, e) = self.index_at(key)?;
        self.stores[p as usize].get_at(e as usize, key)
    }

    /// `get` with the payload checksum verified (payloads linked as code or data).
    fn get_checked(&self, key: u128) -> Option<(u32, Payload<'_>)> {
        let (p, e) = self.index_at(key)?;
        self.stores[p as usize].get_checked_at(e as usize, key)
    }

    /// The checksum of the payload stored under `key` (the store index's sum64), unread: which
    /// of the payloads a key has had it holds now (the startup image keeps it per slot).
    fn entry_sum(&self, key: u128) -> Option<u64> {
        let (p, e) = self.index_at(key)?;
        let x = self.stores[p as usize].index.get(e as usize)?;
        (x.key == key).then_some(x.sum)
    }

    /// The crate whose store file an entry keyed by `crates` goes to: the deepest in the
    /// dependency graph (it depends on the others when there is a chain: its version covers
    /// theirs), ties by crate index.
    fn dominant(&self, crates: &[u32]) -> u32 {
        crates.iter().copied().max_by_key(|&c| (self.depth.get(c as usize).copied().unwrap_or(0), c)).unwrap_or(0)
    }

    /// Whether crate `c`'s dependency closure holds every crate of `crates`.
    fn sees_all(&self, c: u32, crates: &[u32]) -> bool {
        let Some(set) = self.crate_closure.get(c as usize) else { return false };
        crates.iter().all(|&x| set.get(x as usize / 64).is_some_and(|w| w >> (x % 64) & 1 == 1))
    }

    /// The crate whose code store holds an entry made from crates `crates` (its key's, its
    /// certificate's): one whose dependency closure holds them all, as a code store's ledger
    /// lists the late inputs (env!, include!) of its crate's closure alone. The deepest of them
    /// when it sees the others (along a chain it does); else (`r::f::<s::T>`, r deeper than s
    /// and not depending on it) the shallowest crate that sees them all, ties by crate index.
    /// None: no crate the cache opened with does.
    fn store_crate(&self, crates: &[u32]) -> Option<u32> {
        let dom = self.dominant(crates);
        if self.sees_all(dom, crates) {
            return Some(dom);
        }
        (0..self.crate_closure.len() as u32).filter(|&c| self.sees_all(c, crates)).min_by_key(|&c| (self.depth.get(c as usize).copied().unwrap_or(u32::MAX), c))
    }

    /// The pending-store id of crate `c`'s shared code store (its crate index + the crate count).
    fn shared_id(&self, c: u32) -> u32 {
        c + self.code_path.len() as u32
    }

    /// The crate of pending-store id `s` (a shared store's or a code store's).
    fn crate_of_store(&self, s: u32) -> u32 {
        let n = self.code_path.len() as u32;
        if s >= n { s - n } else { s }
    }

    /// Whether this run adds entries to crate `c`'s shared code store: one is open for it (a sealed
    /// crate's), not stale, and the run writes its stores.
    fn shared_writable(&self, c: u32) -> bool {
        self.mode != Mode::ReadOnly && self.shared.is_some()
            && self.shared_path.get(c as usize).is_some_and(|p| p.is_some()) && self.shared_stale.get(c as usize) == Some(&false)
    }

    /// The shared code stores as this cache uses them, for a settle rebuild's new cache: the ones it
    /// found stale or that refused a batch stay so (SharedCode::stale). None: it has none.
    pub fn shared_for_rebuild(&self) -> Option<SharedCode> {
        let mut sh = self.shared.clone()?;
        for (p, stale) in self.shared_path.iter().zip(&self.shared_stale) {
            if let (Some(p), true) = (p, *stale) {
                if !sh.stale.contains(p) { sh.stale.push(p.clone()); }
            }
        }
        Some(sh)
    }

    /// The pending store of a verdict over code key `key` (a borrowck or tier verdict) whose store
    /// crate is `kc`: the shared store of kc when the key is sealed and the run writes it there (the
    /// verdict rests on sealed crates alone, as the code does), else kc's own.
    fn verdict_store(&self, key: u128, kc: u32) -> u32 {
        if self.sealed_keys.contains(&key) && self.shared_writable(kc) { self.shared_id(kc) } else { kc }
    }

    /// Whether store `p` (of `stores`) is a shared code store.
    fn is_shared_store(&self, p: u32) -> bool {
        self.shared.as_ref().is_some_and(|sh| self.stores.get(p as usize).is_some_and(|st| st.path.starts_with(&sh.dir)))
    }

    /// SPEC-V: slot `id`'s body failed the borrow checker. Its code stays out of the cache: a record
    /// not yet written is dropped, later records of it are refused, and an entry that may be on disk
    /// already is replaced by an empty one (newest wins; an empty code payload is a miss), so a
    /// later run never links code the checker refused.
    pub fn reject_verdict(&mut self, u: &Unit, id: u32) {
        if self.mode == Mode::ReadOnly {
            return;
        }
        let Some(key) = self.slot_key(u, id) else { return };
        if !self.verdict_rejected.insert(key) {
            return;
        }
        let before = self.pending.len();
        let mut freed = 0;
        self.pending.retain(|(_, e)| {
            let drop = e.key == key && e.kind == KIND_CODE;
            if drop { freed += e.payload.len() + 32; }
            !drop
        });
        self.pending_bytes -= freed.min(self.pending_bytes);
        let krate = self.key_crate.get(&key).copied().unwrap_or(0);
        // an entry in a shared store is replaced there (where the next open finds it)
        let shared = self.shared_keys.contains(&key) || self.index_at(key).is_some_and(|(p, _)| self.is_shared_store(p));
        let krate = if shared && self.shared_writable(krate) { self.shared_id(krate) } else { krate };
        if self.verbose {
            eprintln!("relax cache: slot {} {} failed the borrow checker: its code entry is dropped ({} pending)", id, u.fns[id as usize].name, before - self.pending.len());
        }
        self.pending_keys.insert(key);
        self.push_pending(krate, NewEntry { key, kind: KIND_CODE, payload: Vec::new() });
    }

    fn push_pending(&mut self, krate: u32, e: NewEntry) {
        self.pending_bytes += e.payload.len() + 32;
        RECORDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.pending.push((krate, e.into()));
    }

    /// Payload bytes recorded but not yet written to the store files (`RECORDS` counts the
    /// records: a reader that saw no new one need not look again).
    pub fn pending_bytes(&self) -> usize {
        self.pending_bytes
    }

    /// The entries recorded so far, taken out for writing during the run (on the owner thread;
    /// the write itself, `Spill::write`, runs off the unit). Memory: a large app's cold run held ~200 MB
    /// of recorded code until the exit flush. The keys stay in `pending_keys` (nothing is
    /// recorded twice); the late-input ledger written with them is this run's so far (a later
    /// write or the exit flush replaces it: newest wins per key).
    pub fn spill_take(&mut self) -> Option<Spill> {
        if self.mode == Mode::ReadOnly || self.pending.is_empty() {
            return None;
        }
        let pending = std::mem::take(&mut self.pending);
        let refresh_claim = self.refresh_claim.as_ref()
            .is_some_and(|(key, _)| pending.iter().rev().any(|(_, e)| e.kind == KIND_MANIFEST && e.key == *key))
            .then(|| self.refresh_claim.take().map(|(_, file)| file))
            .flatten();
        self.pending_bytes = 0;
        let marks = front_run::run_marks();
        let late = crate::sip::late_inputs();
        let moved = crate::sip::late_moved();
        let mut files = Vec::new();
        let mut shared = Vec::new();
        let n = self.code_path.len() as u32;
        for ((c, front), mut entries) in self.by_store_shared(pending) {
            if self.reads_moved(self.crate_of_store(c), front, &moved) {
                continue;
            }
            if !front && c >= n {
                // written under the shared store's lock (Spill::write); refused, it goes to the
                // crate's checkout store, emptied here first when that one was found stale
                let ci = c - n;
                let Some((path, _)) = self.store_of(c, false) else { continue };
                let fallback_ledger = self.code_ledger(ci, &late);
                let merge = self.shared_merge(ci, &late);
                let Some((fallback, stale)) = self.store_of(ci, false) else { continue };
                if std::mem::replace(stale, false) {
                    files.push((fallback.clone(), true, vec![NewEntry { key: LEDGER_KEY, kind: KIND_LEDGER, payload: fallback_ledger.clone() }]));
                }
                shared.push(SharedSpill { path, entries, merge, fallback, fallback_ledger });
                continue;
            }
            if !front {
                entries.insert(0, NewEntry { key: LEDGER_KEY, kind: KIND_LEDGER, payload: self.code_ledger(c, &late) }.into());
            }
            let Some((path, stale)) = self.store_of(c, front) else { continue };
            let stale = std::mem::replace(stale, false);
            files.push((path, stale, entries));
        }
        Some(Spill { dir: self.dir.clone(), files, shared, marks, refresh_claim })
    }

    // ------------------------------------------------------------ stable identities

    /// The maps and restored tables still describe the program: nothing was added since, or
    /// only definitions of crates loaded after the cache opened (a run-time module's), which
    /// have no identity, so no key names them and none decodes to one. (Dropped at a module's
    /// load, the first twin it linked from the cache built core's map again.)
    fn defs_mapped(&mut self, u: &Unit) -> bool {
        let n = u.prog.defs.len();
        if self.crate_defs_n == n { return true; }
        // (the run of modules' definitions is remembered, so a later program definition past
        // them is found at once, not by walking them again on every key)
        let mut i = self.crate_defs_n.max(self.module_defs_n);
        while i < n && u.prog.def(DefId(i as u32)).krate as usize >= self.crate_ident.len() { i += 1; }
        self.module_defs_n = i;
        i == n
    }

    /// A definition's key: its parent's key (the crate's identity at the root), name, kind,
    /// defining file (and, unless its path names it, its offset). Hierarchical, so a crate's
    /// whole map is cheap.
    fn def_key(&mut self, u: &Unit, d: DefId) -> u128 {
        if self.defs_mapped(u) {
            if let Some(k) = self.mapped_definitions.as_ref().and_then(|m| m.key(d)) { return k; }
        }
        if let Some(&k) = self.def_keys.get(&d) {
            return k;
        }
        let mut memo = std::mem::take(&mut self.def_keys);
        let mut files = std::mem::take(&mut self.file_hash);
        let k = def_key_in(&u.prog, &u.tcx, &self.crate_ident, &mut memo, &mut files, d);
        self.def_keys = memo;
        self.file_hash = files;
        k
    }

    /// Every crate's map from definition key to definition, built on several threads (cache
    /// open, before main: nothing changes the program meanwhile). A warm start decodes
    /// definitions of most crates; building their maps lazily on the main thread cost ~30 ms.
    fn build_def_maps(&mut self, prog: &crate::program::Program, tcx: &crate::tcx::Tcx) {
        self.build_def_maps_from(prog, tcx, 0);
    }

    /// build_def_maps of the crates from `first` on (the ones before have mapped tables).
    fn build_def_maps_from(&mut self, prog: &crate::program::Program, tcx: &crate::tcx::Tcx, first: usize) {
        struct ProgTcx<'a> { prog: &'a crate::program::Program, tcx: &'a crate::tcx::Tcx }
        let u = &ProgTcx { prog, tcx };
        let mut by = vec![Vec::new(); u.prog.crates.len()];
        for i in 0..u.prog.defs.len() {
            let d = DefId(i as u32);
            if let Some(v) = by.get_mut(u.prog.def(d).krate as usize) {
                v.push(d);
            }
        }
        self.crate_defs_n = u.prog.defs.len();
        self.module_defs_n = 0;
        let mut order: Vec<usize> = (first..by.len()).filter(|c| !by[*c].is_empty()).collect();
        order.sort_by_key(|c| std::cmp::Reverse(by[*c].len()));
        let n = std::thread::available_parallelism().map_or(4, |x| x.get()).clamp(1, 8);
        let next = std::sync::atomic::AtomicUsize::new(0);
        struct Shared<'a>(&'a ProgTcx<'a>);
        unsafe impl Sync for Shared<'_> {}
        let sh = Shared(u);
        let ci = &self.crate_ident;
        let results: Vec<Vec<(u32, HashMap<u128, DefId>, u64, HashMap<DefId, u128>)>> = crate::pool::scope(|sc| {
            let hs: Vec<_> = (0..n)
                .map(|_| {
                    let (sh, by, order, next) = (&sh, &by, &order, &next);
                    sc.spawn(move || {
                        let u = sh.0;
                        let mut out = Vec::new();
                        let mut files = HashMap::new();
                        loop {
                            let k = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let Some(&c) = order.get(k) else { break };
                            let mut memo = HashMap::new();
                            let mut m = HashMap::with_capacity(by[c].len());
                            let mut dup = HashSet::new();
                            for &d in &by[c] {
                                let kk = def_key_in(&u.prog, &u.tcx, ci, &mut memo, &mut files, d);
                                if m.insert(kk, d).is_some() {
                                    dup.insert(kk);
                                }
                            }
                            // two definitions with one key: neither decodes (a miss, never the wrong one)
                            for kk in &dup {
                                m.remove(kk);
                            }
                            out.push((c as u32, m, dup.len() as u64, memo));
                        }
                        out
                    })
                })
                .collect();
            hs.into_iter().map(|h| h.join().unwrap_or_default()).collect()
        });
        for (c, m, dups, memo) in results.into_iter().flatten() {
            self.stats.def_collisions += dups;
            self.def_maps.insert(c, m);
            self.def_keys.extend(memo);
        }
        // the crates before `first` keep their lists: dec_def builds such a map on its first miss
        for v in by.iter_mut().skip(first) { *v = Vec::new(); }
        self.crate_defs = by;
        self.crate_defs_scan = None;
    }

    /// A file version in an entry: its path and source hash (see file_ids).
    /// A file by path and text. None (nothing written): a version a live edit committed -- its
    /// parse is eager, so its expression and block ids are not those of a boot parse of the same
    /// text, and a key naming them would mean other expressions in a run that booted from it
    /// (an app ran cached code on a warm run, calling `{closure#175197}`, which was no closure there:
    /// SIGILL). Code that names such a file's closures, sites or types is not cached.
    fn enc_file(&mut self, u: &Unit, file: u32, e: &mut E) -> Option<()> {
        if u.prog.is_edit_version(file) {
            return None;
        }
        match u.prog.file_paths.get(file as usize) {
            Some(p) => {
                // A package's lib and bin parse one file separately: the same path and text, two
                // crates, and rules that depend on the crate (the live layout of the root crate's
                // enums) make their code differ. The owner is part of the identity.
                let owner = u.prog.file_crate.get(file as usize).and_then(|&c| self.crate_ident.get(c as usize)).copied().unwrap_or(0);
                let pf = &u.prog.files[file as usize];
                let (source, numbering) = (pf.source_hash(p), pf.numbering());
                // The ident hashes the anchored path with the three: a file's last one is used
                // again while all four are what it hashed (every record names its files, and a
                // cold launch's 87k records name the same files again and again).
                let i = file as usize;
                if let Some(Some(f)) = self.file_idents.get(i) {
                    if f.source == source && f.owner == owner && f.numbering == numbering && f.path == *p {
                        e.u128(f.id);
                        return Some(());
                    }
                }
                let id = file_ident(p, source, owner, numbering);
                if self.file_idents.len() <= i {
                    self.file_idents.resize_with(i + 1, || None);
                }
                self.file_idents[i] = Some(FileIdent { path: p.clone(), source, owner, numbering, id });
                e.u128(id);
            }
            None => e.u128(0),
        }
        Some(())
    }

    /// Closure `expr`'s identity for a key (closure_text_fp), or the one a decoded key gave it
    /// when this run has not parsed it. None: unknown (the key is not cached).
    fn closure_fp(&mut self, u: &Unit, file: u32, expr: u32) -> Option<u64> {
        match closure_text_fp(u, file, expr) {
            Some(fp) => Some(fp),
            None => self.closure_fps.get(&(file, expr)).copied(),
        }
    }

    /// A decoded key or entry says expression `expr` of `file` is the closure with identity
    /// `fp`: true when this program agrees (or has not parsed it yet and no other key said
    /// otherwise; the build checks it then). False rejects the entry: it was made from another
    /// numbering of the file, and linking it would run or call the wrong code.
    fn closure_fp_agrees(&mut self, u: &Unit, file: u32, expr: u32, fp: u64) -> bool {
        let ok = match closure_text_fp(u, file, expr) {
            Some(have) => have == fp,
            None => *self.closure_fps.entry((file, expr)).or_insert(fp) == fp,
        };
        if !ok {
            self.stats.closure_mismatch += 1;
            if self.verbose && self.stats.closure_mismatch <= 8 {
                eprintln!("relax cache: entry rejected: it names expression {} of {} as a closure this program does not have there (made from another parse of the file)",
                    expr & !crate::tcx::ASYNC_FN_BODY, u.prog.file_paths.get(file as usize).map_or("?", |p| p.as_str()));
            }
        }
        ok
    }

    /// The identity a decoded key gave closure `expr` of `file` before this run parsed it
    /// (closure_fps), for the build's check.
    pub(crate) fn closure_expected_fp(&self, file: u32, expr: u32) -> Option<u64> {
        self.closure_fps.get(&(file, expr)).copied()
    }

    /// Item `item`'s closures in order in file version `file` (its current one, or an older one a
    /// running closure names: program::item_in_version), memoized per item and file version.
    /// None: the item has no item in that version.
    fn item_closures(&mut self, u: &Unit, item: DefId, file: u32) -> Option<std::sync::Arc<[u32]>> {
        if let Some(v) = self.closure_ords.get(&(item, file)) {
            return Some(v.clone());
        }
        let at = crate::program::item_in_version(&u.prog, item, file)?;
        let v: std::sync::Arc<[u32]> = crate::program::closure_exprs_at(&u.prog, file, at).into();
        self.closure_ords.insert((item, file), v.clone());
        Some(v)
    }

    /// Closure `expr` of `file` as its owner knows it, the way rustc's DefPath names a closure:
    /// its ordinal among the closures of the item that encloses it (`owner`, or the item a closure
    /// def `owner` is in) and its text, with no file version and no position -- a line added above
    /// it, or anywhere else in its file, leaves it the same closure (its code's entries still say
    /// where it is: code keys hash the enclosing bodies' text and position). The ordinal is taken in
    /// the file version the closure names: after a live edit commits its file, the owner's def is
    /// the new version's while a running closure's type still names the old one, which the boot
    /// parsed; counted there, it keeps the identity the boot gave it, whichever form an encode of it
    /// came from (the startup image's, or a fresh one after the commit). None: an async fn's body,
    /// an owner with no item in that version, or an expression the item's closures do not hold (it
    /// keeps the file-keyed identity).
    fn closure_ordinal(&mut self, u: &Unit, owner: DefId, file: u32, expr: u32) -> Option<(u32, u64)> {
        if expr & crate::tcx::ASYNC_FN_BODY != 0 || (owner.0 as usize) >= u.prog.defs.len() { return None; }
        let item = closure_item(u, owner);
        let Some(closures) = self.item_closures(u, item, file) else {
            crate::gate::CLOSURE_ORDINAL_FILE_MISSES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return None;
        };
        let ord = closures.iter().position(|&x| x == expr)? as u32;
        Some((ord, closure_text_only_fp(u, file, expr)?))
    }

    /// The closure an owner-local identity (closure_ordinal) names in this program: (file,
    /// expr), when the item's closure at that ordinal has that text.
    fn closure_at(&mut self, u: &Unit, owner: DefId, ord: u32, fp: u64) -> Option<(u32, u32)> {
        if (owner.0 as usize) >= u.prog.defs.len() { return None; }
        let item = closure_item(u, owner);
        let file = u.prog.def(item).file;
        let expr = *self.item_closures(u, item, file)?.get(ord as usize)?;
        (closure_text_only_fp(u, file, expr)? == fp).then_some((file, expr))
    }

    fn dec_file(&mut self, u: &Unit, d: &mut D) -> Option<u32> {
        let ident = d.u128()?;
        self.file_by_ident(u, ident)
    }

    /// The file of this program with identity `ident` (enc_file).
    fn file_by_ident(&mut self, u: &Unit, ident: u128) -> Option<u32> {
        if ident == 0 { return None; }
        if self.file_ids_n != u.prog.file_paths.len() {
            for i in self.file_ids_n..u.prog.file_paths.len() {
                // a live edit's version never: its ids are not a boot parse's (enc_file)
                if u.prog.is_edit_version(i as u32) { continue; }
                let p = &u.prog.file_paths[i];
                // the first file with this content keeps the key (later identical copies are the same text)
                let owner = u.prog.file_crate.get(i).and_then(|&c| self.crate_ident.get(c as usize)).copied().unwrap_or(0);
                let pf = &u.prog.files[i];
                self.file_ids.entry(file_ident(p, pf.source_hash(p), owner, pf.numbering())).or_insert(i as u32);
            }
            self.file_ids_n = u.prog.file_paths.len();
        }
        self.file_ids.get(&ident).copied()
    }

    fn enc_def(&mut self, u: &Unit, d: DefId, e: &mut E, crates: &mut Vec<u32>) {
        let c = u.prog.def(d).krate;
        crates.push(c);
        if let Some(v) = self.enc_defs.as_mut() { v.push(d); }
        // a crate loaded after the cache opened (a run-time module) has no identity: its keys
        // are refused by the callers (`crates` carries it)
        e.u128(self.crate_ident.get(c as usize).copied().unwrap_or(0));
        let k = self.def_key(u, d);
        e.u128(k);
    }

    fn dec_def(&mut self, u: &Unit, dd: &mut D) -> Option<DefId> {
        let ci = dd.u128()?;
        let k = dd.u128()?;
        let c = *self.crate_by_ident.get(&ci)?;
        if !self.defs_mapped(u) { self.defs_appended(u); }
        if let Some(mapped) = &self.mapped_definitions {
            // (a partial restore's tables hold for its kept crates' definitions before its suffix;
            // the rest -- the other crates, a kept crate's on-demand tail -- go by the maps)
            match mapped.definition(c, k) {
                Some(d) => return Some(d),
                None if !mapped.partial() => return None,
                None => {}
            }
        }
        if !self.map_crate_defs(u, c, &|| false).ok()? { return None; }
        self.def_maps.get(&c)?.get(&k).copied()
    }

    /// Definitions were added to crates the cache names since the maps were built (a live edit;
    /// definitions are only ever appended): the maps of those crates go, with their lists of
    /// definitions taken anew; every other crate's map, or its list, holds as it was. The
    /// restored tables go as before (they describe the definitions before the append, and the
    /// collected record reuses them up to `crate_defs_n`).
    fn defs_appended(&mut self, u: &Unit) {
        let n = u.prog.defs.len();
        // the crates the cache names that have new definitions, a flag per crate (no sort over the
        // definitions); none while nothing is listed or mapped, as at the first map, whose
        // definitions are all new (it runs inside the startup image build, with no yield check)
        let mut touched: Vec<u32> = Vec::new();
        if !self.crate_defs.is_empty() || !self.def_maps.is_empty() {
            let mut seen = vec![false; self.crate_ident.len()];
            for i in self.crate_defs_n.min(n)..n {
                let k = u.prog.def(DefId(i as u32)).krate as usize;
                if k < seen.len() && !seen[k] {
                    seen[k] = true;
                    touched.push(k as u32);
                }
            }
            touched.sort_unstable();
        }
        // a map built in steps: its definitions back to its crate's list (taken anew below if
        // its crate is one of these)
        if let Some((pc, defs, ..)) = self.def_map_partial.take() {
            if let Some(v) = self.crate_defs.get_mut(pc as usize) { *v = defs; }
        }
        for c in &touched { self.def_maps.remove(c); }
        // (the lists cover the crates loaded since they were made: every crate has its list)
        if !self.crate_defs.is_empty() && self.crate_defs.len() < u.prog.crates.len() {
            self.crate_defs.resize(u.prog.crates.len(), Vec::new());
        }
        if !self.crate_defs.is_empty() && !touched.is_empty() {
            for &c in &touched { if let Some(v) = self.crate_defs.get_mut(c as usize) { v.clear(); } }
            for i in 0..n {
                let d = DefId(i as u32);
                let k = u.prog.def(d).krate;
                if touched.binary_search(&k).is_ok() {
                    if let Some(v) = self.crate_defs.get_mut(k as usize) { v.push(d); }
                }
            }
        }
        self.crate_defs_n = n;
        self.module_defs_n = 0;
        self.mapped_definitions = None;
        #[cfg(test)]
        { self.def_maps_appended.extend(touched); }
    }

    /// Crate `c`'s map from definition key to definition, built when it has none, asking `stop`
    /// every DEF_MAP_STEP definitions (a large crate's map took 10-35 ms in one step inside the
    /// startup image build): a stop keeps what is keyed (`def_map_partial`) for the next call, of
    /// this crate. Each call keys a step before it asks, so a stop that always says yes still
    /// sees the map built. The first call makes every crate's list of definitions, one scan over
    /// the program's, in steps of DEF_SCAN_STEP the same way. Ok(true): `c` has its map;
    /// Ok(false): `stop` said yes; Err: `c` has no list.
    pub(super) fn map_crate_defs(&mut self, u: &Unit, c: u32, stop: &dyn Fn() -> bool) -> Result<bool, ()> {
        if !self.defs_mapped(u) { self.defs_appended(u); }
        if self.def_maps.contains_key(&c) { return Ok(true); }
        let t0 = relax_session::clock::cpu_ns();
        if self.crate_defs.is_empty() {
            // (definitions appended meanwhile are scanned too: the scan runs to the program's end)
            let (mut by, mut i) = self.crate_defs_scan.take().unwrap_or_else(|| (vec![Vec::new(); u.prog.crates.len()], 0));
            // (a saved scan is this program's: definitions are only appended, and a settle
            // rebuild, which replaces the program, opens a new cache that inherits no definition
            // state, inherit_run_state)
            debug_assert!(i <= u.prog.defs.len(), "a saved definition scan past the program's end: {} of {}", i, u.prog.defs.len());
            let start = i;
            while i < u.prog.defs.len() {
                if i > start && (i - start) % DEF_SCAN_STEP == 0 && stop() {
                    self.crate_defs_scan = Some((by, i));
                    return Ok(false);
                }
                let d = DefId(i as u32);
                let k = u.prog.def(d).krate as usize;
                if by.len() <= k {
                    by.resize(k + 1, Vec::new());
                }
                by[k].push(d);
                i += 1;
            }
            if by.len() < u.prog.crates.len() {
                by.resize(u.prog.crates.len(), Vec::new());
            }
            self.crate_defs = by;
        }
        let (defs, mut i, mut m, mut dup) = match self.def_map_partial.take() {
            Some((pc, defs, i, m, dup)) if pc == c => (defs, i, m, dup),
            other => {
                // another crate's map in steps: its definitions back to its list (it starts again)
                if let Some((pc, defs, ..)) = other {
                    if let Some(v) = self.crate_defs.get_mut(pc as usize) { *v = defs; }
                }
                let defs = std::mem::take(self.crate_defs.get_mut(c as usize).ok_or(())?);
                let m = HashMap::with_capacity(defs.len());
                (defs, 0, m, HashSet::new())
            }
        };
        let start = i;
        while i < defs.len() {
            if i > start && (i - start) % DEF_MAP_STEP == 0 && stop() {
                self.def_map_partial = Some((c, defs, i, m, dup));
                return Ok(false);
            }
            let kk = self.def_key(u, defs[i]);
            if m.insert(kk, defs[i]).is_some() {
                dup.insert(kk);
            }
            i += 1;
        }
        // two definitions with one key: neither decodes (a miss, never the wrong one)
        for kk in dup {
            m.remove(&kk);
            self.stats.def_collisions += 1;
        }
        if self.verbose && trace_on() {
            eprintln!("relax cache: def map of crate {} ({} defs) in {:.2} ms", u.prog.syms.str(u.prog.crates[c as usize].name), m.len(), (relax_session::clock::cpu_ns() - t0) as f64 / 1e6);
        }
        self.def_maps.insert(c, m);
        Ok(true)
    }

    /// A monomorphic type by structure. Inference variables, params, etc. cannot be stored.
    /// Written as a tree in which a type the same tree has written before, when that write was
    /// longer than a back-reference, is its position (TY_BACKREF): a closure's type holds its
    /// owner's arguments, which hold other closures of that owner, and a parser built of nested
    /// closures spelled that out in full in keys of megabytes and code entries of gigabytes.
    /// Each top-level type (a key's argument, a list's element) is a tree of its own, so its
    /// bytes are the same wherever it is written.
    fn enc_ty(&mut self, u: &Unit, t: TyId, e: &mut E, crates: &mut Vec<u32>, depth: u32) -> Option<()> {
        let buf = e as *const E as usize;
        let top = self.ty_written.last().is_none_or(|w| w.buf != buf);
        if top {
            let mut w = self.ty_written_spare.pop().unwrap_or_default();
            w.buf = buf;
            self.ty_written.push(w);
        }
        let seen = self.ty_written.last().and_then(|w| w.first.get(&t).copied());
        let written = match seen {
            Some((n, len)) if len > TY_BACKREF_LEN => {
                e.u8(TY_BACKREF);
                e.u32(n);
                Some(())
            }
            _ => {
                let start = e.0.len();
                let r = self.enc_ty_tree(u, t, e, crates, depth);
                // (a tree in another buffer, started inside this one, has ended: this is the last)
                if let (Some(()), Some(w)) = (r, self.ty_written.last_mut()) {
                    let n = w.written;
                    w.written += 1;
                    w.first.entry(t).or_insert((n, (e.0.len() - start) as u32));
                }
                r
            }
        };
        if top {
            if let Some(mut w) = self.ty_written.pop() {
                w.written = 0;
                w.first.clear();
                self.ty_written_spare.push(w);
            }
        }
        written
    }

    fn enc_ty_tree(&mut self, u: &Unit, t: TyId, e: &mut E, crates: &mut Vec<u32>, depth: u32) -> Option<()> {
        if depth > 64 {
            return None;
        }
        let k = u.tcx.tys.kind(t).clone();
        match k {
            TyKind::Bool => e.u8(1),
            TyKind::Char => e.u8(2),
            TyKind::Str => e.u8(3),
            TyKind::Int(p) => {
                e.u8(4);
                e.u8(prim_code(p));
            }
            TyKind::Float(p) => {
                e.u8(5);
                e.u8(prim_code(p));
            }
            TyKind::Foreign(d) => { e.u8(27); self.enc_def(u, d, e, crates); }
            TyKind::Never => e.u8(6),
            TyKind::Tuple(v) => {
                e.u8(7);
                e.u32(u.tcx.tys.list(v).len() as u32);
                for x in u.tcx.tys.list(v).iter().copied() {
                    self.enc_ty(u, x, e, crates, depth + 1)?;
                }
            }
            TyKind::Array(el, n) => {
                e.u8(8);
                self.enc_ty(u, el, e, crates, depth + 1)?;
                self.enc_const(u, n, e, crates, depth + 1)?;
            }
            TyKind::Slice(x) => {
                e.u8(9);
                return self.enc_ty(u, x, e, crates, depth + 1);
            }
            TyKind::Ref(m, x, r) => {
                e.u8(10);
                e.u8(m as u8);
                self.enc_region(u, r, e)?;
                return self.enc_ty(u, x, e, crates, depth + 1);
            }
            TyKind::Ptr(m, x) => {
                e.u8(11);
                e.u8(m as u8);
                return self.enc_ty(u, x, e, crates, depth + 1);
            }
            TyKind::Adt(d, args, regions) => {
                e.u8(12);
                self.enc_def(u, d, e, crates);
                self.enc_regions(u, regions, e)?;
                return self.enc_tys(u, u.tcx.tys.list(args), e, crates, depth);
            }
            TyKind::FnPtr(ps, r, c, n) => {
                e.u8(13);
                self.enc_tys(u, u.tcx.tys.list(ps), e, crates, depth)?;
                self.enc_ty(u, r, e, crates, depth + 1)?;
                e.u8(c.safety as u8);
                e.u8(c.abi as u8);
                e.u8(c.c_variadic as u8);
                e.u32(n);
            }
            TyKind::FnDef(d, args, regions) => {
                e.u8(14);
                self.enc_def(u, d, e, crates);
                self.enc_regions(u, regions, e)?;
                return self.enc_tys(u, u.tcx.tys.list(args), e, crates, depth);
            }
            TyKind::Closure(file, expr, crate::types::ClosureArgs { parent_args: owner, closure_kind_ty, closure_sig_as_fn_ptr_ty: sig, tupled_upvars_ty: state }) => {
                // A coroutine's closure type (an async block's, an async fn body's) takes its own tag in
                // either form (30 for 28, 29 for 17). The type itself does not say so: Tcx::coroutines
                // does, filled by the type check of the body that holds the block. A run that takes that
                // body's code from here never checks it, so the key carries the fact to dec_ty.
                let coroutine = u.tcx.coroutines.contains(&(file, expr));
                // its owner's closure ordinal (closure_ordinal): the owner's type first, which
                // names the item the ordinal counts in
                let def = match u.tcx.tys.kind(owner) { TyKind::FnDef(d, ..) => Some(*d), _ => None };
                // The type names the captured places (`s.a`, `s.b`), but the closure's environment
                // is laid out from its owner's type check: whole captured locals (root-slot
                // storage, layout::ClosureStorage), a struct the places are fields of. Code over
                // the type (Box::new::<C>, C's drop glue and shims, a wrapper closure holding it)
                // bakes that layout in: code_key_bytes hashes the owner's body for it.
                if let (Some(d), Some(v)) = (def, self.enc_closure_items.as_mut()) {
                    let item = closure_item(u, d);
                    if !v.contains(&item) { v.push(item); }
                }
                let edit = u.prog.is_edit_version(file);
                if let Some((ord, fp)) = def.filter(|_| !edit || self.ordinal_in_edits).and_then(|d| self.closure_ordinal(u, d, file, expr)) {
                    // (an edit version's closure, named for the re-key's comparison: not remembered)
                    if edit { self.key_waits = true; }
                    e.u8(if coroutine { 30 } else { 28 });
                    crates.push(u.prog.file_crate.get(file as usize).copied().unwrap_or(0));
                    self.enc_ty(u, owner, e, crates, depth + 1)?;
                    e.u32(ord);
                    e.u64(fp);
                    self.enc_ty(u, closure_kind_ty, e, crates, depth + 1)?; self.enc_ty(u, sig, e, crates, depth + 1)?;
                    return self.enc_ty(u, state, e, crates, depth + 1);
                }
                e.u8(if coroutine { 29 } else { 17 });
                crates.push(u.prog.file_crate.get(file as usize).copied().unwrap_or(0));
                self.enc_file(u, file, e)?;
                e.u32(expr);
                e.u64(self.closure_fp(u, file, expr)?);
                self.enc_ty(u, closure_kind_ty, e, crates, depth + 1)?; self.enc_ty(u, sig, e, crates, depth + 1)?; self.enc_ty(u, state, e, crates, depth + 1)?;
                // The kind and tupled upvars are the type's own args (ClosureArgs).
                return self.enc_ty(u, owner, e, crates, depth + 1);
            }
            TyKind::Alias(rigid, alias) => {
                e.u8(18); e.u8(rigid as u8);
                let tag = match alias.kind { AliasTyKind::Projection { .. } => 0, AliasTyKind::Inherent { .. } => 1,
                    AliasTyKind::Opaque { .. } => 2, AliasTyKind::Free { .. } => 3 };
                e.u8(tag); self.enc_def(u, alias.kind.def_id(), e, crates);
                self.enc_regions(u, alias.regions, e)?;
                return self.enc_tys(u, u.tcx.tys.list(alias.args), e, crates, depth);
            }
            TyKind::Dyn(d, args, binds, regions, r, bound, autos) => {
                e.u8(19);
                self.enc_def(u, d, e, crates);
                self.enc_regions(u, regions, e)?;
                self.enc_region(u, r, e)?;
                e.u32(bound as u32);
                self.enc_tys(u, u.tcx.tys.list(args), e, crates, depth)?;
                e.u32(u.tcx.tys.list(binds).len() as u32);
                for (bd, bt, n) in u.tcx.tys.list(binds).iter().copied() {
                    e.u32(n);
                    self.enc_def(u, bd, e, crates);
                    self.enc_ty(u, bt, e, crates, depth + 1)?;
                }
                e.u32(u.tcx.tys.list(autos).len() as u32);
                for ad in u.tcx.tys.list(autos).iter().copied() { self.enc_def(u, ad, e, crates); }
            }
            TyKind::Const(v) => {
                e.u8(20);
                return self.enc_const(u, v, e, crates, depth + 1);
            }
            TyKind::Param(_) | TyKind::Infer(_) | TyKind::IntVar(_) | TyKind::FloatVar(_) | TyKind::Error | TyKind::Bound(..) | TyKind::Placeholder(_) => return None,
        }
        Some(())
    }

    // rustc_type_ir/src/const_kind.rs:21: persist const structure and stable defs.
    fn enc_const(&mut self, u: &Unit, ct: relax_types::consts::Const, e: &mut E, crates: &mut Vec<u32>, depth: u32) -> Option<()> {
        use relax_types::consts::{ConstKind, AliasConstKind, GenericArg, ValTreeKind};
        if depth > 64 { return None; }
        match u.tcx.tys.const_kind(ct) {
            ConstKind::Value(value) => {
                e.u8(0);
                self.enc_ty(u, value.ty, e, crates, depth + 1)?;
                match value.valtree.kind() {
                    ValTreeKind::Leaf(scalar) => { e.u8(0); e.u8(scalar.size()); e.u128(scalar.to_bits(scalar.size())); }
                    ValTreeKind::Branch(fields) => {
                        e.u8(1); e.u32(fields.len() as u32);
                        for &ct in &**fields { self.enc_const(u, ct, e, crates, depth + 1)?; }
                    }
                }
            }
            ConstKind::Alias(rigid, alias) => {
                e.u8(1); e.u8(rigid as u8);
                e.u8(match alias.kind { AliasConstKind::Projection { .. } => 0, AliasConstKind::InherentSelf { .. } => 1,
                    AliasConstKind::InherentImpl { .. } => 2, AliasConstKind::Free { .. } => 3, AliasConstKind::Anon { .. } => 4 });
                self.enc_def(u, alias.kind.def_id(), e, crates);
                e.u32(alias.args.len() as u32);
                for arg in &*alias.args {
                    match *arg {
                        GenericArg::Type(ty) => { e.u8(0); self.enc_ty(u, ty, e, crates, depth + 1)?; }
                        GenericArg::Const(ct) => { e.u8(1); self.enc_const(u, ct, e, crates, depth + 1)?; }
                        GenericArg::Lifetime(r) => {
                            e.u8(2);
                            self.enc_region(u, r, e)?;
                        }
                    }
                }
            }
            ConstKind::Param(p) => { e.u8(2); e.u32(p.index); }
            ConstKind::Bound(d, b) => { e.u8(3); e.u32(d); e.u32(b.var.0); }
            ConstKind::Infer(_) | ConstKind::Placeholder(_) | ConstKind::Error => return None,
        }
        Some(())
    }

    fn dec_const(&mut self, u: &Unit, d: &mut D, depth: u32) -> Option<relax_types::consts::Const> {
        use relax_types::consts::{ConstKind, AliasConstKind, AliasConst, GenericArg, IsRigid, ValTree, ScalarInt, Value, ParamConst, BoundConst};
        if depth > 64 { return None; }
        let tys = &u.tcx.tys;
        let kind = match d.u8()? {
            0 => {
                let ty = self.dec_ty(u, d, depth + 1)?;
                let valtree = match d.u8()? {
                    0 => { let size = d.u8()?; if size == 0 || size > 16 { return None; }
                        ValTree::from_scalar_int(tys, ScalarInt::try_from_uint(d.u128()?, size)?) }
                    1 => {
                        let count = d.u32()? as usize;
                        if count > d.b.len().saturating_sub(d.p) { return None; }
                        let mut fields = Vec::with_capacity(count);
                        for _ in 0..count { fields.push(self.dec_const(u, d, depth + 1)?); }
                        ValTree::from_branches(tys, &fields)
                    }
                    _ => return None,
                };
                ConstKind::Value(Value { ty, valtree })
            }
            1 => {
                let rigid = match d.u8()? { 0 => IsRigid::Yes, 1 => IsRigid::No, _ => return None };
                let tag = d.u8()?;
                let def_id = self.dec_def(u, d)?;
                let kind = match tag { 0 => AliasConstKind::Projection { def_id }, 1 => AliasConstKind::InherentSelf { def_id },
                    2 => AliasConstKind::InherentImpl { def_id }, 3 => AliasConstKind::Free { def_id }, 4 => AliasConstKind::Anon { def_id }, _ => return None };
                let count = d.u32()? as usize;
                        if count > d.b.len().saturating_sub(d.p) { return None; }
                let mut args = Vec::with_capacity(count);
                for _ in 0..count {
                    args.push(match d.u8()? {
                        0 => GenericArg::Type(self.dec_ty(u, d, depth + 1)?),
                        1 => GenericArg::Const(self.dec_const(u, d, depth + 1)?),
                        2 => GenericArg::Lifetime(self.dec_region(u, d)?),
                        _ => return None,
                    });
                }
                ConstKind::Alias(rigid, AliasConst { kind, args: args.into() })
            }
            2 => ConstKind::Param(ParamConst { index: d.u32()? }),
            3 => ConstKind::Bound(d.u32()?, BoundConst { var: crate::types::BoundVar(d.u32()?) }),
            _ => return None,
        };
        Some(tys.intern_const(kind))
    }

    fn enc_tys(&mut self, u: &Unit, v: &[TyId], e: &mut E, crates: &mut Vec<u32>, depth: u32) -> Option<()> {
        e.u32(v.len() as u32);
        v.iter().try_for_each(|x| self.enc_ty(u, *x, e, crates, depth + 1))
    }

    // Lead round-27 design: preserve Binder arity and ReBound identity, as
    // rustc_type_ir/src/binder.rs:31-60 and region_kind.rs:149-158 @8d1a764.
    // erase_regions keeps these regions because they affect selection and TypeId.
    fn enc_region(&self, u: &Unit, r: crate::types::RegionId, e: &mut E) -> Option<()> {
        match u.tcx.tys.region_kind(r) {
            crate::types::RegionKind::ReErased => e.u8(0),
            crate::types::RegionKind::ReBound(db, var) => { e.u8(1); e.u32(db); e.u32(var.0); }
            _ => return None,
        }
        Some(())
    }

    fn dec_region(&self, u: &Unit, d: &mut D) -> Option<crate::types::RegionId> {
        match d.u8()? {
            0 => Some(crate::types::RegionId::ERASED),
            1 => Some(u.tcx.tys.intern_region(crate::types::RegionKind::ReBound(d.u32()?, crate::types::BoundVar(d.u32()?)))),
            _ => None,
        }
    }

    fn enc_regions(&self, u: &Unit, regions: crate::types::RegionArgsId, e: &mut E) -> Option<()> {
        let regions = u.tcx.tys.region_args(regions);
        e.u32(regions.len() as u32);
        for &r in &*regions {
            self.enc_region(u, r, e)?;
        }
        Some(())
    }

    fn dec_regions(&self, u: &Unit, d: &mut D) -> Option<crate::types::RegionArgsId> {
        let count = d.u32()? as usize;
        if count > d.b.len().saturating_sub(d.p) { return None; }
        let mut regions = Vec::with_capacity(count);
        for _ in 0..count { regions.push(self.dec_region(u, d)?); }
        Some(u.tcx.tys.intern_region_args(&regions))
    }

    /// enc_ty's tree: a TY_BACKREF is the type the same tree read in full at that position.
    fn dec_ty(&mut self, u: &Unit, d: &mut D, depth: u32) -> Option<TyId> {
        let buf = d.b.as_ptr() as usize;
        let top = self.ty_read.last().is_none_or(|r| r.0 != buf);
        if top {
            let v = self.ty_read_spare.pop().unwrap_or_default();
            self.ty_read.push((buf, v));
        }
        let read = if d.b.get(d.p) == Some(&TY_BACKREF) {
            d.p += 1;
            d.u32().and_then(|n| self.ty_read.last()?.1.get(n as usize).copied())
        } else {
            let t = self.dec_ty_tree(u, d, depth);
            if let (Some(t), Some(r)) = (t, self.ty_read.last_mut()) {
                r.1.push(t);
            }
            t
        };
        if top {
            if let Some((_, mut v)) = self.ty_read.pop() {
                v.clear();
                self.ty_read_spare.push(v);
            }
        }
        read
    }

    fn dec_ty_tree(&mut self, u: &Unit, d: &mut D, depth: u32) -> Option<TyId> {
        if depth > 64 {
            return None;
        }
        let tys = &u.tcx.tys;
        let k = match d.u8()? {
            1 => TyKind::Bool,
            2 => TyKind::Char,
            3 => TyKind::Str,
            4 => TyKind::Int(prim_of(d.u8()?)?),
            5 => TyKind::Float(prim_of(d.u8()?)?),
            6 => TyKind::Never,
            7 => TyKind::Tuple(u.tcx.tys.mk_list(&self.dec_tys(u, d, depth)?)),
            8 => {
                let el = self.dec_ty(u, d, depth + 1)?;
                let n = self.dec_const(u, d, depth + 1)?;
                TyKind::Array(el, n)
            }
            9 => TyKind::Slice(self.dec_ty(u, d, depth + 1)?),
            10 => {
                let m = d.u8()? != 0;
                let r = self.dec_region(u, d)?;
                TyKind::Ref(m, self.dec_ty(u, d, depth + 1)?, r)
            }
            11 => {
                let m = d.u8()? != 0;
                TyKind::Ptr(m, self.dec_ty(u, d, depth + 1)?)
            }
            12 => {
                let def = self.dec_def(u, d)?;
                let regions = self.dec_regions(u, d)?;
                let args = self.dec_tys(u, d, depth)?;
                // a key a program with other generics recorded (an edited type, or another std's
                // `Box<T>` read where Box is `Box<T, A>`): no type of this program, so no key
                if u.tcx.adts.get(&def).is_some_and(|adt| adt.n_generics as usize != args.len()) {
                    return None;
                }
                TyKind::Adt(def, u.tcx.tys.mk_list(&args), regions)
            }
            13 => {
                let ps = self.dec_tys(u, d, depth)?;
                let r = self.dec_ty(u, d, depth + 1)?;
                TyKind::FnPtr(tys.mk_list(&ps), r, crate::types::FnHeader {
                    safety: match d.u8()? { 0 => crate::types::Safety::Safe, 1 => crate::types::Safety::Unsafe, _ => return None },
                    abi: crate::types::Abi::from_byte(d.u8()?)?,
                    c_variadic: match d.u8()? { 0 => false, 1 => true, _ => return None },
                }, d.u32()?)
            }
            14 => {
                let def = self.dec_def(u, d)?;
                let regions = self.dec_regions(u, d)?;
                TyKind::FnDef(def, u.tcx.tys.mk_list(&self.dec_tys(u, d, depth)?), regions)
            }
            tag @ (17 | 29) => {
                let file = self.dec_file(u, d)?;
                let expr = d.u32()?;
                if !self.closure_fp_agrees(u, file, expr, d.u64()?) { return None; }
                let kind = self.dec_ty(u, d, depth + 1)?;
                let sig = self.dec_ty(u, d, depth + 1)?;
                let state = self.dec_ty(u, d, depth + 1)?;
                let owner = self.dec_ty(u, d, depth + 1)?;
                // A coroutine is known as one before its type exists here: the body that defines it
                // may never be type-checked in this run (its code is cached), and without the mark
                // the type is a plain closure to the solver, with no `Future` impl: an instance whose
                // body names `<F as Future>::Output` over it fails to normalize.
                // (Looked up first: an insert adds a node each time, and many keys name one coroutine.)
                if tag == 29 && !u.tcx.coroutines.contains(&(file, expr)) { u.tcx.coroutines.insert((file, expr), ()); }
                TyKind::Closure(file, expr, crate::types::ClosureArgs { parent_args: owner, closure_kind_ty: kind, closure_sig_as_fn_ptr_ty: sig, tupled_upvars_ty: state })
            }
            tag @ (28 | 30) => {
                let owner = self.dec_ty(u, d, depth + 1)?;
                let ord = d.u32()?;
                let fp = d.u64()?;
                let TyKind::FnDef(def, ..) = *u.tcx.tys.kind(owner) else { return None };
                let (file, expr) = self.closure_at(u, def, ord, fp)?;
                // 30: a coroutine's, marked before its type is interned (as 29 above)
                if tag == 30 && !u.tcx.coroutines.contains(&(file, expr)) { u.tcx.coroutines.insert((file, expr), ()); }
                let kind = self.dec_ty(u, d, depth + 1)?;
                let sig = self.dec_ty(u, d, depth + 1)?;
                let state = self.dec_ty(u, d, depth + 1)?;
                TyKind::Closure(file, expr, crate::types::ClosureArgs { parent_args: owner, closure_kind_ty: kind, closure_sig_as_fn_ptr_ty: sig, tupled_upvars_ty: state })
            }
            18 => {
                let rigid = match d.u8()? { 0 => crate::consts::IsRigid::Yes, 1 => crate::consts::IsRigid::No, _ => return None };
                let tag = d.u8()?;
                let def_id = self.dec_def(u, d)?;
                let kind = match tag {
                    0 => AliasTyKind::Projection { def_id }, 1 => AliasTyKind::Inherent { def_id },
                    2 => AliasTyKind::Opaque { def_id: def_id },
                    3 => AliasTyKind::Free { def_id }, _ => return None,
                };
                {
                    let regions = self.dec_regions(u, d)?;
                    TyKind::Alias(rigid, AliasTy { kind, args: u.tcx.tys.mk_list(&self.dec_tys(u, d, depth)?), regions })
                }
            }
            19 => {
                let def = self.dec_def(u, d)?;
                let regions = self.dec_regions(u, d)?;
                let r = self.dec_region(u, d)?;
                let bound = d.u32()?;
                let args = self.dec_tys(u, d, depth)?;
                let n = d.u32()? as usize;
                let mut binds = Vec::with_capacity(n);
                for _ in 0..n {
                    let bound = d.u32()?;
                    let bd = self.dec_def(u, d)?;
                    binds.push((bd, self.dec_ty(u, d, depth + 1)?, bound));
                }
                let n = d.u32()? as usize;
                let mut autos = Vec::with_capacity(n);
                for _ in 0..n { autos.push(self.dec_def(u, d)?); }
                autos.sort_by_key(|d| d.0);
                TyKind::Dyn(def, u.tcx.tys.mk_list(&args), u.tcx.tys.mk_list(&binds), regions, r, u16::try_from(bound).ok()?, u.tcx.tys.mk_list(&autos))
            }
            20 => TyKind::Const(self.dec_const(u, d, depth + 1)?),
            27 => TyKind::Foreign(self.dec_def(u, d)?),
            _ => return None,
        };
        Some(tys.intern(k))
    }

    fn dec_tys(&mut self, u: &Unit, d: &mut D, depth: u32) -> Option<Vec<TyId>> {
        let n = d.u32()? as usize;
        let mut v = Vec::with_capacity(n.min(64));
        for _ in 0..n {
            v.push(self.dec_ty(u, d, depth + 1)?);
        }
        Some(v)
    }

    fn enc_fnkey(&mut self, u: &Unit, key: &FnKey, e: &mut E, crates: &mut Vec<u32>, depth: u32) -> Option<()> {
        if depth > 32 {
            return None;
        }
        match key.clone() {
            FnKey::Shim(shim) => {
                use relax_types::instance::{ShimKind, ReifyReason};
                e.u8(KeyKind::Shim as u8);
                let def = shim.kind.def_id();
                let (tag, ty) = match shim.kind {
                    ShimKind::VTable(_) => (0, None),
                    ShimKind::Reify(_, _) => (1, None),
                    ShimKind::FnPtr(_, ty) => (2, Some(ty)),
                    ShimKind::ClosureOnce { .. } => (3, None),
                    ShimKind::FnPtrAsPtr(_, ty) => (4, Some(ty)),
                    ShimKind::FnPtrFromPtr(_, ty) => (5, Some(ty)),
                    ShimKind::Clone(..) | ShimKind::DropGlue(..) => unreachable!("type glue has its own key"),
                };
                e.u8(tag);
                self.enc_def(u, def, e, crates);
                if let Some(ty) = ty { self.enc_ty(u, ty, e, crates, 0)?; }
                match shim.kind {
                    ShimKind::ClosureOnce { closure, track_caller, .. } => {
                        self.enc_def(u, closure, e, crates);
                        e.u8(u8::from(track_caller));
                    }
                    ShimKind::Reify(_, reason) => e.u8(match reason { None => 0, Some(ReifyReason::FnPtr) => 1, Some(ReifyReason::Vtable) => 2 }),
                    _ => {}
                }
                self.enc_tys(u, &shim.args, e, crates, 0)
            }
            // a constant-evaluation twin: its base's key (the twin's code is a function of the
            // base's lowered body, ctfe_twin.rs steps; the kind keeps twin and base code apart)
            FnKey::Ctfe(base) => {
                if base as usize >= u.fns.len() {
                    return None;
                }
                e.u8(KeyKind::Ctfe as u8);
                let bk = u.fns[base as usize].key.clone();
                self.enc_fnkey(u, &bk, e, crates, depth + 1)
            }
            // a sandboxed twin: its domain and its base's key. Its code names what it holds of the
            // run's sandbox by symbols (sandbox.rs thunk_sym ..), linked again here; the domain
            // keeps code one policy made out of another domain's units, and the kind keeps
            // twin and base code apart (an Open macro world has no twins to share)
            FnKey::Sandbox(base) => {
                if base as usize >= u.fns.len() || !crate::sandbox::ready(u) {
                    return None;
                }
                e.u8(KeyKind::Sandbox as u8);
                e.str(crate::sandbox::domain(u));
                let bk = u.fns[base as usize].key.clone();
                self.enc_fnkey(u, &bk, e, crates, depth + 1)
            }
            // SPEC-V: an unverified-mode twin is its base's body lowered as unverified code: keyed
            // by the base (the code that ran before its verdict, and the calls to it, are cached)
            FnKey::Plain(base) => {
                if base as usize >= u.fns.len() {
                    return None;
                }
                e.u8(KeyKind::Twin as u8);
                let bk = u.fns[base as usize].key.clone();
                self.enc_fnkey(u, &bk, e, crates, depth + 1)
            }
            FnKey::Inst(d, args) => {
                e.u8(KeyKind::Inst as u8);
                self.enc_def(u, d, e, crates);
                self.enc_tys(u, &args, e, crates, 0)
            }
            FnKey::Closure(file, expr, parent) => {
                if parent as usize >= u.fns.len() {
                    return None;
                }
                // its owner's closure ordinal, as rustc names it (closure_ordinal)
                let owner = key_defs(u, &u.fns[parent as usize].key).first().copied();
                let edit = u.prog.is_edit_version(file);
                if let Some((ord, fp)) = owner.filter(|_| !edit || self.ordinal_in_edits).and_then(|o| self.closure_ordinal(u, o, file, expr)) {
                    // (an edit version's closure, named for the re-key's comparison: not remembered)
                    if edit { self.key_waits = true; }
                    e.u8(KeyKind::Closure as u8);
                    crates.push(u.prog.file_crate.get(file as usize).copied().unwrap_or(0));
                    e.u32(ord);
                    e.u64(fp);
                    let pk = u.fns[parent as usize].key.clone();
                    return self.enc_fnkey(u, &pk, e, crates, depth + 1);
                }
                e.u8(KeyKind::ClosureInFile as u8);
                crates.push(u.prog.file_crate.get(file as usize).copied().unwrap_or(0));
                self.enc_file(u, file, e)?;
                e.u32(expr);
                e.u64(self.closure_fp(u, file, expr)?);
                let pk = u.fns[parent as usize].key.clone();
                self.enc_fnkey(u, &pk, e, crates, depth + 1)
            }
            // the slot of a startup image key that did not decode (image.rs): no key, and none
            // remembered
            FnKey::Glue(crate::jit::GLUE_UNNAMED, _) => {
                self.key_waits = true;
                None
            }
            FnKey::Glue(g, t) => {
                e.u8(KeyKind::Glue as u8);
                if g < 0xFF {
                    e.u8(g as u8);
                } else {
                    e.u8(0xFF);
                    e.u32(g);
                }
                self.enc_ty(u, t, e, crates, 0)
            }
        }
    }

    /// Slots and call-site notes from earlier runs under this program and cache configuration.
    /// The slot keys resolve against the current unit. The note strings are stable across runs.
    pub fn rt_set_load(&mut self, u: &Unit, root: u32) -> RtSet {
        let key = self.rt_set_key(u, root);
        let Some(store) = Store::open(&self.rt_set_path(key)) else { return Default::default() };
        let Some((KIND_RT_SET, b)) = store.get(key) else { return Default::default() };
        let Ok(head) = b.as_ref().try_into() else { return Default::default() };
        let mut set = RtSet::default();
        for part in 0..u32::from_le_bytes(head) {
            let Some((KIND_RT_SET_PART, b)) = store.get(Self::rt_set_part_key(key, part)) else { break };
            let mut d = D { b: &b, p: 0 };
            for _ in 0..d.u32().unwrap_or(0) {
                let Some(miss) = d.u8() else { break };
                let Some(k) = d.bytes() else { break };
                if miss == 0 { set.marked.push(k.to_vec()) } else { set.miss.push(k.to_vec()) }
            }
            for _ in 0..d.u32().unwrap_or(0) {
                let Some(note) = d.str() else { break };
                set.notes.push(note.to_string());
            }
        }
        set
    }

    /// Writes slots and notes in one part and publishes the part count in the same append.
    /// Part zero starts the record. A failed write leaves its entries for the next append.
    /// Each slot with whether it joined through a counted miss or an audit's hole (RtSet).
    pub fn rt_set_store(&mut self, u: &Unit, root: u32, ids: &[(u32, bool)], notes: &[String], part: u32) -> bool {
        if self.mode == Mode::ReadOnly {
            return false;
        }
        let mut keys = E::default();
        let (mut n, mut misses) = (0, 0);
        for &(id, miss) in ids {
            if let Some(b) = self.slot_bytes(u, id) {
                keys.u8(miss as u8);
                keys.bytes(&b);
                n += 1;
                misses += miss as u32;
            }
        }
        let mut e = E::default();
        e.u32(n);
        e.0.extend_from_slice(&keys.0);
        e.u32(notes.len() as u32);
        for note in notes { e.str(note); }
        let key = self.rt_set_key(u, root);
        let entries = vec![
            NewEntry { key: Self::rt_set_part_key(key, part), kind: KIND_RT_SET_PART, payload: e.0 },
            NewEntry { key, kind: KIND_RT_SET, payload: (part + 1).to_le_bytes().to_vec() },
        ];
        let stored = crate::store::append(&self.rt_set_path(key), entries, part == 0).is_ok();
        if stored && crate::jit::rt_trace() {
            eprintln!("relax rt: recorded part {}: {} of {} slots ({} through misses), {} call-site notes", part, n, ids.len(), misses, notes.len());
        }
        stored
    }

    /// The real-time set's key: the root crate's name under this cache configuration (the codegen
    /// identity: compiler stamps and std digest, the format and the code options) and worktree.
    fn rt_set_key(&self, u: &Unit, root: u32) -> u128 {
        let mut h = Sip128::new();
        h.str("rt-set-notes");
        h.u128(RT_SET_RULE as u128);
        // the worktree: payloads still hold its absolute paths (Target B removes this per payload)
        h.u128(crate::dirs::anchors_key());
        h.u128(self.cfg);
        h.str(&crate::codegen_id::target_tag());
        h.str(u.prog.crates.get(root as usize).map_or("program", |c| u.prog.syms.str(c.name)));
        h.finish128()
    }

    /// Each numbered part belongs to the real-time set under `key`.
    fn rt_set_part_key(key: u128, part: u32) -> u128 {
        let mut h = Sip128::new();
        h.str("rt-set-part");
        h.u128(key);
        h.u32(part);
        h.finish128()
    }

    /// The real-time set's store: its own, pruned as every store is (one per key)
    fn rt_set_path(&self, key: u128) -> PathBuf {
        self.dir.join(format!("rt_set-{:016x}.rcs", key as u64))
    }

    /// memory report (RELAX_MEM_REPORT): the recorder's and linker's tables (capacity based)
    pub(crate) fn mem_lines(&self) -> Vec<(String, u64)> {
        fn map<K, V, S>(name: &str, m: &HashMap<K, V, S>, deep: impl Fn(&V) -> usize) -> (String, u64) {
            let slot = std::mem::size_of::<(K, V)>() + 1;
            (format!("cache {} ({})", name, m.len()), (m.capacity() * slot + m.values().map(deep).sum::<usize>()) as u64)
        }
        fn set<K, S>(name: &str, m: &HashSet<K, S>) -> (String, u64) {
            (format!("cache {} ({})", name, m.len()), (m.capacity() * (std::mem::size_of::<K>() + 1)) as u64)
        }
        vec![
            (format!("cache pending entries ({}; payload bytes)", self.pending.len()), self.pending_bytes as u64),
            map("key_crate", &self.key_crate, |_| 0),
            (format!("cache index ({})", self.index.len()), (self.index.capacity() * 41) as u64),
            map("slot_crates", &self.slot_crates, |v| v.capacity() * 4),
            map("def_bodies", &self.def_bodies, |_| 0),
            map("def_maps", &self.def_maps, |m| m.capacity() * 21),
            (format!("cache crate_defs ({})", self.crate_defs_n), self.crate_defs.iter().map(|v| v.capacity() * 4).sum::<usize>() as u64),
            map("def_keys", &self.def_keys, |_| 0),
            map("file_ids", &self.file_ids, |_| 0),
            map("file_hash", &self.file_hash, |_| 0),
            (format!("cache file_idents ({})", self.file_idents.len()), (self.file_idents.iter().flatten().map(|f| f.path.capacity()).sum::<usize>() + self.file_idents.capacity() * std::mem::size_of::<Option<FileIdent>>()) as u64),
            map("data_addr", &self.data_addr, |_| 0),
            map("data_key", &self.data_key, |_| 0),
            set("linked", &self.linked), set("missed", &self.missed),
            map("linked_key", &self.linked_key, |_| 0),
            map("linked_crates", &self.linked_crates, |v| v.capacity() * 4),
            map("slot_keys", &self.slot_keys, |_| 0),
            map("fnkey_bytes", &self.fnkey_bytes, |v| v.as_ref().map_or(0, |b| b.capacity())),
            map("slot_by_bytes", &self.slot_by_bytes, |_| 0),
            (format!("cache slot_by_bytes key bytes"), self.slot_by_bytes.keys().map(|k| k.len()).sum::<usize>() as u64),
            map("pending_verdicts", &self.pending_verdicts, |_| 0),
            map("closure_fps", &self.closure_fps, |_| 0),
            (format!("cache manifest ({})", self.manifest.len()), self.manifest.iter().map(|m| m.capacity() + 24).sum::<usize>() as u64),
        ]
    }

    /// Slot `id`'s key encoding (memo).
    fn slot_bytes(&mut self, u: &Unit, id: u32) -> Option<Vec<u8>> {
        if let Some(b) = self.fnkey_bytes.get(&id) {
            return b.clone();
        }
        // a slot the startup image made: the key it was made from (image.rs)
        if let Some(b) = self.image_ids.as_ref().and_then(|i| i.bytes_of(id)) {
            return Some(b.to_vec());
        }
        // The exit manifest uses only identities already encoded by a lookup/record.
        // enc_fnkey -> enc_ty -> capture_query can type-check a closure's owner and
        // lazily parse/lower its body, after the exiting thread's TLS is gone.
        if crate::preempt::is_stopped() && !self.recording_pending { return None; }
        let key = u.fns[id as usize].key.clone();
        let mut e = E::default();
        let mut cr = Vec::new();
        let outer = std::mem::replace(&mut self.key_waits, false);
        let b = self.enc_fnkey(u, &key, &mut e, &mut cr, 0)
            // As for code_key_bytes: run-time crates have no boot identity. Do not
            // leave their unresolvable slots in the startup manifest either.
            .filter(|()| cr.iter().all(|&c| (c as usize) < self.crate_ident.len())).map(|()| e.0);
        if !self.key_waits { self.fnkey_bytes.insert(id, b.clone()); }
        self.key_waits |= outer;
        b
    }

    /// Whether slot `id` has an entry (speculative linking only follows cached callees).
    pub fn has(&mut self, u: &Unit, id: u32) -> bool {
        match self.slot_key(u, id) {
            Some(k) => self.has_index(&k),
            None => false,
        }
    }

    /// makepad inspect (`versions`): the cache key of slot `id`'s code entry.
    pub(crate) fn inspect_key(&mut self, u: &Unit, id: u32) -> Option<u128> {
        self.slot_key(u, id)
    }

    /// The cache key of slot `id`'s O1 code, and the function's identity bytes.
    fn slot_key(&mut self, u: &Unit, id: u32) -> Option<u128> {
        if let Some(k) = self.slot_keys.get(&id) {
            return *k;
        }
        // build_image also comes here: no capture queries or body digests at exit.
        // Leave an unknown key for the next run's ordinary lookup / mid-run write.
        if crate::preempt::is_stopped() && !self.recording_pending { return None; }
        let outer = std::mem::replace(&mut self.key_waits, false);
        let k = self.slot_key_uncached(u, id);
        if !self.key_waits {
            // the identity bytes too: the exit's manifest and image name a slot only by bytes
            // already encoded (slot_bytes), and a warm run's slots are encoded here, by their
            // lookup, never by a record -- without this, its manifest kept only what it compiled
            if let Some((_, bytes)) = &k {
                self.fnkey_bytes.entry(id).or_insert_with(|| Some(bytes.clone()));
            }
            self.slot_keys.insert(id, k.as_ref().map(|(k, _)| *k));
        }
        self.key_waits |= outer;
        k.map(|(k, _)| k)
    }

    /// Slot `id`'s code key and its identity bytes (`enc_fnkey`, as `slot_bytes` encodes them).
    fn slot_key_uncached(&mut self, u: &Unit, id: u32) -> Option<(u128, Vec<u8>)> {
        let key = u.fns[id as usize].key.clone();
        let (k, crates, bytes) = self.code_key_bytes(u, &key)?;
        self.slot_crates.insert(id, crates);
        Some((k, bytes))
    }

    /// The code key the slot identity `b` (enc_fnkey bytes) has this run without making it: the
    /// loaded manifest's, when it holds the identity and `b` names only crates unchanged since it
    /// was recorded (`manifest_key_crates`; a closure, named by its file: no). A certificate
    /// compares this with the key it holds: an unchanged identity says the key is the manifest's,
    /// not the certificate's, whose entry can be older than the manifest.
    pub(super) fn recorded_key(&self, b: &[u8]) -> Option<u128> {
        if self.manifest_keys.is_empty() || !crate::reload::edited_crates().is_empty() { return None; }
        if let Some(ok) = &self.manifest_key_crates {
            let mut all = true;
            let mut d = D { b, p: 0 };
            let read = image::skip_fnkey(&mut d, 0, &mut |a| all &= match a {
                image::Atom::Crate(ident) => self.crate_by_ident.get(&ident).is_some_and(|&c| ok.get(c as usize) == Some(&true)),
                image::Atom::File(_) => false,
            });
            if read.is_none() || d.p != b.len() || !all { return None; }
        }
        self.manifest_keys.get(&identity_hash(b)).copied()
    }

    fn code_key_bytes(&mut self, u: &Unit, key: &FnKey) -> Option<(u128, Vec<u32>, Vec<u8>)> {
        let mut e = E::default();
        let mut crates = Vec::new();
        let outer = self.enc_defs.replace(Vec::new());
        let outer_items = self.enc_closure_items.replace(Vec::new());
        let r = self.enc_fnkey(u, key, &mut e, &mut crates, 0);
        // the allocator shim's callers call the program's #[global_allocator] (or the default),
        // checked or not (Unit::routes_allocator): their code depends on both, which the fn's own
        // identity does not show
        let mut shim = E::default();
        if key_defs(u, key).first().is_some_and(|&d| u.calls_allocator_shim(d)) {
            match u.global_allocator() {
                Some((s, t)) => {
                    shim.u8(1 + u.routes_allocator as u8);
                    self.enc_def(u, s, &mut shim, &mut crates);
                    self.enc_ty(u, t, &mut shim, &mut crates, 0)?;
                }
                None => shim.u8(0),
            }
        }
        let named = std::mem::replace(&mut self.enc_defs, outer).unwrap_or_default();
        let closure_items = std::mem::replace(&mut self.enc_closure_items, outer_items).unwrap_or_default();
        r?;
        // code of (or instantiated with) a crate loaded after the cache opened: never cached
        if crates.iter().any(|&c| c as usize >= self.crate_ident.len()) {
            return None;
        }
        crates.sort_unstable();
        crates.dedup();
        let dom = self.store_crate(&crates)?;
        // a slot of the startup manifest whose crates are as it was recorded from and none
        // edited since: its key as recorded (the bodies below hash to what they hashed to then)
        let unchanged = |c: &u32| self.manifest_key_crates.as_ref().is_none_or(|ok| ok.get(*c as usize) == Some(&true));
        let recorded = if self.manifest_keys.is_empty() || !crate::reload::edited_crates().is_empty() || !crates.iter().all(unchanged) { None }
            else { self.manifest_keys.get(&identity_hash(&e.0)).copied() };
        let k = match recorded {
            Some(k) => k,
            None => {
                let g = self.deps_graph(u);
                let mut h = Sip128::new();
                h.str("code-deps");
                // the checkout (payloads can hold its absolute paths); code of sealed crates alone
                // the places no checkout owns instead, so every checkout over them has its key: an
                // entry made from it holds a checkout's paths only through a slot it took in (its
                // certificate names it with its key) or a late input (its store's ledger)
                h.u128(if crates.iter().all(|&c| self.sealed.get(c as usize) == Some(&true)) { self.sealed_key } else { self.anchors_key });
                h.u128(self.cfg);
                h.write(&e.0);
                h.write(&shim.0);
                // what the crates give besides their items (deps.rs): name, cfg, dependencies,
                // bound crates, the whole fingerprints of the sysroot, and the items every node of
                // the crate sees (inner attributes, glob imports)
                for &c in &crates {
                    h.u128(*self.view.get(c as usize)?);
                    h.u128(g.always(c));
                    // the text of its and its dependencies' files the boot skipped, whole
                    if let Some(&late) = self.late_view.get(c as usize).filter(|l| **l != 0) {
                        h.str("late");
                        h.u128(late);
                    }
                }
                // the items the identity names (the definition, the types of its arguments): what
                // they reach of the program's interfaces; one with no node (an item a fn body
                // defines) by its crate's whole interface fingerprint
                let mut defs = named.clone();
                defs.sort_unstable_by_key(|d| d.0);
                defs.dedup();
                let kd = key_defs(u, key);
                for &d in &defs {
                    match g.def_closure(&u.prog, d) {
                        Some(x) => h.u128(x),
                        None if g.in_graph(&u.prog, d) => {
                            h.str("coarse");
                            h.u128(*self.iface.get(u.prog.def(d).krate as usize)?);
                        }
                        None => {}
                    }
                    // A type argument: its impls are found under its name, not from its own item,
                    // and the code's text may name only a parameter (`T::K` folds `impl Kind for
                    // A`'s value, `T::Out` lays out its type). An impl lives in its trait's crate
                    // or its type's, and those are what the crates named here can see.
                    if !kd.contains(&d) {
                        let n = deps::name_of(u.prog.name(d).as_bytes());
                        for &c in &crates {
                            h.u128(self.name_closure(&g, c, n));
                        }
                    }
                }
                // the bodies the code is made from: the definition's, a closure's enclosing fns'
                // -- their text and position, and what the names in them find -- and the items
                // whose closures its types name: their type check lays out those closures'
                // environments (enc_ty_tree), which the code holds as they were
                let mut bodies = kd.clone();
                for d in closure_items {
                    if !bodies.contains(&d) { bodies.push(d); }
                }
                for &d in &bodies {
                    h.u128(self.def_body(u, d));
                    h.u128(self.body_names_of(u, d, &g));
                }
                // types defined in a fn body (their text is that body's)
                self.local_bodies(u, &named, &mut h);
                let k0 = h.finish128();
                // and what the names of their macro expansions find (unknown until the body is
                // parsed or an earlier run recorded them: no key yet, none remembered)
                let mut h = Sip128::new();
                h.str("code-exp");
                h.u128(k0);
                for &d in &bodies {
                    match self.exp_closure(u, d, k0, dom, &g) {
                        Some(x) => h.u128(x),
                        None => {
                            self.key_waits = true;
                            return None;
                        }
                    }
                }
                h.finish128()
            }
        };
        self.key_crate.insert(k, dom);
        // (only with shared stores: a run without them writes every verdict to its checkout)
        if self.shared.is_some() && crates.iter().all(|&c| self.sealed.get(c as usize) == Some(&true)) {
            self.sealed_keys.insert(k);
        }
        Some((k, crates, e.0))
    }

    /// The item graph now (deps_graph): `makepad run`'s app check beside main has it built before
    /// main, where the check before main had its first code key build it -- else main's first
    /// compile does, half a second of a large app's cold boot on its path.
    pub fn build_item_graph(&mut self, u: &Unit) {
        self.deps_graph(u);
    }

    /// The item graph (cache/deps.rs), on the first need: the stored one when it was built from
    /// this program's very sources (a warm start maps it), else built over it -- the rows of the
    /// crates whose sources and dependencies are as it was built from are taken over, only the
    /// other crates' boot files are digested and walked (a restored collected program digests
    /// files lazily) -- and recorded for the next start. RELAX_DEPS_VERIFY=1: a graph built
    /// over a stored one is checked against one built from scratch.
    fn deps_graph(&mut self, u: &Unit) -> std::sync::Arc<deps::Deps> {
        if let Some(g) = &self.deps {
            return g.clone();
        }
        let t0 = std::time::Instant::now();
        let prog = &u.prog;
        let ncr = self.iface.len();
        let valid = deps::Deps::valid(prog, self.cfg, &self.fps);
        let root = self.manifest_root.unwrap_or(ncr.saturating_sub(1) as u32);
        let key = self.deps_key(root);
        let stored = key.and_then(|k| {
            let (si, _) = self.index_at(k)?;
            let store = self.stores.get(si as usize)?.clone();
            let (kind, p) = store.get_mapped_checked(k)?;
            if kind != KIND_DEPS { return None; }
            // SAFETY: `store` (kept by the graph) holds the mapping
            let p: &'static [u8] = unsafe { std::slice::from_raw_parts(p.as_ptr(), p.len()) };
            deps::Deps::read(prog, ncr, p, store)
        });
        if stored.as_ref().is_some_and(|g| g.built_from() == valid && g.crate_count() == prog.crates.len()) {
            let g = std::sync::Arc::new(stored.unwrap());
            if self.verbose {
                eprintln!("relax cache: item graph: {} nodes mapped in {:.1} ms", g.nodes_n, t0.elapsed().as_secs_f64() * 1e3);
            }
            self.deps = Some(g.clone());
            return g;
        }
        if self.digests.len() < prog.files.len() {
            self.digests.resize(prog.files.len(), None);
        }
        let atomic = deps::atomic_crates(prog, ncr);
        let digest = |clean: &[bool], digests: &mut Vec<Option<std::sync::Arc<items::FileDigest>>>| {
            let want: Vec<usize> = (0..prog.boot_files.min(prog.files.len()))
                .filter(|&f| digests[f].is_none() && prog.file_crate.get(f).is_some_and(|&c| !atomic.get(c as usize).copied().unwrap_or(true) && !clean.get(c as usize).copied().unwrap_or(false)))
                .collect();
            items::file_digests_of(prog, &want, digests);
            want.len()
        };
        // (a graph whose component ids ran far is not built over: the next one starts them again)
        let stored = stored.filter(|g| g.ids_left());
        let clean = deps::Deps::clean_crates(prog, &prog.files, &[], &self.iface_plain, stored.as_ref());
        let mut digested = digest(&clean, &mut self.digests);
        let t_dg = t0.elapsed();
        // the item graph lives as long as the program (a settle rebuild's new cache inherits
        // it): built in the slot arena, it never pins the cold state's compiler chunks
        let built = crate::zone_alloc::slots_with(|| deps::Deps::build(prog, &prog.files, &[], &self.digests, &self.iface_plain, valid, stored.as_ref()));
        let over = built.is_some() && clean.iter().any(|&c| c);
        let g = match built {
            Some(g) => g,
            None => {
                // the alias or macro names changed: every crate is walked
                digested += digest(&[], &mut self.digests);
                crate::zone_alloc::slots_with(|| deps::Deps::build(prog, &prog.files, &[], &self.digests, &self.iface_plain, valid, None)).expect("a graph built from scratch")
            }
        };
        if self.verbose {
            eprintln!("relax cache: item graph: {} nodes ({} walked, {} of {} crates taken over), {} edges, {} coarse, built in {:.1} ms (digests of {} files {:.1} ms; files to {:.1}, edges to {:.1}, components to {:.1}, hashed to {:.1})",
                g.nodes_n, g.walked, if over { clean.iter().filter(|&&c| c).count() } else { 0 }, clean.len(), g.edges, g.coarse, t0.elapsed().as_secs_f64() * 1e3,
                digested, t_dg.as_secs_f64() * 1e3, g.phases[0], g.phases[1], g.phases[2], g.phases[3]);
        }
        if over && std::env::var("RELAX_DEPS_VERIFY").is_ok_and(|v| v == "1") {
            digest(&[], &mut self.digests);
            let scratch = deps::Deps::build(prog, &prog.files, &[], &self.digests, &self.iface_plain, valid, None).expect("a graph built from scratch");
            match g.same_closures(&scratch) {
                Ok(()) => eprintln!("relax cache: item graph verified: built over the stored graph = built from scratch"),
                Err(e) => eprintln!("relax cache: item graph verify FAILED: {e}"),
            }
        }
        if let Some(k) = key.filter(|_| self.mode != Mode::ReadOnly && (root as usize) < ncr) {
            // (one slot per root: the newest graph replaces the one it was built over)
            self.pending_keys.insert(k);
            self.push_pending(root, NewEntry { key: k, kind: KIND_DEPS, payload: g.encode() });
        }
        let g = crate::zone_alloc::slots_with(|| std::sync::Arc::new(g));
        self.deps = Some(g.clone());
        g
    }

    /// The key of the stored item graph of the program rooted at crate `root`: one per root and
    /// Relax build (a newer graph replaces it; Deps::valid says what it was built from).
    fn deps_key(&self, root: u32) -> Option<u128> {
        let mut h = Sip128::new();
        h.str("deps-graph-v2");
        // the worktree: payloads still hold its absolute paths (Target B removes this per payload)
        h.u128(crate::dirs::anchors_key());
        h.u128(self.cfg);
        h.u128(*self.crate_ident.get(root as usize)?);
        Some(h.finish128())
    }

    /// File `f`'s digest (made on the first need).
    fn digest_of(&mut self, u: &Unit, f: usize) -> Option<std::sync::Arc<items::FileDigest>> {
        let pf = u.prog.files.get(f)?;
        if self.digests.len() <= f {
            self.digests.resize(u.prog.files.len(), None);
        }
        Some(self.digests[f].get_or_insert_with(|| std::sync::Arc::new(items::file_digest(pf))).clone())
    }

    /// What name `n` finds from crate `c` (memo of deps.rs name_closure).
    fn name_closure(&mut self, g: &deps::Deps, c: u32, n: deps::Name) -> u128 {
        *self.name_memo.entry((c, n)).or_insert_with(|| g.name_closure(c, n))
    }

    /// Definition `d`'s body (when a hole: deps.rs): what the names written in it find.
    fn body_names_of(&mut self, u: &Unit, d: DefId, g: &deps::Deps) -> u128 {
        if let Some(&k) = self.body_names.get(&d) {
            return k;
        }
        let def = u.prog.def(d);
        let (f, item, c) = (def.file as usize, def.item, def.krate);
        let mut h = Sip128::new();
        h.str("body-names");
        if let Some(dg) = self.digest_of(u, f) {
            if let Some((lo, hi)) = dg.body_span(item) {
                let (mut names, mut invoked) = (Vec::new(), Vec::new());
                deps::scan(&u.prog.files[f].src, &[(lo, hi)], &[], &mut names, &mut invoked);
                names.sort_unstable();
                names.dedup();
                let mut v: Vec<u128> = names.iter().map(|&n| self.name_closure(g, c, n)).filter(|&x| x != 0).collect();
                v.sort_unstable();
                v.dedup();
                h.u32(v.len() as u32);
                for x in v { h.u128(x); }
            }
        }
        let k = h.finish128();
        self.body_names.insert(d, k);
        k
    }

    /// What the names of the macro expansions in definition `d`'s body find (0: its body invokes
    /// no macro that can name anything; deps.rs). The names come from the body's parse in this run
    /// (then recorded under `k0`, the code key without them, for a later run) or from that record.
    /// None: the body is not parsed and nothing was recorded (the key is not known yet).
    fn exp_closure(&mut self, u: &Unit, d: DefId, k0: u128, dom: u32, g: &deps::Deps) -> Option<u128> {
        let def = u.prog.def(d);
        let (f, item, c) = (def.file as usize, def.item, def.krate);
        let Some(dg) = self.digest_of(u, f) else { return Some(0) };
        let Some((lo, hi)) = dg.body_span(item) else { return Some(0) };
        let pf = &u.prog.files[f];
        let (mut names, mut invoked) = (Vec::new(), Vec::new());
        deps::scan(&pf.src, &[(lo, hi)], &[], &mut names, &mut invoked);
        let loud = invoked.iter().any(|&m| g.loud(m));
        let late_mac = invoked.iter().any(|&m| deps::late_builtin(m));
        if !loud && !late_mac {
            return Some(0);
        }
        let mut kh = Sip128::new();
        kh.str("exp-names-v2");
        kh.u128(k0);
        kh.u128(self.def_key(u, d));
        let ekey = kh.finish128();
        let owner = dg.hole_owner(item);
        let lazy = matches!(pf.ast.items.get(owner as usize).map(|it| &it.kind), Some(crate::ast::ItemKind::Fn(_, body, _)) if body.is_none());
        let (text_hash, names) = match deps::exp_body(pf, lo, hi, lazy) {
            Some((th, n)) => {
                if self.mode != Mode::ReadOnly && !self.has_index(&ekey) && self.pending_keys.insert(ekey) {
                    let mut p = Vec::with_capacity(20 + n.len() * 8);
                    p.extend_from_slice(&th.to_le_bytes());
                    p.extend_from_slice(&(n.len() as u32).to_le_bytes());
                    for x in &n { p.extend_from_slice(&x.to_le_bytes()); }
                    // a sealed store crate's: every crate the key names is sealed (its closure
                    // is), and so is k0 -- the shared store, where the next checkout finds them
                    let store = if self.sealed.get(dom as usize) == Some(&true) && self.shared_writable(dom) { self.shared_id(dom) } else { dom };
                    self.push_pending(store, NewEntry { key: ekey, kind: KIND_EXP_NAMES, payload: p });
                }
                (th, n)
            }
            None => match self.get_checked(ekey) {
                Some((KIND_EXP_NAMES, p)) => {
                    let th = u128::from_le_bytes(p.get(0..16)?.try_into().ok()?);
                    let n = u32::from_le_bytes(p.get(16..20)?.try_into().ok()?) as usize;
                    if p.len() != 20 + n * 8 { return None; }
                    let names = (0..n).map(|i| u64::from_le_bytes(p[20 + i * 8..28 + i * 8].try_into().unwrap())).collect();
                    (th, names)
                }
                _ => return None,
            },
        };
        let mut v: Vec<u128> = if loud {
            names.iter().map(|&n| self.name_closure(g, c, n)).filter(|&x| x != 0).collect()
        } else {
            Vec::new()
        };
        v.sort_unstable();
        v.dedup();
        let mut h = Sip128::new();
        h.str("exp-closure");
        if late_mac {
            h.u128(text_hash);
        }
        h.u32(v.len() as u32);
        for x in v { h.u128(x); }
        Some(h.finish128())
    }

    /// The bodies that define any of `named` (local items), into a key.
    fn local_bodies(&mut self, u: &Unit, named: &[DefId], h: &mut Sip128) {
        let mut seen: Vec<u128> = Vec::new();
        for &d in named {
            let def = u.prog.def(d);
            let f = def.file as usize;
            let Some(pf) = u.prog.files.get(f) else { continue };
            if self.digests.len() <= f {
                self.digests.resize(u.prog.files.len(), None);
            }
            let dg = self.digests[f].get_or_insert_with(|| std::sync::Arc::new(items::file_digest(pf))).clone();
            if let Some(b) = items::nested_body_hash(pf, &dg, def.item) {
                if !seen.contains(&b) {
                    seen.push(b);
                    h.u128(b);
                }
            }
        }
    }

    /// Definition `d`'s own part of the keys of its code: its body (when outside its crate's
    /// interface) and where its code reports itself (cache/items.rs).
    fn def_body(&mut self, u: &Unit, d: DefId) -> u128 {
        if let Some(&k) = self.def_bodies.get(&d) {
            return k;
        }
        let t0 = relax_session::clock::cpu_ns();
        let def = u.prog.def(d);
        let f = def.file as usize;
        let mut h = Sip128::new();
        h.str("def-body");
        if let Some(pf) = u.prog.files.get(f) {
            if self.digests.len() <= f {
                self.digests.resize(u.prog.files.len(), None);
            }
            // a file loaded after the cache opened (a run-time module) gets its digest now
            let dg = self.digests[f].get_or_insert_with(|| std::sync::Arc::new(items::file_digest(pf))).clone();
            match items::body_hash(pf, &dg, def.item) {
                Some(b) => { h.u8(1); h.u128(b); }
                None => h.u8(0),
            }
            h.u128(items::pos_digest(pf, &dg, def.item));
        }
        let k = h.finish128();
        self.def_bodies.insert(d, k);
        self.stats.body_ns += relax_session::clock::cpu_ns() - t0;
        k
    }

    /// borrowck lane: the verdict key of slot `id`: metadata of its tier-0 code entry, keyed by
    /// that entry's key (the fn key, the interface fingerprints of its crates -- each covers its
    /// dependencies, so a callee's signature or field view -- and its own body) and the checker
    /// version. It goes to the code entry's store.
    pub fn borrowck_key(&mut self, u: &Unit, id: u32) -> Option<u128> {
        let code = self.slot_key(u, id)?;
        let mut h = Sip128::new();
        h.str("borrowck");
        h.u32(BORROWCK_VERSION);
        h.u128(code);
        let k = h.finish128();
        let dom = self.key_crate.get(&code).copied().unwrap_or(0);
        self.key_crate.insert(k, dom);
        if self.sealed_keys.contains(&code) {
            self.sealed_keys.insert(k);
        }
        Some(k)
    }

    /// The key of the run's coherence verdict (orphan rules, overlapping impls: Tcx::report_coherence):
    /// the checker version, the cache configuration (Relax build, options), every crate's
    /// interface fingerprint (its items outside fn bodies, cfg, dependencies) and the files the
    /// program's impls come from (the selection loads a subset of files). A clean verdict under this key is stored
    /// as a borrowck-kind entry with an empty payload. None after a live edit.
    pub fn coherence_key(&self, prog: &crate::program::Program) -> Option<u128> {
        if !crate::reload::edited_crates().is_empty() || self.iface_plain.len() != prog.crates.len() { return None; }
        let mut h = Sip128::new();
        h.str("coherence-verdict");
        // the worktree: payloads still hold its absolute paths (Target B removes this per payload)
        h.u128(crate::dirs::anchors_key());
        h.u32(COHERENCE_VERSION);
        h.u128(self.cfg);
        // by the crates' interfaces (their impls and every item they can name; a fn body is
        // interface when it declares an impl), not their whole texts: a body edit checks nothing
        h.u32(self.iface_plain.len() as u32);
        for i in &self.iface_plain { h.u128(*i); }
        let mut from = vec![false; prog.files.len()];
        for im in &prog.impls {
            *from.get_mut(prog.def(im.def).file as usize)? = true;
        }
        h.u32(prog.impls.len() as u32);
        for (i, f) in from.iter().enumerate() {
            if *f { h.str(&crate::dirs::anchored(prog.file_paths.get(i).map_or("", |p| p.as_str()))); }
        }
        Some(h.finish128())
    }

    /// A whole-crate check's clean verdict for crate `c`: `mode` 0, `makepad run`'s type check of
    /// its every body (run.rs up front for the app's crates, typeck_bg.rs after the first present
    /// for the others); 1 and 2, `makepad test`'s up-front check of a test subject (check.rs
    /// subjects_mode: a plain program, a libtest harness; run.rs check_test_subjects);
    /// ITEMS_KEY_MODE, a run's item check (at the app gate or in the background for dependencies). The test
    /// dependency check keys by its dependencies' interfaces instead (`dep_check_key`). The key:
    /// the Relax build and options (cfg), the crate's fingerprint with the text of the files the
    /// boot skipped (fp_now: its loaded files, those a restored image holds past its boot's, and
    /// its dependencies'), as the code keys rest on, and `skipped`, the text of its files this
    /// boot's selection did not load (check.rs skipped_text_hash): every file of it. A
    /// borrowck-kind entry (record_borrowck). A fingerprint miss tries `app_check_key` for
    /// mode 0 and `items_check_key` for ITEMS_KEY_MODE.
    pub fn crate_check_key(&mut self, c: u32, skipped: u128, mode: u8) -> Option<u128> {
        let fp = self.fp_now(c as usize)?;
        let mut h = Sip128::new();
        h.str(match mode {
            0 => "run-typeck-crate",
            ITEMS_KEY_MODE => "run-items-crate",
            _ => "test-check-crate",
        });
        // the worktree: payloads still hold its absolute paths (Target B removes this per payload)
        h.u128(crate::dirs::anchors_key());
        h.u8(mode);
        h.u32(CRATE_CHECK_VERSION);
        h.u128(self.cfg);
        h.u128(fp);
        h.u128(skipped);
        let k = h.finish128();
        self.key_crate.insert(k, c);
        Some(k)
    }

    /// The key of one file's progress in a crate's background check (typeck_bg.rs Files): every
    /// body owner of the file at `path` was checked clean under the crate's key `crate_key`
    /// (crate_check_key: the crate's text, every file of it, and the Relax build). A borrowck-kind
    /// entry in the crate's store, written once; the crate's verdict comes when all its files are in.
    pub fn file_check_key(&mut self, crate_key: u128, path: &str) -> u128 {
        let k = file_check_key(crate_key, path);
        if let Some(&c) = self.key_crate.get(&crate_key) {
            self.key_crate.insert(k, c);
        }
        k
    }

    /// The key of the warnings of `makepad test`'s check of the crates whose check keys
    /// (crate_check_key) are `keys`, in the order checked.
    fn test_warnings_key(keys: &[u128]) -> u128 {
        let mut h = Sip128::new();
        h.str("test-check-warnings");
        for &k in keys { h.u128(k); }
        h.finish128()
    }

    /// Records the warnings of a passing test check of the crates whose check keys are `keys`.
    pub fn record_test_warnings(&mut self, keys: &[u128], lines: &[String]) {
        let key = Self::test_warnings_key(keys);
        if !self.pending_keys.insert(key) { return; }
        let mut e = E::default();
        e.u32(lines.len() as u32);
        for l in lines { e.str(l); }
        let kc = keys.first().and_then(|k| self.key_crate.get(k)).copied().unwrap_or(0);
        self.push_pending(kc, NewEntry { key, kind: KIND_TEST_WARNINGS, payload: e.0 });
    }

    /// The warnings a passing test check of the crates whose check keys are `keys` printed
    /// (record_test_warnings); None: no such check is stored.
    pub fn test_warnings(&self, keys: &[u128]) -> Option<Vec<String>> {
        let Some((KIND_TEST_WARNINGS, p)) = self.get(Self::test_warnings_key(keys)) else { return None };
        let mut d = D { b: &p, p: 0 };
        (0..d.u32()?).map(|_| d.str().map(str::to_owned)).collect()
    }

    /// The test dependency check's clean verdict for crate `c` (every body type- and
    /// borrow-checked, errors only: check.rs start_test_deps). What its bodies' verdicts rest on:
    /// the Relax build and options (cfg) and the crate's own text (`own` covers how rustc is
    /// invoked and the files the boot loaded, `skipped` covers the files it skipped).
    /// Each crate in its dependency `closure` contributes its interface (including const fn,
    /// `impl Trait` return and async fn bodies, and a proc-macro crate's whole text), its check
    /// extra (items.rs `check_extra`: its statics with their initializers, which a constant can
    /// read, and each file's places where a constant can read a position), and the text of its
    /// skipped files. So a body edit in a dependency checks that dependency again, not every crate
    /// above it (M51). Late inputs (include_str!, include_bytes!, env!) need no key term because
    /// `ledger_current` drops the whole store when its run read a different value.
    /// A borrowck-kind entry (record_borrowck). Returns None for an unknown interface.
    pub fn dep_check_key(&mut self, c: u32, own: u128, skipped: u128, closure: impl Iterator<Item = (u32, u128, u128)>) -> Option<u128> {
        self.iface_check_key("test-deps-check-crate", c, own, skipped, closure)
    }

    /// `makepad run`'s check of crate `c` (crate_check_key mode 0), keyed by its own text and
    /// its dependencies' interfaces, as dep_check_key keys the test dependency check. After a
    /// body edit in a dependency, the fingerprint key misses and this second lookup can hit.
    pub fn app_check_key(&mut self, c: u32, own: u128, skipped: u128, closure: impl Iterator<Item = (u32, u128, u128)>) -> Option<u128> {
        self.iface_check_key("run-typeck-crate-iface", c, own, skipped, closure)
    }

    /// The run's item verdict uses the same dependency terms as its body verdict, with the
    /// crate's own interface and the text of holes defining nested items (`own_items`).
    pub(crate) fn items_check_key(&mut self, c: u32, own_items: u128, skipped: u128, closure: impl Iterator<Item = (u32, u128, u128)>) -> Option<u128> {
        self.iface_check_key("run-items-crate-iface", c, own_items, skipped, closure)
    }

    fn iface_check_key(&mut self, tag: &str, c: u32, own: u128, skipped: u128, closure: impl Iterator<Item = (u32, u128, u128)>) -> Option<u128> {
        // the closure as a set: crate indices follow the load order, which an edited start
        // changes (its reordered load puts the clean crates first and the edited suffix after
        // them), so the terms go in sorted (an interface names its crate: no two are equal)
        let mut terms = Vec::new();
        for (d, text, extra) in closure {
            terms.push((*self.iface.get(d as usize)?, extra, text));
        }
        terms.sort_unstable();
        let mut h = Sip128::new();
        h.str(tag);
        // the worktree: payloads still hold its absolute paths (Target B removes this per payload)
        h.u128(crate::dirs::anchors_key());
        h.u32(CRATE_CHECK_VERSION);
        h.u128(self.cfg);
        h.u128(own);
        h.u128(skipped);
        for (iface, extra, text) in terms {
            h.u128(iface);
            h.u128(extra);
            h.u128(text);
        }
        let k = h.finish128();
        self.key_crate.insert(k, c);
        Some(k)
    }

    /// The verdict stored for this key (on disk, or recorded by this run).
    pub fn borrowck_stored(&self, key: u128) -> Option<StoredVerdict> {
        match self.get(key) {
            Some((KIND_BORROWCK, p)) => dec_verdict(&p),
            _ => self.pending_verdicts.get(&key).cloned(),
        }
    }

    pub fn owner_verdicts(&self, epoch: u64) -> OwnerVerdicts {
        let store = self.code_path.first().and_then(|p| self.stores.iter().find(|st| st.path == *p)).cloned();
        OwnerVerdicts::new(self.cfg, self.fps.clone(), self.boot_iface.clone(), epoch, store)
    }

    /// borrowck lane: definition `d`'s body in the seen-bodies index (its path and its text,
    /// not its place). None: a body that is no hole of its file (an interface body), or none.
    fn seen_body_key(&mut self, u: &Unit, d: DefId) -> Option<u128> {
        if let Some(k) = self.seen_body_keys.get(&d) {
            return *k;
        }
        let def = u.prog.def(d);
        let k = self.digest_of(u, def.file as usize).and_then(|dg| items::body_hash(&u.prog.files[def.file as usize], &dg, def.item)).map(|b| seen_bodies::key(&u.prog.def_path(d), b));
        self.seen_body_keys.insert(d, k);
        k
    }

    /// borrowck lane: whether the background check of slot `id` (definition `d`, verdict key
    /// `key`, its stored verdict `cached`) goes ahead of the startup's other checks: its body is
    /// not one an earlier run of this program checked clean ([`seen_bodies`]). A reused clean
    /// verdict marks it seen now; a check's is marked as it is recorded ([`Self::record_borrowck`]).
    pub fn edited_body(&mut self, u: &Unit, d: DefId, key: Option<u128>, cached: Option<&StoredVerdict>) -> bool {
        let Some(seen) = self.seen_body_key(u, d) else { return false };
        let index = self.seen_bodies.get_or_insert_with(|| {
            let root = crate::layout::root_crate() as usize;
            let name = self.crate_names.get(root).map_or("program", String::as_str);
            let ident = self.crate_ident.get(root).copied().unwrap_or(0);
            seen_bodies::SeenBodies::open(crate::gitstore::relax_home().join("seen-bodies"), &format!("{name}-{:016x}", ident as u64))
        });
        match cached {
            Some(StoredVerdict::Failed(_)) => index.edited(seen),
            Some(_) => { index.clean(seen); false }
            // (a body with no verdict key is never marked seen: it would rank first every start)
            None => {
                let Some(k) = key else { return false };
                self.seen_of.insert(k, seen);
                index.edited(seen)
            }
        }
    }

    /// Writes the bodies checked clean since the last write to the seen-bodies index.
    pub fn flush_seen_bodies(&mut self) {
        if let Some(index) = self.seen_bodies.as_mut() {
            if let Err(e) = index.flush() {
                eprintln!("relax cache: the seen-bodies index is not written ({e}): this run's clean bodies rank first again at the next start");
            }
        }
    }

    /// Records a completed verdict (written with the next flush).
    pub fn record_borrowck(&mut self, key: u128, v: StoredVerdict) {
        if let Some(seen) = self.seen_of.remove(&key).filter(|_| !matches!(v, StoredVerdict::Failed(_))) {
            if let Some(index) = self.seen_bodies.as_mut() { index.clean(seen); }
        }
        if self.pending_keys.insert(key) {
            let kc = self.key_crate.get(&key).copied().unwrap_or(0);
            let kc = self.verdict_store(key, kc);
            self.push_pending(kc, NewEntry { key, kind: KIND_BORROWCK, payload: enc_verdict(&v) });
            self.pending_verdicts.insert(key, v);
        }
    }

    // ------------------------------------------------------------ recording

    fn why(&mut self, w: &'static str) {
        *self.why_unencodable.entry(w).or_insert(0) += 1;
        self.last_why = w;
    }

    /// Encodes one symbol + offset as a stable reference; None when it cannot be stored.
    /// `rw`: the writable blocks the entry named so far (their `Syms::rw_blocks` indices): a
    /// block symbol is encoded with its position in it, so a decode that links the entry's symbols
    /// in the same order gives every reloc to one block (a slice iterator's pointer and its end
    /// pointer) the one block, not a fresh block per reloc.
    fn enc_sym(&mut self, u: &Unit, s: Sym, e: &mut E, rw: &mut Vec<u32>) -> Option<()> {
        let Some(k) = u.syms.kind(s.id) else {
            self.why("symbol without a kind");
            return None;
        };
        match k {
            SymKind::Rt(n) => {
                e.u8(1);
                e.str(n);
            }
            SymKind::Data(i) => {
                let dk = match self.data_entry(u, i) {
                    Some(k) => k,
                    None => {
                        // data_entry named why (its own, or a pointer word's target's)
                        if self.last_why.is_empty() || self.last_why == "unrecorded reason" {
                            self.why("data object");
                        }
                        return None;
                    }
                };
                e.u8(2);
                e.u128(dk);
            }
            SymKind::Static(d) => {
                e.u8(3);
                let mut cr = Vec::new();
                self.enc_def(u, d, e, &mut cr);
            }
            SymKind::Foreign(_) => {
                // by its definition: the address comes from the same lookup a fresh compile makes
                let Some(d) = foreign_def_of(u, s) else {
                    self.why("foreign symbol without a definition");
                    return None;
                };
                let d = self.canon_foreign(u, d);
                e.u8(4);
                let mut cr = Vec::new();
                self.enc_def(u, d, e, &mut cr);
            }
            SymKind::Missing(_) => {
                self.why("missing foreign fn");
                return None;
            }
            // a static's domain-0 address (asm! sym): code naming one is not cached
            SymKind::StaticAddr(_) => {
                self.why("asm sym of a static");
                return None;
            }
            SymKind::Site(i) => {
                let sites = u.sites.lock().unwrap_or_else(|x| x.into_inner());
                let st = sites.get(i as usize)?;
                e.u8(6);
                self.enc_file(u, st.file, e)?;
                e.u32(st.pos);
                e.str(&st.msg);
            }
            SymKind::Thunk(id) => {
                e.u8(7);
                let key = u.fns[id as usize].key.clone();
                let mut cr = Vec::new();
                if self.enc_fnkey(u, &key, e, &mut cr, 0).is_none() {
                    self.why("thunk key");
                    return None;
                }
            }
            SymKind::TierRec(id) => {
                e.u8(12);
                let key = u.fns[id as usize].key.clone();
                let mut cr = Vec::new();
                if self.enc_fnkey(u, &key, e, &mut cr, 0).is_none() {
                    self.why("loop counter key");
                    return None;
                }
            }
            SymKind::Rw(k) => {
                // a constant's per-domain copy holds the value, so it is named as the copy of the
                // constant's data object (tag 10: the link copies the linked object again), never
                // as a fresh block (tag 8: zeroed, for storage code writes before it reads)
                let copied = u.syms.const_copies.lock().unwrap_or_else(|x| x.into_inner()).get(&s.id).copied();
                if let Some(orig) = copied {
                    let i = match u.syms.data_at(orig).and_then(|d| u.syms.kind(d.id)) {
                        Some(SymKind::Data(i)) => i,
                        _ => {
                            self.why("constant copied per domain");
                            return None;
                        }
                    };
                    let dk = self.data_entry(u, i)?;
                    e.u8(10);
                    e.u128(dk);
                    e.u64(s.off as u64);
                    return Some(());
                }
                let (sz, al) = u.syms.rw_blocks.lock().unwrap_or_else(|x| x.into_inner()).get(k as usize).copied()?;
                e.u8(8);
                e.u64(sz);
                e.u64(al);
                let ord = rw.iter().position(|b| *b == k).unwrap_or_else(|| {
                    rw.push(k);
                    rw.len() - 1
                });
                e.u32(ord as u32);
            }
            SymKind::Provided(n) => {
                e.u8(9);
                e.str(&n);
            }
            // a `#[thread_local]` static's offset: placed again by the linking run, which must
            // give the code's shape (static TLS or the block, the first-access copy or not)
            SymKind::ThreadLocal(d) => {
                let pl = u.tls_places.get(&d).copied()?;
                e.u8(11);
                e.u8(tls_shape(&pl));
                let mut cr = Vec::new();
                self.enc_def(u, d, e, &mut cr);
            }
            // sandboxed code's values of the run (sandbox.rs thunk_sym ..): the twin, data,
            // thread-local or host entry they are of; the link places each again
            // (13 was a retired kind's)
            SymKind::SbThunk(t) => {
                e.u8(14);
                let key = u.fns[t as usize].key.clone();
                let mut cr = Vec::new();
                if self.enc_fnkey(u, &key, e, &mut cr, 0).is_none() {
                    self.why("sandbox thunk key");
                    return None;
                }
            }
            SymKind::SbPlace(inner) => {
                e.u8(15);
                self.enc_sym(u, Sym::new(inner), e, rw)?;
            }
            SymKind::SbTls(inner) => {
                e.u8(16);
                self.enc_sym(u, Sym::new(inner), e, rw)?;
            }
            SymKind::SbTable => e.u8(17),
            SymKind::SbHost(n) => {
                e.u8(18);
                e.str(&n);
            }
            SymKind::Note(n) => {
                e.u8(19);
                e.str(&n);
            }
            // a vtable's made cell: by the vtable, so the link gives the cell of the vtable it links
            // (20-27 and 31 are relocation tags of the list around it)
            SymKind::Made(v) => {
                e.u8(28);
                self.enc_sym(u, Sym::new(v), e, rw)?;
            }
        }
        e.u64(s.off as u64);
        Some(())
    }

    /// The content key of data object `idx` (bytes, alignment, pointer words), recording its
    /// entry; None when it cannot be stored (mutable, opaque, unattributed pointers).
    fn data_entry(&mut self, u: &Unit, idx: u32) -> Option<u128> {
        // the store it goes to: the entry's (a shared one's own key and store); the memo tells a
        // scanned object (a sealed entry's) from one encoded unscanned
        let store = if self.cur_shared { self.shared_id(self.cur_crate) } else { self.cur_crate };
        let memo = (idx, store | if self.cur_sealed { MEMO_SCANNED } else { 0 });
        if let Some(&k) = self.data_key.get(&memo) {
            if k.is_none() {
                let w = self.data_why.get(&idx).copied().unwrap_or("data object: cycle");
                self.why(w);
            }
            return k;
        }
        // a cycle through this object (only statics can be cyclic; they are not data objects)
        self.data_key.insert(memo, None);
        let r = (|| {
            let (start, len, align, mutable) = u.syms.obj_info(idx)?;
            if mutable {
                self.why("data object: mutable");
                return None;
            }
            let mut ptrs = match crate::syms::obj_pointer_words(u, idx) {
                Some(p) => p,
                None => {
                    self.why("data object: pointer words");
                    return None;
                }
            };
            ptrs.sort_unstable_by_key(|(o, _)| *o);
            let bytes = unsafe { std::slice::from_raw_parts(start as *const u8, len as usize) }.to_vec();
            // code keyed by no checkout links no path of the checkout that wrote it (a constant a
            // macro made from the environment): the objects it points to are scanned the same way
            // (enc_sym below encodes them through here)
            if self.cur_sealed && self.checkout_text.found_in(&bytes) {
                self.why(WHY_CHECKOUT_TEXT);
                return None;
            }
            let mut e = E::default();
            e.u32(ENTRY_VERSION);
            e.u64(align);
            let name = u.syms.obj_name(idx);
            e.u8(name.is_some() as u8);
            if let Some(n) = &name {
                e.str(n);
            }
            let mut b = bytes;
            let mut end = 0;
            for (o, _) in &ptrs {
                let o = *o as usize;
                if o < end || o + 8 > b.len() {
                    self.why("data object: pointer words");
                    return None;
                }
                b[o..o + 8].fill(0);
                end = o + 8;
            }
            e.bytes(&b);
            e.u32(ptrs.len() as u32);
            let mut rw = Vec::new();
            for (o, t) in &ptrs {
                e.u32(*o);
                self.enc_sym(u, *t, &mut e, &mut rw)?;
            }
            let key = {
                let mut h = Sip128::new();
                h.str("data");
                // the checkout, as the code's key; a shared entry's objects the sealed key
                h.u128(if self.cur_shared { self.sealed_key } else { self.anchors_key });
                h.u128(self.cfg);
                h.write(&e.0);
                // a named object (a constant, a vtable, a location) is its own entry: two
                // constants with equal bytes are two objects, as lowering makes them, so code
                // linked from the cache has the constant pool a fresh compile gives it
                // (merged by content, a warm run's fresh builds pooled them as one word)
                if let Some(n) = u.syms.obj_name(idx) {
                    h.str(&n);
                }
                h.finish128()
            };
            if let (Some(w), Some(n)) = (dump_filter().filter(|_| self.verbose), u.syms.obj_name(idx)) {
                if n.contains(w) {
                    let hex: String = e.0.iter().map(|b| format!("{:02x}", b)).collect();
                    let ws: Vec<String> = ptrs.iter().map(|(o, t)| format!("{}:{}+{}", o, crate::syms::describe(u, *t), t.off)).collect();
                    eprintln!("relax cache: DATA {} key {:032x} ptrs {:?} enc {}", n, key, ws, hex);
                }
            }
            let kc = store;
            if self.mode != Mode::ReadOnly && !self.data_reaches(key, kc) {
                self.pending_keys.insert(key);
                self.data_crates.entry(key).or_default().push(kc);
                self.push_pending(kc, NewEntry { key, kind: KIND_DATA, payload: e.0 });
            }
            Some(key)
        })();
        if r.is_none() && !self.data_why.contains_key(&idx) {
            self.data_why.insert(idx, self.last_why);
        }
        self.data_key.insert(memo, r);
        r
    }

    /// Whether data entry `key` is where every program that links crate `kc`'s code entries finds
    /// it: in the store of `kc` or of a crate `kc` depends on (a program that has `kc` opens
    /// theirs), on disk or recorded by this run. Not only where this program finds it: an object
    /// a build script's own code named first went to that script's store, and the std code naming
    /// it after failed to link in every other program
    fn data_reaches(&self, key: u128, kc: u32) -> bool {
        // (pending-store ids: a shared store's entry finds its data in the shared stores, which
        // every checkout opens; a code store's in the code stores)
        let n = self.code_path.len() as u32;
        let shared = kc >= n;
        let closure = self.crate_closure.get(self.crate_of_store(kc) as usize).map_or(&[][..], |set| &set[..]);
        let reaches = |s: u32| (s >= n) == shared && { let c = self.crate_of_store(s) as usize; closure.get(c / 64).is_some_and(|w| w >> (c % 64) & 1 == 1) };
        if self.data_crates.get(&key).is_some_and(|cs| cs.iter().any(|&c| reaches(c))) {
            return true;
        }
        // where the index has it (one store of those holding it), or `kc`'s own store
        let store_id = |p: u32| {
            let path = &self.stores[p as usize].path;
            self.code_path.iter().position(|cp| cp == path).map(|c| c as u32)
                .or_else(|| self.shared_path.iter().position(|sp| sp.as_ref() == Some(path)).map(|c| c as u32 + n))
        };
        if self.index_at(key).is_some_and(|(p, _)| store_id(p).is_some_and(reaches)) {
            return true;
        }
        let own = if shared { self.shared_path.get((kc - n) as usize).and_then(|p| p.as_ref()) } else { self.code_path.get(kc as usize) };
        self.stores.iter().any(|st| Some(&st.path) == own && st.index.binary_search_by(|e| { let k = e.key; k.cmp(&key) }).is_ok())
    }

    /// Records slot `id`'s freshly compiled O1 code (on the owner thread).
    /// `code` is the backend's output (relocated fields zeroed), `relocs` its relocations.
    pub fn record(&mut self, u: &Unit, id: u32, code: &[u8], relocs: &[RelocAt], pc_map: &[(u32, u64)]) {
        if u.fns[id as usize].unverified.load(std::sync::atomic::Ordering::Relaxed) { warm_count::add(warm_count::REC_UNVERIFIED, 1); }
        self.record_entry(u, id, code, relocs, pc_map, None, RecKind::First, None)
    }

    /// What the install of slot `id` leaves for its entry's encoding later (the main thread's
    /// installs before the first present: key and certificate encoding is the cost). The code is
    /// the backend's unrelocated output, which installing patches in place; the nounwind inputs,
    /// the tier and the dependency slots can change or be reclaimed before the encoding runs.
    /// None: `record` would store nothing.
    pub(crate) fn defer_record(&self, u: &Unit, id: u32, code: &[u8], relocs: &[RelocAt], pc_map: &[(u32, u64)], pc: Option<PcSection>) -> Option<PendingRecord> {
        self.defer_record_as(u, id, code, relocs, pc_map, RecKind::First, pc)
    }

    /// `defer_record` for O2 code (`record_o2`'s) or verified O1 code (`record_o1_verified`'s):
    /// they replace the slot's entry, so a slot whose code came from the cache gets them too.
    pub(crate) fn defer_record_as(&self, u: &Unit, id: u32, code: &[u8], relocs: &[RelocAt], pc_map: &[(u32, u64)], kind: RecKind, pc: Option<PcSection>) -> Option<PendingRecord> {
        if self.mode == Mode::ReadOnly || u.fns[id as usize].patch_gen != 0 || kind == RecKind::First && self.linked.contains(&id) {
            return None;
        }
        if u.fns[id as usize].unverified.load(std::sync::atomic::Ordering::Relaxed) { warm_count::add(warm_count::REC_UNVERIFIED, 1); }
        let rir = u.fns[id as usize].rir.as_ref();
        Some(PendingRecord {
            id,
            code: code.to_vec(),
            relocs: relocs.to_vec(),
            pc_map: pc_map.to_vec(),
            nounwind: rir.map_or_else(Vec::new, |r| r.nounwind_inputs.clone()),
            baseline: rir.is_some_and(|r| r.baseline),
            unverified: u.fns[id as usize].unverified.load(std::sync::atomic::Ordering::Relaxed),
            deps: record_deps(u, id, &[]),
            inlined: record_inlined(u, id, &[]),
            pending: rir.map_or_else(Vec::new, |r| r.pending.clone()),
            epoch: crate::jit::patch_epoch(),
            o3: None,
            standin: false,
            digest: rir.map(|r| crate::gate::of_func(r)),
            kind,
            pc,
        })
    }

    /// `record_o3`'s inputs for an encoding later (the O3 install is a publish: the record's key and
    /// certificate encoding runs in the bounded record batches instead). None: it would store nothing.
    pub(crate) fn defer_record_o3(&self, u: &Unit, id: u32, code: &[u8], relocs: &[RelocAt], pc_map: &[(u32, u64)], inlined: &[u32], nounwind: &[(u32, bool)], digest: std::sync::Arc<crate::gate::CodeDigest>) -> Option<PendingRecord> {
        if matches!(u.fns[id as usize].key, FnKey::Ctfe(_)) { return None; }
        if self.mode == Mode::ReadOnly || u.fns[id as usize].patch_gen != 0 {
            return None;
        }
        let extra: Vec<u32> = inlined.iter().copied().chain(nounwind.iter().filter(|x| x.1).map(|x| x.0)).collect();
        Some(PendingRecord {
            id,
            code: code.to_vec(),
            relocs: relocs.to_vec(),
            pc_map: pc_map.to_vec(),
            nounwind: nounwind.to_vec(),
            baseline: false,
            unverified: false,
            deps: record_deps(u, id, &extra),
            inlined: record_inlined(u, id, inlined),
            pending: Vec::new(),
            epoch: crate::jit::patch_epoch(),
            o3: Some((inlined.to_vec(), nounwind.to_vec())),
            standin: false,
            digest: Some(digest),
            kind: RecKind::First,
            pc: None,
        })
    }

    /// Captures a verified `--ahead` stand-in O3 build for deferred encoding as
    /// `TIER_O3 | TIER_PROVISIONAL`: warm launches link it directly without recompiling while
    /// preserving call-counter arming for hot PGO O3 promotion, and never overwriting an
    /// existing non-rejected entry.
    pub(crate) fn defer_record_o3_standin(&self, u: &Unit, id: u32, code: &[u8], relocs: &[RelocAt], pc_map: &[(u32, u64)], inlined: &[u32], nounwind: &[(u32, bool)], digest: std::sync::Arc<crate::gate::CodeDigest>) -> Option<PendingRecord> {
        let f = &u.fns[id as usize];
        if matches!(f.key, FnKey::Ctfe(_) | FnKey::Plain(_)) { return None; }
        if self.mode == Mode::ReadOnly || f.patch_gen != 0 || u.prog.is_edit_version(f.file) || self.linked.contains(&id) {
            return None;
        }
        let extra: Vec<u32> = inlined.iter().copied().chain(nounwind.iter().filter(|x| x.1).map(|x| x.0)).collect();
        Some(PendingRecord {
            id,
            code: code.to_vec(),
            relocs: relocs.to_vec(),
            pc_map: pc_map.to_vec(),
            nounwind: nounwind.to_vec(),
            baseline: false,
            unverified: false,
            deps: record_deps(u, id, &extra),
            inlined: record_inlined(u, id, inlined),
            pending: Vec::new(),
            epoch: crate::jit::patch_epoch(),
            o3: Some((inlined.to_vec(), nounwind.to_vec())),
            standin: true,
            digest: Some(digest),
            kind: RecKind::First,
            pc: None,
        })
    }

    /// Encodes a deferred record: `record`, from the install-time inputs.
    pub(crate) fn record_pending(&mut self, u: &Unit, p: &PendingRecord) {
        if !pending_current(u, p) {
            // a source changed (or the slot was patched) since the install: its key would name
            // the new text for old code. A lost entry is harmless; a stale one is not.
            if p.o3.is_some() && !p.standin { warm_count::add(warm_count::O3_STALE, 1); }
            return;
        }
        // O2, verified O1, and provisional stand-in O3 code never go below the slot's full O3 code
        // (record_o2, record_o1_verified), installed since or linked from the cache
        if (p.kind != RecKind::First || p.standin) && u.fns[p.id as usize].o3.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        let previous = std::mem::replace(&mut self.recording_pending, true);
        let o3 = p.o3.as_ref().map(|(i, n)| (i.as_slice(), n.as_slice()));
        self.record_entry(u, p.id, &p.code, &p.relocs, &p.pc_map, o3, p.kind, Some(p));
        self.recording_pending = previous;
    }

    /// Records the O2 code of slot `id` (the O2 worker's full build: a `#[relax(O2)]` slot, or a
    /// slot found hot) as its ordinary entry, replacing the O1 entry it may have, so a warm
    /// launch links O2 code at the first call. A replaced entry's code may be in the startup
    /// image: the manifest is written again.
    pub fn record_o2(&mut self, u: &Unit, id: u32, code: &[u8], relocs: &[RelocAt], pc_map: &[(u32, u64)]) {
        // The O2 worker can finish after O3 installed (or linked from the cache). Never
        // downgrade its entry, even when that O3 build itself was too large to cache.
        if u.fns[id as usize].o3.load(std::sync::atomic::Ordering::Relaxed) { return; }
        self.record_entry(u, id, code, relocs, pc_map, None, RecKind::O2, None)
    }

    /// Records verified O1 code of slot `id` (jit.rs o1v: a slot whose SPEC-V verdict came clean
    /// after its unverified -- baseline -- code was built, or a slot only ever inlined into O3
    /// code) as its entry, replacing an entry below O1 (baseline), never one at O1 or above:
    /// the cache keeps the session's final verified code. False: nothing was recorded.
    pub fn record_o1_verified(&mut self, u: &Unit, id: u32, code: &[u8], relocs: &[RelocAt], pc_map: &[(u32, u64)]) -> bool {
        if u.fns[id as usize].o3.load(std::sync::atomic::Ordering::Relaxed) { return false; }
        let before = warm_count::get(warm_count::O1V_WRITTEN);
        self.record_entry(u, id, code, relocs, pc_map, None, RecKind::O1Up, None);
        warm_count::get(warm_count::O1V_WRITTEN) != before
    }

    /// Records that slot `id`'s counted window showed too little work for O3 (KIND_TIER).
    pub fn record_tier_parked(&mut self, u: &Unit, id: u32) {
        self.record_tier(u, id, TIER_PARKED_SALT, Vec::new());
    }

    /// Records that slot `id` was queued for O3 by its calls or loops at cost rate `rate` (KIND_TIER).
    pub fn record_tier_queued(&mut self, u: &Unit, id: u32, rate: u64) {
        self.record_tier(u, id, TIER_QUEUED_SALT, rate.to_le_bytes().to_vec());
    }

    fn record_tier(&mut self, u: &Unit, id: u32, salt: u128, payload: Vec<u8>) {
        if self.mode == Mode::ReadOnly || u.fns[id as usize].patch_gen != 0 { return; }
        let Some(key) = self.slot_key(u, id) else { return };
        let vk = key ^ salt;
        if self.has_index(&vk) || !self.pending_keys.insert(vk) { return; }
        let kc = self.key_crate.get(&key).copied().unwrap_or(0);
        let kc = self.verdict_store(key, kc);
        self.push_pending(kc, NewEntry { key: vk, kind: KIND_TIER, payload });
    }

    /// The tier verdict an earlier run stored for code entry `key` (record_tier_parked / _queued).
    pub(crate) fn tier_verdict_key(&self, key: u128) -> TierVerdict {
        if matches!(self.get(key ^ TIER_PARKED_SALT), Some((KIND_TIER, _))) {
            return TierVerdict::Parked;
        }
        match self.get(key ^ TIER_QUEUED_SALT) {
            Some((KIND_TIER, p)) => TierVerdict::Queued(p.get(..8).map_or(0, |b| u64::from_le_bytes(b.try_into().unwrap()))),
            _ => TierVerdict::None,
        }
    }

    fn ahead_persisted_key(&self, root: u32) -> Option<u128> {
        let ident = *self.crate_ident.get(root as usize)?;
        let fp = *self.fps.get(root as usize)?;
        let mut h = Sip128::new();
        h.str("ahead-o3-persisted");
        h.u128(self.cfg);
        h.u128(ident);
        h.u128(fp);
        Some(h.finish128() ^ TIER_AHEAD_SALT)
    }

    /// Marks the root crate's store as holding a completed `--ahead` stand-in O3 pass, once
    /// run-ahead O3 has drained to idle.
    pub(crate) fn record_ahead_persisted(&mut self, root: u32) {
        if self.mode == Mode::ReadOnly { return; }
        let root = if (root as usize) < self.fps.len() { root } else { self.fps.len().saturating_sub(1) as u32 };
        let Some(key) = self.ahead_persisted_key(root) else { return };
        if self.has_index(&key) || !self.pending_keys.insert(key) { return; }
        self.push_pending(root, NewEntry { key, kind: KIND_TIER, payload: Vec::new() });
    }

    /// Whether slot `id` was linked from the disk cache or startup image in this run.
    pub(crate) fn is_linked(&self, id: u32) -> bool {
        self.linked.contains(&id)
    }

    /// The tier verdict stored for the entry slot `id` was linked from this run; None: its code
    /// was not linked from the cache (or is a provisional `--ahead` stand-in O3 entry without a
    /// stored parked/queued verdict, which keeps its call counter armed to allow PGO promotion).
    pub(crate) fn tier_verdict(&self, id: u32) -> Option<TierVerdict> {
        let v = self.tier_verdict_key(*self.linked_key.get(&id)?);
        if matches!(v, TierVerdict::None) && self.standin_o3_linked.contains(&id) {
            return None;
        }
        Some(v)
    }

    /// The rank (tier_rank: RANK_O1 and above is complete code at O1 or above) of slot `id`'s
    /// newest entry, recorded this run or stored: None when the slot has no storable key,
    /// Some(None) when it has no entry.
    pub(crate) fn slot_entry_rank(&mut self, u: &Unit, id: u32) -> Option<Option<u8>> {
        let key = self.slot_key(u, id)?;
        if self.cert_rejected.contains(&key) && !self.pending_keys.contains(&key) { return Some(None); }
        Some(self.rec_tier.get(&key).copied().or_else(|| self.entry_tier(key)).map(tier_rank))
    }

    #[allow(clippy::too_many_arguments)]
    fn record_entry(&mut self, u: &Unit, id: u32, code: &[u8], relocs: &[RelocAt], pc_map: &[(u32, u64)], o3: Option<(&[u32], &[(u32, bool)])>, kind: RecKind, pending: Option<&PendingRecord>) {
        let _mem = crate::memstat::tag(crate::memstat::Tag::CacheStore);
        let o2 = kind == RecKind::O2;
        let standin = pending.is_some_and(|p| p.standin);
        let full_o3 = o3.is_some() && !standin;
        // full O3 and O2 code replace the slot's entry, verified O1 code a baseline one;
        // O1 code and provisional `--ahead` stand-in O3 code are recorded once (never overwriting
        // an existing non-rejected entry)
        let replace = full_o3 || kind != RecKind::First;
        let f = &u.fns[id as usize];
        if self.mode == Mode::ReadOnly || f.patch_gen != 0 || u.prog.is_edit_version(f.file) || (!replace && self.linked.contains(&id)) {
            trace_lookup(u, id, "norecord:mode/patch/linked");
            if full_o3 { warm_count::add(warm_count::O3_DROPPED, 1); }
            return;
        }
        // a foreign fn's slot holds a jump to the C address (no relocation): never stored
        if matches!(u.fns[id as usize].key, FnKey::Inst(d, _) if u.prog.def(d).kind == DefKind::ForeignFn) {
            return;
        }
        // a live session's guards that compare a copy version which moved (jit::copy_ver): a later
        // session's version starts at 0 and would reach their value again
        if crate::jit::names_moved_copy_ver(u, relocs.iter().filter_map(|r| match r.target { Reloc::Sym(s) => Some(s), _ => None })) {
            trace_lookup(u, id, "norecord:copy version moved");
            if full_o3 { warm_count::add(warm_count::O3_DROPPED, 1); }
            return;
        }
        let Some(key) = self.slot_key(u, id) else {
            if full_o3 { warm_count::add(warm_count::O3_DROPPED, 1); }
            self.stats.unencodable += 1;
            self.why("fn key");
            trace_lookup(u, id, "unstorable:fn key");
            relax_codegen::warm::reason(id, "unstorable:fn key");
            self.remember_outcome(u, id, None, "cold record-rejected:fn key");
            return;
        };
        if self.layout_edit_reaches(id) {
            trace_lookup(u, id, "norecord:layout edit");
            if full_o3 { warm_count::add(warm_count::O3_DROPPED, 1); }
            return;
        }
        // a body the borrow checker rejected (reject_verdict): never stored
        if self.verdict_rejected.contains(&key) {
            trace_lookup(u, id, "norecord:verdict failed");
            return;
        }
        // the entry's store file (its data objects go there too)
        self.cur_crate = self.key_crate.get(&key).copied().unwrap_or(0);
        // an entry this run rejected (a slot its code took in changed) is replaced
        let rejected = self.cert_rejected.contains(&key) && !self.pending_keys.contains(&key);
        let existing = (self.has_index(&key) && !rejected) || self.pending_keys.contains(&key);
        if existing && !replace {
            trace_lookup(u, id, "norecord:exists");
            return;
        }
        // a verified O1 rebuild never replaces an entry at O1 or above
        if kind == RecKind::O1Up && existing && self.rec_tier.get(&key).copied().or_else(|| self.entry_tier(key)).is_some_and(|t| tier_rank(t) >= tier_rank(TIER_O1)) {
            trace_lookup(u, id, "norecord:o1v-not-below");
            return;
        }
        // O2 code never downgrades an entry above O2 (stand-in O3 or full O3)
        if kind == RecKind::O2 && existing && self.rec_tier.get(&key).copied().or_else(|| self.entry_tier(key)).is_some_and(|t| tier_rank(t) > tier_rank(TIER_O2)) {
            trace_lookup(u, id, "norecord:o2-not-above");
            return;
        }
        self.cur_sealed = false;
        self.cur_shared = false;
        let enc = self.encode_entry(u, id, code, relocs, pc_map, o3, kind, pending);
        self.cur_sealed = false;
        let shared = std::mem::replace(&mut self.cur_shared, false);
        let Some((payload, sealed)) = enc else {
            if full_o3 { warm_count::add(warm_count::O3_UNENCODABLE, 1); }
            let w = self.last_why;
            if w == WHY_CHECKOUT_TEXT { self.stats.checkout_text += 1; }
            trace_lookup(u, id, &format!("norecord:encode:{}", w));
            if o3.is_none() {
                relax_codegen::warm::reason(id, &format!("unstorable:{}", w));
                self.remember_outcome(u, id, Some(key), &format!("cold record-rejected:{}", w));
            }
            return;
        };
        // the same code again (a hot slot rebuilt by every run): the entry and the startup
        // image that holds it stay as they are, nothing is appended
        if replace && existing && !self.pending_keys.contains(&key) && self.get(key).is_some_and(|(kind, p)| kind == KIND_CODE && p.as_ref() == &payload[..]) {
            if full_o3 { warm_count::add(warm_count::O3_SAME, 1); }
            return;
        }
        // provisional code never replaces an entry that ranks above it
        if replace && existing && payload_tier(&payload).is_some_and(|new| new & TIER_PROVISIONAL != 0 && self.rec_tier.get(&key).copied().or_else(|| self.entry_tier(key)).is_some_and(|old| tier_rank(old) > tier_rank(new))) {
            trace_lookup(u, id, "norecord:provisional-below");
            return;
        }
        // a shared entry is written once: replaced only by code of a higher tier (another
        // checkout's O3 code of the same fn does not rewrite it, nor the startup images over it)
        if shared && existing && !payload_tier(&payload).zip(self.rec_tier.get(&key).copied().or_else(|| self.entry_tier(key))).is_some_and(|(new, old)| tier_rank(new) > tier_rank(old)) {
            trace_lookup(u, id, "norecord:shared-written");
            return;
        }
        self.pending_keys.insert(key);
        // a replacement of an entry with no recorded tier, and one that moves its slot's tier up
        // (O1 -> O2/O3), count like a stale image slot (record_manifest: rewritten past 2%; the
        // next start leaves a slot lazy whose entry outranks its image code, img_live, and the
        // image code of an entry replaced at the same tier is code for the same key); an O3
        // payload replacing an O3 entry neither (PGO-driven O3 code differs run to run; every
        // warm run rewrote the whole image)
        if replace && (existing || self.linked.contains(&id)) {
            match self.entry_tier(key) {
                None => { self.stats.rewrite_why[0] += 1; self.replaced.push(id); }
                Some(old) if payload_tier(&payload).is_some_and(|new| tier_rank(new) > tier_rank(old)) => { self.stats.rewrite_why[1] += 1; self.replaced.push(id); }
                Some(_) => {}
            }
        }
        if let Some(t) = payload_tier(&payload) {
            self.rec_tier.insert(key, t);
            if trace_on() {
                // (what the record was made from: deferred or the slot as it is now, its RIR's kind
                // and inlined slots, the code's length)
                let r = u.fns[id as usize].rir.as_ref();
                let rir = r.map_or("none".to_string(), |r| format!("{}{} inl {}", if r.baseline { "baseline" } else if r.full { "full" } else { "normal" }, if r.plain_calls { " plain-calls" } else { "" }, r.inl_slots.len()));
                trace_keyed(u, id, &format!("rec:{}{} {:?}{} rir {} deps {} code {}", ["base", "O1", "O2", "O3"][tier_level(t) as usize], if t & TIER_PROVISIONAL != 0 { "-provisional" } else { "" }, kind, if pending.is_some() { " deferred" } else { "" }, rir, u.body_deps.get(&id).map_or(0, |v| v.len()), code.len()), Some(key));
            }
        }
        // (the store encode_entry chose: the slot's verdict and tier records follow its code)
        let kc = self.cur_crate;
        self.key_crate.insert(key, kc);
        if self.slot_crates.get(&id).is_some_and(|c| self.dominant(c) != kc) { self.stats.wider_store += 1; }
        if sealed { self.stats.sealed_records += 1; }
        let store = if shared {
            self.shared_keys.insert(key);
            self.stats.shared_records += 1;
            self.shared_id(kc)
        } else {
            kc
        };
        self.push_pending(store, NewEntry { key, kind: KIND_CODE, payload });
        self.stats.recorded += 1;
        warm_count::add(warm_count::RECORDED, 1);
        if full_o3 { warm_count::add(warm_count::O3_WRITTEN, 1); }
        if o2 { warm_count::add(warm_count::O2_WRITTEN, 1); }
        if kind == RecKind::O1Up { warm_count::add(warm_count::O1V_WRITTEN, 1); }
        if o3.is_none() { self.remember_outcome(u, id, Some(key), "recorded"); }
    }

    fn nounwind_bytes(&mut self, u: &Unit, facts: &[(u32, bool)]) -> Option<Vec<u8>> {
        let mut e = E::default();
        let mut nw = Vec::with_capacity(facts.len());
        for &(c, value) in facts {
            let Some(key) = self.slot_bytes(u, c) else {
                self.stats.unencodable += 1;
                self.why("nounwind callee key");
                return None;
            };
            nw.push((key, value));
        }
        nw.sort_unstable();
        e.u32(nw.len() as u32);
        for (key, value) in nw { e.bytes(&key); e.u8(value as u8); }
        Some(e.0)
    }

    /// The dependency certificate of a code: every slot of `deps` (`record_deps`: the slots whose
    /// RIR it took in), by its key encoding with its key
    /// now. The entry links only while each still has that key (its body, position and
    /// interface unchanged). With it, the crates those keys come from. None: one has no key (the
    /// entry cannot be stored).
    fn cert_bytes(&mut self, u: &Unit, deps: &[u32]) -> Option<(Vec<u8>, Vec<u32>)> {
        let t0 = relax_session::clock::cpu_ns();
        let r = self.cert_bytes_inner(u, deps);
        self.stats.cert_write_ns += relax_session::clock::cpu_ns() - t0;
        r
    }

    fn cert_bytes_inner(&mut self, u: &Unit, deps: &[u32]) -> Option<(Vec<u8>, Vec<u32>)> {
        let mut items: Vec<(Vec<u8>, u128)> = Vec::new();
        let mut crates: Vec<u32> = Vec::new();
        for &c in deps {
            // A new caller can inline an edited body without itself being a patch. Its
            // cached/memoized key must not certify code built from that live file version.
            let f = &u.fns[c as usize];
            if f.patch_gen != 0 || u.prog.is_edit_version(f.file) { return None; }
            let b = self.slot_bytes(u, c)?;
            let k = self.slot_key(u, c)?;
            crates.extend(self.slot_crates.get(&c).into_iter().flatten().copied());
            items.push((b, k));
        }
        items.sort_unstable();
        items.dedup();
        let mut e = E::default();
        // the fast path: the crates every dependency's key comes from, with a hash of their
        // whole fingerprints now -- while that hash is the same, no source those keys are made
        // of changed, and the list below need not be checked
        let mut idents: Vec<u128> = crates.iter().map(|&c| self.crate_ident.get(c as usize).copied()).collect::<Option<Vec<_>>>()?;
        idents.sort_unstable();
        idents.dedup();
        e.u32(idents.len() as u32);
        for &i in &idents { e.u128(i); }
        e.u128(self.cert_fps(&idents)?);
        e.u32(items.len() as u32);
        for (b, k) in items {
            e.bytes(&b);
            e.u128(k);
        }
        Some((e.0, crates))
    }

    /// A hash of crates `idents`' whole fingerprints (certificate fast path). None: one is
    /// not a crate of this program.
    fn cert_fps(&self, idents: &[u128]) -> Option<u128> {
        let mut h = Sip128::new();
        h.str("cert-fps");
        for i in idents {
            let c = *self.crate_by_ident.get(i)?;
            h.u128(*i);
            h.u128(self.fp_now(c as usize)?);
            // a const edit reached it: no entry's hash matches, read or written, and each
            // key the entry names is compared
            if self.keys_moved_crates.get(c as usize) == Some(&true) {
                h.str("keys moved");
                h.u32(self.keys_moved);
            }
        }
        Some(h.finish128())
    }

    /// An entry's build inputs as encode_entry writes them: the code's level (TIER_O1 / TIER_O3 /
    /// TIER_O2 / TIER_BASE, TIER_PROVISIONAL on provisional code), the inlined slots and the pending
    /// ones -- O3 code: the callees it kept as calls for lack of a body (PendingRecord::with_kept),
    /// those without a key left out -- (each list by key, in key order: the same slots encode the
    /// same in every session), the nounwind answers and the dependency certificate. Verify compares
    /// a cached entry's with the fresh build's. Returns the crates the certificate's keys come from.
    fn encode_inputs(&mut self, u: &Unit, id: u32, o3: Option<(&[u32], &[(u32, bool)])>, kind: RecKind, pending: Option<&PendingRecord>, breaches: bool, e: &mut E) -> Option<Vec<u32>> {
        let o2 = kind == RecKind::O2;
        let base = o3.is_none() && kind == RecKind::First && match pending {
            Some(p) => p.baseline,
            None => u.fns[id as usize].rir.as_ref().is_some_and(|r| r.baseline),
        };
        let unverified = base && match pending {
            Some(p) => p.unverified,
            None => u.fns[id as usize].unverified.load(std::sync::atomic::Ordering::Relaxed),
        };
        // (O3 code is outside the rule: never provisional, never compared)
        let left: &[u32] = match pending {
            Some(p) => &p.pending,
            None if o3.is_some() => &[],
            None => u.fns[id as usize].rir.as_ref().map_or(&[][..], |r| r.pending.as_slice()),
        };
        let level = if o3.is_some() { TIER_O3 } else if o2 { TIER_O2 } else if base { TIER_BASE } else { TIER_O1 };
        let standin_o3 = o3.is_some() && pending.is_some_and(|p| p.standin);
        let provisional = standin_o3 || (o3.is_none() && (unverified || !left.is_empty()));
        e.u8(if provisional { level | TIER_PROVISIONAL } else { level });
        let inlined;
        let inl = match pending {
            Some(p) => &p.inlined,
            None => {
                inlined = record_inlined(u, id, o3.map_or(&[][..], |t| t.0));
                &inlined
            }
        };
        // (verify, `breaches`: a record) the purity rule's invariant: a complete record at O1 or
        // below names no inlined slot whose inline body is provisional -- that slot would be one
        // of its pending slots
        if breaches && !provisional && level != TIER_O2 && level != TIER_O3 {
            for &x in inl {
                if x != id && (x as usize) < u.fns.len() && crate::jit::inline_body(&u.fns[x as usize]).is_some_and(|r| !r.pending.is_empty()) {
                    self.stats.purity_breaches += 1;
                    if self.verbose {
                        eprintln!("relax cache: purity breach: {} [{}] inlines {}, whose body is provisional", crate::syms::stable_fn_name(u, id), if level == TIER_BASE { "base" } else { "O1" }, crate::syms::stable_fn_name(u, x));
                    }
                }
            }
        }
        // (an O3 build's kept callee without a key is left out: no later launch could name it)
        for (list, what, optional) in [(inl.as_slice(), "inlined slot key", false), (left, "pending slot key", o3.is_some())] {
            let mut keys = Vec::with_capacity(list.len());
            for &x in list {
                let Some(b) = self.slot_bytes(u, x) else {
                    if optional {
                        continue;
                    }
                    self.stats.unencodable += 1;
                    self.why(what);
                    return None;
                };
                keys.push((b, x));
            }
            keys.sort_unstable();
            e.u32(keys.len() as u32);
            for (b, _) in &keys {
                e.bytes(b);
            }
            // (the digest gate names an inline context's slot by its key's position here)
            if what == "inlined slot key" {
                self.cur_inl = keys.into_iter().map(|k| k.1).collect();
            }
        }
        // its nounwind inputs: stable keys replace session slots; false answers are included
        // so absence/recursion cannot become an implicit input
        let facts = match (pending, o3) {
            (Some(p), _) => p.nounwind.as_slice(),
            (_, Some(t)) => t.1,
            _ => u.fns[id as usize].rir.as_ref().map_or(&[][..], |r| r.nounwind_inputs.as_slice()),
        };
        e.0.extend_from_slice(&self.nounwind_bytes(u, facts)?);
        // the slots whose RIR this code took in, with their keys (link_entry checks them)
        let extra: Vec<u32> = match o3 {
            Some((inl, nw)) => inl.iter().copied().chain(nw.iter().filter(|x| x.1).map(|x| x.0)).collect(),
            None => Vec::new(),
        };
        // the slots whose RIR this code took in, with their keys (link_entry checks them)
        let deps;
        let deps = match pending {
            Some(p) => &p.deps,
            None => {
                deps = record_deps(u, id, &extra);
                &deps
            }
        };
        let Some((cert, crates)) = self.cert_bytes(u, deps) else {
            self.stats.unencodable += 1;
            self.why("dependency key");
            return None;
        };
        e.0.extend_from_slice(&cert);
        Some(crates)
    }

    /// The payload of a code entry (O1, or O3 with its inlined slots);
    /// None: it cannot be stored (`last_why` says why).
    #[allow(clippy::too_many_arguments)]
    /// Slot `id`'s code entry: its payload, and whether it is made from sealed crates only (its
    /// key's and its certificate's: sealed_crates). It leaves cur_sealed and cur_shared set for
    /// the caller (whether the entry goes to the shared store of its store crate).
    fn encode_entry(&mut self, u: &Unit, id: u32, code: &[u8], relocs: &[RelocAt], pc_map: &[(u32, u64)], o3: Option<(&[u32], &[(u32, bool)])>, kind: RecKind, pending: Option<&PendingRecord>) -> Option<(Vec<u8>, bool)> {
        // unlinked code only: a pool word must still be zero (linked code holds this run's values)
        for rl in relocs {
            let o = rl.at as usize;
            if rl.kind == RelocKind::Pool64 && code.get(o..o + 8).map_or(true, |w| w.iter().any(|b| *b != 0)) {
                self.stats.unencodable += 1;
                self.why("linked code");
                return None;
            }
        }
        self.last_why = "unrecorded reason";
        if let Some(w) = dump_filter().filter(|_| self.verbose) {
            let name = crate::syms::stable_fn_name(u, id);
            if name.contains(w) {
                for rl in relocs {
                    let t = match &rl.target {
                        Reloc::Sym(s) => format!("{} +{}", crate::syms::describe(u, *s), s.off),
                        Reloc::Slot(x) | Reloc::Thunk(x) | Reloc::Call(x) | Reloc::Body(x) => format!("slot {}", crate::syms::stable_fn_name(u, *x)),
                        r => format!("{:?}", r),
                    };
                    eprintln!("relax cache: RELOCS rec {} {} {}", name, rl.at, t);
                }
            }
        }
        let mut e = E::default();
        e.u32(ENTRY_VERSION);
        e.str(&u.fns[id as usize].name);
        let mut named = self.encode_inputs(u, id, o3, kind, pending, self.mode == Mode::Verify, &mut e)?;
        let is_sealed = |c: &u32| self.sealed.get(*c as usize) == Some(&true);
        let sealed = named.iter().all(is_sealed) && self.slot_crates.get(&id).is_some_and(|k| k.iter().all(is_sealed));
        // code that took in slots of crates its store's crate does not see (a std fn that inlined
        // a caller of the workspace allocator's shim): the store of one that sees those too, whose
        // ledger lists their late inputs (store_crate); its data objects, encoded below, go along
        if !self.sees_all(self.cur_crate, &named) {
            named.push(self.cur_crate);
            let Some(c) = self.store_crate(&named) else {
                self.stats.unencodable += 1;
                self.why("no crate sees the certificate's crates");
                return None;
            };
            self.cur_crate = c;
        }
        // made from sealed crates alone: its data is scanned for the checkout's path, and it goes
        // to the shared store of its (sealed) store crate when this run writes it
        self.cur_sealed = sealed;
        self.cur_shared = sealed && self.shared_writable(self.cur_crate);
        e.bytes(code);
        e.u32(relocs.len() as u32);
        let mut rw = Vec::new();
        // each callee's key once: a later relocation to it names the key's position (RELOC_KEY_REF).
        // A key is the callee's whole instance identity, and a fn calls the same callees many times.
        let mut keyed = HashMap::new();
        // each symbol's bytes once: code names the same symbol at many places (a loop counter's
        // or a thunk's key at each use: thousands in a large body), and its bytes are the same
        // each time -- a key's types are trees of their own (enc_ty), and a block's place in
        // `rw` is fixed by its first write. A later relocation to it copies them.
        let mut syms: HashMap<(u32, i64), (usize, usize)> = HashMap::new();
        for rl in relocs {
            e.u32(rl.at);
            e.u8(kind_code(rl.kind));
            let r = &rl.target;
            let ok = match r {
                Reloc::Sym(s) => match syms.get(&(s.id, s.off)) {
                    Some(&(a, b)) => {
                        e.0.extend_from_within(a..b);
                        true
                    }
                    None => {
                        let a = e.0.len();
                        let ok = self.enc_sym(u, *s, &mut e, &mut rw).is_some();
                        if ok {
                            syms.insert((s.id, s.off), (a, e.0.len()));
                        }
                        ok
                    }
                },
                Reloc::Slot(x) | Reloc::Thunk(x) | Reloc::Call(x) | Reloc::Body(x) => {
                    let (tag, _) = reloc_callee(r).unwrap();
                    let ok = write_callee(&mut e, tag, *x, &mut keyed, || self.slot_bytes(u, *x));
                    if !ok {
                        self.why("callee key");
                    }
                    ok
                }
                Reloc::TlsKey => {
                    e.u8(22);
                    true
                }
                Reloc::TlsSlow => {
                    e.u8(23);
                    true
                }
                Reloc::Resume => {
                    e.u8(24);
                    true
                }
                Reloc::Value(_) => {
                    self.why("value reloc");
                    false
                }
            };
            if !ok {
                self.stats.unencodable += 1;
                if trace_on() {
                    let w = match r {
                        Reloc::Slot(x) | Reloc::Thunk(x) | Reloc::Call(x) | Reloc::Body(x) => format!("slot/thunk key {}", crate::syms::stable_fn_name(u, *x)),
                        Reloc::Sym(s) => format!("{} ({})", self.last_why, crate::syms::describe(u, *s)),
                        _ => self.last_why.to_string(),
                    };
                    trace_lookup(u, id, &format!("unstorable:{}", w));
                }
                return None;
            }
        }
        // the pc map as the jit keeps it (PcMap: varint offset and position deltas), its
        // positions naming this entry's file table by index: the back end's, made off the owner
        // (BackWork::run), else made here
        let own;
        let sec = match pending.and_then(|p| p.pc.as_ref()) {
            Some(sec) => sec,
            None => {
                own = pc_section(pc_map);
                &own
            }
        };
        e.bytes(&sec.bytes);
        e.u32(sec.files.len() as u32);
        for &f in &sec.files {
            // a live edit's version: positions unknown to the next run (enc_file)
            if self.enc_file(u, f, &mut e).is_none() {
                e.str("");
                e.u128(0);
            }
        }
        // last, the digest gate's tail (gate.rs): what the code was built from -- the pending
        // record's (taken at the install), else the slot's RIR (an O1 record made at its build)
        let digest = match pending {
            Some(p) => p.digest.clone(),
            None if o3.is_none() => u.fns[id as usize].rir.as_ref().map(|r| crate::gate::of_func(r)),
            None => None,
        };
        let inl = std::mem::take(&mut self.cur_inl);
        let mut r = crate::gate::Resolver::new(u, self);
        crate::gate::encode(&mut |g| r.resolve(g), id, digest.as_deref(), &inl, &mut e.0);
        Some((e.0, sealed))
    }

    // ------------------------------------------------------------ linking

    #[cfg(test)]
    fn link_data(&mut self, u: &mut Unit, key: u128) -> Option<u64> {
        unsafe { Linker::new(self).link_data(u, key) }
    }

    /// Looks slot `id` up and links it.
    pub fn lookup(&mut self, u: &mut Unit, id: u32) -> Option<LinkedCode> {
        unsafe { Linker::new(self).lookup(u, id) }
    }

    /// This program's startup manifest was loaded: an earlier run of it reached main with this cache.
    /// The loaded startup manifest carries a startup image (prelink's input).
    pub fn has_startup_image(&self) -> bool {
        self.image.is_some()
    }

    pub fn has_startup_manifest(&self) -> bool {
        !self.manifest.is_empty()
    }

    /// The loaded startup manifest describes this cache: every code entry its slots linked is
    /// in the index.
    pub fn startup_manifest_valid(&self) -> bool {
        self.has_startup_manifest() && self.manifest_missing == 0
    }

    /// A start that links cached code checks nothing ahead (slot_ahead's rule: its few misses
    /// check their own bodies). Whether it does is known from its links, not at the open: once
    /// LINKED_START_MISSES lookups missed and more missed than slots linked (from the startup image
    /// or a lookup; an edit reached most of the program, as a field of a type almost every fn
    /// touches does), it is a cold start, and the ahead checks go back on.
    fn cold_linked_start(&self, u: &Unit) {
        let (linked, missed) = (self.stats.prelinked + self.stats.hits, self.stats.misses);
        if missed >= LINKED_START_MISSES && missed > linked && u.front.linked_start.swap(false, std::sync::atomic::Ordering::Relaxed) && self.verbose {
            eprintln!("relax cache: the start links little ({linked} slots linked, {missed} lookups missed): ahead checks on");
        }
    }

    // ------------------------------------------------------------ writing

    /// Writes the entries recorded this run as one new pack (with this run's late macro inputs),
    /// then prunes the cache (prune_root). Called at exit.
    fn manifest_key(&self, root: u32) -> Option<u128> {
        let mut h = Sip128::new();
        h.str("startup slots");
        // the worktree: payloads still hold its absolute paths (Target B removes this per payload)
        h.u128(crate::dirs::anchors_key());
        h.u128(self.cfg);
        // the program's view, not its interface: the manifest names each slot's key, which says
        // whether its entry holds after an edit (load_manifest)
        h.u128(*self.view.get(root as usize)?);
        Some(h.finish128())
    }

    /// Key of a startup manifest's session tail (record_tail).
    fn manifest_tail_key(&self, manifest: u128) -> u128 {
        let mut h = Sip128::new();
        h.str("startup slots tail");
        h.u128(manifest);
        h.finish128()
    }

    /// Key of the entry naming the sources a startup manifest's code keys were made from.
    fn manifest_sources_key(&self, manifest: u128) -> u128 {
        let mut h = Sip128::new();
        h.str("startup slots sources");
        h.u128(manifest);
        h.finish128()
    }

    /// Every crate's fingerprint (sources, cfg, dependencies) and the code configuration: equal
    /// in two runs, the code key of every slot is equal too. (A changed late input makes the
    /// root's code store, which holds the manifest, stale: `code_ledger`.)
    fn sources_fp(&self) -> u128 {
        let mut h = Sip128::new();
        h.str("sources");
        h.u128(self.cfg);
        for c in 0..self.fps.len() {
            h.u128(self.fp_now(c).unwrap_or(0));
        }
        h.finish128()
    }

    /// Crate `c`'s fingerprint (of the files the boot loaded and its dependencies') with the text
    /// of its and their files the boot's selection skipped (late_view): what says whether code
    /// keys recorded earlier hold -- the startup manifest's sources, the image's crates, a
    /// certificate's fast path. The fingerprint itself when there is no such text.
    pub(super) fn fp_now(&self, c: usize) -> Option<u128> {
        let fp = *self.fps.get(c)?;
        Some(match self.late_view.get(c).copied().unwrap_or(0) {
            0 => fp,
            late => {
                let mut h = Sip128::new();
                h.str("fp-late");
                h.u128(fp);
                h.u128(late);
                h.finish128()
            }
        })
    }

    /// The settle rebuild's new cache (opened as a warm start opens it, from the same stores) takes
    /// over what the old one learned about this process: which data objects and slots were
    /// linked from which entries (a second link of the same data object must find its address,
    /// not place a copy), the entries it rejected, the counters, and that the collected program
    /// was committed (the exit does not encode it again). The old cache's recorded entries were
    /// written to the stores before this one opened them (`spill_take`).
    pub(crate) fn inherit_run_state(&mut self, old: &Cache) {
        self.data_addr = old.data_addr.clone();
        self.const_copy = old.const_copy.clone();
        self.data_key = old.data_key.clone();
        self.data_crates = old.data_crates.clone();
        self.linked = old.linked.clone();
        self.linked_key = old.linked_key.clone();
        self.linked_crates = old.linked_crates.clone();
        self.base_linked = old.base_linked.clone();
        self.standin_o3_linked = old.standin_o3_linked.clone();
        self.warm_code_boot = old.warm_code_boot;
        self.warm_ahead_boot = old.warm_ahead_boot;
        self.cert_rejected = old.cert_rejected.clone();
        self.pending_keys = old.pending_keys.clone();
        self.rec_tier = old.rec_tier.clone();
        self.pending_verdicts = old.pending_verdicts.clone();
        self.manifest_done = old.manifest_done;
        self.manifest_len = old.manifest_len;
        self.manifest_store_gen = old.manifest_store_gen;
        self.written_ids = old.written_ids.clone();
        self.image_built = old.image_built.clone();
        self.image_slots = old.image_slots;
        self.image_stale = old.image_stale;
        self.image_rekeyed = old.image_rekeyed;
        self.replaced = old.replaced.clone();
        self.collected_committed = true;
        self.stats = old.stats.clone();
        // the same program (settle_rebuild compares it): the same item graph and definitions
        self.deps = old.deps.clone();
        self.name_memo = old.name_memo.clone();
        self.body_names = old.body_names.clone();
    }

    /// Reads the newest startup manifest of the program rooted at crate `root` (and its
    /// prelinked startup image, if it has one).
    /// Where the loaded startup manifest holds slot `id`: Some(true) among its own slots,
    /// Some(false) in the session tail after them, None not at all.
    #[cfg(test)]
    pub(crate) fn manifest_holds(&mut self, u: &Unit, id: u32) -> Option<bool> {
        let b = self.slot_bytes(u, id)?;
        let i = self.manifest.iter().position(|m| *m == b)?;
        Some(i < self.manifest_main)
    }

    pub fn load_manifest(&mut self, root: u32) {
        self.manifest_root = Some(root);
        let Some(key) = self.manifest_key(root) else { return };
        if let Some(pk) = self.stores.iter().find(|st| st.path == self.code_path[root as usize]).cloned() {
            // checksummed before use: its image section becomes executable code (prelink)
            if let Some((KIND_MANIFEST, p)) = pk.get_mapped_checked(key) {
                let mut d = D { b: p, p: 0 };
                let mut out = Vec::new();
                let mut keys = Vec::new();
                let (mut missing, mut uncached, mut present_cached) = (0, 0, 0);
                let ok = (|| {
                    if d.u32()? != ENTRY_VERSION {
                        return None;
                    }
                    let n = d.u32()? as usize;
                    let present = d.u32()? as usize;
                    for i in 0..n {
                        out.push(d.bytes()?.to_vec());
                        let k = d.u128()?;
                        keys.push(k);
                        match k {
                            0 => uncached += 1,
                            k if !self.has_index(&k) => missing += 1,
                            _ => if i < present { present_cached += 1 },
                        }
                    }
                    Some(present.min(n))
                })();
                if let Some(present) = ok {
                    self.manifest_store_gen = pk.generation;
                    // the image section after the slot list (the store keeps the mapping alive)
                    if d.u32() == Some(IMAGE_MAGIC) {
                        let rest = &p[d.p..];
                        self.image = Some(ManifestImage { _store: pk.clone(), at: rest.as_ptr() as usize, len: rest.len() });
                    }
                    // recorded from these very sources: its keys are this run's keys; else those
                    // of the slots whose crates its image records with this run's fingerprints
                    let sources = self.manifest_sources_key(key);
                    let same = pk.get_mapped(sources).is_some_and(|(kind, p)| kind == KIND_MANIFEST && D { b: p, p: 0 }.u128() == Some(self.sources_fp()));
                    let crates = if same { Some(None) } else {
                        self.image.as_ref().and_then(|im| image::image_crates(im.bytes())).map(|recorded| {
                            let recorded: HashMap<u128, u128> = recorded.into_iter().collect();
                            Some(self.crate_ident.iter().enumerate().map(|(c, id)| recorded.get(id).is_some_and(|fp| self.fp_now(c) == Some(*fp))).collect())
                        })
                    };
                    // the session tail the last quit wrote (record_tail): the slots its run installed
                    // past this manifest's, seeded after them (jit::spec_seed_manifest); their keys
                    // only when recorded from these very sources
                    let main = out.len();
                    if let Some((KIND_MANIFEST, t)) = pk.get_mapped_checked(self.manifest_tail_key(key)) {
                        let fp = self.sources_fp();
                        let seen: HashSet<u128> = out.iter().map(|b| identity_hash(b)).collect();
                        let mut d = D { b: t, p: 0 };
                        let _ = (|| {
                            if d.u32()? != ENTRY_VERSION {
                                return None;
                            }
                            let same = d.u128()? == fp;
                            let n = d.u32()? as usize;
                            for _ in 0..n {
                                let b = d.bytes()?;
                                let k = d.u128()?;
                                if !seen.contains(&identity_hash(b)) {
                                    out.push(b.to_vec());
                                    keys.push(if same && k != 0 && self.has_index(&k) { k } else { 0 });
                                }
                            }
                            Some(())
                        })();
                        if self.verbose { eprintln!("relax cache: the startup manifest's session tail: {} slots past its {}", out.len() - main, main); }
                    }
                    if let Some(crates) = crates.filter(|_| missing == 0 && self.mode != Mode::Verify) {
                        self.manifest_keys = out.iter().zip(&keys).filter(|(_, k)| **k != 0).map(|(b, k)| (identity_hash(b), *k)).collect();
                        self.manifest_key_crates = crates;
                    }
                    self.manifest = out;
                    self.manifest_old_keys = keys;
                    self.manifest_main = main;
                    self.manifest_present = present;
                    self.manifest_missing = missing;
                    self.manifest_uncached = uncached;
                    self.manifest_present_cached = present_cached;
                    self.image_rewrite = self.image.is_none();
                }
                return;
            }
        }
    }

    /// Elect one writer among processes that prelinked the same image before its refresh.
    /// A sibling may already have committed and released the lock since our manifest load.
    fn claim_rekey_refresh(&mut self, root: u32, key: u128) -> bool {
        let sources_key = self.manifest_sources_key(key);
        if self.refresh_claim.as_ref().is_some_and(|(k, _)| *k == sources_key) {
            return true;
        }
        self.refresh_claim = None;
        let dir = self.dir.join("refresh");
        if std::fs::create_dir_all(&dir).is_err() { return true; }
        let path = dir.join(format!("{key:032x}.lock"));
        let Ok(file) = std::fs::File::options().create(true).truncate(false).read(true).write(true).open(path) else { return true };
        if file.try_lock().is_err() { return false; }
        let store_path = &self.code_path[root as usize];
        if crate::reload::edited_crates().is_empty() && crate::store::header_generation(store_path) != Some(self.manifest_store_gen) {
            if let Some(st) = Store::open(store_path) {
                if let Some((KIND_MANIFEST, p)) = st.get_mapped(sources_key) {
                    let want = self.sources_fp();
                    if want != 0 && (D { b: p, p: 0 }).u128() == Some(want) {
                        return false; // dropping the file releases the lock
                    }
                }
            }
        }
        self.refresh_claim = Some((sources_key, file));
        true
    }

    /// Records this run's startup manifest (the slots installed in the first seconds after main,
    /// in order, the first `present` of them before the first present; per slot its stable key
    /// encoding and the code entry it maps to, 0 when its code has none) unless the loaded one
    /// already covers it (on the owner thread).
    /// `stop` (a mid-run write: a request waits for the owner thread) is asked every 64
    /// slots; yes drops this record (false comes back) and a later write makes it again.
    pub fn record_manifest(&mut self, u: &Unit, root: u32, order: &[u32], present: usize, stop: &dyn Fn() -> bool) -> bool {
        // past a const edit the slots' code is of two texts: the image would hold new values under
        // the crate fingerprints of the start, and the next start keeps the manifest it has
        // (past a struct's edit, of two layouts)
        if self.keys_moved != 0 || !self.layout_edited.is_empty() {
            self.manifest_done = true;
            self.manifest_len = order.len();
            self.discard_image_resume();
            self.refresh_claim = None;
            return true;
        }
        let t0 = std::time::Instant::now();
        if !crate::preempt::is_stopped() && relax_codegen::warm::enabled() {
            // (every slot of the unit: a waiting request goes first, as in the steps below)
            crate::run::yield_section("manifest outcomes");
            for (id, f) in u.fns.iter().enumerate() {
                if id % 4096 == 4095 && stop() {
                    return false;
                }
                if !f.compiled && !f.history().inlined_into.is_empty() {
                    self.remember_outcome(u, id as u32, None, "cold inlined-only; no standalone code entry");
                }
            }
        }
        let _mem = crate::memstat::tag(crate::memstat::Tag::CacheStore);
        if self.mode == Mode::ReadOnly || order.is_empty() || (self.manifest_done && order.len() <= self.manifest_len && !self.image_rewrite && !self.image_needs_rebuild()) {
            self.discard_image_resume();
            self.refresh_claim = None;
            return true;
        }
        // at exit the slots' keys can no longer be made: after the mid-run manifest the exit
        // keeps the image (a rewrite there covers only the slots already keyed, and the
        // next start would prelink a few dozen slots instead of ~20,000). Slots whose entry
        // an O2/O3 build replaced since stay lazy at the next start (image.rs img_live).
        if self.manifest_done && crate::preempt::is_stopped() {
            self.discard_image_resume();
            self.refresh_claim = None;
            return true;
        }
        let Some(key) = self.manifest_key(root) else {
            self.manifest_done = true; self.manifest_len = order.len();
            self.discard_image_resume();
            self.refresh_claim = None;
            return true;
        };
        // what earlier spills of this run wrote: the image takes those entries too (mid-run, as the
        // cache writer opened their stores before this request: open_written)
        if !self.index_written(crate::preempt::is_stopped()) {
            if self.verbose { eprintln!("relax cache: startup manifest waits for the stores a spill wrote since this write began"); }
            return false;
        }
        if self.image_built.is_none() && self.image_rekeyed > 0 && !self.image_rewrite && self.mode == Mode::On && !self.claim_rekey_refresh(root, key) {
            if self.verbose { eprintln!("relax cache: re-keyed startup image refresh skipped (already in flight or current on disk)"); }
            self.image_rekeyed = 0;
            if !self.image_needs_refresh() {
                self.linked_crates.clear();
                self.linked_crates.shrink_to_fit();
            }
        }
        // an exit whose image could not replace the loaded one makes neither the keys nor the
        // image: it leaves what the guard after the build leaves (a test binary's children: 556 of
        // a suite's 571 exits built an image of the slots they keyed and dropped it, a median
        // 135 ms each)
        if let Some(k) = self.exit_image_bound() {
            if self.verbose { eprintln!("relax cache: startup manifest kept: at exit an image could cover at most the {} slots this run keyed of the {} the loaded one has", k, self.image_slots); }
            self.manifest_done = true; self.manifest_len = order.len();
            self.discard_image_resume();
            self.refresh_claim = None;
            return true;
        }
        crate::run::yield_section("manifest keys");
        let mut list: Vec<(Vec<u8>, u128)> = Vec::with_capacity(order.len());
        let mut before_present = 0;
        let mut present_ids = Vec::new();
        for (n, &id) in order.iter().enumerate() {
            if n % 16 == 15 && stop() { return false; }
            if let Some(b) = self.slot_bytes(u, id) {
                let entry = match self.slot_key(u, id).or_else(|| self.recorded_key(&b)) {
                    Some(k) if self.has_index(&k) || self.pending_keys.contains(&k) => k,
                    _ => 0,
                };
                list.push((b, entry));
                if n < present {
                    before_present = list.len();
                    present_ids.push(id);
                }
            }
        }
        if self.verbose { eprintln!("relax cache: manifest phases: {} slots keyed in {:.1} ms", order.len(), t0.elapsed().as_secs_f64() * 1e3); }
        if stop() { return false; }
        crate::run::yield_section("manifest compare");
        let mut old: HashSet<&[u8]> = HashSet::with_capacity(self.manifest.len());
        for (i, b) in self.manifest.iter().enumerate() {
            if i % 1024 == 1023 && stop() { return false; }
            old.insert(b.as_slice());
        }
        let mut new = 0;
        for (i, b) in list.iter().enumerate() {
            if i % 1024 == 1023 && stop() { return false; }
            new += !old.contains(b.0.as_slice()) as usize;
        }
        // The manifest and its image are the union of recent startups: a start whose slots the
        // loaded ones already hold is not recorded again, whichever of the recent starts it was (a
        // suite's tests, an app opened on another tab), and a new one is recorded with the slots
        // of the loaded ones added. Two tests that started differently each rebuilt the 38 MB image
        // for their own start, which the next test rebuilt back: 175-315 ms on the owner and up
        // to half a second of the exit, every session. The image's slots no call reached are
        // dropped once they outnumber the ones calls reached (`lean`): a start that moved on
        // prelinks no dead weight. (A loaded manifest that is not valid is not kept either.)
        let exit_refresh = crate::preempt::is_stopped() && self.image_built.is_none() && self.image_needs_refresh();
        let lean = !self.startup_manifest_valid() || (!exit_refresh && crate::jit::not_called_at_present() * 2 > self.image_slots);
        // the same start as before (within 2%), the loaded manifest still valid and its image
        // current (within 2%, covering all but 2% of its cached slots, and not mostly slots no
        // call reached while its window was open: jit::startup_set_called): no new one
        let image_current = !self.image_rewrite && !self.image_needs_rebuild() && match &self.image_built {
            Some(_) => true,
            None => self.image_slots == 0 || (self.image_slots * 50 >= self.manifest_present_cached * 49 && !lean),
        };
        if self.startup_manifest_valid() && new * 50 <= list.len() && image_current {
            self.manifest_done = true; self.manifest_len = order.len();
            self.image_kept = None;
            self.discard_image_resume();
            self.refresh_claim = None;
            return true;
        }
        if self.verbose {
            eprintln!("relax cache: startup manifest rewritten: valid {} (missing {}), {} new of {}, image rewrite {} (replacements without a stored entry {}, tier-ups {}; of the image's own slots {}), image slots {} stale {} rekeyed {} cached at present {}",
                self.startup_manifest_valid(), self.manifest_missing, new, list.len(), self.image_rewrite, self.stats.rewrite_why[0], self.stats.rewrite_why[1], self.image_replaced().0, self.image_slots, self.image_stale, self.image_rekeyed, self.manifest_present_cached);
        }
        // the union: the loaded manifest's own slots this start did not install, after this start's,
        // and the slots its image installed ahead in this run's image. A carried slot keeps its
        // recorded code entry only when this run takes that key as its own (recorded_key: the
        // loaded manifest was made from these sources, or every crate the slot names is unchanged
        // since, and no live edit), else none (its key is made again when it runs). This manifest
        // is stamped with this run's sources, so the next start trusts every key it names: a key
        // carried across a source change named code made for the earlier source, and a struct
        // that gained a field had its old layout's code prelinked by every later start.
        let mut image_ids = present_ids;
        let mut carried = (0, 0, 0);
        if !lean {
            let mine: HashSet<u128> = list.iter().map(|(b, _)| identity_hash(b)).collect();
            for (i, b) in self.manifest[..self.manifest_main.min(self.manifest.len())].iter().enumerate() {
                if i % 1024 == 1023 && stop() { return false; }
                if mine.contains(&identity_hash(b)) { continue; }
                let k = self.recorded_key(b).or_else(|| {
                    if !crate::reload::edited_crates().is_empty() { return None; }
                    let id = self.image_ids.as_ref()?.slot_of(b)?;
                    self.slot_keys.get(&id).copied().flatten()
                }).filter(|k| self.has_index(k) || self.pending_keys.contains(k)).unwrap_or(0);
                carried.2 += (k == 0 && self.manifest_old_keys.get(i).is_some_and(|o| *o != 0)) as usize;
                list.push((b.clone(), k));
                carried.0 += 1;
            }
            let have: HashSet<u32> = image_ids.iter().copied().collect();
            let ahead: Vec<u32> = crate::jit::prelinked_ahead().into_iter().filter(|id| !have.contains(id)).collect();
            carried.1 = ahead.len();
            image_ids.extend(ahead);
        }
        if self.verbose {
            eprintln!("relax cache: startup manifest {}: {} slots of the loaded manifest ({} without the code entry it recorded: not this run's key) and {} its image installed ahead kept with this start's", if lean { "lean (this start's slots only)" } else { "the union of recent startups" }, carried.0, carried.2, carried.1);
        }
        crate::run::yield_section("manifest image");
        // the image an earlier try built and then gave way after (a busy session's tries each
        // threw away 0.7-0.9 s of build, and some never finished before the quit)
        let edited = crate::reload::edited_crates().len();
        let kept = self.image_kept.take().filter(|(_, n, at, ed, bits)| *ed == edited && self.replaced_in(bits, *at) * 100 <= *n as usize);
        let (img, built_at) = match kept {
            Some((b, n, at, _, bits)) => {
                self.discard_image_resume();
                if self.verbose { eprintln!("relax cache: startup image of {} slots kept from the try that gave way ({} of them replaced since)", n, self.replaced_in(&bits, at)); }
                (Some((b, n, bits)), at)
            }
            None if self.mode == Mode::Verify => (None, self.replaced.len()),
            None => {
                let t = std::time::Instant::now();
                let built = self.build_image(u, &image_ids, stop);
                if self.verbose {
                    eprintln!("relax cache: startup image of {} slots {} in {:.1} ms", image_ids.len(), if built.is_ok() { "built" } else { "gave way" }, t.elapsed().as_secs_f64() * 1e3);
                }
                match built { Err(()) => return false, Ok(image_and_at) => image_and_at }
            }
        };
        // at exit no key can be made any more (slot_key): slots no lookup or record keyed this
        // run fall out of the image. A rewrite then (O2/O3 code replaced startup code since the
        // mid-run write) must not replace the loaded image with one covering fewer slots: the
        // next start would prelink a fraction of it (Calculator: 16,000 -> 2 slots)
        let n_img = img.as_ref().map_or(0, |i| i.1 as usize);
        let mut e = E::default();
        let mut written: HashSet<u128> = HashSet::with_capacity(list.len());
        let mut gone: Vec<u128> = Vec::new();
        let made = 'steps: {
        crate::run::yield_section("manifest tail");
        if stop() { break 'steps false; }
        let live_slots = self.image_slots.saturating_sub(self.image_stale);
        if crate::preempt::is_stopped() && live_slots > 0 && n_img * 50 < live_slots * 49 {
            if self.verbose {
                eprintln!("relax cache: startup manifest kept: at exit the image would cover {} of the {} slots the loaded one has", n_img, self.image_slots);
            }
            self.manifest_done = true; self.manifest_len = order.len();
            self.discard_image_resume();
            self.refresh_claim = None;
            return true;
        }
        // the entry first (the yield checks: nothing is queued before the last of them)
        crate::run::yield_section("manifest entry");
        // (its whole size at once, as build_image's: the image copied below would grow it in steps
        // that each move all of it between two yield checks)
        e.0.reserve(img.as_ref().map_or(0, |i| i.0.len()) + list.iter().map(|(b, _)| b.len() + 20).sum::<usize>() + 16);
        e.u32(ENTRY_VERSION);
        e.u32(list.len() as u32);
        e.u32(before_present as u32);
        for (i, (b, entry)) in list.iter().enumerate() {
            if i % 1024 == 1023 && stop() { break 'steps false; }
            e.bytes(b);
            e.u128(*entry);
        }
        if let Some((img, _, _)) = &img {
            e.u32(IMAGE_MAGIC);
            for part in img.chunks(1 << 20) {
                e.0.extend_from_slice(part);
                if stop() { break 'steps false; }
            }
        }
        // the code entries this manifest supersedes: a slot of the loaded manifest whose key
        // changed (an edit reached what its code is made from) left its old entry behind under a
        // key nothing names any more (code stores are named by the crate's view, which an edit
        // keeps). Removed with this manifest's write, its bytes are dead space: the store
        // rewrite drops them once they outgrow a quarter of the live ones (store.rs append).
        crate::run::yield_section("manifest superseded");
        for (i, (b, _)) in list.iter().enumerate() {
            if i % 1024 == 1023 && stop() { break 'steps false; }
            written.insert(identity_hash(b));
        }
        if self.manifest.len() == self.manifest_old_keys.len() {
            let mut old_keys: HashMap<&[u8], u128> = HashMap::with_capacity(self.manifest.len());
            for (i, (b, k)) in self.manifest.iter().zip(&self.manifest_old_keys).enumerate() {
                if i % 1024 == 1023 && stop() { break 'steps false; }
                if *k != 0 { old_keys.insert(b.as_slice(), *k); }
            }
            for (i, (b, k)) in list.iter().enumerate() {
                if i % 1024 == 1023 && stop() { break 'steps false; }
                if let Some(o) = old_keys.get(b.as_slice()).filter(|o| *k != 0 && **o != *k && !self.pending_keys.contains(o)) { gone.push(*o); }
            }
        }
        true
        };
        if !made {
            // the retry takes this image while at most 1% of its slots were replaced since
            if let Some((b, n, bits)) = img { self.image_kept = Some((b, n, built_at, edited, bits)); }
            return false;
        }
        // (past the last yield check: this manifest is the run's)
        self.manifest_done = true; self.manifest_len = order.len();
        self.written_ids = Some(written);
        if let Some((_, _, bits)) = img.filter(|_| n_img > 0) {
            // (as built: what was replaced since counts against it)
            self.image_built = Some((built_at, n_img, bits));
            self.linked_crates.clear();
            self.linked_crates.shrink_to_fit();
        }
        let mut removed = 0;
        for o in gone {
            let Some((p, _)) = self.index_at(o) else { continue };
            let Some(c) = self.code_path.iter().position(|cp| *cp == self.stores[p as usize].path) else { continue };
            self.push_pending(c as u32, NewEntry { key: o, kind: crate::store::KIND_REMOVED, payload: Vec::new() });
            removed += 1;
        }
        if self.verbose && removed != 0 { eprintln!("relax cache: {} code entries superseded by this manifest: removed", removed); }
        self.push_pending(root, NewEntry { key, kind: KIND_MANIFEST, payload: e.0 });
        // the sources the keys above were made from (none after a live edit: this run's
        // fingerprints describe its start, not the edited files)
        let mut f = E::default();
        f.u128(if crate::reload::edited_crates().is_empty() { self.sources_fp() } else { 0 });
        self.push_pending(root, NewEntry { key: self.manifest_sources_key(key), kind: KIND_MANIFEST, payload: f.0 });
        self.image_rewrite = false;
        self.discard_image_resume();
        true
    }

    /// Skip the exit build when it cannot cover 98% of the loaded image's live slots. At exit
    /// a slot needs a memoised key or a verified prelink with its crate dependencies. A build
    /// kept or resumed from mid-run could already contain slots outside that bound.
    fn exit_image_bound(&self) -> Option<usize> {
        let live_slots = self.image_slots.saturating_sub(self.image_stale);
        if !crate::preempt::is_stopped() || self.recording_pending || self.image_resume.is_some() || self.image_kept.is_some() || live_slots == 0 {
            return None;
        }
        // (one pass over the memo: a median 18 us for a test child's ~10,000 keys)
        let mut keyed = self.slot_keys.values().filter(|k| k.is_some()).count();
        if !self.linked_crates.is_empty() && self.image_built.is_none() && self.image_needs_refresh() {
            for id in self.linked_crates.keys() {
                if self.linked_key.contains_key(id) && !self.slot_keys.get(id).is_some_and(Option::is_some) {
                    keyed += 1;
                }
            }
        }
        (keyed * 50 < live_slots * 49).then_some(keyed)
    }

    /// The quit's record of the session (on the owner thread): the slots of this run's install
    /// order past the startup manifest the next start loads (the one this run wrote, else the
    /// loaded one's own slots) become its session tail, which the next start's speculative workers
    /// link ahead after its first present, after the manifest's later slots. The manifest and its
    /// image stay as written: rebuilding the image at the quit held the exit for a second and more
    /// (image_refresh_due rebuilds it in the session instead).
    /// `stop` as for record_manifest: yes drops this record (false), a later pass makes it again.
    pub fn record_tail(&mut self, u: &Unit, root: u32, order: &[u32], stop: &dyn Fn() -> bool) -> bool {
        if self.mode == Mode::ReadOnly || self.keys_moved != 0 || !self.layout_edited.is_empty() {
            return true;
        }
        let Some(key) = self.manifest_key(root) else { return true };
        let t0 = std::time::Instant::now();
        let _mem = crate::memstat::tag(crate::memstat::Tag::CacheStore);
        let known = match self.written_ids.take() {
            Some(w) => w,
            None => self.manifest[..self.manifest_main.min(self.manifest.len())].iter().map(|b| identity_hash(b)).collect(),
        };
        crate::run::yield_section("manifest tail keys");
        let mut list: Vec<(Vec<u8>, u128)> = Vec::new();
        let mut gave_way = false;
        for (n, &id) in order.iter().enumerate() {
            if n % 64 == 63 && stop() { gave_way = true; break; }
            let Some(b) = self.slot_bytes(u, id) else { continue };
            if known.contains(&identity_hash(&b)) {
                continue;
            }
            let entry = match self.slot_key(u, id) {
                Some(k) if self.has_index(&k) || self.pending_keys.contains(&k) => k,
                _ => 0,
            };
            list.push((b, entry));
        }
        self.written_ids = Some(known);
        if gave_way || stop() {
            return false;
        }
        let mut e = E::default();
        e.u32(ENTRY_VERSION);
        e.u128(if crate::reload::edited_crates().is_empty() { self.sources_fp() } else { 0 });
        e.u32(list.len() as u32);
        for (b, entry) in &list {
            e.bytes(b);
            e.u128(*entry);
        }
        self.push_pending(root, NewEntry { key: self.manifest_tail_key(key), kind: KIND_MANIFEST, payload: e.0 });
        if self.verbose {
            eprintln!("relax cache: the startup manifest's session tail: {} of the {} slots installed, in {:.1} ms", list.len(), order.len(), t0.elapsed().as_secs_f64() * 1e3);
        }
        true
    }

    /// Rebuild during a manifest write if any loaded slot was re-keyed or over 2% are stale.
    fn image_needs_rebuild(&self) -> bool {
        let (replaced, n) = self.image_replaced();
        if n == 0 { return false; }
        match &self.image_built {
            Some(_) => replaced * 50 > n,
            None => self.image_rekeyed > 0 || (self.image_stale + replaced) * 50 > n,
        }
    }

    /// Request a refresh for changed fingerprints or over 5% stale slots. Once this run
    /// has built an image, only replacements since that build count against it.
    pub fn image_needs_refresh(&self) -> bool {
        if self.mode != Mode::On || self.keys_moved != 0 || !self.layout_edited.is_empty() {
            return false;
        }
        match &self.image_built {
            Some((at, n, bits)) => *n > 0 && self.replaced_in(bits, *at) * 20 > *n,
            None => self.image_slots > 0 && (self.image_rekeyed > 0
                || (self.image_stale + self.replaced_in(self.loaded_bits(), 0)) * 20 > self.image_slots),
        }
    }

    /// The session already wrote its manifest and needs another image.
    pub fn image_refresh_due(&self) -> bool {
        self.manifest_done && self.image_needs_refresh()
    }

    /// The startup image's slots replaced this run, and its slots: this run's image, those
    /// replaced since it was built; else the loaded one, those replaced since its prelink.
    fn image_replaced(&self) -> (usize, usize) {
        match &self.image_built {
            Some((at, n, bits)) => (self.replaced_in(bits, *at), *n),
            None => (self.replaced_in(self.loaded_bits(), 0), self.image_slots),
        }
    }

    /// How many of the slots in `bits` (a bit per slot id) `replaced[from..]` names, each once.
    fn replaced_in(&self, bits: &[u64], from: usize) -> usize {
        let mut seen = vec![0u64; bits.len()];
        let mut n = 0;
        for &id in &self.replaced[from.min(self.replaced.len())..] {
            let (w, b) = ((id / 64) as usize, 1u64 << (id % 64));
            if bits.get(w).is_some_and(|x| x & b != 0) && seen[w] & b == 0 {
                seen[w] |= b;
                n += 1;
            }
        }
        n
    }

    pub fn flush_front_graphs() -> Result<(), String> {
        flush_front_graphs()
    }

    /// (verbose, at the close) The code entries the cache holds after this run: each key's
    /// entry, this run's records over the stored ones, by level, complete or provisional. None:
    /// no code entries.
    fn census(&self) -> Option<String> {
        let mut tiers: KeyMap<u8> = KeyMap::default();
        for (si, st) in self.stores.iter().enumerate() {
            for (e, ix) in st.index.iter().enumerate() {
                if ix.logical_kind() != KIND_CODE || self.index_at(ix.key) != Some((si as u32, e as u32)) {
                    continue;
                }
                if let Some(t) = stored_tier(st, e, ix.key) {
                    tiers.insert(ix.key, t);
                }
            }
        }
        tiers.extend(self.rec_tier.iter().map(|(&k, &t)| (k, t)));
        if tiers.is_empty() {
            return None;
        }
        let mut n = [[0u64; 2]; 4];
        for &t in tiers.values() {
            n[tier_level(t) as usize][usize::from(t & TIER_PROVISIONAL != 0)] += 1;
        }
        let provisional: u64 = n.iter().map(|x| x[1]).sum();
        let levels = ["base", "O1", "O2", "O3"].iter().zip(n).map(|(l, x)| format!("{l} {} + {} provisional", x[0], x[1])).collect::<Vec<_>>().join(", ");
        Some(format!("{} code entries ({levels}), {} provisional ({:.2}%)", tiers.len(), provisional, 100.0 * provisional as f64 / tiers.len() as f64))
    }

    pub fn flush(&mut self) -> Result<usize, String> {
        let _claim = self.refresh_claim.take();
        if let Some(c) = self.verbose.then(|| self.census()).flatten() {
            eprintln!("relax cache: census: {c}");
        }
        if self.verbose && self.mode == Mode::Verify {
            let s = &self.stats;
            eprintln!("relax cache: verify: {} identical, {} different ({} with other recorded inputs, {} code from the same inputs, {} only a relocation), {} of another tier, {} provisional (not compared), outside the rule (not compared): {} O2, {} O3; {} purity breaches", s.verify_same, s.verify_diff, s.verify_diff_inputs, s.verify_diff_code, s.verify_diff_reloc, s.verify_other_tier, s.verify_provisional, s.verify_outside[0], s.verify_outside[1], s.purity_breaches);
        }
        if self.mode == Mode::ReadOnly {
            return Ok(0);
        }
        // data entries matter only to code that refers to them: alone (a function that then
        // could not be stored) they are not worth a write
        if !self.pending.iter().any(|e| e.1.kind != KIND_DATA) {
            return Ok(0);
        }
        let pending = std::mem::take(&mut self.pending);
        self.pending_bytes = 0;
        self.pending_keys.clear();
        let n = pending.len();
        // the images the references among `pending` name, written by now
        let marks = front_run::run_marks();
        let late = crate::sip::late_inputs();
        let moved = crate::sip::late_moved();
        pack::ensure_private_dir(&self.dir)?;
        let _io = spill_io_write();
        let ncode = self.code_path.len() as u32;
        for ((c, front), entries) in self.by_store_shared(pending) {
            if self.reads_moved(self.crate_of_store(c), front, &moved) {
                continue;
            }
            // a shared store's batch: written with its ledger merged with the one on disk, under the
            // store's lock (SharedMerge); refused, it goes to the crate's checkout store
            let (c, mut entries) = if !front && c >= ncode {
                let ci = c - ncode;
                let Some((path, _)) = self.store_of(c, false) else { continue };
                let merge = self.shared_merge(ci, &late);
                match crate::store::append_ledgered(&path, entries, LEDGER_KEY, &mut |disk| merge.merge(disk).map(|payload| NewEntry { key: LEDGER_KEY, kind: KIND_LEDGER, payload })) {
                    Ok(None) => continue,
                    Ok(Some(back)) => {
                        self.shared_refused(ci, &back);
                        (ci, back)
                    }
                    Err(e) => return Err(format!("{}: {}", path.display(), e)),
                }
            } else {
                (c, entries)
            };
            // the ledger: the include!/env! inputs as this run saw them -- the crate's own for its
            // front store, its dependency closure's for its code store
            let ledger = if front { None } else { Some(self.code_ledger(c, &late)) };
            let Some((path, stale)) = self.store_of(c, front) else { continue };
            let stale = std::mem::replace(stale, false);
            let payload = ledger.unwrap_or_else(|| own_ledger(&path, &late));
            entries.insert(0, NewEntry { key: LEDGER_KEY, kind: KIND_LEDGER, payload }.into());
            append_store(&path, entries, stale, &marks)?;
        }
        if let Some(root) = self.dir.parent() {
            prune_root(root);
        }
        if let Some(sh) = self.shared.as_ref() {
            prune_shared(&sh.dir);
        }
        Ok(n)
    }
}

/// Declares KeyKind and its byte map together: `of` names every kind the enum has.
macro_rules! key_kinds {
    ($($(#[$m:meta])* $name:ident = $v:literal,)*) => {
        /// The first byte of a slot identity's bytes (enc_fnkey): the kind of key it is. Its readers
        /// match on this enum without a catch-all, so a new kind does not build until each of
        /// them says what it does with it (the startup image's count stubs missed a new closure
        /// kind once, a twin before: KeyKind::counted).
        #[derive(Clone, Copy, PartialEq, Eq, Debug)]
        #[repr(u8)]
        pub(crate) enum KeyKind { $($(#[$m])* $name = $v,)* }
        impl KeyKind {
            /// The kind a key's first byte names (None: no key's first byte).
            pub(crate) fn of(b: u8) -> Option<KeyKind> {
                match b { $($v => Some(KeyKind::$name),)* _ => None }
            }
        }
    };
}

key_kinds! {
    /// an instance: its def and type args
    Inst = 0,
    /// a closure by its file's identity, its expression and its text (async fn bodies, live
    /// edits' file versions)
    ClosureInFile = 1,
    /// type glue: its kind and type
    Glue = 2,
    /// a shim: its kind, def and type args
    Shim = 3,
    /// an unverified-mode twin: its base's key
    Twin = 4,
    /// a closure by its owner's closure ordinal and its text (closure_ordinal)
    Closure = 5,
    /// a sandboxed twin: its confinement domain's name and its base's key
    Sandbox = 6,
    /// a constant-evaluation twin (ctfe_twin.rs): its base's key
    Ctfe = 7,
}

impl KeyKind {
    /// Slots of this kind count their calls and loops for O3 (jit::counted_key's rule, for the
    /// slots the startup image installs before their identities decode: jit arm_counters).
    pub(crate) fn counted(self) -> bool {
        match self {
            KeyKind::Inst | KeyKind::ClosureInFile | KeyKind::Closure | KeyKind::Twin | KeyKind::Sandbox => true,
            KeyKind::Glue | KeyKind::Shim | KeyKind::Ctfe => false,
        }
    }
}

/// A slot identity's bytes (enc_fnkey) as a 128-bit hash: the manifest_keys index.
fn identity_hash(b: &[u8]) -> u128 {
    let mut h = Sip128::new();
    h.str("identity");
    h.write(b);
    h.finish128()
}

/// Pending entries by the store they go to: (crate, front store) -- front images to the crate's
/// front store, everything else to its code store.
fn by_store(pending: Vec<(u32, NewEntry)>) -> HashMap<(u32, bool), Vec<NewEntry>> {
    let mut by: HashMap<(u32, bool), Vec<NewEntry>> = HashMap::new();
    // Records arrive oldest first; store::append keeps the first entry for a duplicate key.
    // A later O3/retier must win over O1/O2 recorded in the same spill or exit flush.
    for (c, e) in pending.into_iter().rev() {
        let front = matches!(e.kind, KIND_FRONT | KIND_FRONT_REF | KIND_FRONT_CRATE | KIND_LINK_META);
        by.entry((c, front)).or_default().push(e);
    }
    by
}

impl Cache {
    /// Crate `c`'s front or code store file and its stale flag.
    fn store_of(&mut self, c: u32, front: bool) -> Option<(PathBuf, &mut bool)> {
        let n = self.code_path.len();
        if front {
            Some((self.crate_path.get(c as usize)?.clone(), self.stale.get_mut(c as usize)?))
        } else if (c as usize) < n {
            Some((self.code_path.get(c as usize)?.clone(), self.code_stale.get_mut(c as usize)?))
        } else {
            let c = c as usize - n;
            Some((self.shared_path.get(c)?.clone()?, self.shared_stale.get_mut(c)?))
        }
    }

    /// by_store, the batch of a shared store this run no longer writes (its ledger refused an
    /// earlier batch: shared_refused) in the checkout's code store of the crate (same keys).
    fn by_store_shared(&mut self, pending: Vec<(u32, NewEntry)>) -> HashMap<(u32, bool), Vec<NewEntry>> {
        let mut by = by_store(pending);
        let n = self.code_path.len() as u32;
        let shared: Vec<u32> = by.keys().filter(|(c, front)| !front && *c >= n).map(|(c, _)| *c).collect();
        for s in shared {
            let c = s - n;
            if self.shared_stale.get(c as usize) != Some(&true) { continue; }
            let entries = by.remove(&(s, false)).unwrap_or_default();
            self.stats.shared_kept_out += entries.iter().filter(|e| e.kind == KIND_CODE).count() as u64;
            by.entry((c, false)).or_default().extend(entries);
        }
        by
    }

    /// Crate `c`'s shared store refused a batch (`entries`, now the checkout store's): its ledger on
    /// disk names a value this run does not have, or this run's names a file under the checkout.
    /// The run writes no more to it.
    fn shared_refused(&mut self, c: u32, entries: &[NewEntry]) {
        if let Some(stale) = self.shared_stale.get_mut(c as usize) { *stale = true; }
        self.stats.shared_kept_out += entries.iter().filter(|e| e.kind == KIND_CODE).count() as u64;
        if self.verbose {
            eprintln!("relax cache: the shared code store of crate {} refused {} entries: its ledger and this run's late inputs differ", self.crate_names.get(c as usize).map_or("?", |n| n.as_str()), entries.len());
        }
    }

    /// The merge of crate `c`'s shared store ledger (SharedMerge) under this run's late inputs.
    fn shared_merge(&self, c: u32, late: &[(String, u8, String, u128)]) -> SharedMerge {
        let index: HashMap<&str, usize> = self.crate_names.iter().enumerate().map(|(i, n)| (n.as_str(), i)).collect();
        let set = self.crate_closure.get(c as usize);
        let in_scope = |i: usize| set.is_some_and(|set| set.get(i / 64).is_some_and(|w| w >> (i % 64) & 1 == 1));
        let run = late.iter().filter_map(|(cn, k, name, h)| {
            let i = *index.get(cn.as_str())?;
            if !in_scope(i) { return None; }
            Some((ident_hex(*self.crate_ident.get(i)?), *k, name.clone(), *h))
        }).collect();
        SharedMerge {
            run,
            names: self.crate_ident.iter().zip(&self.crate_names).map(|(id, n)| (ident_hex(*id), n.clone())).collect(),
            late: late.iter().map(|(c, k, n, h)| ((c.clone(), *k, n.clone()), *h)).collect(),
            machine: self.machine_dirs.clone(),
            verbose: self.verbose,
        }
    }
}

/// A crate's identity (Cache::crate_ident) as a shared store's ledger names the crate: the same in
/// every checkout over the crate's sources (a multi-version name can hold a unit index).
fn ident_hex(id: u128) -> String {
    format!("{id:032x}")
}

/// The merge of a shared code store's ledger with the one on disk, under the store's lock
/// (store::append_ledgered). The batch is written when every input the disk ledger names for a crate
/// of this program has this run's value, and none of this run's inputs is a file outside the places
/// no checkout owns (another checkout would check it against its own tree). The ledger written is
/// the disk's, verbatim (inputs of crates this program lacks included), plus this run's it lacks.
/// Else nothing is written: the batch goes to the checkout's store (Fable's ledger rule, step 4).
struct SharedMerge {
    /// this run's late inputs of the crate's closure, crates by ident (ident_hex)
    run: Vec<(String, u8, String, u128)>,
    /// ident (ident_hex) -> this program's crate name, every crate of the program
    names: HashMap<String, String>,
    /// this run's late inputs, by (crate name, kind, name)
    late: HashMap<(String, u8, String), u128>,
    /// the places no checkout owns (Anchors::machine_dirs)
    machine: Vec<String>,
    verbose: bool,
}

impl SharedMerge {
    fn merge(&self, disk: Option<&[u8]>) -> Option<Vec<u8>> {
        let say = |why: String| if self.verbose { eprintln!("relax cache: shared store ledger: {why}"); };
        if let Some((_, _, name, _)) = self.run.iter().find(|(_, k, name, _)| crate::sip::late_base(*k) == crate::sip::LATE_FILE
            && !self.machine.iter().any(|m| std::path::Path::new(name).starts_with(m))) {
            say(format!("the included file {name} lies in the checkout"));
            return None;
        }
        let mut all = match disk {
            Some(b) => decode_ledger(b)?,
            None => Vec::new(),
        };
        for (c, k, name, h) in &all {
            let Some(cname) = self.names.get(c) else { continue };
            let now = self.late.get(&(cname.clone(), *k, name.clone())).copied().unwrap_or_else(|| late_now(cname, *k, name));
            if now != *h {
                say(format!("crate {cname}: `{name}` differs from the stored value"));
                return None;
            }
        }
        let have: HashSet<(String, u8, String)> = all.iter().map(|(c, k, n, _)| (c.clone(), *k, n.clone())).collect();
        all.extend(self.run.iter().filter(|(c, k, n, _)| !have.contains(&(c.clone(), *k, n.clone()))).cloned());
        all.sort();
        let mut sites = match disk {
            Some(b) => ledger_include_sites(b)?,
            None => Vec::new(),
        };
        sites.extend(crate::builtins::recorded_include_sites());
        Some(encode_ledger_sites(all.iter(), sites))
    }
}

/// A spill's batch for a shared code store (Cache::spill_take): written under the store's lock with
/// `merge`; refused, to `fallback` (the crate's checkout store) under `fallback_ledger`.
struct SharedSpill {
    path: PathBuf,
    entries: Vec<NewEntry>,
    merge: SharedMerge,
    fallback: PathBuf,
    fallback_ledger: Vec<u8>,
}

/// Every spelling of a checkout's folders (Anchors::checkout_dirs: the workspace, the run dir) a
/// data object could hold: as given and symlink-resolved, with either separator and as a Windows
/// extended path, in UTF-8 and UTF-16LE, matched without ASCII case (the file systems of macOS and
/// Windows ignore it), and Relax's anchored form (`\0ws\0`, `\0run\0`). Code keyed by no checkout
/// (code_key_bytes) holds none of them (data_entry).
#[derive(Default)]
pub(crate) struct CheckoutText {
    /// the spellings, ASCII-lowercased, sorted (those of one first byte in a row)
    forms: Vec<Vec<u8>>,
    /// the first bytes of `forms`, a bit each
    first: [u64; 4],
    /// the spellings of the shared roots (Anchors::shared_roots, spelled as `forms`): a spelling
    /// of the checkout found wholly inside one of them is part of that root's path, not the
    /// checkout's (a non-ASCII root has none: what it holds counts)
    roots: Vec<Vec<u8>>,
}

/// A folder's spellings as a data object could hold it: as written and with its links resolved,
/// with either separator and in the `\\?\` form, ASCII-lowercased, in UTF-8 and UTF-16. None:
/// a folder with non-ASCII characters (its NFC and NFD spellings differ byte by byte).
fn dir_spellings(dir: &str) -> Option<Vec<Vec<u8>>> {
    let canon = resolved_spelling(dir);
    if !dir.is_ascii() || !canon.is_ascii() {
        return None;
    }
    let mut texts = vec![dir.to_string(), canon];
    for t in texts.clone() {
        texts.push(t.replace('/', "\\"));
        texts.push(t.replace('\\', "/"));
        texts.push(format!("\\\\?\\{}", t.replace('/', "\\")));
    }
    let mut forms = Vec::new();
    for t in texts {
        let t = t.to_ascii_lowercase();
        forms.push(t.encode_utf16().flat_map(u16::to_le_bytes).collect());
        forms.push(t.into_bytes());
    }
    Some(forms)
}

impl CheckoutText {
    /// None: a folder whose spellings cannot all be listed (non-ASCII: its NFC and NFD spellings
    /// differ byte by byte), where no crate is sealed.
    pub(crate) fn of(anchors: &crate::dirs::Anchors) -> Option<CheckoutText> {
        let mut forms: Vec<Vec<u8>> = vec![b"\0ws\0".to_vec(), b"\0run\0".to_vec()];
        for dir in anchors.checkout_dirs().filter(|d| !d.is_empty()) {
            forms.extend(dir_spellings(dir)?);
        }
        forms.sort();
        forms.dedup();
        let mut first = [0u64; 4];
        for f in &forms {
            first[(f[0] >> 6) as usize] |= 1 << (f[0] & 63);
        }
        let mut roots: Vec<Vec<u8>> = anchors.shared_roots().iter().filter_map(|r| dir_spellings(r)).flatten().collect();
        roots.sort();
        roots.dedup();
        Some(CheckoutText { forms, first, roots })
    }

    /// Whether `bytes` holds one of the spellings, other than wholly inside a shared root's: one
    /// pass, a spelling compared only where a byte starts one (it runs over each data object
    /// sealed code names, once a run). A spelling that continues past the root's (a value made
    /// from the checkout's folder and more text) still counts.
    pub(crate) fn found_in(&self, bytes: &[u8]) -> bool {
        let at = |j: usize, f: &[u8]| bytes[j..].get(..f.len()).is_some_and(|w| w.eq_ignore_ascii_case(f));
        (0..bytes.len()).any(|i| {
            let b = bytes[i].to_ascii_lowercase();
            self.first[(b >> 6) as usize] >> (b & 63) & 1 == 1
                && self.forms[self.forms.partition_point(|f| f[0] < b)..].iter().take_while(|f| f[0] == b).any(|f| {
                    let end = i + f.len();
                    at(i, f) && !self.roots.iter().any(|r| r.len() >= f.len() && (end.saturating_sub(r.len())..=i).any(|j| at(j, r)))
                })
        })
    }
}

/// `dir` with its symbolic links resolved: of its deepest existing folder (a run dir not made
/// yet), the rest appended as written.
fn resolved_spelling(dir: &str) -> String {
    let path = std::path::Path::new(dir);
    for base in path.ancestors() {
        if let Ok(real) = std::fs::canonicalize(base) {
            let rest = path.strip_prefix(base).unwrap_or(std::path::Path::new(""));
            let full = if rest.as_os_str().is_empty() { real } else { real.join(rest) };
            return full.to_string_lossy().into_owned();
        }
    }
    dir.to_string()
}

/// Entries taken out of a running cache (Cache::spill_take), written off the unit.
pub struct Spill {
    dir: PathBuf,
    refresh_claim: Option<std::fs::File>,
    files: Vec<(PathBuf, bool, Vec<NewEntry>)>,
    /// batches of the shared code stores, written after `files`
    shared: Vec<SharedSpill>,
    /// the images their references name, written by the time they were taken
    marks: front_run::RunMarks,
}

/// store::append for the crate and code stores: the run-store images any reference among
/// `entries` names (written by the time `marks` was taken) are committed first, so another
/// process never finds a reference to an image it cannot read.
fn append_store(path: &std::path::Path, entries: Vec<NewEntry>, stale: bool, marks: &front_run::RunMarks) -> Result<(), String> {
    if entries.iter().any(|e| e.kind == KIND_FRONT_REF) { front_run::commit_marks(marks)?; }
    crate::store::append(path, entries, stale).map_err(|e| format!("{}: {}", path.display(), e))
}

/// The slowest store a spill wrote (diagnostics, verbose): path, ms, entries
static SPILL_SLOWEST: relax_session::sync::Mutex<Option<(PathBuf, f64, usize)>> = relax_session::sync::Mutex::new(None);

fn spill_slowest(path: &std::path::Path, t: std::time::Instant, n: usize) {
    if !crate::run::VERBOSE.load(std::sync::atomic::Ordering::Relaxed) { return; }
    let ms = t.elapsed().as_secs_f64() * 1e3;
    let mut s = SPILL_SLOWEST.lock().unwrap_or_else(|e| e.into_inner());
    // (process state: kept heap)
    if s.as_ref().is_none_or(|x| x.1 < ms) { crate::zone_alloc::kept_with(|| *s = Some((path.to_path_buf(), ms, n))); }
}

/// Spills/flushes exclude all writers. Cold writers share the gate only while holding
/// their store's lock, so independent stores can progress during serial collection.
pub static SPILL_IO: std::sync::RwLock<()> = std::sync::RwLock::new(());

fn spill_io_write() -> std::sync::RwLockWriteGuard<'static, ()> {
    SPILL_IO.write().unwrap_or_else(|e| e.into_inner())
}

fn spill_io_read() -> std::sync::RwLockReadGuard<'static, ()> {
    SPILL_IO.read().unwrap_or_else(|e| e.into_inner())
}

// Weak entries coordinate concurrent compiler worlds without retaining old stores.
static PATHS: relax_session::sync::Mutex<Option<HashMap<PathBuf, std::sync::Weak<relax_session::sync::Mutex<()>>>>> = relax_session::sync::Mutex::new(None);

fn front_store_lock(path: &std::path::Path) -> std::sync::Arc<relax_session::sync::Mutex<()>> {
    let mut paths = PATHS.lock().unwrap_or_else(|e| e.into_inner());
    let paths = paths.get_or_insert_with(HashMap::new);
    paths.retain(|_, lock| lock.strong_count() != 0);
    if let Some(lock) = paths.get(path).and_then(std::sync::Weak::upgrade) { return lock; }
    let lock = std::sync::Arc::new(relax_session::sync::Mutex::new(()));
    paths.insert(path.to_owned(), std::sync::Arc::downgrade(&lock));
    lock
}

impl Spill {
    pub fn write(self) -> Result<usize, String> {
        let t = std::time::Instant::now();
        let _g = spill_io_write();
        let gate = t.elapsed();
        let late = crate::sip::late_inputs();
        let (files, shared) = (self.files.len(), self.shared.len());
        let r = self.write_locked(&_g, &late);
        if crate::run::VERBOSE.load(std::sync::atomic::Ordering::Relaxed) {
            let (slow, slow_ms, slow_n) = crate::zone_alloc::kept_with(|| SPILL_SLOWEST.lock().unwrap_or_else(|e| e.into_inner()).take()).unwrap_or_default();
            eprintln!("relax cache: spill write: the gate in {:.1} ms, {} stores and {} shared batches written in {:.1} ms (slowest {} of {} entries, {:.1} ms)", gate.as_secs_f64() * 1e3, files, shared, (t.elapsed() - gate).as_secs_f64() * 1e3, slow.display(), slow_n, slow_ms);
        }
        r
    }

    /// The caller holds SPILL_IO exclusively, or shared plus the cold store's lock.
    fn write_locked(self, _guard: &impl std::ops::Deref<Target = ()>, late: &[(String, u8, String, u128)]) -> Result<usize, String> {
        let _claim = self.refresh_claim;
        pack::ensure_private_dir(&self.dir)?;
        let mut n = 0;
        for (path, stale, mut entries) in self.files {
            let code: Vec<u128> = entries.iter().filter(|e| e.kind == KIND_CODE || e.kind == KIND_DATA).map(|e| e.key).collect();
            // a code store's spill carries its closure ledger (spill_take); a front store gets its own
            if entries.first().is_some_and(|e| e.kind == KIND_LEDGER) {
                n += entries.len() - 1;
            } else {
                n += entries.len();
                entries.insert(0, NewEntry { key: LEDGER_KEY, kind: KIND_LEDGER, payload: own_ledger(&path, late) }.into());
            }
            let (t, n_entries) = (std::time::Instant::now(), entries.len());
            append_store(&path, entries, stale, &self.marks)?;
            spill_slowest(&path, t, n_entries);
            if !code.is_empty() {
                // process state: kept heap
                let mut w = WRITTEN.lock().unwrap_or_else(|e| e.into_inner());
                crate::zone_alloc::kept_with(|| w.push((self.dir.clone(), path.clone(), code.clone())));
            }
        }
        // a shared store's batch with its ledger merged under the store's lock; refused, the
        // checkout store's (the run's later batches try again: the spill does not stop them)
        for SharedSpill { path, entries, merge, fallback, fallback_ledger } in self.shared {
            n += entries.len();
            let code: Vec<u128> = entries.iter().filter(|e| e.kind == KIND_CODE || e.kind == KIND_DATA).map(|e| e.key).collect();
            let (t, n_entries) = (std::time::Instant::now(), entries.len());
            let back = crate::store::append_ledgered(&path, entries, LEDGER_KEY, &mut |disk| merge.merge(disk).map(|payload| NewEntry { key: LEDGER_KEY, kind: KIND_LEDGER, payload }))
                .map_err(|e| format!("{}: {}", path.display(), e))?;
            spill_slowest(&path, t, n_entries);
            let at = match back {
                None => path,
                Some(mut back) => {
                    back.insert(0, NewEntry { key: LEDGER_KEY, kind: KIND_LEDGER, payload: fallback_ledger });
                    append_store(&fallback, back, false, &self.marks)?;
                    fallback
                }
            };
            if !code.is_empty() {
                let mut w = WRITTEN.lock().unwrap_or_else(|e| e.into_inner());
                crate::zone_alloc::kept_with(|| w.push((self.dir.clone(), at.clone(), code.clone())));
            }
        }
        Ok(n)
    }
}

/// Code and data entries this run's spills wrote, by store file (cache dir, store, keys): the
/// owning cache indexes them (`Cache::index_written`) so the startup image is built from every code
/// entry the store has, not only the ones still pending. A cold run's first mid-run write spills
/// its code before the manifest window closes: its image covered 23-392 of ~45k slots, and the
/// first warm run rewrote the whole image (~435 ms on the owner) and started unprelinked.
static WRITTEN: relax_session::sync::Mutex<Vec<(PathBuf, PathBuf, Vec<u128>)>> = relax_session::sync::Mutex::new(Vec::new());

/// The stores of WRITTEN's entries, opened and searched off the owner thread (`open_written`):
/// (cache dir, store path, the store, the keys WRITTEN named in it, (key, entry) of the ones it holds).
static OPENED: relax_session::sync::Mutex<Vec<(PathBuf, PathBuf, std::sync::Arc<Store>, Vec<u128>, Vec<(u128, u32)>)>> = relax_session::sync::Mutex::new(Vec::new());

/// Opens the stores this run's spills wrote to the cache at `dir` (WRITTEN) and finds the
/// entries they wrote, for `Cache::index_written`. On the cache writer, not the owner thread: an
/// open takes the store file's shared lock and reads its index (a mid-run write on a loaded box
/// held the owner 1.5 s here, while program threads' lazy compiles queued behind it). A store
/// opened before is opened again once, for its earlier keys and its new ones.
pub fn open_written(dir: &std::path::Path) {
    crate::zone_alloc::kept_with(|| {
        // (process state, in the kept heap: what stays is another cache's, kept as it was)
        let mut paths: Vec<(PathBuf, Vec<u128>)> = Vec::new();
        {
            let mut w = WRITTEN.lock().unwrap_or_else(|e| e.into_inner());
            let mut i = 0;
            while i < w.len() {
                if w[i].0 == dir {
                    let (_, path, keys) = w.swap_remove(i);
                    match paths.iter_mut().find(|p| p.0 == path) {
                        Some(p) => p.1.extend(keys),
                        None => paths.push((path, keys)),
                    }
                } else {
                    i += 1;
                }
            }
        }
        if paths.is_empty() { return; }
        {
            let mut o = OPENED.lock().unwrap_or_else(|e| e.into_inner());
            let mut i = 0;
            while i < o.len() {
                match paths.iter_mut().find(|p| o[i].0 == dir && p.0 == o[i].1) {
                    Some(p) => { let (_, _, _, keys, _) = o.swap_remove(i); p.1.extend(keys); }
                    None => i += 1,
                }
            }
        }
        for (path, keys) in paths {
            let Some(st) = Store::open(&path) else { continue };
            let want: HashSet<u128> = keys.iter().copied().collect();
            let found: Vec<(u128, u32)> = st.index.iter().enumerate().filter_map(|(e, ix)| { let key = ix.key; want.contains(&key).then_some((key, e as u32)) }).collect();
            OPENED.lock().unwrap_or_else(|e| e.into_inner()).push((dir.to_path_buf(), path, std::sync::Arc::new(st), keys, found));
        }
    });
}

impl Cache {
    /// Indexes the code and data entries this run's spills wrote to this cache's stores, as
    /// `open_written` found them: their entries replace what the index had for their keys, as the
    /// file's own index does. `open`: the stores not opened yet are opened here first (the exit:
    /// nothing waits for the owner thread then), again until no spill is left that landed while
    /// they opened. false: a spill wrote to this cache since the last `open_written` (a mid-run
    /// startup image waits for the next write, which opens it).
    fn index_written(&mut self, open: bool) -> bool {
        loop {
            if open { open_written(&self.dir); }
            let mine: Vec<(std::sync::Arc<Store>, Vec<(u128, u32)>)> = crate::zone_alloc::kept_with(|| {
                let mut o = OPENED.lock().unwrap_or_else(|e| e.into_inner());
                let mut mine = Vec::new();
                let mut i = 0;
                while i < o.len() {
                    if o[i].0 == self.dir {
                        let (_, _, st, _, found) = o.swap_remove(i);
                        mine.push((st, found));
                    } else {
                        i += 1;
                    }
                }
                mine
            });
            for (st, found) in &mine {
                if found.is_empty() { continue; }
                let si = self.stores.len() as u32;
                for &(key, e) in found {
                    self.index.insert(key, (si, e));
                }
                self.add_store(st.clone());
            }
            crate::zone_alloc::kept_with(|| drop(mine));
            let left = WRITTEN.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|w| w.0 == self.dir);
            // at the exit a spill still in flight can land while the stores open: the exit's
            // manifest gave up on it, and the next start ran without one (after a cold run, its
            // first warm slice took 8.36 s against 7.13). The exit has stopped the compiles, so
            // the spills end and these passes with them.
            if !left || !open { return !left; }
        }
    }

    /// The directory of this cache's stores
    pub fn dir(&self) -> &std::path::Path {
        &self.dir
    }
}

/// What a code record is: a first record (O1 / baseline / O3: recorded once, O3 replaces), an O2
/// build (replaces), a verified O1 rebuild (replaces only an entry below O1)
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum RecKind { First, O2, O1Up }

/// A stored tier's order (the tier bytes are not in tier order): baseline < O1 < O2 < O3, and
/// within a level provisional code below complete code (2 * level, + 1 when complete).
const fn tier_rank(t: u8) -> u8 {
    let level = match t & !TIER_PROVISIONAL { TIER_O1 => 1, TIER_O2 => 2, TIER_O3 => 3, _ => 0 };
    2 * level + if t & TIER_PROVISIONAL == 0 { 1 } else { 0 }
}

/// A stored tier's level: baseline 0, O1 1, O2 2, O3 3.
const fn tier_level(t: u8) -> u8 {
    tier_rank(t) / 2
}

/// The rank of complete O1 code (slot_entry_rank).
pub(crate) const RANK_O1: u8 = tier_rank(TIER_O1);

/// A stored record begins with the version and the byte length of its UTF-8 name.
fn stored_tier(store: &Store, i: usize, key: u128) -> Option<u8> {
    if store.index.get(i)?.logical_kind() != KIND_CODE { return None; }
    let head = store.get_prefix_at(i, key, 8)?;
    let mut d = D { b: &head, p: 0 };
    if d.u32()? != ENTRY_VERSION { return None; }
    let end = (d.u32()? as usize).checked_add(9)?;
    payload_tier(&store.get_prefix_at(i, key, end)?)
}

/// A code entry payload's tier byte.
fn payload_tier(p: &[u8]) -> Option<u8> {
    let mut d = D { b: p, p: 0 };
    if d.u32()? != ENTRY_VERSION { return None; }
    d.str()?;
    d.u8()
}

/// Whether a pack's recorded late macro inputs (include!/env! contents) still have the same
/// content: a pack from a run that read different bytes is not used.
fn ledger_current(p: &Store, present: &HashSet<String>, memo: &mut HashMap<(u8, String, String), u128>) -> bool {
    ledger_current_named(p, &|c| present.contains(c).then(|| c.to_string()), memo)
}

/// The content hash a late input has now (crates::late_value_now).
fn late_now(c: &str, k: u8, name: &str) -> u128 {
    crate::sip::late_hash(crate::crates::late_value_now(c, k, name).as_deref())
}

/// A ledger's entries: (crate, kind, name, content hash); None: it does not decode.
fn decode_ledger(payload: &[u8]) -> Option<Vec<(String, u8, String, u128)>> {
    let mut d = D { b: payload, p: 0 };
    let n = d.u32()?;
    let mut v = Vec::with_capacity(n.min(1 << 16) as usize);
    for _ in 0..n {
        v.push((d.str()?.to_string(), d.u8()?, d.str()?.to_string(), d.u128()?));
    }
    Some(v)
}

/// ledger_current, the crate a ledger entry names mapped to this program's crate name by `name_of`
/// (None: not in this program; a shared store's ledger names crates by ident).
fn ledger_current_named(p: &Store, name_of: &dyn Fn(&str) -> Option<String>, memo: &mut HashMap<(u8, String, String), u128>) -> bool {
    let payload = match p.get(LEDGER_KEY) {
        Some((KIND_LEDGER, b)) => b,
        _ => return false,
    };
    let mut d = D { b: &payload, p: 0 };
    let n = match d.u32() {
        Some(n) => n,
        None => return false,
    };
    for _ in 0..n {
        let (c, k, name, h) = match (d.str(), d.u8(), d.str(), d.u128()) {
            (Some(c), Some(k), Some(n), Some(h)) => (c, k, n, h),
            _ => return false,
        };
        let Some(c) = name_of(c) else { continue };
        let c = c.as_str();
        // each input is read once per open, however many packs name it
        let now = *memo.entry((k, c.to_string(), name.to_string())).or_insert_with(|| late_now(c, k, name));
        if now != h {
            if crate::run::VERBOSE.load(std::sync::atomic::Ordering::Relaxed) {
                eprintln!("relax cache: stale code store: crate {c}: late input {} `{name}` changed (stored {h:032x}, now {now:032x})", crate::sip::late_kind_name(k));
            }
            return false;
        }
    }
    true
}

/// Replays a validated pack's `KIND_LEDGER` into `sip` (with the hashes `ledger_current` just
/// verified), so a later write's ledger still lists the inputs this run took from the cache.
fn replay_store_ledger(p: &Store, present: &HashSet<String>, memo: &HashMap<(u8, String, String), u128>) {
    replay_store_ledger_named(p, &|c| present.contains(c).then(|| c.to_string()), memo)
}

/// replay_store_ledger, crates mapped as ledger_current_named maps them. Its include sites
/// restore include ownership when cached code did not expand the calls in this run.
fn replay_store_ledger_named(p: &Store, name_of: &dyn Fn(&str) -> Option<String>, memo: &HashMap<(u8, String, String), u128>) {
    let Some((KIND_LEDGER, payload)) = p.get(LEDGER_KEY) else { return };
    let mut d = D { b: &payload, p: 0 };
    let Some(n) = d.u32() else { return };
    let mut files = HashSet::default();
    for _ in 0..n {
        let (Some(c), Some(k), Some(name), Some(h)) = (d.str(), d.u8(), d.str(), d.u128()) else { return };
        let Some(c) = name_of(c) else { continue };
        let cur = memo.get(&(k, c.clone(), name.to_string())).copied().unwrap_or(h);
        crate::sip::note_late_hash(&c, k, name, cur);
        if crate::sip::late_base(k) == crate::sip::LATE_FILE { files.insert(name.to_string()); }
    }
    if let Some(sites) = ledger_include_sites(&payload) { replay_include_sites(&sites, &files); }
}

/// The include sites after a ledger's late-input rows. Every ledger has them: each store's key
/// names the build that wrote it (front_id, codegen_id::id), so no store of a build without
/// them is read. They are in no key or validation hash.
type IncludeSites = Vec<(String, Vec<(u32, String)>)>;
const INCLUDE_SITES_TAG: &[u8] = b"include-sites\0";

/// The include sites of a ledger (None: a malformed ledger).
fn ledger_include_sites(payload: &[u8]) -> Option<IncludeSites> {
    let mut d = D { b: payload, p: 0 };
    for _ in 0..d.u32()? {
        d.str()?; d.u8()?; d.str()?; d.u128()?;
    }
    crate::crate_image::decode(d.b.get(d.p..)?.strip_prefix(INCLUDE_SITES_TAG)?)
}

/// Replay only sites of validated late files, including when a demand part or a crate's image
/// supplied the parsed items without running include_input. Never infer an includer from a crate.
fn replay_include_sites(sites: &IncludeSites, files: &HashSet<String>) {
    if files.is_empty() { return; }
    for (includer, sites) in sites {
        for (at, path) in sites {
            if files.contains(path) { crate::builtins::note_include_site(includer, *at, path); }
        }
    }
}

/// Store the usual late-input rows and their recorded include sites, outside cache identities.
fn encode_ledger<'a>(inputs: impl Iterator<Item = &'a (String, u8, String, u128)>) -> Vec<u8> {
    encode_ledger_sites(inputs, crate::builtins::recorded_include_sites())
}

/// Encode a late-input ledger with sites from this run and any retained ledger. Only paths in
/// its late-file rows are kept; grouping and sorting make the optional tail deterministic.
fn encode_ledger_sites<'a>(inputs: impl Iterator<Item = &'a (String, u8, String, u128)>, sites: IncludeSites) -> Vec<u8> {
    let inputs: Vec<_> = inputs.collect();
    let files: HashSet<&str> = inputs.iter().filter(|(_, k, _, _)| crate::sip::late_base(*k) == crate::sip::LATE_FILE).map(|(_, _, p, _)| p.as_str()).collect();
    let mut grouped = std::collections::BTreeMap::<String, Vec<(u32, String)>>::new();
    for (includer, sites) in sites {
        for site in sites {
            if files.contains(site.1.as_str()) { grouped.entry(includer.clone()).or_default().push(site); }
        }
    }
    let sites: IncludeSites = grouped.into_iter().map(|(p, mut sites)| { sites.sort(); sites.dedup(); (p, sites) }).collect();
    let mut e = E::default();
    e.u32(inputs.len() as u32);
    for (c, k, name, h) in inputs {
        e.str(c);
        e.u8(*k);
        e.str(name);
        e.u128(*h);
    }
    e.0.extend_from_slice(INCLUDE_SITES_TAG);
    e.0.extend_from_slice(&crate::crate_image::encode(&sites));
    e.0
}

/// A front store's ledger: the late inputs of its own crate (named by the store's file name).
fn own_ledger(path: &std::path::Path, late: &[(String, u8, String, u128)]) -> Vec<u8> {
    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let cname = name.rsplit_once('-').map_or("", |x| x.0);
    encode_ledger(late.iter().filter(|x| x.0 == cname))
}

/// Per crate, the crates it can see through its dependencies, itself included (bitsets).
fn dep_closures(prog: &crate::program::Program, ncr: usize) -> Vec<Vec<u64>> {
    fn visit(c: usize, prog: &crate::program::Program, ncr: usize, out: &mut Vec<Option<Vec<u64>>>) {
        if out[c].is_some() { return; }
        let words = ncr.div_ceil(64);
        // in progress: a cycle (a crate graph has none) ends at the crate itself
        out[c] = Some(vec![0; words]);
        let mut set = vec![0u64; words];
        set[c / 64] |= 1 << (c % 64);
        for &(_, d) in &prog.crates[c].deps {
            let d = d as usize;
            if d >= ncr || d == c { continue; }
            visit(d, prog, ncr, out);
            for (w, x) in set.iter_mut().zip(out[d].as_deref().unwrap_or(&[])) { *w |= *x; }
        }
        out[c] = Some(set);
    }
    let mut out: Vec<Option<Vec<u64>>> = vec![None; ncr];
    for c in 0..ncr { visit(c, prog, ncr, &mut out); }
    out.into_iter().map(Option::unwrap_or_default).collect()
}

/// Per crate: whether no checkout owns its code, so that two checkouts would build the same code
/// from it. Its root and every file of it the program loaded are sources no checkout owns
/// (Anchors::sealed_source: under the cargo home or std's folder, outside the workspace and the
/// run dir), it has no build-script output (a registered OUT_DIR: the run dir's), and so is
/// every crate of its dependency closure (`closure`, dep_closures): a code store's ledger checks
/// the late inputs of the closure, and one of them may be a checkout's file.
fn sealed_crates(prog: &crate::program::Program, ncr: usize, anchors: &crate::dirs::Anchors, closure: &[Vec<u64>]) -> Vec<bool> {
    let mut own: Vec<bool> = (0..ncr).map(|c| {
        let krate = &prog.crates[c];
        let root = prog.mods.get(krate.root_mod as usize).and_then(|m| prog.file_paths.get(m.file as usize));
        root.is_some_and(|p| anchors.sealed_source(p)) && crate::crates::crate_env_registered(prog.syms.str(krate.name), "OUT_DIR").is_none()
    }).collect();
    for (path, &c) in prog.file_paths.iter().zip(&prog.file_crate) {
        if own.get(c as usize) == Some(&true) && !anchors.sealed_source(path) {
            own[c as usize] = false;
        }
    }
    (0..ncr).map(|c| closure.get(c).is_some_and(|set| (0..ncr).all(|d| set.get(d / 64).is_none_or(|w| w >> (d % 64) & 1 == 0) || own[d]))).collect()
}

impl Cache {
    /// Whether crate `c`'s store (`front`: its front store, else its code store) has in its ledger
    /// a late input whose hash moved in this run (`moved`: sip::late_moved, a live edit of an
    /// included file). Its entries are not written: those built before the edit read the old
    /// contents and the ledger would name the new, so a run of the restored file found the store
    /// stale, the good entries an earlier run wrote with it, and started cold (cache_warm_const_edit's
    /// include probes, now and then: when a session lived long enough to spill, 11-14).
    fn reads_moved(&self, c: u32, front: bool, moved: &[(String, u8, String)]) -> bool {
        if moved.is_empty() {
            return false;
        }
        let at = |name: &str| self.crate_names.iter().position(|n| n == name);
        let hit = match front {
            true => moved.iter().any(|m| at(&m.0) == Some(c as usize)),
            false => {
                let Some(set) = self.crate_closure.get(c as usize) else { return false };
                moved.iter().any(|m| at(&m.0).is_some_and(|i| set.get(i / 64).is_some_and(|w| w >> (i % 64) & 1 == 1)))
            }
        };
        if hit && self.verbose {
            eprintln!("relax cache: the {} store of crate {} is not written: an included file it reads changed in this run", if front { "front" } else { "code" }, self.crate_names.get(c as usize).map_or("?", |n| n.as_str()));
        }
        hit
    }

    /// Crate `c`'s code store ledger: the late inputs of every crate in its dependency closure.
    fn code_ledger(&self, c: u32, late: &[(String, u8, String, u128)]) -> Vec<u8> {
        let Some(set) = self.crate_closure.get(c as usize) else { return encode_ledger(std::iter::empty()) };
        let index: HashMap<&str, usize> = self.crate_names.iter().enumerate().map(|(i, n)| (n.as_str(), i)).collect();
        encode_ledger(late.iter().filter(|x| {
            index.get(x.0.as_str()).is_some_and(|&i| set.get(i / 64).is_some_and(|w| w >> (i % 64) & 1 == 1))
        }))
    }
}

/// The definitions whose bodies a fn key's code is made from: an instance's definition, and a
/// closure's enclosing fns up to that instance (the closure's own text is in its key: file
/// version and position).
fn key_defs(u: &Unit, key: &FnKey) -> Vec<DefId> {
    let mut out = Vec::new();
    let mut k = key.clone();
    for _ in 0..32 {
        match k {
            FnKey::Inst(d, _) => { out.push(d); break; }
            FnKey::Closure(_, _, parent) | FnKey::Plain(parent) | FnKey::Sandbox(parent) | FnKey::Ctfe(parent) if (parent as usize) < u.fns.len() => k = u.fns[parent as usize].key.clone(),
            _ => break,
        }
    }
    out
}

fn foreign_def_of(u: &Unit, s: Sym) -> Option<DefId> {
    u.syms.foreign_def(s.id)
}

impl Cache {
    /// The canonical declaration of foreign item `d`: the first (smallest DefId; load order is
    /// fixed for a program) foreign item with its link name. A C symbol is often declared in
    /// several extern blocks (`__errno_location`), and which declaration a run met first
    /// depended on compile order -- the entry's encoding with it.
    fn canon_foreign(&mut self, u: &Unit, d: DefId) -> DefId {
        if self.foreign_canon.is_none() {
            let mut m: HashMap<String, DefId> = HashMap::new();
            for i in 0..u.prog.defs.len() {
                let di = DefId(i as u32);
                if matches!(u.prog.def(di).kind, DefKind::ForeignFn | DefKind::ForeignStatic) {
                    m.entry(u.link_name(di)).or_insert(di);
                }
            }
            self.foreign_canon = Some(m);
        }
        let name = u.link_name(d);
        self.foreign_canon.as_ref().and_then(|m| m.get(&name).copied()).unwrap_or(d)
    }
}

/// Cache keys are SipHash-128 outputs (uniform): their low 64 bits are the map hash.
#[derive(Default, Clone, Copy)]
pub struct KeyHasher(u64);

impl std::hash::Hasher for KeyHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, b: &[u8]) {
        for (i, x) in b.iter().take(8).enumerate() {
            self.0 ^= (*x as u64) << (8 * i);
        }
    }
    fn write_u128(&mut self, v: u128) {
        self.0 ^= v as u64;
    }
}

pub type KeyMap<V> = HashMap<u128, V, std::hash::BuildHasherDefault<KeyHasher>>;

pub fn app_store_files(dir: &std::path::Path, krate: &str) -> Vec<PathBuf> {
    let prefix = format!("{krate}-");
    let mut bases: Vec<PathBuf> = crate::store::stores_with_prefix(dir, &prefix).into_iter()
        .filter(|p| p.file_name().is_some_and(|n| n.len() == prefix.len() + 20)).collect();
    for g in crate::store::stores_with_prefix(dir, "front_graph-") {
        let Some(st) = Store::open(&g) else { continue };
        for i in 0..st.index.len() {
            let Some(e) = st.index.get(i).copied() else { continue };
            let (key, kind) = (e.key, e.logical_kind());
            if kind != KIND_FRONT_GRAPH { continue; }
            let Some((_, bytes)) = st.get_at(i, key) else { continue };
            let Some(graph) = crate::crate_image::decode::<crate::crate_image::GraphImage>(&bytes) else { continue };
            let graph = graph.head;
            if graph.crates.iter().any(|((name, _, _), _)| name == krate) {
                bases.push(g.clone());
                bases.push(collected::path(dir, graph.identity));
            }
        }
    }
    bases.sort();
    bases.dedup();
    let mut files = Vec::new();
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let n = e.file_name();
        let Some(n) = n.to_str() else { continue };
        if bases.contains(&dir.join(crate::store::split_gen(n).0)) {
            files.push(dir.join(n));
        }
    }
    files.sort();
    files
}

// Relax keeps a tenth of the store folder's volume free, at most FREE_MAX (prune): room for every
// other program's writes between two runs (swap growth, a few builds). Under it, stores go, least
// recently used first. The rule is relax-session's, where devhub's disk guard reads it too.
use relax_session::store_floor::{free_floor, FREE_MAX, FREE_SHARE};
/// Under the floor, Relax holds back when all it could free is under 1/FUTILE_SHARE of what the
/// volume lacks: other programs' files fill it, and deleting the cache would cost warm starts and
/// leave the volume as short (said once per process).
const FUTILE_SHARE: u64 = 10;

/// The floor's rule, as the messages say it.
fn floor_rule() -> String {
    format!("1/{FREE_SHARE} of it, at most {} GB", FREE_MAX >> 30)
}
/// A store no run used for this long goes (prune): what a cache holds is what its runs used in
/// the last week, not every build and crate version it ever saw. A run uses one again cold.
const UNUSED_FOR: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 3600);
/// A store another Relax build last committed goes once no run used it for this long: a lane's
/// JIT build writes a full set of stores per box it runs on, and none is read once the lane is
/// gone (a build box held 49 builds' stores, 205 GB, all from the last three days, 11-18). A
/// build still in use stamps its own stores (store::mark_live); other builds' reads do not.
const OTHER_UNUSED_FOR: std::time::Duration = std::time::Duration::from_secs(24 * 3600);
/// Maximum number of inactive *other* Relax builds retained for up to `OTHER_UNUSED_FOR` (e.g., an
/// A/B benchmark pair or a recently stopped app from an earlier binary). Older inactive builds
/// beyond this count whose newest store is older than `UNNAMED_KEPT` are retired promptly so a day
/// of rapid compiler rebuilds does not pile up 30+ GB of dead build caches. Running builds are
/// always protected by their live locks.
const MAX_OTHER_BUILDS: usize = 2;
/// A build script's output folder or a `--allow-c` build's that no root names stays this long
/// after its last use (native.rs, unitgraph.rs prune_build: a run that started meanwhile may be
/// about to name it), as does a store of an older store format (prune: a run of a build from
/// before the change may be using it).
const UNNAMED_KEPT: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// Keeps the cache: first every store's older generations go (store.rs: a rewrite leaves the
/// generation it replaced for readers that still have it open), except one this process
/// itself opened; a delete that fails (open elsewhere, on Windows) is retried by the next
/// start. A store of another store format goes once no run stamped it for UNNAMED_KEPT: no build
/// of this format can read it. Other Relax builds' stores stay for when that build runs again: store names hash the
/// codegen identity (codegen_id.rs), so no other build reads them as its own (a crate's front
/// images are looked for in every store of the crate, which stamps none of another build's), and a
/// box whose lanes run several builds went cold each time one of them pruned (the Windows node
/// lost a stopped app's 109 code stores to a test of another build, 11-04). Whole store files go
/// when no run used them for UNUSED_FOR, another build's after OTHER_UNUSED_FOR (a run stamps the
/// files of its own build it uses: store::mark_live),
/// and, while the volume holding `<root>/cache` has less than its floor free (1/FREE_SHARE of it, at
/// most FREE_MAX), least recently used first until it has -- unless all it could free is under
/// 1/FUTILE_SHARE of the shortfall -- never one a running pass touched (store::running_passes: a
/// `check -p` command's stores stay from its first package to its last), nor one this process
/// opened or wrote, nor one of a build running right now (every running process holds its
/// build's live lock). No size of the cache is a reason: a fixed or run-derived cap evicted what
/// the next pass of the same packages needed (a 317-package check reused nothing, 11-16). What
/// went, and why, is kept in `<root>/cache/evicted.log`; on a volume under its floor the run also
/// says so. A build with no store left loses its sets and its lock file. Only checked store files
/// are ever deleted. Returns (bytes before, after).
/// `--allow-c` build outputs (`<root>/native`) are kept by reachability, not by size: what a
/// slot's last build uses stays (native.rs prune). So are the outputs of the build scripts Relax
/// runs (`<root>/build`): what a script pass's last run used stays (unitgraph.rs prune_build).
pub fn prune_root(root: &std::path::Path) -> (u64, u64) {
    let sizes = prune(root, &crate::store::live(), &crate::store::open_files(), &crate::store::programs(), None);
    let since = std::time::SystemTime::now().checked_sub(UNNAMED_KEPT).unwrap_or(std::time::UNIX_EPOCH);
    let native = crate::native::prune(&root.join("native"), since, false);
    if native > 0 && std::env::var_os("RELAX_CACHE_TRACE").is_some() {
        eprintln!("relax cache: pruned {native} native build director(ies) no root names");
    }
    let build = crate::unitgraph::prune_build(&root.join("build"), since, false);
    if build > 0 && std::env::var_os("RELAX_CACHE_TRACE").is_some() {
        eprintln!("relax cache: pruned {build} build script director(ies) no root names");
    }
    sizes
}

/// Keeps a shared code folder (SharedCode, Target B) by use alone: prune with no programs, so no
/// store sets and no retiring list there (a program's set is named by the program's identity, the
/// same in two checkouts of one app: one checkout's set would retire the stores of the other's
/// views). Replaced generations go; then whole stores no run used for UNUSED_FOR, and while the
/// folder's volume is under its floor the least recently used, never one a running pass touched,
/// one this process uses or one of a running build (its live lock in the folder). An evicted entry
/// is compiled again: a miss, never a failure. Returns (bytes before, after).
pub fn prune_shared(root: &std::path::Path) -> (u64, u64) {
    prune_shared_with(root, &crate::store::live(), &crate::store::open_files(), None)
}

/// prune_shared with this run's stores `live`, the generation files it opened `open` and the
/// bytes to free (None: what the volume's floor asks for).
fn prune_shared_with(root: &std::path::Path, live: &HashSet<PathBuf>, open: &HashSet<PathBuf>, need: Option<u64>) -> (u64, u64) {
    prune(root, live, open, &[], need)
}

/// What the volume holding store folder `dir` lacks of its floor (1/FREE_SHARE of it free, at most
/// FREE_MAX), in bytes, with what it has free and its floor; 0 where the system does not say.
fn below_floor(dir: &std::path::Path) -> (u64, u64, u64) {
    match crate::dirs::volume_space(dir) {
        Some((free, size)) => {
            let floor = free_floor(size);
            (floor.saturating_sub(free), free, floor)
        }
        None => (0, 0, 0),
    }
}

/// At exit: every store's replaced generations go, including the ones this process itself
/// read (it is ending; on Windows a mapped file cannot be deleted and stays for the next
/// start's prune). Without this the generation a run's write replaced would stay on disk until
/// the next start (a whole copy of each rewritten store). `dir`: the cache folder.
pub fn retire_replaced_generations(dir: &std::path::Path) {
    retire_replaced_generations_except(dir, None);
}

/// Like `retire_replaced_generations`, but keeps generation files this running process itself still
/// has mapped (`open_files`): safe to call mid-run after a spill so long-running sessions do not
/// accumulate 1+ GB of superseded `.rcs.<g>` generations.
pub fn retire_replaced_unused(dir: &std::path::Path) {
    let open = crate::store::open_files();
    retire_replaced_generations_except(dir, Some(&open));
}

fn retire_replaced_generations_except(dir: &std::path::Path, keep_open: Option<&HashSet<PathBuf>>) {
    let names: Vec<String> = std::fs::read_dir(dir).into_iter().flatten().flatten()
        .filter_map(|e| e.file_name().into_string().ok()).filter(|n| crate::store::name_ours(n)).collect();
    let mut newest: HashMap<String, u32> = HashMap::new();
    for n in &names {
        let (base, g) = crate::store::split_gen(n);
        let e = newest.entry(base.to_string()).or_insert(0);
        *e = (*e).max(g);
    }
    for n in &names {
        let (base, g) = crate::store::split_gen(n);
        if g < newest[base] {
            let p = dir.join(n);
            if keep_open.is_some_and(|open| open.contains(&p)) { continue; }
            crate::store::delete_checked(&p);
        }
    }
}

/// retire_replaced_generations in the folders of the stores this process opened or wrote.
pub fn retire_replaced_in_use() {
    let dirs: HashSet<PathBuf> = crate::store::live().iter().filter_map(|p| p.parent().map(|d| d.to_path_buf())).collect();
    for d in dirs { retire_replaced_generations(&d); }
}

/// Mid-run generation cleanup across all folders this process writes stores to.
pub fn retire_replaced_unused_in_use() {
    let dirs: HashSet<PathBuf> = crate::store::live().iter().filter_map(|p| p.parent().map(|d| d.to_path_buf())).collect();
    for d in dirs { retire_replaced_unused(&d); }
}

/// prune_root with this run's stores `live` (generation 0 paths), the generation files it opened
/// `open`, and the bytes to free (None: what the volume's floor asks for, below_floor).
fn prune(root: &std::path::Path, live: &HashSet<PathBuf>, open: &HashSet<PathBuf>, programs: &[(u64, std::collections::BTreeMap<String, String>)], need: Option<u64>) -> (u64, u64) {
    let mut before = 0u64;
    let dir = root.join("cache");
    let mut files: Vec<(std::time::SystemTime, PathBuf, u64)> = match std::fs::read_dir(&dir) {
        Ok(rd) => rd
            .filter_map(|e| e.ok())
            .filter_map(|e| {
                let n = e.file_name().to_string_lossy().to_string();
                let p = dir.join(&n);
                let m = std::fs::symlink_metadata(&p).ok()?;
                if !crate::store::name_ours(&n) || !m.file_type().is_file() {
                    return None;
                }
                Some((m.modified().unwrap_or(std::time::UNIX_EPOCH), p, m.len()))
            })
            .collect(),
        Err(_) => Vec::new(),
    };
    let mut newest: HashMap<PathBuf, u32> = HashMap::new();
    for f in &files {
        let g = crate::store::split_gen(&f.1.file_name().unwrap_or_default().to_string_lossy()).1;
        let e = newest.entry(crate::store::base_path(&f.1)).or_insert(0);
        *e = (*e).max(g);
    }
    before += files.iter().map(|f| f.2).sum::<u64>();
    files.retain(|f| {
        let base = crate::store::base_path(&f.1);
        let g = crate::store::split_gen(&f.1.file_name().unwrap_or_default().to_string_lossy()).1;
        let stale = g < newest[&base] && !open.contains(&f.1);
        !(stale && crate::store::delete_checked(&f.1))
    });
    // whose stores these are (a store being written right now, or unreadable, has no build here);
    // what a running build uses stays (the live lock)
    let me = crate::store::this_build();
    let builds: HashMap<PathBuf, Option<u64>> = files.iter().map(|f| (f.1.clone(), crate::store::build_of(&f.1))).collect();
    let sets = dir.join("sets");
    let mut runs: HashMap<u64, bool> = HashMap::new();
    let running: HashSet<PathBuf> = files.iter()
        .filter(|f| builds[&f.1].is_some_and(|b| b != me && *runs.entry(b).or_insert_with(|| crate::store::build_runs(&dir, b))))
        .map(|f| f.1.clone())
        .collect();
    let now = std::time::SystemTime::now();
    // the stores running passes touched (their records, read once a store could go); the records
    // of passes that ended go now
    let passes = crate::store::running_passes(&dir);
    let pass_names: std::cell::OnceCell<HashSet<String>> = std::cell::OnceCell::new();
    let in_pass = |n: &str| pass_names.get_or_init(|| crate::store::pass_lists(&passes)).contains(n);
    // this build's replaced crate stores (store sets, write_sets): one a program's set named and
    // its current set no longer names goes once no set or demand part names it and no running
    // pass uses it (until then it stays on the retiring list)
    let name = |p: &PathBuf| crate::store::base_path(p).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    // stores of another store format: no build of this format reads them (store.rs Header::parse),
    // only a build from before the format changed, whose runs stamp what they use. One no run
    // stamped for UNNAMED_KEPT goes, a run store too: kept by use for UNUSED_FOR, as other builds'
    // stores are, they outweighed the stores of every build since the change. (A store of
    // this format names its build, so only a store with none is read for its format.)
    let mut outdated: Vec<String> = Vec::new();
    files.retain(|(t, p, len)| {
        let age = now.duration_since(*t).unwrap_or_default();
        let gone = builds[p].is_none() && age >= UNNAMED_KEPT && crate::store::format_of(p).is_some_and(|f| f != crate::store::FORMAT)
            && !live.contains(&crate::store::base_path(p)) && !open.contains(p) && !in_pass(&name(p)) && crate::store::delete_checked(p);
        if gone { outdated.push(format!("{} {} MB, last used {} h ago: an older store format", name(p), len >> 20, age.as_secs() / 3600)); }
        !gone
    });
    if !outdated.is_empty() {
        note_evicted(&dir, &outdated);
        crate::progress::log(&format!("relax cache: {} store(s) of an older store format went ({}/evicted.log)", outdated.len(), dir.display()));
    }
    let keep = |f: &(std::time::SystemTime, PathBuf, u64)| builds.get(&f.1).copied().flatten() != Some(me)
        || live.contains(&crate::store::base_path(&f.1)) || open.contains(&f.1) || in_pass(&name(&f.1));
    let (named, retiring) = write_sets(&sets, me, programs);
    let mut part_named: HashSet<String> = HashSet::new();
    // the front stores demand parts take images from (each graph store lists them); a graph
    // store that cannot be read right now (being written) may name any of them
    let mine = |f: &(std::time::SystemTime, PathBuf, u64)| builds.get(&f.1).copied().flatten() == Some(me);
    // (and the stores a collected image's files are in: each collected store lists them)
    let parts_known = files.iter().filter(|f| mine(f) && matches!(family(&name(&f.1)), "front_graph" | "collected_graph")).all(|f| match crate::store::peek(&f.1, KIND_DEMAND_STORES) {
        Some(lists) => {
            part_named.extend(lists.iter().flat_map(|b| String::from_utf8_lossy(b).lines().map(str::to_string).collect::<Vec<_>>()));
            true
        }
        None => false,
    });
    if parts_known {
        files.retain(|f| {
            let n = name(&f.1);
            !(retiring.contains(&n) && !named.contains(&n) && !part_named.contains(&n) && !keep(f) && crate::store::delete_checked(&f.1))
        });
    }
    // what stays retiring: still on disk (in use or stamped recently now) and named by no set
    if !retiring.is_empty() || retiring_path(&sets, me).exists() {
        let left: std::collections::BTreeSet<String> = files.iter().map(|f| name(&f.1)).filter(|n| retiring.contains(n) && !named.contains(n)).collect();
        let text: String = left.iter().map(|n| format!("{n}\n")).collect();
        // (unchanged: not renamed over again)
        if std::fs::read_to_string(retiring_path(&sets, me)).ok().as_deref() != Some(text.as_str()) {
            let _ = pack::write_atomic_with(&sets, &format!("{me:016x}.retiring"), |f| std::io::Write::write_all(f, text.as_bytes()));
        }
    }
    // A surviving crate store of any build can refer to an older run. A writer may hold an
    // uncommitted tail between appends, including a sibling process of this same build.
    let current_runs = std::cell::OnceCell::new();
    let protected = |p: &PathBuf, n: &str| live.contains(&crate::store::base_path(p)) || open.contains(p) || running.contains(p) || in_pass(n);
    let run_build_idle = |p: &PathBuf| match builds[p] {
        Some(0) | None => false,
        Some(b) if b == me => !*current_runs.get_or_init(|| crate::store::other_process_of_this_build_runs(&dir)),
        Some(_) => !running.contains(p),
    };
    let idle_run = |f: &(std::time::SystemTime, PathBuf, u64)| {
        let n = name(&f.1);
        family(&n) == RUN_STORE_FAMILY && run_build_idle(&f.1) && !protected(&f.1, &n)
    };
    // Even while a sibling process of this build stays running (e.g. a long-lived app), an
    // unreferenced `front_run` of this build older than `UNNAMED_KEPT` and listed by no running
    // pass cannot belong to a live writer (`RunStore::create_at` registers in `passes/` before
    // creating the file) and can be reclaimed safely under the file lock (`delete_checked`).
    let aged_mine_run = |f: &(std::time::SystemTime, PathBuf, u64)| {
        let n = name(&f.1);
        family(&n) == RUN_STORE_FAMILY && builds[&f.1] == Some(me) && !run_build_idle(&f.1)
            && now.duration_since(f.0).unwrap_or_default() >= UNNAMED_KEPT && !protected(&f.1, &n)
    };
    // Keep references grouped by owner. An age or pressure eviction below can remove the
    // last owner of a run, or the only unreadable store, after the first sweep made room.
    type RunOwners = HashMap<PathBuf, Option<HashSet<String>>>;
    fn referenced_runs(owners: &RunOwners) -> Option<HashSet<&str>> {
        let mut referenced = HashSet::new();
        for names in owners.values() {
            referenced.extend(names.as_ref()?.iter().map(String::as_str));
        }
        Some(referenced)
    }
    let mut owners = RunOwners::new();
    if files.iter().any(|f| idle_run(f) || aged_mine_run(f)) {
        for (_, p, _) in files.iter().filter(|f| family(&name(&f.1)) != RUN_STORE_FAMILY) {
            let names: Option<HashSet<String>> = crate::store::peek(p, KIND_FRONT_REF).map(|refs| refs.iter()
                .filter_map(|entry| front_run::decode_ref(entry).map(|(n, _)| n.to_owned())).collect());
            if names.as_ref().is_none_or(|v| !v.is_empty()) {
                owners.insert(p.clone(), names);
            }
        }
        let referenced = referenced_runs(&owners);
        files.retain_mut(|f| {
            let is_idle = idle_run(f);
            let is_aged_mine = !is_idle && aged_mine_run(f);
            if !is_idle && !is_aged_mine { return true; }
            let n = name(&f.1);
            if referenced.as_ref().is_some_and(|r| !r.contains(n.as_str())) {
                let removed = if is_idle { crate::store::delete_retired_run(&f.1) } else { crate::store::delete_checked(&f.1) };
                if removed { return false; }
            } else if is_idle {
                // Even when a writer prevented the reference scan, nothing published can refer to
                // bytes past a run's committed end. The helper also unlinks a wholly uncommitted run.
                crate::store::trim_uncommitted_tail(&f.1);
            }
            // A writer may have finished, or another prune trimmed the file, since read_dir.
            match f.1.symlink_metadata() {
                Ok(m) => { f.2 = m.len(); true }
                Err(e) => e.kind() != std::io::ErrorKind::NotFound,
            }
        });
    }
    let mut total: u64 = files.iter().map(|f| f.2).sum();
    // Inactive other builds beyond the `MAX_OTHER_BUILDS` most recently used ones (and idle for at
    // least `UNNAMED_KEPT`) are retired promptly instead of waiting 24 h.
    let superseded_builds: HashSet<u64> = {
        let mut by_build: HashMap<u64, std::time::SystemTime> = HashMap::new();
        for (t, p, _) in &files {
            if let Some(b) = builds[p].filter(|&b| b != 0 && b != me) {
                if !running.contains(p) {
                    by_build.entry(b).and_modify(|m| { if *t > *m { *m = *t; } }).or_insert(*t);
                }
            }
        }
        let mut ranked: Vec<(std::time::SystemTime, u64)> = by_build.into_iter().map(|(b, t)| (t, b)).collect();
        ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        ranked.into_iter().skip(MAX_OTHER_BUILDS)
            .filter(|(t, _)| now.duration_since(*t).unwrap_or_default() >= UNNAMED_KEPT)
            .map(|(_, b)| b)
            .collect()
    };
    // whole stores: the ones no run used for UNUSED_FOR, another build's for OTHER_UNUSED_FOR
    // (or superseded beyond MAX_OTHER_BUILDS; run stores go by reference, above), and
    // while the volume lacks room the least recently used -- never one in use
    let (lack, free, floor) = match need {
        Some(n) => (n, 0, 0),
        None => below_floor(&dir),
    };
    // under the floor: what this rule could free at most (every store not in use). Far below what
    // the volume lacks, it frees nothing: the cache is not what fills the volume
    let futile = need.is_none() && lack > 0 && {
        let evictable: u64 = files.iter()
            .filter(|(_, p, _)| {
                let n = name(p);
                !protected(p, &n) && (family(&n) != RUN_STORE_FAMILY || run_build_idle(p))
            })
            .map(|f| f.2).sum();
        let futile = evictable < lack / FUTILE_SHARE;
        static HELD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if futile && !HELD.swap(true, std::sync::atomic::Ordering::Relaxed) {
            crate::progress::say(&format!("relax cache: the volume holding {} has {} MB free, under the {} MB ({}) Relax keeps free, but the cache could free only {} MB of the {} MB it lacks: it keeps its stores (other files fill the volume)",
                dir.display(), free >> 20, floor >> 20, floor_rule(), evictable >> 20, lack >> 20));
        }
        futile
    };
    let lack = if futile { 0 } else { lack };
    files.sort();
    let mut evicted: HashSet<&PathBuf> = HashSet::new();
    let mut owner_evicted = false;
    let (mut freed, mut unused, mut pressed) = (0u64, (0usize, 0u64), (0usize, 0u64));
    let mut lines: Vec<String> = Vec::new();
    for (t, p, len) in &files {
        let age = now.duration_since(*t).unwrap_or_default();
        let other = builds.get(p).copied().flatten().is_some_and(|b| b != me);
        let superseded = builds.get(p).copied().flatten().is_some_and(|b| superseded_builds.contains(&b));
        let old = superseded || age >= if other { OTHER_UNUSED_FOR } else { UNUSED_FOR };
        // stamps ascend: once neither rule applies to any build's store, none applies to a later one
        if age < OTHER_UNUSED_FOR && freed >= lack && superseded_builds.is_empty() {
            break;
        }
        let n = name(p);
        let aged = old && family(&n) != RUN_STORE_FAMILY;
        if (!aged && freed >= lack) || protected(p, &n) {
            continue;
        }
        let deleted = if family(&n) == RUN_STORE_FAMILY { crate::store::delete_retired_run(p) } else { crate::store::delete_checked(p) };
        if !deleted {
            continue;
        }
        total -= len;
        freed += len;
        evicted.insert(p);
        owner_evicted |= owners.remove(p).is_some();
        let why = if aged {
            unused.0 += 1;
            unused.1 += len;
            if superseded { format!("another superseded build's, last used {} h ago", age.as_secs() / 3600) }
            else if other { format!("another build's, no run used it for {} h", age.as_secs() / 3600) }
            else { format!("no run used it for {} days", age.as_secs() / 86400) }
        } else {
            pressed.0 += 1;
            pressed.1 += len;
            match need {
                Some(_) => format!("asked to free {lack} bytes"),
                None => format!("the volume has {} MB free, under the {} MB ({}) kept free", free >> 20, floor >> 20, floor_rule()),
            }
        };
        lines.push(format!("{n} {} MB, last used {} h ago: {why}", len >> 20, age.as_secs() / 3600));
    }
    if owner_evicted {
        if let Some(referenced) = referenced_runs(&owners) {
            for f in &files {
                if !evicted.contains(&f.1) && !referenced.contains(name(&f.1).as_str()) {
                    let removed = if idle_run(f) { crate::store::delete_retired_run(&f.1) }
                        else if aged_mine_run(f) { crate::store::delete_checked(&f.1) }
                        else { false };
                    if removed {
                        total -= f.2;
                        freed += f.2;
                        evicted.insert(&f.1);
                    }
                }
            }
        }
    }
    if !lines.is_empty() {
        note_evicted(&dir, &lines);
        let what = |(n, b): (usize, u64)| format!("{n} store(s), {} MB", b >> 20);
        if unused.0 > 0 {
            crate::progress::log(&format!("relax cache: {} no run used for {} days (another build's: {} h) went ({}/evicted.log)", what(unused), UNUSED_FOR.as_secs() / 86400, OTHER_UNUSED_FOR.as_secs() / 3600, dir.display()));
        }
        if pressed.0 > 0 {
            // a person may want to make room: said, not only logged
            crate::progress::say(&format!("relax cache: the volume holding {} has {} MB free, under the {} MB ({}) Relax keeps free: {} went, least recently used first (evicted.log there)",
                dir.display(), free >> 20, floor >> 20, floor_rule(), what(pressed)));
        }
        if std::env::var_os("RELAX_CACHE_TRACE").is_some() {
            for l in &lines {
                eprintln!("relax cache: evicted {l}");
            }
        }
    }
    static SHORT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if need.is_none() && freed < lack && !SHORT.swap(true, std::sync::atomic::Ordering::Relaxed) {
        // what is left is in use: the run goes on, its writes may fail (a miss, never a failure)
        crate::progress::say(&format!("relax cache: the volume holding {} has {} MB free, under the {} MB ({}) Relax keeps free; the {} MB left in the cache is in use",
            dir.display(), (free + freed) >> 20, floor >> 20, floor_rule(), total >> 20));
    }
    // a build prune took the last store of (or that left only its lock file)
    let holding: HashSet<u64> = files.iter().filter(|f| !evicted.contains(&f.1)).filter_map(|f| builds[&f.1]).collect();
    for b in crate::store::lock_builds(&dir) {
        if b != me && !holding.contains(&b) {
            crate::store::retire_build(&dir, b, || {
                for n in set_files(&sets, b) {
                    let _ = std::fs::remove_file(sets.join(n));
                }
                let _ = std::fs::remove_file(retiring_path(&sets, b));
            });
        }
    }
    (before, total)
}

/// Appends what prune evicted (`lines`) to `<dir>/evicted.log`, each line with the time (UTC),
/// this process and its pass (one write: two processes' lines do not interleave). Past
/// EVICTED_LOG_MAX bytes the log keeps its newer half.
fn note_evicted(dir: &std::path::Path, lines: &[String]) {
    const EVICTED_LOG_MAX: u64 = 1 << 20;
    let path = dir.join("evicted.log");
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let head = format!("{} pid {} pass {}:", utc_text(secs), std::process::id(), crate::store::pass_token());
    let text: String = lines.iter().map(|l| format!("{head} {l}\n")).collect();
    let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) else { return };
    let _ = std::io::Write::write_all(&mut f, text.as_bytes());
    if f.metadata().map_or(0, |m| m.len()) > EVICTED_LOG_MAX {
        let old = std::fs::read_to_string(&path).unwrap_or_default();
        let half = old.len() / 2;
        let from = old[half..].find('\n').map_or(old.len(), |i| half + i + 1);
        let _ = pack::write_atomic_with(dir, "evicted.log", |f| std::io::Write::write_all(f, old[from..].as_bytes()));
    }
}

/// `secs` after the Unix epoch as `YYYY-MM-DDTHH:MM:SSZ` (the civil calendar from days).
fn utc_text(secs: u64) -> String {
    let (days, rem) = ((secs / 86400) as i64, secs % 86400);
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem / 60 % 60, rem % 60)
}

/// The run stores' family (front_run.rs): file images, kept while a store refers to them.
const RUN_STORE_FAMILY: &str = "front_run";

/// A store name's family: the crate (or `front_graph`, `collected_graph`, `front_run`, ...)
/// before its 16 hex.
fn family(name: &str) -> &str {
    name.rsplit_once('-').map_or(name, |x| x.0)
}

/// The set files of build `build` in `sets` (`<build hex>-<program hex>`).
fn set_files(sets: &std::path::Path, build: u64) -> Vec<String> {
    let prefix = format!("{build:016x}-");
    std::fs::read_dir(sets).into_iter().flatten().flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.len() == 33 && n.starts_with(&prefix) && n.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'))
        .collect()
}

/// A root can keep an eager check, a demand-planned run and multiple Cargo
/// feature selections warm. Edits replace stores within the same selection.
fn program_store_set(root: u128, parse: u128, lazy_auto: bool, mut features: Vec<(u128, &str)>) -> u64 {
    let mut h = Sip128::new();
    h.str("program-store-set");
    h.u128(root);
    h.u128(parse);
    h.u8(lazy_auto as u8);
    features.sort_unstable();
    features.dedup();
    for (krate, feature) in features {
        h.u128(krate);
        h.str(feature);
    }
    h.finish128() as u64
}

/// Store sets: each program this process runs (`programs`, store::note_program) names the
/// stores it uses, one per role (a crate's front store, its code store, the program's graph
/// stores), in `<cache>/sets/<build>-<program>` (`role name` lines). A store the previous
/// run's set named and the program's set no longer names was replaced (a crate or the graph
/// changed): it joins `<cache>/sets/<build>.retiring`
/// until it can go (prune; a retained demand part still naming an old front store keeps it,
/// KIND_DEMAND_STORES). Returns every store name the build's sets hold now, and the retiring list.
fn write_sets(sets: &std::path::Path, build: u64, programs: &[(u64, std::collections::BTreeMap<String, String>)]) -> (HashSet<String>, HashSet<String>) {
    let mut retiring: HashSet<String> = std::fs::read_to_string(retiring_path(sets, build)).unwrap_or_default()
        .lines().filter(|n| crate::store::name_ours(n)).map(str::to_string).collect();
    if !programs.is_empty() && pack::ensure_private_dir(sets).is_ok() {
        for (prog, roles) in programs {
            let file = format!("{build:016x}-{prog:016x}");
            let prev = std::fs::read_to_string(sets.join(&file)).unwrap_or_default();
            let now: HashSet<&String> = roles.values().collect();
            retiring.extend(prev.lines().filter_map(|l| l.rsplit_once(' ')).filter(|(r, _)| r.starts_with("code ") || r.starts_with("front ") || matches!(*r, "graph" | "collected"))
                .map(|(_, n)| n.to_string()).filter(|n| !now.contains(n) && crate::store::name_ours(n)));
            let text: String = roles.iter().map(|(r, n)| format!("{r} {n}\n")).collect();
            // (unchanged: not renamed over again)
            if text != prev {
                let _ = pack::write_atomic_with(sets, &file, |f| std::io::Write::write_all(f, text.as_bytes()));
            }
        }
    }
    let named = set_files(sets, build).iter()
        .flat_map(|n| std::fs::read_to_string(sets.join(n)).unwrap_or_default().lines().filter_map(|l| l.rsplit_once(' ').map(|x| x.1.to_string())).collect::<Vec<_>>())
        .collect();
    (named, retiring)
}

/// The build's list of replaced code stores not deleted yet (write_sets).
fn retiring_path(sets: &std::path::Path, build: u64) -> PathBuf {
    sets.join(format!("{build:016x}.retiring"))
}

/// Each crate's longest dependency chain (core 0).
fn crate_depths(prog: &crate::program::Program) -> Vec<u32> {
    let n = prog.crates.len();
    let mut d: Vec<Option<u32>> = vec![None; n];
    fn go(prog: &crate::program::Program, c: usize, d: &mut Vec<Option<u32>>, guard: u32) -> u32 {
        if let Some(x) = d[c] {
            return x;
        }
        if guard > 256 {
            return 0;
        }
        d[c] = Some(0);
        let v = prog.crates[c].deps.iter().map(|(_, dc)| go(prog, *dc as usize, d, guard + 1) + 1).max().unwrap_or(0);
        d[c] = Some(v);
        v
    }
    (0..n).map(|c| go(prog, c, &mut d, 0)).collect()
}

fn prim_code(p: crate::program::Prim) -> u8 {
    use crate::program::Prim::*;
    match p {
        I8 => 1,
        I16 => 2,
        I32 => 3,
        I64 => 4,
        I128 => 5,
        Isize => 6,
        U8 => 7,
        U16 => 8,
        U32 => 9,
        U64 => 10,
        U128 => 11,
        Usize => 12,
        F32 => 13,
        F64 => 14,
        _ => 0,
    }
}

fn prim_of(c: u8) -> Option<crate::program::Prim> {
    use crate::program::Prim::*;
    Some(match c {
        1 => I8,
        2 => I16,
        3 => I32,
        4 => I64,
        5 => I128,
        6 => Isize,
        7 => U8,
        8 => U16,
        9 => U32,
        10 => U64,
        11 => U128,
        12 => Usize,
        13 => F32,
        14 => F64,
        _ => return None,
    })
}

/// A definition's key: its parent's key (the crate's identity at the root), name, kind,
/// defining file and, for an item its path does not name (block-scoped, `const _`), its place
/// there (stable::block_place: its fn's key and its ordinal) -- the identity stable::def_ident
/// gives TypeId (memoized in `memo`; parents are in
/// the same crate).
pub(crate) fn def_key_in(prog: &crate::program::Program, tcx: &crate::tcx::Tcx, crate_ident: &[u128], memo: &mut HashMap<DefId, u128>, files: &mut HashMap<u32, u128>, d: DefId) -> u128 {
    if let Some(&k) = memo.get(&d) {
        return k;
    }
    let def = prog.def(d);
    let parent = if def.parent == NO_DEF { crate_ident.get(def.krate as usize).copied().unwrap_or(u128::MAX ^ def.krate as u128) } else { def_key_in(prog, tcx, crate_ident, memo, files, def.parent) };
    let fk = *files.entry(def.file).or_insert_with(|| hash_bytes(crate::dirs::anchored(prog.file_paths.get(def.file as usize).map_or("", |p| p.as_str())).as_bytes()));
    let mut h = Sip128::new();
    h.u128(parent);
    h.str(prog.syms.str(def.name));
    h.u32(def_kind_code(&def.kind));
    h.u128(fk);
    // the item's place only when its path does not name it -- the identity TypeId uses
    // (stable::def_ident): a key and the TypeId folded into its code never disagree
    if crate::stable::ident_has_place(prog, d) {
        let (owner, ord) = crate::stable::block_place(prog, d);
        if let Some(o) = owner {
            h.str("block of");
            h.u128(def_key_in(prog, tcx, crate_ident, memo, files, o));
        }
        h.u32(ord);
    }
    // not def.sub: module / impl indices are global to the program (they differ per app).
    // Impls (derived ones share their type's item) by what they implement for what.
    if def.kind == DefKind::Impl {
        if let Some(t) = tcx.impl_self.get(&d) {
            h.u128(crate::stable::type_hash(&prog, &tcx, *t));
        }
        if let Some(tr) = tcx.impl_trait.get(&d) {
            let mut th = Sip128::new();
            crate::stable::def_ident(&prog, *tr, &mut th);
            h.u128(th.finish128());
        }
        if let Some(args) = tcx.impl_trait_args.get(&d) {
            for t in args {
                h.u128(crate::stable::type_hash(&prog, &tcx, *t));
            }
        }
    }
    let k = h.finish128();
    memo.insert(d, k);
    k
}

/// Stable kind tags shared by code-cache keys and the stored body-fact table's candidate index.
pub(crate) fn def_kind_code(k: &DefKind) -> u32 {
    match k {
        DefKind::Mod => 1,
        DefKind::Fn => 2,
        DefKind::Struct => 3,
        DefKind::Union => 4,
        DefKind::Enum => 5,
        DefKind::Variant => 6,
        DefKind::Const => 7,
        DefKind::Static => 8,
        DefKind::Trait => 9,
        DefKind::Impl => 10,
        DefKind::TypeAlias => 11,
        DefKind::AssocFn => 12,
        DefKind::AssocConst => 13,
        DefKind::AssocTy => 14,
        DefKind::ForeignFn => 15,
        DefKind::ForeignStatic => 16,
        DefKind::ForeignTy => 22,
        DefKind::MacroRules => 17,
        DefKind::AnonConst => 18,
        DefKind::OpaqueTy => 19,
        DefKind::Closure => 20,
        DefKind::Field => 21,
        DefKind::Prim(p) => 100 + prim_code(*p) as u32,
    }
}

/// RELAX_CACHE_TRACE=<file>: one line per lookup (ms since start, hit/miss, thread, crate, slot
/// name, stable name), kept in memory and written at exit (no I/O on the compile path).
static TRACE: relax_session::sync::Mutex<Option<String>> = relax_session::sync::Mutex::new(None);

/// Definitions a crate's map keys between two asks of `stop` (map_crate_defs); few in tests, so a
/// small crate's map is built in steps too.
const DEF_MAP_STEP: usize = if cfg!(test) { 4 } else { 1024 };
/// Definitions the scan that makes the crates' lists takes between two asks of `stop`
/// (map_crate_defs: a list push each, where a map's step makes a key each).
const DEF_SCAN_STEP: usize = if cfg!(test) { 4 } else { 32768 };

pub(crate) fn trace_on() -> bool {
    static T: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *T.get_or_init(|| std::env::var_os("RELAX_CACHE_TRACE").is_some())
}

pub(crate) fn trace_lookup(u: &Unit, id: u32, what: &str) {
    trace_keyed(u, id, what, None)
}

/// trace_lookup with the code key given (a record runs with the cache taken out of the unit).
pub(crate) fn trace_keyed(u: &Unit, id: u32, what: &str, code_key: Option<u128>) {
    if !trace_on() {
        return;
    }
    let krate = match &u.fns[id as usize].key {
        FnKey::Inst(d, _) => u.prog.syms.str(u.prog.crates[u.prog.def(*d).krate as usize].name).to_string(),
        FnKey::Closure(f, _, _) => u.prog.file_crate.get(*f as usize).map_or("-".to_string(), |c| u.prog.syms.str(u.prog.crates[*c as usize].name).to_string()),
        FnKey::Shim(_) | FnKey::Glue(..) | FnKey::Sandbox(_) | FnKey::Plain(_) | FnKey::Ctfe(_) => "-".to_string(),
    };
    let on_main = crate::owner::for_main();
    // the code key and the identity of the fn (its key bytes without interfaces and bodies): the same
    // identity under another key in two runs is a function the cache failed to share
    let (key, ident) = u.cache.as_ref().map_or((0, 0), |c| (c.slot_keys.get(&id).copied().flatten().unwrap_or(0), c.fnkey_bytes.get(&id).and_then(|b| b.as_ref()).map_or(0, |b| identity_hash(b))));
    let key = code_key.unwrap_or(key);
    let line = format!("{:.1}\t{}\t{}\t{}\t{}\t{}\t{:032x}\t{:032x}\n", crate::jit::wall_ns() as f64 / 1e6, what, if on_main { "main" } else { "worker" }, krate, u.fns[id as usize].name, crate::syms::stable_fn_name(u, id), key, ident);
    crate::zone_alloc::kept_with(|| TRACE.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(String::new).push_str(&line));
}

/// Writes RELAX_CACHE_TRACE (at exit).
pub fn write_trace() {
    if let Ok(p) = std::env::var("RELAX_CACHE_TRACE") {
        // ({pid}: one file per process -- a program's build scripts run under the same env)
        let p = p.replace("{pid}", &std::process::id().to_string());
        // (the whole trace each time: the quit write and the exit both write it)
        if let Some(t) = TRACE.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            let _ = std::fs::write(p, t);
        }
    }
}

/// The address of a provided (host-built) crate's entry in this process (SymKind::Provided).
fn provided_value(u: &Unit, name: &str) -> Option<u64> {
    if let Some(key) = name.strip_prefix("static:") {
        return u.provided.iter().find_map(|(_, pc)| pc.shared.get(key).map(|&(addr, _, _)| addr as u64));
    }
    if let Some(key) = name.strip_prefix("shim:") {
        for (_, pc) in &u.provided {
            if let Some(sh) = pc.shims.get(key) {
                return Some(sh.f as usize as u64);
            }
        }
        return None;
    }
    if let Some(c) = name.strip_prefix("last_panic:") {
        return u.provided.iter().find(|(_, pc)| pc.name == c).map(|(_, pc)| pc.last_panic as usize as u64);
    }
    if let Some(path) = name.strip_prefix("drop:") {
        return u.provided_types.iter().find(|(d, _)| u.prog.def_path(**d) == path).map(|(_, a)| *a).filter(|a| *a != 0);
    }
    None
}

impl Cache {
    /// Verify mode: the entry this run would record for slot `id` (fresh code + relocs) against
    /// the cached entry: same declared nounwind inputs, pool-zeroed code and encoded
    /// relocations. Prints the first difference, including changed conservative answers. None
    /// (counted here): the cached code is another tier than the fresh build's (baseline or O1), or
    /// provisional code on either side that was built from other inputs, so the two say nothing
    /// about each other.
    pub fn verify_entry(&mut self, u: &Unit, id: u32, fresh: &[u8], relocs: &[RelocAt]) -> Option<bool> {
        let key = match self.slot_key(u, id) {
            Some(k) => k,
            None => return Some(true),
        };
        let cached = match self.get(key) {
            Some((KIND_CODE, p)) => p.into_owned(),
            _ => return Some(true),
        };
        let rir = u.fns[id as usize].rir.as_ref();
        let base = rir.is_some_and(|r| r.baseline);
        let provisional = base && u.fns[id as usize].unverified.load(std::sync::atomic::Ordering::Relaxed) || rir.is_some_and(|r| !r.pending.is_empty());
        let fresh_tier = (if base { TIER_BASE } else { TIER_O1 }) | (if provisional { TIER_PROVISIONAL } else { 0 });
        if let Some(t) = payload_tier(&cached).filter(|t| *t != fresh_tier) {
            match tier_level(t) {
                l @ 2..=3 => self.stats.verify_outside[l as usize - 2] += 1,
                _ if (t | fresh_tier) & TIER_PROVISIONAL != 0 => self.stats.verify_provisional += 1,
                _ => self.stats.verify_other_tier += 1,
            }
            return None;
        }
        // an entry of a shared store was recorded in the sealed key's namespace (its data objects
        // keyed by the sealed key: data_entry): the fresh encoding is made in the same one
        let shared_crate = self.index_at(key).filter(|&(p, _)| self.is_shared_store(p)).and_then(|(p, _)| {
            let path = &self.stores[p as usize].path;
            self.shared_path.iter().position(|q| q.as_ref() == Some(path))
        });
        let outside = (self.cur_crate, self.cur_sealed, self.cur_shared);
        if let Some(c) = shared_crate {
            (self.cur_crate, self.cur_sealed, self.cur_shared) = (c as u32, true, true);
        }
        let same = self.verify_same_tier(u, id, &cached, fresh, relocs, provisional);
        (self.cur_crate, self.cur_sealed, self.cur_shared) = outside;
        same
    }

    /// Verify mode: where two encodings of a record's build inputs part (encode_inputs): the
    /// level, the pending slots, the inlined slots (the fresh build's that the cached record
    /// lacks, by name, and how many the other way), else the dependency certificate (the nounwind
    /// answers are compared before)
    fn inputs_diff(&mut self, u: &Unit, id: u32, cached: &[u8], fresh: &[u8]) -> String {
        fn slots(d: &mut D<'_>) -> Option<Vec<Vec<u8>>> {
            let n = d.u32()?;
            (0..n).map(|_| d.bytes().map(|b| b.to_vec())).collect()
        }
        let (mut c, mut f) = (D { b: cached, p: 0 }, D { b: fresh, p: 0 });
        let (ct, ft) = (c.u8(), f.u8());
        if ct != ft {
            return format!("level {:?}/{:?}", ct, ft);
        }
        let (Some(cl), Some(fl), Some(cp), Some(fp)) = (slots(&mut c), slots(&mut f), slots(&mut c), slots(&mut f)) else { return "unreadable inputs".into() };
        if cp != fp {
            return format!("pending {}/{}", cp.len(), fp.len());
        }
        if cl == fl {
            let (cn, fnw) = (c.p, f.p);
            return match (skip_nounwind_and_cert(&mut c), skip_nounwind_and_cert(&mut f)) {
                (Some((_, ce)), Some((_, fe))) if cached[cn..ce] != fresh[fnw..fe] => "nounwind answers".into(),
                _ => "dependency certificate".into(),
            };
        }
        let fresh_only: Vec<String> = record_inlined(u, id, &[]).into_iter().filter(|&x| self.slot_bytes(u, x).is_some_and(|b| !cl.contains(&b))).map(|x| crate::syms::stable_fn_name(u, x)).collect();
        format!("inlined {}/{}, fresh only {:?}, cached only {}", cl.len(), fl.len(), fresh_only, cl.iter().filter(|b| !fl.contains(b)).count())
    }

    /// (verify report) how a cached nounwind answer list differs from the fresh build's: the
    /// answers only one side has and those whose value differs, with the callee's state now
    fn nounwind_diff(&mut self, u: &Unit, cached: &[u8], facts: &[(u32, bool)]) -> String {
        let mut d = D { b: cached, p: 0 };
        let Some(n) = d.u32() else { return "unreadable".into() };
        let Some(c) = (0..n).map(|_| Some((d.bytes()?.to_vec(), d.u8()? != 0))).collect::<Option<Vec<_>>>() else { return "unreadable".into() };
        let state = |x: u32| {
            let f = &u.fns[x as usize];
            let unv = if f.unverified.load(std::sync::atomic::Ordering::Relaxed) { " unverified" } else { "" };
            match f.rir.as_ref() {
                None => format!("no rir{unv}"),
                Some(r) => format!("{}{}{}{unv}", if r.baseline { "baseline" } else if r.full { "full" } else { "normal" }, if r.plain_calls { " plain-calls" } else { "" }, if r.pending.is_empty() { "" } else { " provisional" }),
            }
        };
        let mut fresh_only = Vec::new();
        let mut value = Vec::new();
        let mut keys = Vec::new();
        for &(x, v) in facts {
            let Some(k) = self.slot_bytes(u, x) else { continue };
            match c.iter().find(|e| e.0 == k) {
                None => fresh_only.push(format!("{}={} [{}]", crate::syms::stable_fn_name(u, x), v, state(x))),
                Some(e) if e.1 != v => value.push(format!("{}: cached {} fresh {} [{}]", crate::syms::stable_fn_name(u, x), e.1, v, state(x))),
                _ => {}
            }
            keys.push(k);
        }
        let cached_only: Vec<String> = c.iter().filter(|e| !keys.contains(&e.0)).map(|e| format!("{}={}", String::from_utf8_lossy(&e.0).chars().filter(|ch| ch.is_ascii_graphic()).take(60).collect::<String>(), e.1)).collect();
        format!("answers {}/{}; fresh only {:?}; cached only {:?}; value differs {:?}", c.len(), facts.len(), fresh_only, cached_only, value)
    }

    fn verify_same_tier(&mut self, u: &Unit, id: u32, cached: &[u8], fresh: &[u8], relocs: &[RelocAt], provisional: bool) -> Option<bool> {
        let mut d = D { b: cached, p: 0 };
        if d.u32() != Some(ENTRY_VERSION) || d.str().is_none() { return Some(false); }
        let inputs_at = d.p;
        let Some((start, end)) = skip_build_inputs(&mut d) else { return Some(false) };
        let facts = u.fns[id as usize].rir.as_ref().map_or(&[][..], |r| r.nounwind_inputs.as_slice());
        let Some(encoded) = self.nounwind_bytes(u, facts) else { return Some(false) };
        // provisional code (both sides: the tiers are equal) built with other pending slots or
        // nounwind answers: not compared
        let same_nounwind = cached[start..end] == encoded;
        let mut fresh_inputs = E::default();
        let inputs_end = d.p;
        let encodable = self.encode_inputs(u, id, None, RecKind::First, None, false, &mut fresh_inputs).is_some();
        let same_inputs = same_nounwind && encodable && fresh_inputs.0[..] == cached[inputs_at..inputs_end];
        if provisional && !same_inputs {
            self.stats.verify_provisional += 1;
            return None;
        }
        // only the nounwind answers differ (the cached inputs with the fresh answers in their place
        // are the fresh inputs): its own class. Answers that differ beside other inlined or
        // pending slots follow from those (another body asks about other calls): the code
        // comparison below reports the inputs.
        let only_nounwind = !same_nounwind && encodable && fresh_inputs.0[..] == [&cached[inputs_at..start], &encoded[..], &cached[end..inputs_end]].concat()[..];
        if only_nounwind {
            eprintln!("relax cache: VERIFY nounwind inputs differ: {} ({})", crate::syms::stable_fn_name(u, id), self.nounwind_diff(u, &cached[start..end], facts));
            self.stats.verify_diff_inputs += 1;
            return Some(false);
        }
        // (the recorded inputs as the fresh build has them -- level, inlined and pending slots,
        // nounwind answers, dependency keys --: a difference from other inputs is counted apart
        // from one from the same)
        let inputs_word = if same_inputs { "same inputs" } else { "recorded inputs differ" };
        let Some(ccode) = d.bytes() else { return Some(false) };
        let ccode = ccode.to_vec();
        let fz = fresh.to_vec();
        let name = crate::syms::stable_fn_name(u, id);
        if fz != ccode {
            let mut diffs = Vec::new();
            for k in (0..fz.len().min(ccode.len())).step_by(4) {
                if fz[k..k + 4] != ccode[k..k + 4] && diffs.len() < 4 {
                    diffs.push(format!("{}: {:08x}/{:08x}", k, u32::from_le_bytes(ccode[k..k + 4].try_into().unwrap()), u32::from_le_bytes(fz[k..k + 4].try_into().unwrap())));
                }
            }
            let why = if same_inputs { String::new() } else { format!(": {}", self.inputs_diff(u, id, &cached[inputs_at..inputs_end], &fresh_inputs.0)) };
            let level = ["base", "O1", "O2", "O3"][tier_level(cached[inputs_at]) as usize];
            eprintln!("relax cache: VERIFY code differs: {} [{}] ({} vs {} bytes, {}{}) cached/fresh {:?}", name, level, ccode.len(), fz.len(), inputs_word, why, diffs);
            if same_inputs { self.stats.verify_diff_code += 1 } else { self.stats.verify_diff_inputs += 1 }
            // the fresh relocations whose encoding the cached entry does not hold (what the two
            // builds' constant pools disagree on)
            if dump_filter().map_or(false, |w| name.contains(w)) {
                let rest = &cached[d.p..];
                let n_cached = d.clone_u32_at_rest();
                let mut missing = Vec::new();
                let mut rw = Vec::new();
                for rl in relocs {
                    let mut e = E::default();
                    let ok = match &rl.target {
                        Reloc::Sym(s) => self.enc_sym(u, *s, &mut e, &mut rw).is_some(),
                        Reloc::Slot(x) | Reloc::Thunk(x) | Reloc::Call(x) | Reloc::Body(x) => self.slot_bytes(u, *x).map(|b| e.bytes(&b)).is_some(),
                        _ => false,
                    };
                    if ok && !rest.windows(e.0.len().max(1)).any(|w| w == &e.0[..]) {
                        missing.push(match &rl.target {
                            Reloc::Sym(s) => format!("{} {}", rl.at, crate::syms::describe(u, *s)),
                            Reloc::Slot(x) | Reloc::Thunk(x) | Reloc::Call(x) | Reloc::Body(x) => format!("{} slot {}", rl.at, crate::syms::stable_fn_name(u, *x)),
                            _ => String::new(),
                        });
                    }
                }
                eprintln!("relax cache: VERIFY {}: cached {} relocations, fresh {}; fresh ones the cached entry lacks: {:?}", name, n_cached, relocs.len(), missing);
                for rl in relocs {
                    let t = match &rl.target {
                        Reloc::Sym(s) => format!("{} +{}", crate::syms::describe(u, *s), s.off),
                        Reloc::Slot(x) | Reloc::Thunk(x) | Reloc::Call(x) | Reloc::Body(x) => format!("slot {}", crate::syms::stable_fn_name(u, *x)),
                        r => format!("{:?}", r),
                    };
                    eprintln!("relax cache: RELOCS fresh {} {} {}", name, rl.at, t);
                }
            }
            return Some(false);
        }
        let Some(n) = d.u32() else { return Some(false) };
        if n as usize != relocs.len() {
            eprintln!("relax cache: VERIFY relocation count differs: {} ({} cached, {} fresh, {})", name, n, relocs.len(), inputs_word);
            if same_inputs { self.stats.verify_diff_reloc += 1 } else { self.stats.verify_diff_inputs += 1 }
            return Some(false);
        }
        let mut rw = Vec::new();
        // the callee keys written so far, as the entry's writer counts them (write_callee)
        let mut keyed = HashMap::new();
        for rl in relocs {
            let (o, r) = (&rl.at, &rl.target);
            let co = d.u32().unwrap_or(u32::MAX);
            let ck = d.u8().and_then(kind_of);
            let mut e = E::default();
            let ok = match r {
                Reloc::Sym(s) => self.enc_sym(u, *s, &mut e, &mut rw).is_some(),
                Reloc::Slot(x) | Reloc::Thunk(x) | Reloc::Call(x) | Reloc::Body(x) => {
                    let (tag, _) = reloc_callee(r).unwrap();
                    write_callee(&mut e, tag, *x, &mut keyed, || self.slot_bytes(u, *x))
                }
                Reloc::TlsKey => { e.u8(22); true }
                Reloc::TlsSlow => { e.u8(23); true }
                Reloc::Resume => { e.u8(24); true }
                Reloc::Value(_) => false,
            };
            let cbytes = d.b.get(d.p..d.p + e.0.len()).map(|x| x.to_vec());
            if co != *o || ck != Some(rl.kind) || !ok || cbytes.as_deref() != Some(&e.0[..]) {
                // (what differs: the cached offset, kind and target bytes against the fresh ones)
                let first = cbytes.as_deref().map_or(0, |b| b.iter().zip(&e.0).take_while(|(x, y)| x == y).count());
                let hex = |b: &[u8]| format!("[{}/{}] {}", first, b.len(), b.iter().skip(first.saturating_sub(4)).take(16).map(|x| format!("{:02x}", x)).collect::<String>());
                eprintln!("relax cache: VERIFY RELOC differs: {} at {} ({:?} -> {}, {}; cached at {} kind {}, target {} / fresh {})", name, o, r, match r { Reloc::Sym(s) => crate::syms::describe(u, *s), Reloc::Slot(x) | Reloc::Thunk(x) | Reloc::Call(x) | Reloc::Body(x) => crate::syms::stable_fn_name(u, *x), _ => String::new() }, inputs_word, co, if ck == Some(rl.kind) { "same" } else { "differs" }, cbytes.as_deref().map_or(String::from("-"), |b| hex(b)), if ok { hex(&e.0) } else { String::from("unencodable") });
                if same_inputs { self.stats.verify_diff_reloc += 1 } else { self.stats.verify_diff_inputs += 1 }
                return Some(false);
            }
            d.p += e.0.len();
        }
        Some(true)
    }
}

/// RELAX_CACHE_DUMP=<name substring>: link details of matching entries (read once).
fn dump_filter() -> Option<&'static str> {
    static F: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    relax_session::phase::env_once(&F, "RELAX_CACHE_DUMP")
}

fn kind_code(k: RelocKind) -> u8 {
    match k {
        RelocKind::Pool64 => 0,
        RelocKind::X64Rel32 => 1,
        RelocKind::A64Adrp => 2,
        RelocKind::A64AddLo12 => 3,
        RelocKind::A64LdrLo12X => 4,
        RelocKind::Imm32 => 5,
        RelocKind::A64MovzMovk => 6,
        RelocKind::A64CoverageBit { .. } => unreachable!("coverage disables the code cache"),
        RelocKind::X64Branch32 => 7,
        RelocKind::A64Branch26 => 8,
        RelocKind::Note => 9,
    }
}

fn kind_of(c: u8) -> Option<RelocKind> {
    Some(match c {
        0 => RelocKind::Pool64,
        1 => RelocKind::X64Rel32,
        2 => RelocKind::A64Adrp,
        3 => RelocKind::A64AddLo12,
        4 => RelocKind::A64LdrLo12X,
        5 => RelocKind::Imm32,
        6 => RelocKind::A64MovzMovk,
        7 => RelocKind::X64Branch32,
        8 => RelocKind::A64Branch26,
        9 => RelocKind::Note,
        _ => return None,
    })
}

/// Skips a code entry's capture section (Cache::capture_section).
/// A closure's identity in its parse (closure keys and capture sections carry it): the text of
/// its expression (an async fn body: its block) and where that text was authored. A closure's
/// expression id is a position in one parse's arenas, so a key holds what that position must
/// still be. None: this run has not parsed the expression.
fn closure_text_fp(u: &Unit, file: u32, expr: u32) -> Option<u64> {
    let pf = u.prog.files.get(file as usize)?;
    let body = expr & crate::tcx::ASYNC_FN_BODY != 0;
    let (lo, hi) = if body {
        let b = crate::ast::BlockId(expr & !crate::tcx::ASYNC_FN_BODY);
        if !pf.ast.has_block(b) {
            return None;
        }
        let b = pf.ast.block(b);
        (b.lo, b.hi)
    } else {
        let x = crate::ast::ExprId(expr);
        if !pf.ast.has_expr(x) {
            return None;
        }
        let x = pf.ast.expr(x);
        (x.lo, x.hi)
    };
    let at = pf.source_span(lo);
    let mut h = Sip128::new();
    h.str("closure");
    h.u8(body as u8);
    h.write(pf.bytes(lo, hi));
    h.u32(at.lo);
    h.u32(at.hi);
    Some(h.finish128() as u64)
}

/// The item a closure def is in (closure defs' parents, up to the first that is no closure).
fn closure_item(u: &Unit, mut d: DefId) -> DefId {
    for _ in 0..64 {
        let def = u.prog.def(d);
        if def.kind != DefKind::Closure || def.parent == NO_DEF { break; }
        d = def.parent;
    }
    d
}

/// A closure expression's text alone (closure_ordinal's identity): closure_text_fp without
/// where the text is.
fn closure_text_only_fp(u: &Unit, file: u32, expr: u32) -> Option<u64> {
    let pf = u.prog.files.get(file as usize)?;
    let x = crate::ast::ExprId(expr);
    if !pf.ast.has_expr(x) {
        return None;
    }
    let x = pf.ast.expr(x);
    let mut h = Sip128::new();
    h.str("closure-text");
    h.write(pf.bytes(x.lo, x.hi));
    Some(h.finish128() as u64)
}

/// Build check of closure slot `id` (jit, before lowering it from its parent's body): false
/// when a cache entry this run linked named its expression as a closure with another identity.
pub(crate) fn closure_identity_ok(u: &Unit, file: u32, expr: u32) -> bool {
    let Some(c) = u.cache.as_ref() else { return true };
    let want = c.closure_expected_fp(file, expr);
    match (want, closure_text_fp(u, file, expr)) {
        (Some(w), Some(have)) => w == have,
        _ => true,
    }
}


/// A record's pc map section (Cache::encode_entry): the map's bytes, its positions naming the
/// record's own file table by index, and that table's session files, whose idents the record
/// writes after them. A function of the pc map alone: a back end makes it off the owner
/// (BackWork::run) and the record's encoding takes it as it is.
pub(crate) struct PcSection {
    bytes: Vec<u8>,
    files: Vec<u32>,
}

/// The pc map section of code whose pc map is `pc_map` (PcSection).
pub(crate) fn pc_section(pc_map: &[(u32, u64)]) -> PcSection {
    let mut files: Vec<u32> = Vec::new();
    let mut local = Vec::with_capacity(pc_map.len());
    // (the variable table's entries after its length entry are raw bytes, four per entry, as
    // PcMap::encode_to writes them: no position, nothing to map)
    let mut raw = 0usize;
    // (the last entry's file, and its index: consecutive positions are mostly in one file)
    let mut last = (u32::MAX, 0usize);
    for (o, pos) in pc_map {
        if raw > 0 && *o == relax_backend::dbgloc::PC_VARS {
            local.push((*o, *pos));
            raw -= raw.min(4);
            continue;
        }
        raw = 0;
        let f = relax_backend::rir::pos_file(*pos);
        let fi = if f == last.0 { last.1 } else {
            let fi = match files.iter().position(|x| *x == f) {
                Some(i) => i,
                None => {
                    files.push(f);
                    files.len() - 1
                }
            };
            last = (f, fi);
            fi
        };
        // (the inline context in the top bits stays)
        local.push((*o, (fi as u64) << 32 | (*pos & 0xffff_ffff) | (*pos & !relax_backend::rir::pos_plain(u64::MAX))));
        if *o == relax_backend::dbgloc::PC_VARS {
            raw = *pos as u32 as usize;
        }
    }
    let mut bytes = Vec::new();
    crate::jit::PcMap::encode_to(&mut bytes, local.into_iter());
    PcSection { bytes, files }
}

/// A file's ident and what it was hashed from (Cache::enc_file).
struct FileIdent {
    path: String,
    source: u128,
    owner: u128,
    numbering: u128,
    id: u128,
}

/// Reads the nounwind inputs and the dependency certificate; returns the nounwind section (for
/// verification).
/// A file version's identity in an entry: a hash of its path, source, owning crate and how its
/// parse numbered it (one 16-byte id where the path string and two hashes were stored per file
/// and entry).
fn file_ident(path: &str, source: u128, owner: u128, numbering: u128) -> u128 {
    let mut h = Sip128::new();
    h.str("file-ident");
    h.str(&crate::dirs::anchored(path));
    h.u128(source);
    h.u128(owner);
    h.u128(numbering);
    h.finish128()
}

// Native O3 always emits unwind info. A malformed part must miss instead of
// taking split_unwind_info's fallback for callers that accept trailerless code.
fn cached_code_len(code: &[u8], tier: u8) -> Option<usize> {
    if relax_codegen::interp::blob::is_blob(code) { return Some(code.len()); }
    let split = relax_backend::rir::split_unwind_info(code);
    if tier & !TIER_PROVISIONAL == TIER_O3 && (code.len() % 4 != 0 || split.host.is_none()) { return None; }
    Some(split.code_len)
}

fn skip_build_inputs(d: &mut D) -> Option<(usize, usize)> {
    // the tier byte, the inlined slots and the pending ones
    d.u8()?;
    for _ in 0..2 {
        let n = d.u32()?;
        for _ in 0..n {
            d.bytes()?;
        }
    }
    skip_nounwind_and_cert(d)
}

/// The nounwind inputs and the dependency certificate; returns the nounwind subsection.
fn skip_nounwind_and_cert(d: &mut D) -> Option<(usize, usize)> {
    let start = d.p;
    let n = d.u32()?;
    for _ in 0..n { d.bytes()?; d.u8()?; }
    let end = d.p;
    // the dependency certificate
    let nc = d.u32()?;
    for _ in 0..nc { d.u128()?; }
    d.u128()?;
    let n = d.u32()?;
    for _ in 0..n { d.bytes()?; d.u128()?; }
    Some((start, end))
}

// Shared with pre-parse discovery: keep the filename's build/target/fingerprint formula in
// one place. Front metadata has its own versioned key in addition to the codegen identity.
fn front_store_name(options: &crate::options::Options, name: &str, fp: u128) -> String {
    front_store_name_with(crate::crate_image::parse_options(options), name, fp)
}
/// front_store_name with the options' parse fingerprint computed once for many crates
fn front_store_name_with(parse_options: u128, name: &str, fp: u128) -> String {
    let mut h = Sip128::new();
    h.str("store");
    // the worktree: payloads still hold its absolute paths (Target B removes this per payload)
    h.u128(crate::dirs::anchors_key());
    h.u128(crate::codegen_id::id());
    h.str(&crate::codegen_id::target_tag());
    h.u128(fp);
    // parser policy changes the trees (and their ids) under the same sources
    h.u8(crate::parser::lazy_auto() as u8);
    h.u128(parse_options);
    format!("{}-{:016x}.rcs", name, h.finish128() as u64)
}
/// A crate's code store: the front store's formula over its interface fingerprint (another
/// hash domain, so never the front store's name).
fn code_store_name(options: &crate::options::Options, name: &str, iface: u128, anchors_key: u128) -> String {
    let mut h = Sip128::new();
    h.str("code-store");
    // the worktree (Cache::anchors_key): payloads still hold its absolute paths (Target B
    // removes this per payload)
    h.u128(anchors_key);
    h.u128(crate::codegen_id::id());
    h.str(&crate::codegen_id::target_tag());
    h.u128(iface);
    h.u8(crate::parser::lazy_auto() as u8);
    h.u128(options.fingerprint());
    h.u8((relax_base::compile_time::policy() == crate::sandbox::Policy::Sandboxed) as u8);
    format!("{}-{:016x}.rcs", name, h.finish128() as u64)
}
/// A crate image's key: name and root (a package's lib and bin crates share the name)
fn front_crate_key(name: &str, root: &str) -> u128 {
    let mut h = Sip128::new();
    h.str("front-crate");
    // the worktree: payloads still hold its absolute paths (Target B removes this per payload)
    h.u128(crate::dirs::anchors_key());
    h.u32(crate::crate_image::VERSION);
    h.u128(crate::codegen_id::front_id());
    h.str(name);
    h.str(&crate::dirs::anchored(root));
    h.finish128()
}

/// The persisted front graph key for this recipe and worktree.
fn front_graph_key(identity: u128) -> u128 {
    let mut h = Sip128::new();
    h.str("front-graph");
    // the worktree: payloads still hold its absolute paths (Target B removes this per payload)
    h.u128(crate::dirs::anchors_key());
    h.u128(crate::codegen_id::id());
    h.str(&crate::codegen_id::target_tag());
    h.u128(identity);
    h.finish128()
}
/// The persisted load order key for this crate set and worktree.
fn front_order_key(set: u128) -> u128 {
    let mut h = Sip128::new();
    h.str("front-order");
    // the worktree: payloads still hold its absolute paths (Target B removes this per payload)
    h.u128(crate::dirs::anchors_key());
    h.u128(crate::codegen_id::id());
    h.str(&crate::codegen_id::target_tag());
    h.u128(set);
    h.finish128()
}
fn front_order_path(dir: &std::path::Path, set: u128) -> PathBuf {
    dir.join(format!("front_order-{:016x}.rcs", front_order_key(set) as u64))
}
/// The load order the last collected image of a program with these crates was recorded in.
fn read_front_order(dir: &std::path::Path, set: u128) -> Option<Vec<crate::preload::CrateKey>> {
    let store = Store::open(&front_order_path(dir, set))?;
    let (kind, bytes) = store.get(front_order_key(set))?;
    if kind != KIND_FRONT_ORDER { return None; }
    crate::crate_image::decode(&bytes)
}
/// Records `recipe`'s order as its crate set's last one (after its collected image is written:
/// the next start loads in this order and restores that image). Unchanged: nothing written.
pub(crate) fn write_front_order(dir: &std::path::Path, recipe: &crate::crate_image::GraphRecipe) {
    if read_front_order(dir, recipe.set).as_ref() == Some(&recipe.crates) { return; }
    let entry = NewEntry { key: front_order_key(recipe.set), kind: KIND_FRONT_ORDER, payload: crate::crate_image::encode(&recipe.crates) };
    let _ = crate::store::append(&front_order_path(dir, recipe.set), vec![entry], true);
}

/// The stored graph a reordered load restores its leading crates from (FrontImages::load_order):
/// the last recorded order of the same crates, of which this load keeps the first `common`.
pub(crate) struct BaseOrder {
    pub(crate) set: u128,
    pub(crate) identity: u128,
    pub(crate) pre: Vec<crate::preload::PreCrate>,
    pub(crate) common: usize,
}
/// Each crate's recorded front record as FrontImages::prefix_records reads it.
pub(crate) type PrefixRecords = Vec<Result<(u128, Vec<String>), &'static str>>;

fn demand_stores_key(identity: u128) -> u128 {
    let mut h = Sip128::new();
    h.str("demand-stores");
    h.u128(front_graph_key(identity));
    h.finish128()
}
fn front_graph_path(dir: &std::path::Path, identity: u128) -> PathBuf {
    dir.join(format!("front_graph-{:016x}.rcs", front_graph_key(identity) as u64))
}
/// A graph generation and its verified metadata. A whole collected restore only
/// needs the header. An edited load can decode its demand selection from this
/// same immutable mapping, even when a concurrent writer publishes a new graph.
pub(crate) struct StoredFrontGraph {
    head: crate::crate_image::GraphHead,
    fingerprint: u128,
    demand: Option<StoredDemand>,
}

struct StoredDemand {
    store: Store,
    key: u128,
    start: usize,
    image: std::sync::OnceLock<Option<std::sync::Arc<crate::preload::DemandImage>>>,
}

impl StoredFrontGraph {
    fn demand_image(&self) -> Option<std::sync::Arc<crate::preload::DemandImage>> {
        let demand = self.demand.as_ref()?;
        demand.image.get_or_init(|| {
            let (_, bytes) = demand.store.get(demand.key)?;
            crate::crate_image::decode(bytes.get(demand.start..)?)
        }).clone()
    }
}

impl std::ops::Deref for StoredFrontGraph {
    type Target = crate::crate_image::GraphHead;
    fn deref(&self) -> &Self::Target { &self.head }
}

fn read_front_graph(dir: &std::path::Path, identity: u128) -> Option<StoredFrontGraph> {
    let store = Store::open(&front_graph_path(dir, identity))?;
    let key = front_graph_key(identity);
    let (bytes, fingerprint) = store.certified_header(key, KIND_FRONT_GRAPH)?;
    let (head, has_plan) = crate::crate_image::GraphHead::from_record(&bytes)?;
    let start = bytes.len();
    drop(bytes);
    let demand = has_plan.then(|| StoredDemand { store, key, start, image: Default::default() });
    Some(StoredFrontGraph { head, fingerprint, demand })
}

/// Published after all eager crate stores exist. A stable graph key replaces the
/// old certificate on edits even when an independent Rust-only crate is last.
struct FrontGraphWrite {
    dir: PathBuf,
    options: crate::options::Options,
    recipe: crate::crate_image::GraphRecipe,
    fps: Vec<Option<u128>>,
    /// the load's demand plan: its image is taken on the writer (a plan still planning is not waited for here)
    demand: Option<std::sync::Arc<crate::preload::DemandPlan>>,
    profile: bool,
}
static FRONT_GRAPH_WRITES: relax_session::sync::Mutex<Vec<FrontGraphWrite>> = relax_session::sync::Mutex::new(Vec::new());

impl FrontGraphWrite {
    fn capture(prog: &crate::program::Program, dir: &std::path::Path, fps: &[Option<u128>]) -> Option<Self> {
        let recipe = prog.front_graph.as_ref()?;
        if recipe.crates.len() != prog.crates.len() || recipe.crates.iter().zip(&prog.crates)
            .any(|(key, c)| crate::preload::crate_key(prog.syms.str(c.name), c.root_path(), &c.cfg) != *key) { return None; }
        Some(Self { dir: dir.to_owned(), options: prog.session.options.clone(), recipe: recipe.clone(),
            fps: fps.to_vec(), demand: prog.demand_plan.clone(), profile: prog.session.runtime.profile })
    }
}

/// A boot's crate records and its graph, written after the first present (`flush_front_graphs`, from
/// the first-present hook, the mid-run writer and the exit): the records first (each store is
/// complete before the graph certifies it), then the graph.
struct DeferredFront {
    writers: Option<FrontWriters>,
    graph: Option<FrontGraphWrite>,
}
static DEFERRED_FRONT: relax_session::sync::Mutex<Vec<DeferredFront>> = relax_session::sync::Mutex::new(Vec::new());

/// Starts the writer of the boot's deferred records and graph on its own thread (low priority). Called
/// at the point a present marks (`after`: an app's first present, a check's load, a live test
/// session's first pass, the quiet start of a program that never presents); anything not started
/// by then is written by the mid-run writer or the exit.
pub fn start_deferred_front(after: &'static str) {
    if DEFERRED_FRONT.lock().unwrap().is_empty() { return; }
    let _k = crate::zone_alloc::kept();
    let _ = crate::run_threads::spawn("run-front-graph", move || { let _z = crate::zone_alloc::compiler_thread();
        makepad_cpu_budget::set_thread_class(makepad_cpu_budget::BACKGROUND);
        let t = std::time::Instant::now();
        let r = flush_front_graphs();
        if crate::preload::trace() {
            eprintln!("relax front: records and graph written after {after}: {:?} in {:.1} ms (t={:.0} ms)", r, t.elapsed().as_secs_f64() * 1e3, crate::clock::ms_since_start());
        }
    });
}

/// One graph writer at a time, for the whole write: a second caller (the exit while the quit
/// or mid-run writer is writing) waits for that write instead of finding no pending job,
/// recording the collected program against a graph not yet written ("graph certificate")
/// and ending the process under the writer.
static FRONT_GRAPH_WRITER: relax_session::sync::Mutex<()> = relax_session::sync::Mutex::new(());

/// The demand plans of the queued graph writes that are neither made nor failed (locks
/// DEFERRED_FRONT, then FRONT_GRAPH_WRITES: the writer's order).
fn unready_plans() -> Vec<std::sync::Arc<crate::preload::DemandPlan>> {
    let deferred = DEFERRED_FRONT.lock().unwrap();
    let writes = FRONT_GRAPH_WRITES.lock().unwrap();
    deferred.iter().filter_map(|d| d.graph.as_ref()).chain(writes.iter())
        .filter_map(|job| job.demand.as_ref())
        .filter(|p| p.ready().is_none() && !p.failed()).cloned().collect()
}

/// A queued graph write waits for its demand plan.
pub fn front_plans_pending() -> bool { !unready_plans().is_empty() }

/// Off the owner thread, settle every queued graph write's demand plan, waiting on its
/// condvar for completion or failure. Include plans queued during the wait.
/// With `report`, it is called with the plan and the time waited for it each period the wait goes on.
pub fn settle_front_plans(mut report: Option<(std::time::Duration, &mut dyn FnMut(&crate::preload::DemandPlan, std::time::Duration))>) {
    debug_assert!(!crate::owner::is_owner());
    loop {
        let plans = unready_plans();
        if plans.is_empty() { break; }
        for p in plans {
            let _ = match report.as_mut() {
                Some((every, report)) => p.settle_reporting(*every, &mut |waited| report(&*p, waited)),
                None => p.settle(),
            };
        }
    }
}

/// What an exit waiting for a queued graph write's demand plan says: the plan's program crate
/// and how far its selection got.
pub fn front_plan_wait_line(plan: &crate::preload::DemandPlan, waited: std::time::Duration) -> String {
    let crates = plan.crates();
    let name = crates.last().map_or("?", |c| c.name.as_str());
    format!("the exit is waiting for the demand plan of `{name}` ({} of {} crates selected so far, {:.0} s); the run's front graph is written once it is made",
        plan.early_prefix().min(crates.len()), crates.len(), waited.as_secs_f64())
}

fn flush_front_graphs() -> Result<(), String> {
    // Discovery may need the owner to compile a macro. Writers wait for plans outside
    // the writer lock, and the owner leaves unfinished plans queued.
    if !crate::owner::is_owner() { settle_front_plans(None); }
    // Only the cache-writer threads wait here; queueing and pending probes
    // keep their short lock. An empty queue does not mean a mid-run writer
    // has finished the jobs it took. Exit must wait for their demand parts
    // and graph commit before publishing the collected image or terminating.
    let _writer = FRONT_GRAPH_WRITER.lock().unwrap_or_else(|e| e.into_inner());
    let deferred = {
        let mut pending = DEFERRED_FRONT.lock().unwrap();
        let mut writes = FRONT_GRAPH_WRITES.lock().unwrap();
        let mut deferred = std::mem::take(&mut *pending);
        writes.extend(deferred.iter_mut().filter_map(|d| d.graph.take()));
        deferred
    };
    for mut d in deferred {
        if let Some(w) = d.writers.as_mut() { w.finish(); }
    }
    let (writes, n) = {
        let mut pending = FRONT_GRAPH_WRITES.lock().unwrap();
        let writes: Vec<_> = pending.extract_if(.., |job| job.demand.as_ref().is_none_or(|p| p.ready().is_some() || p.failed())).collect();
        (writes, pending.len())
    };
    let mut writes = writes.into_iter();
    while let Some(job) = writes.next() {
        if job.demand.as_ref().is_some_and(|p| p.failed()) {
            if crate::preload::trace() { eprintln!("relax front: skipping graph write because its demand plan failed"); }
            continue;
        }
        let recorded = write_front_graph(&job).is_some();
        if job.profile { crate::load_profile::flush_current(); }
        if !recorded {
            // Retain the immutable load snapshot for a later writer/exit attempt.
            let mut pending = FRONT_GRAPH_WRITES.lock().unwrap();
            pending.push(job);
            pending.extend(writes);
            return Err("front graph recording deferred: crate stores unavailable".into());
        }
    }
    if n > 0 { return Err(format!("front graph deferred: {n} demand plan(s) still planning")); }
    Ok(())
}

/// `f` over `items` on the loader's worker count (each takes the next item: sizes differ a
/// lot, std's demand part is many times an app crate's), results in order.
fn par_map<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let next = std::sync::atomic::AtomicUsize::new(0);
    let out: Vec<relax_session::sync::Mutex<Option<R>>> = items.iter().map(|_| relax_session::sync::Mutex::new(None)).collect();
    crate::pool::scope(|scope| {
        for _ in 0..crate::preload::jobs().min(items.len()).max(1) {
            scope.spawn(|| { loop {
                let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let Some(item) = items.get(i) else { break };
                *out[i].lock().unwrap() = Some(f(item));
            } });
        }
    });
    out.into_iter().map(|r| r.into_inner().unwrap().expect("par_map result")).collect()
}

/// Where a test puts the time a graph's stats are recorded at (0: the clock's). The racy rule
/// measures from it, so a test places a recording a known distance from an edit, whatever the
/// load before the recording took
#[cfg(test)]
static RECORD_NOW_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The time a graph's input stats are recorded at: an input changed within `STAT_RACY_NS` of it
/// gets no stat (source_context::input_stamp)
fn record_now_ns() -> u64 {
    #[cfg(test)]
    {
        let t = RECORD_NOW_NS.load(std::sync::atomic::Ordering::Relaxed);
        if t != 0 {
            return t;
        }
    }
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64)
}

/// Write the validated graph and demand parts, with a late-input ledger carrying their include
/// sites. The ledger's include sites change no graph, part, front-image or code key.
fn write_front_graph(job: &FrontGraphWrite) -> Option<()> {
    let _profile = crate::load_profile::span(job.profile, "front-graph-write", "graph writer");
    // RELAX_BOOT_TRACE: where a graph write's time goes (one line per recorded graph)
    let t0 = std::time::Instant::now();
    let mut marks: Vec<(&str, f64)> = Vec::new();
    let mut mark = |name: &'static str| marks.push((name, t0.elapsed().as_secs_f64() * 1e3));
    let (dir, recipe, fps) = (&job.dir, &job.recipe, &job.fps);
    let mut graph = crate::crate_image::GraphImage {
        head: crate::crate_image::GraphHead { identity: recipe.identity, crates: Vec::new(), inputs: Vec::new(), stamps: Vec::new(), probes: Vec::new() },
        demand_image: match &job.demand {
            Some(plan) => Some(plan.ready()?.image.clone()),
            None => None,
        },
    };
    let mut inputs = std::collections::BTreeMap::new();
    let mut probes = std::collections::BTreeMap::new();
    let crates_span = crate::load_profile::span(job.profile, "front-graph-crates", "graph writer");
    for (ci, key) in recipe.crates.iter().enumerate() {
        let fp = fps.get(ci).copied().flatten()?;
        let store = Store::open(&dir.join(front_store_name(&job.options, &key.0, fp)))?;
        let bytes = store.sized_header(front_crate_key(&key.0, &key.1), KIND_FRONT_CRATE)?;
        let rec = crate::crate_image::decode_record_head(&bytes)?;
        if !rec.complete || rec.name != key.0 || rec.root != key.1 { return None; }
        for (path, hash) in rec.inputs.into_iter().chain(rec.files) {
            if inputs.insert(path, hash).is_some_and(|old| old != hash) { return None; }
        }
        for (path, exists) in rec.probes {
            if probes.insert(path, exists).is_some_and(|old| old != exists) { return None; }
        }
        graph.head.crates.push((key.clone(), fp));
    }
    // Selection reads even skipped files and negative module candidates. Keep
    // that global proof in the graph, not in any crate's input certificate.
    // Replacing this record also refreshes demand when the final crate is clean.
    // (a carried plan's proof is the earlier load's: its parts carry their own inputs)
    if let Some(demand) = graph.demand_image.as_ref().filter(|_| !job.demand.as_ref().is_some_and(|p| p.is_carried())) {
        for (path, hash) in &demand.inputs {
            if inputs.insert(path.clone(), *hash).is_some_and(|old| old != *hash) { return None; }
        }
        for (path, exists) in &demand.probes {
            if probes.insert(path.clone(), *exists).is_some_and(|old| old != *exists) { return None; }
        }
    }
    drop(crates_span);
    mark("crates");
    graph.head.inputs = inputs.into_iter().collect();
    let _stamps = crate::load_profile::span(job.profile, "front-graph-stamps", "graph writer");
    // each input's stat, taken only where the recorded hash is the file's hash right now and the
    // file has been quiet for a while: validation then trusts an equal stat (see begin_load)
    let now_ns = record_now_ns();
    // read and hashed on the loader's worker count (1600 Calculator inputs: 0.2 s on one)
    graph.head.stamps = par_map(&graph.head.inputs, |(p, h)| crate::source_context::input_stamp(p, *h, now_ns));
    graph.head.probes = probes.into_iter().collect();
    drop(_stamps);
    mark("stamps");
    if job.profile { eprintln!("front-graph-inputs: {} inputs, {} probes", graph.head.inputs.len(), graph.head.probes.len()); }
    let path = front_graph_path(dir, recipe.identity);
    let mut entries = Vec::new();
    let mut retained = Vec::new();
    let previous;
    if let Some(demand) = &graph.demand_image {
        // Keep the original mappings alive until the exact-set check and possible rewrite.
        previous = [Some(path.clone()), recipe.base.map(|b| front_graph_path(dir, b))].into_iter().flatten().filter_map(|p| Store::open(&p)).collect::<Vec<_>>();
        let mut header = (**demand).clone();
        let recorded = { let _r = crate::load_profile::span(job.profile, "front-graph-demand-record", "graph writer"); demand.recorded_parts() };
        mark("demand-record");
        if recorded.len() != demand.parts.len() { return None; }
        let mut sites = crate::builtins::recorded_include_sites();
        for st in &previous {
            if let Some((KIND_LEDGER, payload)) = st.get(LEDGER_KEY) { sites.extend(ledger_include_sites(&payload)?); }
        }
        let mut late = demand.late_inputs.clone();
        for part in &recorded { late.extend(part.late_inputs.iter().cloned()); }
        late.sort(); late.dedup();
        entries.push(NewEntry { key: LEDGER_KEY, kind: KIND_LEDGER, payload: encode_ledger_sites(late.iter(), sites) });
        let _encode = crate::load_profile::span(job.profile, "rust-demand-encode", "graph writer");
        if job.profile { eprintln!("rust-demand-parts: encoded={} retained={} writer=post-load", recorded.iter().filter(|p| p.key == 0).count(), recorded.iter().filter(|p| p.key != 0).count()); }
        // the changed crates' parts are encoded in parallel, each opening its crate's front-image
        // store (the part references sources/tokens there); unchanged ones keep their row
        let indices: Vec<usize> = (0..recorded.len()).collect();
        let runs = demand::OpenStores::new();
        let encoded = par_map(&indices, |&ci| -> Option<Option<(u128, Vec<u8>)>> {
            let part = &recorded[ci];
            if part.key != 0 { return Some(None); }
            let name = &recipe.crates[ci].0;
            let mut images = demand::Images::open(dir, front_store_name(&job.options, name, fps[ci]?), &runs)?;
            let body = part.encode_body(&mut images, job.profile, name)?;
            images.finish(job.profile, name)?;
            Some(Some(body))
        });
        let mut part_stores = std::collections::BTreeSet::new();
        header.parts = recorded.iter().zip(encoded).map(|(part, body)| {
            let (key, name) = match body? {
                Some((key, payload)) => {
                    let name = crate::preload::DemandPart::image_store(&payload)?;
                    entries.push(NewEntry { key, kind: KIND_DEMAND_PART, payload });
                    (key, name)
                }
                None => {
                    let (store, i) = previous.iter().find_map(|st| {
                        let i = st.index.binary_search_by_key(&part.key, |e| e.key).ok()?;
                        Some((st, i))
                    })?;
                    let bytes = demand_part_header(store, part.key)?;
                    retained.push((store, i));
                    (part.key, crate::preload::DemandPart::image_store(&bytes)?)
                }
            };
            part_stores.insert(name);
            Some(std::sync::Arc::new(part.header(key)))
        }).collect::<Option<Vec<_>>>()?;
        graph.demand_image = Some(std::sync::Arc::new(header));
        let names: String = part_stores.iter().map(|n| format!("{n}\n")).collect();
        entries.push(NewEntry { key: demand_stores_key(recipe.identity), kind: KIND_DEMAND_STORES, payload: names.into_bytes() });
    }
    mark("demand-encode");
    let payload = crate::crate_image::encode(&graph);
    entries.push(NewEntry { key: front_graph_key(recipe.identity), kind: KIND_FRONT_GRAPH, payload });
    // a load of the same graph makes the same entries (a test's subject loads again for its lints
    // each run, run.rs test_lints): the store holds them already, and its rewrite wrote 72 MB on
    // every warm run of a scenario test of a large app
    if Store::open(&path).is_some_and(|st| st.holds_exactly(&entries, &retained)) {
        mark("unchanged");
    } else {
        // A changed graph needs the retained records as logical entries for its writer.
        for (store, i) in retained {
            let key = store.index[i].key;
            let (kind, bytes) = store.get_checked_at(i, key)?;
            entries.push(NewEntry { key, kind, payload: bytes.into_owned() });
        }
        let _io = spill_io_write();
        mark("io-lock");
        let _commit = crate::load_profile::span(job.profile, "front-graph-commit", "graph writer");
        crate::store::append(&path, entries, true).ok()?;
        mark("commit");
    }
    if crate::preload::trace() {
        let mut prev = 0.0;
        let parts: Vec<String> = marks.iter().map(|&(n, t)| { let d = t - prev; prev = t; format!("{}={:.0}", n, d) }).collect();
        eprintln!("relax front: graph recorded ({} crates, {} inputs) in {:.0} ms: {}", graph.head.crates.len(), graph.head.inputs.len(), prev, parts.join(" "));
    }
    if let (Some(source), Some(written)) = (&job.demand, &graph.demand_image) {
        source.ready()?.image.recording_written(written.parts.clone());
    }
    Some(())
}

/// Version 15 records have an unsized header. New records can be inspected without
/// inflating their outlines, including when a graph writer carries their rows forward.
fn demand_part_header(store: &Store, key: u128) -> Option<crate::store::Payload<'_>> {
    let bytes = store.sized_header(key, KIND_DEMAND_PART)?;
    if crate::preload::DemandPart::legacy_header(&bytes) { Some(store.get(key)?.1) } else { Some(bytes) }
}

/// The store fingerprint of a crate added at run time (modules::add_crates: an app domain's):
/// its store is apart from the one a boot of the same crate keeps, whose record and images are
/// a boot load's.
fn added_store_fp(fp: u128) -> u128 {
    let mut h = Sip128::new();
    h.str("added at run time");
    h.u128(fp);
    h.finish128()
}

/// What a collected image of a program with crates added at run time (`fps[boot..]`, every
/// crate's fingerprint) is certified and restored by (the settle rebuild): each added crate's
/// references to its files' images, in a store of its own (`added_store_fp`), then the graph of
/// `recipe` -- the boot graph (`boot`) with the added crates' files as inputs and the program's
/// module probes. The added crates have no crate record: a restore of the graph goes by its
/// certificate (one that finds it stale has none of their records, and parses). Under the
/// caller's front read. The fingerprints the graph names come back.
pub(crate) fn record_added_crates(prog: &crate::program::Program, dir: &std::path::Path, boot: &crate::crate_image::GraphRecipe,
    recipe: &crate::crate_image::GraphRecipe, fps: &[u128]) -> Result<Vec<u128>, String> {
    let b = boot.crates.len();
    let base = read_front_graph(dir, boot.identity).ok_or("the boot's graph is not in the store")?;
    if base.crates.iter().map(|(key, _)| key).ne(boot.crates.iter()) || base.crates.iter().map(|(_, fp)| fp).ne(fps[..b].iter())
        || base.stamps.len() != base.inputs.len() || recipe.crates.len() != fps.len() || recipe.crates[..b] != boot.crates[..] {
        return Err("the boot's graph is not this program's".into());
    }
    let stored: Vec<u128> = fps.iter().enumerate().map(|(ci, &fp)| if ci < b { fp } else { added_store_fp(fp) }).collect();
    let mut inputs: std::collections::BTreeMap<String, (u128, Option<crate::vfs::FileStat>)> =
        base.inputs.iter().zip(&base.stamps).map(|((p, h), s)| (p.clone(), (*h, *s))).collect();
    let mut entries: Vec<Vec<NewEntry>> = (b..prog.crates.len()).map(|_| Vec::new()).collect();
    let mut keys = HashSet::new();
    for (f, (pf, path)) in prog.files.iter().zip(&prog.file_paths).enumerate() {
        let Some(k) = prog.file_crate.get(f).map(|&k| k as usize).filter(|&k| k >= b) else { continue };
        let hash = pf.source_hash(path);
        let image = pf.image.as_ref().ok_or_else(|| format!("{path} has no front image"))?;
        // (one image per source key: a file loaded twice cannot say which parse it is)
        if !keys.insert((k, path.as_str(), hash)) { return Err(format!("{path} is loaded twice")); }
        entries[k - b].push(NewEntry { key: Cache::front_key(path, hash), kind: KIND_FRONT_REF, payload: front_run::encode_ref(image) });
        if let Some(part) = pf.part.get().and_then(|p| p.image.as_ref()) {
            entries[k - b].push(NewEntry { key: Cache::front_part_key(path, hash), kind: KIND_FRONT_REF, payload: front_run::encode_ref(part) });
        }
        // (a module a macro made is no input of its own: its macro's file is)
        if !prog.front_macro_fragments.contains(&f) {
            if inputs.get(path).is_some_and(|(h, _)| *h != hash) { return Err(format!("{path} changed since the boot")); }
            inputs.entry(path.clone()).or_insert((hash, None));
        }
    }
    let late = crate::sip::late_inputs();
    let marks = front_run::run_marks();
    for (i, entries) in entries.into_iter().enumerate() {
        let ci = b + i;
        let path = dir.join(front_store_name(&prog.session.options, prog.syms.str(prog.crates[ci].name), stored[ci]));
        let lock = front_store_lock(&path);
        let _store = lock.lock().unwrap_or_else(|e| e.into_inner());
        let guard = spill_io_read();
        Spill { dir: dir.to_owned(), files: vec![(path, false, entries)], shared: Vec::new(), marks: marks.clone(), refresh_claim: None }.write_locked(&guard, &late)?;
    }
    let mut probes: std::collections::BTreeMap<String, bool> = base.probes.iter().cloned().collect();
    for (p, exists) in &prog.module_probes { probes.entry(p.clone()).or_insert(*exists); }
    // the added inputs' stats (the boot's are its graph's)
    let now_ns = record_now_ns();
    let fresh: Vec<(String, u128)> = inputs.iter().filter(|(p, _)| base.inputs.binary_search_by(|(q, _)| q.as_str().cmp(p.as_str())).is_err())
        .map(|(p, (h, _))| (p.clone(), *h)).collect();
    for ((p, _), stamp) in fresh.iter().zip(par_map(&fresh, |(p, h)| crate::source_context::input_stamp(p, *h, now_ns))) {
        if let Some(e) = inputs.get_mut(p) { e.1 = stamp; }
    }
    let (inputs, stamps) = inputs.into_iter().map(|(p, (h, s))| ((p, h), s)).unzip();
    let graph = crate::crate_image::GraphImage {
        head: crate::crate_image::GraphHead { identity: recipe.identity, crates: recipe.crates.iter().cloned().zip(stored.iter().copied()).collect(),
            inputs, stamps, probes: probes.into_iter().collect() }, demand_image: None,
    };
    let entry = NewEntry { key: front_graph_key(recipe.identity), kind: KIND_FRONT_GRAPH, payload: crate::crate_image::encode(&graph) };
    let _io = spill_io_write();
    crate::store::append(&front_graph_path(dir, recipe.identity), vec![entry], true).map_err(|e| format!("the graph write: {e}"))?;
    Ok(stored)
}

pub fn front_graph_pending() -> bool {
    // one lock at a time: the writer and `unready_plans` nest DEFERRED_FRONT, then FRONT_GRAPH_WRITES
    let writes = !FRONT_GRAPH_WRITES.lock().unwrap().is_empty();
    writes || !DEFERRED_FRONT.lock().unwrap().is_empty()
}

#[derive(Default)]
pub struct FrontImages {
    dir: PathBuf,
    hashes: relax_session::sync::Mutex<Option<HashMap<String, Option<u128>>>>,
    /// inputs whose contents this handle read and hashed to validate (an unchanged warm start: 0)
    content_hashes: std::sync::atomic::AtomicU64,
    probes: relax_session::sync::Mutex<Option<HashMap<String, bool>>>,
    stores: relax_session::sync::Mutex<HashMap<crate::preload::CrateKey, PathBuf>>,
    certificate: relax_session::sync::Mutex<Option<std::sync::Arc<StoredFrontGraph>>>,
    /// the begun load's graph as read from its store (begin_load), certified or not: the restore and
    /// the demand plan's lookups read it once
    graph_read: relax_session::sync::Mutex<Option<std::sync::Arc<StoredFrontGraph>>>,
    begun: relax_session::sync::Mutex<Option<u128>>,
    /// the crates a partial collected restore kept (name, fingerprint): the crates loaded after
    /// them name them as dependencies (restore_collected, full_deps)
    retained: relax_session::sync::Mutex<Vec<(String, u128)>>,
    /// of them, the proc-macro crates (CrateImages::retained_proc_macros)
    retained_proc: relax_session::sync::Mutex<Vec<(String, u128)>>,
    /// a reordered load's stored graph (load_order): the restore keeps its leading crates
    base: relax_session::sync::Mutex<Option<BaseOrder>>,
    /// the records load_order read of graph `.0` (the restore reads them once)
    records: relax_session::sync::Mutex<Option<(u128, PrefixRecords)>>,
    // A failed collected restore must hand its completed plan to ordinary preload.
    pending_plan: relax_session::sync::Mutex<Option<(u128, std::sync::Arc<crate::preload::DemandPlan>)>>,
    /// writes the images of the files this run parses (None: a read-only cache)
    sink: Option<std::sync::Arc<FrontSink>>,
    /// crates (name, root) a collected restore never keeps: `makepad check`'s checked crates,
    /// which load again so their resolution and expansion record what the lints read (import
    /// and macro uses); the restore keeps every crate before them
    reload: relax_session::sync::Mutex<Vec<(String, String)>>,
    /// the last restore loaded crates again (`reload`) of a graph certified whole whose collected
    /// image was recorded of that graph: loading them again makes the program the image holds
    reload_current: std::sync::atomic::AtomicBool,
}
impl FrontImages {
    /// See `reload`.
    pub fn reload_crates(&self, crates: Vec<(String, String)>) {
        *self.reload.lock().unwrap() = crates;
    }
    pub(crate) fn reloads(&self, name: &str, root: &str) -> bool {
        self.reload.lock().unwrap().iter().any(|(n, r)| n == name && r == root)
    }
    pub(crate) fn reloading(&self) -> bool {
        !self.reload.lock().unwrap().is_empty()
    }
    /// See `reload_current`.
    pub(crate) fn reload_current(&self) -> bool {
        self.reload_current.load(std::sync::atomic::Ordering::Relaxed)
    }
    /// A first load of `pre`'s crate set (no graph of it is stored here): true when another
    /// run was making it and has now recorded it (store.rs `flight`), so a restore finds its
    /// stores; the begun load is forgotten for that read. false: this run makes the load.
    pub(crate) fn follow_first_load(&self, pre: &[crate::preload::PreCrate]) -> bool {
        let identity = crate::crate_image::GraphRecipe::new(pre).identity;
        if self.front_graph(identity).is_some() || !crate::store::flight(&self.dir, identity) { return false; }
        *self.begun.lock().unwrap() = None;
        true
    }
    /// Graph `identity` as its store holds it: the begun load's read when it is that graph.
    pub(crate) fn front_graph(&self, identity: u128) -> Option<std::sync::Arc<StoredFrontGraph>> {
        if let Some(g) = self.graph_read.lock().unwrap().as_ref().filter(|g| g.identity == identity) { return Some(g.clone()); }
        read_front_graph(&self.dir, identity).map(std::sync::Arc::new)
    }
    pub fn open(options: &crate::options::Options) -> Option<Self> {
        // A build script's run (its own small world: std plus the script's crates) keeps no
        // front images: they are read only when a script runs again, which a cached build
        // result makes rare, while they cost a second copy of the std world on disk.
        if mode_from_env(options).is_none() || std::env::var_os("RELAX_BUILD_SCRIPT").is_some() {
            return None;
        }
        let root = crate::dirs::relax_dir();
        pack::ensure_private_dir(&root).ok()?;
        let dir = root.join("cache");
        pack::ensure_private_dir(&dir).ok()?;
        let sink = ColdFront::enabled(options).then(|| FrontSink::for_dir(&dir));
        Some(Self { dir, sink, ..Default::default() })
    }
    /// Whether the stored graph of `pre` is current (its certificate holds): a restore of it then
    /// reads its collected image and stores only.
    pub(crate) fn certified(&self, pre: &[crate::preload::PreCrate]) -> bool {
        self.certificate(pre).is_some()
    }
    /// The stored graph of `pre` when it is current: its certificate (begin_load validates it;
    /// a load of `pre` after this one does not again).
    pub(crate) fn certificate(&self, pre: &[crate::preload::PreCrate]) -> Option<std::sync::Arc<StoredFrontGraph>> {
        crate::crate_image::CrateImages::begin_load(self, pre);
        self.certificate.lock().unwrap().clone()
    }
    /// What writes the images of the files and parts a program parses (Program::front_sink).
    pub fn sink(&self) -> Option<std::sync::Arc<dyn crate::parser::ImageSink>> {
        self.sink.clone().map(|s| s as std::sync::Arc<dyn crate::parser::ImageSink>)
    }
    fn input_current(&self, path: &str, expected: u128) -> bool {
        self.memo_input_hash(path) == Some(expected)
    }
    /// An input's content hash, from the load's validation memo while it is active.
    fn memo_input_hash(&self, path: &str) -> Option<u128> {
        let cached = self.hashes.lock().unwrap().as_ref().and_then(|hashes| hashes.get(path)).copied();
        cached.unwrap_or_else(|| {
            self.content_hashes.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let hash = crate::source_context::input_hash(path);
            if let Some(hashes) = self.hashes.lock().unwrap().as_mut() { hashes.insert(path.to_owned(), hash); }
            hash
        })
    }
    fn probe_current(&self, path: &str, expected: bool) -> bool {
        let cached = self.probes.lock().unwrap().as_ref().and_then(|probes| probes.get(path)).copied();
        let exists = cached.unwrap_or_else(|| {
            let exists = crate::vfs::exists(path);
            if let Some(probes) = self.probes.lock().unwrap().as_mut() { probes.insert(path.to_owned(), exists); }
            exists
        });
        exists == expected
    }
    fn inputs_current(&self, inputs: &[(&str, u128)]) -> bool {
        // A graph certificate normally populated the memo already. Do not start
        // another validation thread group for each crate just to read that memo.
        let cached = self.hashes.lock().unwrap().as_ref().and_then(|hashes| {
            inputs.iter().try_fold(true, |valid, (path, hash)| Some(valid && hashes.get(*path)? == &Some(*hash)))
        });
        cached.unwrap_or_else(|| {
            let chunk = inputs.len().div_ceil(crate::preload::jobs().clamp(1, 8)).max(1);
            crate::pool::scope(|scope| {
                let workers: Vec<_> = inputs.chunks(chunk).map(|v| scope.spawn(move || { v.iter().all(|(p, h)| self.input_current(p, *h)) })).collect();
                workers.into_iter().all(|w| w.join().unwrap_or(false))
            })
        })
    }
    /// `why`: the last check reached (RELAX_BOOT_TRACE names it when the image is not used)
    /// Crate `c`'s image from the front store at `path`. Only a store whose image is taken is
    /// marked as used by this run (store.rs mark_used): the variants a scan rejects stay unused
    /// (cache.rs prune retires replaced variants).
    fn candidate(&self, options: &crate::options::Options, c: &crate::preload::PreCrate, deps: &[u128], path: &std::path::Path, why: &std::cell::Cell<&'static str>, selection: Option<(u128, &[String])>) -> Option<crate::crate_image::CrateImage> {
        why.set("store open");
        let st = std::sync::Arc::new(Store::open_unmarked(path)?);
        let r = self.candidate_of(options, c, deps, &st, why, selection);
        if r.is_some() {
            st.mark_used();
        }
        r
    }

    fn candidate_of(&self, options: &crate::options::Options, c: &crate::preload::PreCrate, deps: &[u128], st: &std::sync::Arc<Store>, why: &std::cell::Cell<&'static str>, selection: Option<(u128, &[String])>) -> Option<crate::crate_image::CrateImage> {
        use crate::crate_image::{decode, CrateImage, Record};
        let st = st.clone();
        let path = &st.path;
        why.set("no crate record");
        let (kind, b) = st.get(front_crate_key(&c.name, &c.root))?;
        if kind != KIND_FRONT_CRATE {
            return None;
        }
        why.set("record decode");
        let mut rec: Record = decode(&b)?;
        why.set("context demand selection");
        if selection.is_some_and(|(plan, deferred)| rec.ahead.demand_plan != plan || rec.ahead.deferred != deferred) {
            if crate::preload::trace() {
                eprintln!("boot-trace: {}: recorded selection {:016x} deferred {:?}, now {:016x} {:?}", c.name, rec.ahead.demand_plan as u64, rec.ahead.deferred, selection.map_or(0, |s| s.0) as u64, selection.map(|s| s.1));
            }
            return None;
        }
        let mut cfg = c.cfg.set.clone();
        cfg.sort();
        let checks: [(&'static str, bool); 9] = [
            ("identity: name", rec.name == c.name),
            ("identity: root", rec.root == c.root),
            ("identity: edition", rec.edition == c.edition),
            ("identity: cfg", rec.cfg == cfg),
            ("identity: proc_macro", rec.proc_macro == c.proc_macro),
            ("identity: dependency names", rec.deps == c.image_dep_names),
            ("identity: dependency fingerprints", rec.dep_fps == deps),
            ("identity: lazy bodies", rec.lazy_auto == crate::parser::lazy_auto()),
            ("identity: parser options", rec.parse_options == crate::crate_image::parse_options(options)),
        ];
        if let Some((w, _)) = checks.iter().find(|x| !x.1) {
            if crate::preload::trace() && *w == "identity: parser options" {
                eprintln!("boot-trace: {}: recorded parser options {:032x}, now {:032x}; options now: {:?}", c.name, rec.parse_options, crate::crate_image::parse_options(options), options);
            }
            if crate::preload::trace() && w.starts_with("identity: dependency") {
                eprintln!("boot-trace: {}: recorded dependencies {:?}, now {:?}", c.name, rec.deps, c.image_dep_names);
            }
            why.set(w);
            return None;
        }
        why.set("incomplete scan or root");
        if !rec.ahead.complete || rec.files.is_empty() || rec.files[0].path != c.root || rec.ahead.name != c.name || rec.ahead.mods.src != c.root {
            return None;
        }
        why.set("module probes");
        if rec.ahead.probes.iter().any(|(p, exists)| !self.probe_current(p, *exists)) {
            return None;
        }
        // The scan's full input set matters even for files subsequently cfg-stripped by collect.
        // No mod lexer is needed: unchanged bytes plus unchanged path choices close the graph.
        why.set("input files changed");
        let mut inputs = std::collections::BTreeMap::new();
        for (path, hash) in rec.ahead.inputs.iter().map(|(p, h)| (p, *h)).chain(rec.files.iter().map(|f| (&f.path, f.hash))) {
            if inputs.insert(path, hash).is_some_and(|old| old != hash) {
                return None;
            }
        }
        let inputs: Vec<_> = inputs.into_iter().map(|(p, h)| (p.as_str(), h)).collect();
        if !self.inputs_current(&inputs) {
            if crate::preload::trace() {
                let changed: Vec<&str> = inputs.iter().filter(|(p, h)| !self.input_current(p, *h)).map(|(p, _)| *p).take(5).collect();
                eprintln!("boot-trace: {}: changed inputs of {} ({} recorded): {}", c.name, path.display(), inputs.len(), changed.join(", "));
            }
            return None;
        }
        why.set("fingerprint / store name");
        let canon = crate::crate_image::canon_deps(c.image_dep_names.iter().map(|x| x.1.clone()).zip(deps.iter().copied()).collect());
        let fp = crate::crate_image::fingerprint(&c.name, &c.root, c.edition, c.proc_macro, &cfg, rec.file_hashes().into_iter(), &canon, rec.selection_hash);
        if path.file_name()?.to_str()? != front_store_name(options, &c.name, fp) {
            return None;
        }
        why.set("late inputs (include!/env!)");
        let present = std::iter::once(c.name.clone()).collect();
        if !ledger_current(&st, &present, &mut HashMap::new()) {
            return None;
        }
        // Offsets, lengths and kinds are checked here; an image of the current epoch needs no
        // payload checksum, and one of an earlier boot is checked at its first read
        // (Store::get_at) -- checksumming every image here touched all of their pages on the
        // boot path. Pin only after validation.
        // the file images: all in this store, else the record still certifies the fingerprint
        // (dependents restore; this crate is parsed)
        let restored = (|| -> Option<Vec<(String, crate::preload::Preparsed)>> {
            why.set("file image missing");
            let mut entries = HashMap::new();
            for f in &rec.files {
                let main = Cache::front_key(&f.path, f.hash);
                let part = Cache::front_part_key(&f.path, f.hash);
                for key in [main, part] {
                    let ix = st.index.binary_search_by_key(&key, |e| e.key).ok();
                    if key == main && ix.is_none() {
                        return None;
                    }
                    if let Some(ix) = ix {
                        let (kind, _) = st.get_at(ix, key)?;
                        if kind != KIND_FRONT_REF {
                            return None;
                        }
                        entries.insert(key, ix);
                    }
                }
            }
            let mapped = |key| front_file_entry(&st, *entries.get(&key)?, key);
            why.set("file image restore");
            let mut files = Vec::new();
            for mut f in rec.files.drain(..) {
                let (loc, img) = mapped(Cache::front_key(&f.path, f.hash))?;
                let mut pf = crate::front::restore(&mut f, img)?;
                pf.image = Some(loc);
                pf.sink = self.sink();
                if let Some((loc, part)) = mapped(Cache::front_part_key(&f.path, f.hash)) {
                    if !crate::front::apply_part(&f.path, &mut pf, part, &c.cfg, false) {
                        return None;
                    }
                    pf.part.get_mut()?.image = Some(loc);
                }
                if f.prep.idents.iter().any(|&(lo, hi)| lo > hi || hi as usize > pf.src.len()) {
                    return None;
                }
                let path = f.path.clone();
                files.push((
                    path,
                    crate::preload::Preparsed {
                        derive_failures: Vec::new(),
                        error: None,
                        parsed: Some((pf, f.used)),
                        prep: Some(f.prep),
                        mod_path: f.module,
                        src_len: f.src_len as usize,
                        verify: crate::front::verify().then_some(crate::front::verify_file),
                        // (restored from its image: no worker wrote one)
                        image_bytes: 0,
                    },
                ));
            }
            Some(files)
        })();
        let Some(files) = restored else {
            return Some(CrateImage { selection_hash: rec.selection_hash, fingerprint: fp, ahead: rec.ahead, files: Vec::new(), fp_only: true });
        };
        // Restore the late-input union too: otherwise a warm run's next flush could erase
        // include/env dependencies that no parser needed to read this time.
        replay_front_ledger(&st)?;
        // A macro expansion may have declared a module the textual prescan never saw.
        // Its loaded file still has a complete image and must be submitted to the loader.
        for (path, _) in &files {
            if !rec.ahead.files.contains(path) {
                rec.ahead.files.push(path.clone());
            }
        }
        Some(CrateImage { selection_hash: rec.selection_hash, fingerprint: fp, ahead: rec.ahead, files, fp_only: false })
    }
}
impl FrontImages {
    /// CrateImages::previous_files: the newest record of crate `c` (among its stores) whose
    /// identity is `c`'s -- name, root, edition, cfg, kind, dependencies and their fingerprints,
    /// parser options -- with a complete scan and current late inputs (include!/env!): its files'
    /// images by path, source hash and module path, each taken at most once, with its replay data
    /// (a file recorded without it is parsed). Taking one maps it as a crate image's file is
    /// (its lazily parsed part is not taken: the bodies are parsed on demand in this crate's
    /// scope). The record's late inputs are noted for the crate's next record.
    fn previous_files_of(&self, c: &crate::preload::PreCrate, deps: Option<&[u128]>, proc_fps: &[u128]) -> Option<crate::crate_image::PreviousFiles> {
        use crate::crate_image::{decode, FileMeta, Record};
        let tr = |path: &std::path::Path, why: &str| if crate::preload::trace() { eprintln!("boot-trace: {}: earlier record {} not taken: {}", c.name, path.display(), why); };
        let deps = deps.and_then(|d| self.full_deps(c, d));
        if deps.is_none() && proc_fps.is_empty() {
            tr(&self.dir, "dependency fingerprints");
            return None;
        }
        let options = &c.cfg.session.options;
        let mut cfg = c.cfg.set.clone();
        cfg.sort();
        let prefix = format!("{}-", c.name);
        let paths: Vec<_> = crate::store::stores_with_prefix(&self.dir, &prefix).into_iter()
            .filter(|p| p.file_name().is_some_and(|n| n.len() == prefix.len() + 20)).collect();
        let present: HashSet<String> = std::iter::once(c.name.clone()).collect();
        // every such record's files, the newest record's first (any one at a path and source hash
        // is the same parse)
        let mut stores: Vec<_> = paths.iter().filter_map(|p| { let st = Store::open_unmarked(p); if st.is_none() { tr(p, "open"); } st })
            .map(|st| (st.modified(), std::sync::Arc::new(st))).collect();
        stores.sort_by(|a, b| b.0.cmp(&a.0));
        let mut files: HashMap<(String, u128), (FileMeta, std::sync::Arc<Store>, usize)> = HashMap::new();
        for (_, st) in stores {
            let path = st.path.clone();
            let Some((KIND_FRONT_CRATE, b)) = st.get(front_crate_key(&c.name, &c.root)) else { continue };
            let Some(rec) = decode::<Record>(&b) else { tr(&path, "decode"); continue };
            let same = rec.name == c.name && rec.root == c.root && rec.edition == c.edition && rec.cfg == cfg && rec.proc_macro == c.proc_macro
                && rec.deps == c.image_dep_names && (deps.as_ref().is_some_and(|d| rec.dep_fps == *d) || rec.proc_fps.is_some_and(|p| proc_fps.contains(&p))) && rec.lazy_auto == crate::parser::lazy_auto()
                && rec.parse_options == crate::crate_image::parse_options(options) && rec.ahead.complete;
            if !same {
                if crate::preload::trace() {
                    let checks = [rec.name == c.name, rec.root == c.root, rec.edition == c.edition, rec.cfg == cfg, rec.proc_macro == c.proc_macro, rec.deps == c.image_dep_names,
                        deps.as_ref().is_some_and(|d| rec.dep_fps == *d), rec.proc_fps.is_some_and(|p| proc_fps.contains(&p)), rec.lazy_auto == crate::parser::lazy_auto(), rec.ahead.complete];
                    eprintln!("boot-trace: {}: earlier record {} not taken: identity {:?} (proc {:?} recorded {:?})", c.name, path.display(), checks, proc_fps.iter().map(|&x| x as u64).collect::<Vec<_>>(), rec.proc_fps.map(|x| x as u64));
                }
                continue;
            }
            if !ledger_current(&st, &present, &mut HashMap::new()) { tr(&path, "late inputs"); continue; }
            let before = files.len();
            for f in rec.files {
                if f.replay.0.is_empty() || files.contains_key(&(f.path.clone(), f.hash)) { continue; }
                let key = Cache::front_key(&f.path, f.hash);
                let Ok(ix) = st.index.binary_search_by_key(&key, |e| e.key) else { continue };
                if !matches!(st.get_at(ix, key), Some((KIND_FRONT_REF, _))) { continue; }
                files.insert((f.path.clone(), f.hash), (f, st.clone(), ix));
            }
            if files.len() == before { tr(&path, "no file with replay data"); continue; }
            replay_front_ledger(&st)?;
            if crate::preload::trace() { eprintln!("boot-trace: {}: parsed, unchanged files' images from {}", c.name, path.display()); }
        }
        if files.is_empty() { return None; }
        let sink = self.sink();
        let files = std::sync::Mutex::new(files);
        Some(std::sync::Arc::new(move |path: &str, hash: u128, module: &str| {
            let (mut f, st, ix) = files.lock().unwrap().remove(&(path.to_string(), hash))?;
            if f.module != module { return None; }
            let key = Cache::front_key(&f.path, f.hash);
            let (loc, img) = front_file_entry(&st, ix, key)?;
            let mut pf = crate::front::restore(&mut f, img)?;
            pf.image = Some(loc);
            pf.sink = sink.clone();
            if f.prep.idents.iter().any(|&(lo, hi)| lo > hi || hi as usize > pf.src.len()) { return None; }
            let used = crate::macros::MacroUse::from_replay(f.used.local, f.used.uses, &f.replay.0)?;
            // (a store an image is taken from is in use: prune keeps it)
            st.mark_used();
            Some(crate::preload::Preparsed {
                derive_failures: Vec::new(),
                error: None,
                parsed: Some((pf, used)),
                prep: Some(f.prep),
                mod_path: f.module,
                src_len: f.src_len as usize,
                verify: crate::front::verify().then_some(crate::front::verify_file),
                image_bytes: 0,
            })
        }))
    }

    /// Crate `c`'s dependency fingerprints in its record's order: `deps` are those of its
    /// dependencies loaded in this batch; the ones a partial collected restore kept are not
    /// in the batch (run.rs drops them from `image_deps`), their fingerprints come from the
    /// restored graph. None: a kept dependency's name is ambiguous.
    fn full_deps(&self, c: &crate::preload::PreCrate, deps: &[u128]) -> Option<Vec<u128>> {
        let kept = self.retained.lock().unwrap();
        if kept.is_empty() { return Some(deps.to_vec()); }
        let mut rest = deps.iter();
        let mut out = Vec::with_capacity(c.image_dep_names.len());
        for (_, name) in &c.image_dep_names {
            let mut m = kept.iter().filter(|(n, _)| n == name);
            match (m.next(), m.next()) {
                (Some(&(_, fp)), None) => out.push(fp),
                (None, _) => out.push(*rest.next()?),
                _ => return None,
            }
        }
        rest.next().is_none().then_some(out)
    }

    fn selected_image(&self, c: &crate::preload::PreCrate, deps: &[u128], selection: Option<(u128, &[String])>) -> Option<crate::crate_image::CrateImage> {
        let deps = &self.full_deps(c, deps)?;
        let options = &c.cfg.session.options;
        let certified = self.stores.lock().unwrap().get(&c.key()).cloned();
        if let Some(path) = certified {
            if let Some(image) = self.candidate(options, c, deps, &path, &std::cell::Cell::new(""), selection) { return Some(image); }
        }
        let prefix = format!("{}-", c.name);
        let paths: Vec<_> = crate::store::stores_with_prefix(&self.dir, &prefix).into_iter()
            .filter(|p| p.file_name().is_some_and(|n| n.len() == prefix.len() + 20)).collect();
        let why = std::cell::Cell::new("no store");
        let mut whys: Vec<String> = Vec::new();
        let mut fp_only = None;
        let r = paths.into_iter().find_map(|p| {
            let r = self.candidate(options, c, deps, &p, &why, selection);
            if r.as_ref().map_or(true, |i| i.fp_only) {
                whys.push(format!("{}: {}", p.file_name().and_then(|n| n.to_str()).unwrap_or("?"), why.get()));
            }
            match r {
                Some(i) if i.fp_only => {
                    fp_only.get_or_insert(i);
                    None
                }
                r => r,
            }
        });
        if r.is_none() && fp_only.is_some() && crate::preload::trace() {
            eprintln!("boot-trace: {}: parsed, fingerprint from its record ({})", c.name, whys.join("; "));
            return fp_only;
        }
        let r = r.or(fp_only);
        if r.is_none() && crate::preload::trace() {
            eprintln!("boot-trace: {}: crate image not used: {}", c.name, if whys.is_empty() { "no store".to_string() } else { whys.join("; ") });
        }
        r
    }
}
impl crate::crate_image::CrateImages for FrontImages {
    fn begin_load(&self, crates: &[crate::preload::PreCrate]) {
        let recipe = crate::crate_image::GraphRecipe::new(crates);
        if *self.begun.lock().unwrap() == Some(recipe.identity) { return; }
        *self.begun.lock().unwrap() = Some(recipe.identity);
        *self.certificate.lock().unwrap() = None;
        *self.hashes.lock().unwrap() = Some(HashMap::new());
        *self.probes.lock().unwrap() = Some(HashMap::new());
        self.stores.lock().unwrap().clear();
        let rejected = |why: &str| if crate::preload::trace() {
            eprintln!("relax front: graph certificate not restored: {}", why);
        };
        let Some(graph) = read_front_graph(&self.dir, recipe.identity).map(std::sync::Arc::new) else { rejected("store"); return; };
        *self.graph_read.lock().unwrap() = Some(graph.clone());
        if graph.identity != recipe.identity || graph.crates.len() != recipe.crates.len()
            || !graph.crates.iter().zip(&recipe.crates).all(|((key, _), expected)| key == expected)
            { rejected("recipe"); return; }
        // the module probes and the inputs' stats: thousands of stat calls, spread over threads
        let jobs = crate::preload::jobs().clamp(1, 8);
        let chunk = graph.probes.len().max(graph.inputs.len()).div_ceil(jobs).max(1);
        if graph.stamps.len() != graph.inputs.len() { rejected("input stamps"); return; }
        let g = &graph;
        let probes_ok = crate::pool::scope(|scope| {
            let workers: Vec<_> = (0..jobs).map(|k| scope.spawn(move || {
                let range = |n: usize| (k * chunk).min(n)..((k + 1) * chunk).min(n);
                let ok = g.probes[range(g.probes.len())].iter().all(|(p, exists)| self.probe_current(p, *exists));
                // An input whose stat is the recorded one is unchanged: its recorded hash goes in
                // the memo and its contents are not read. The others are hashed below.
                let trusted: Vec<_> = g.inputs[range(g.inputs.len())].iter().zip(&g.stamps[range(g.inputs.len())])
                    .filter(|((path, _), stamp)| stamp.is_some() && crate::vfs::file_stat(path) == **stamp).map(|((path, hash), _)| (path.clone(), *hash)).collect();
                (ok, trusted)
            })).collect();
            let mut ok = true;
            for w in workers {
                let (probes, trusted) = w.join().unwrap_or((false, Vec::new()));
                ok &= probes;
                let mut memo = self.hashes.lock().unwrap();
                memo.as_mut().unwrap().extend(trusted.into_iter().map(|(path, hash)| (path, Some(hash))));
            }
            ok
        });
        if !probes_ok {
            if crate::preload::trace() {
                if let Some((p, existed)) = graph.probes.iter().find(|(p, e)| !self.probe_current(p, *e)) {
                    rejected(&format!("probe {} was {}", p, existed));
                }
            }
            return;
        }
        let inputs: Vec<_> = graph.inputs.iter().map(|(p, h)| (p.as_str(), *h)).collect();
        if !self.inputs_current(&inputs) {
            if crate::preload::trace() {
                if let Some((p, _)) = inputs.iter().find(|(p, h)| !self.input_current(p, *h)) {
                    rejected(&format!("input {}", p));
                }
            }
            return;
        }
        let mut stores = self.stores.lock().unwrap();
        for (c, (key, fp)) in crates.iter().zip(&graph.crates) {
            stores.insert(key.clone(), self.dir.join(front_store_name(&c.cfg.session.options, &c.name, *fp)));
        }
        *self.certificate.lock().unwrap() = Some(graph);
        if crates.first().is_some_and(|c| c.cfg.session.runtime.profile) {
            eprintln!("relax front: graph certificate restored ({} crates)", crates.len());
        }
    }
    fn end_load(&self) {
        *self.base.lock().unwrap() = None;
        *self.records.lock().unwrap() = None;
        self.hashes.lock().unwrap().take();
        *self.probes.lock().unwrap() = None;
        self.stores.lock().unwrap().clear();
        *self.certificate.lock().unwrap() = None;
        *self.graph_read.lock().unwrap() = None;
        *self.begun.lock().unwrap() = None;
    }
    fn demand_image(&self, crates: &[crate::preload::PreCrate], graph: u128) -> Option<std::sync::Arc<crate::preload::DemandImage>> {
        let recipe = crate::crate_image::GraphRecipe::new(crates);
        let saved = self.front_graph(recipe.identity)?;
        if saved.identity != recipe.identity || saved.crates.iter().map(|(key, _)| key).ne(recipe.crates.iter()) { return None; }
        let image = saved.demand_image()?;
        if image.graph != graph || image.eager_prefix > crates.len() { return None; }
        let indexed: std::collections::BTreeSet<_> = image.files.iter().map(|f| (f.ci, f.path.as_str())).collect();
        if indexed.iter().any(|(ci, _)| *ci >= crates.len())
            || image.reached.iter().any(|(ci, p)| !indexed.contains(&(*ci, p.as_str())))
            || image.probes.iter().any(|(p, e)| !self.probe_current(p, *e)) {
            if crate::preload::trace() {
                for (p, e) in image.probes.iter().filter(|(p, e)| !self.probe_current(p, *e)) { eprintln!("boot-trace: context demand image: probe {} was {}", p, e); }
            }
            return None;
        }
        let late = image.late_inputs.iter().map(|(c, kind, name, hash)| {
            (c, *kind, name, *hash, crate::crates::late_value_now(c, *kind, name))
        }).collect::<Vec<_>>();
        if late.iter().any(|(_, _, _, hash, content)| crate::sip::late_hash(content.as_deref()) != *hash) {
            if crate::preload::trace() { eprintln!("boot-trace: context demand image: late input changed"); }
            return None;
        }
        let inputs = image.inputs.iter().map(|(p, h)| (p.as_str(), *h)).collect::<Vec<_>>();
        if !self.inputs_current(&inputs) {
            if crate::preload::trace() {
                for (p, h) in &image.inputs {
                    if !self.input_current(p, *h) { eprintln!("boot-trace: context demand image: input changed: {}", p); }
                }
            }
            return None;
        }
        // the graph's ledger (write_front_graph writes one beside every demand image)
        let st = Store::open(&front_graph_path(&self.dir, recipe.identity))?;
        let Some((KIND_LEDGER, payload)) = st.get(LEDGER_KEY) else { return None };
        let files = late.iter().filter(|(_, k, _, _, _)| crate::sip::late_base(*k) == crate::sip::LATE_FILE).map(|(_, _, p, _, _)| (*p).clone()).collect();
        replay_include_sites(&ledger_include_sites(&payload)?, &files);
        for (c, kind, name, _, content) in late { crate::sip::note_late_input(c, kind, name, content.as_deref()); }
        Some(image)
    }
    fn carried_demand_image(&self, crates: &[crate::preload::PreCrate]) -> Option<std::sync::Arc<crate::preload::DemandImage>> {
        let recipe = crate::crate_image::GraphRecipe::new(crates);
        let saved = self.front_graph(recipe.identity)?;
        if saved.identity != recipe.identity || saved.crates.iter().map(|(key, _)| key).ne(recipe.crates.iter()) { return None; }
        self.carried_demand(saved.demand_image(), crates, None)
    }
    fn take_demand_plan(&self, crates: &[crate::preload::PreCrate]) -> Option<std::sync::Arc<crate::preload::DemandPlan>> {
        let (identity, plan) = self.pending_plan.lock().unwrap().take()?;
        (identity == crate::crate_image::GraphRecipe::new(crates).identity).then_some(plan)
    }
    fn demand_parts(&self, crates: &[crate::preload::PreCrate], graph: u128) -> Option<crate::crate_image::DemandParts> {
        let recipe = crate::crate_image::GraphRecipe::new(crates);
        // a reordered load (load_order): the base graph's parts, each crate's taken at its position
        // there (a part is order-free: DemandPart::read); the plan validates each one as usual
        let (identity, graph, reordered) = match self.front_graph(recipe.identity) {
            Some(_) => (recipe.identity, graph, false),
            None => {
                let base = self.base.lock().unwrap();
                let base = base.as_ref().filter(|b| b.set == recipe.set)?;
                (base.identity, crate::preload::demand_recipe_identity(&base.pre), true)
            }
        };
        let Some(saved) = self.front_graph(identity) else { return None; };
        if saved.identity != identity || saved.crates.len() != crates.len() { return None; }
        // this load's crate k is the stored graph's crate from[k]
        let at: HashMap<_, usize> = saved.crates.iter().enumerate().map(|(j, (key, _))| (key, j)).collect();
        let from: Vec<usize> = recipe.crates.iter().map(|key| at.get(key).copied()).collect::<Option<_>>()?;
        if !reordered && from.iter().enumerate().any(|(k, &j)| k != j) { return None; }
        let Some(image) = saved.demand_image().filter(|image| image.graph == graph && image.parts.len() == crates.len()) else { return None; };
        let path = front_graph_path(&self.dir, identity);
        let store = Store::open(&path)?;
        // the graph's ledger (write_front_graph writes one beside every demand image)
        let Some((KIND_LEDGER, ledger)) = store.get(LEDGER_KEY) else { return None };
        let sites = ledger_include_sites(&ledger)?;
        let profile = crates.first().is_some_and(|c| c.cfg.session.runtime.profile);
        let keys = from.iter().zip(crates).map(|(&j, c)| {
            let part = &image.parts[j];
            let bytes = demand_part_header(&store, part.key)?;
            let part = crate::preload::DemandPart::read_header(part.key, &bytes)?;
            if let Some((p, _)) = part.probes.iter().find(|(p, e)| !self.probe_current(p, *e)) {
                if profile { eprintln!("rust-demand-part-invalid: {} probe {p}", c.name); }
                return None;
            }
            let inputs = part.inputs.iter().map(|(p, h)| (p.as_str(), *h)).collect::<Vec<_>>();
            if !self.inputs_current(&inputs) {
                if profile { for (p, h) in &inputs { if !self.input_current(p, *h) { eprintln!("rust-demand-part-invalid: {} input {p}", c.name); } } }
                return None;
            }
            let late = part.late_inputs.iter().map(|(c, kind, name, hash)| {
                (c, *kind, name, *hash, crate::crates::late_value_now(c, *kind, name))
            }).collect::<Vec<_>>();
            if let Some((_, kind, name, _, _)) = late.iter().find(|(_, _, _, hash, content)| crate::sip::late_hash(content.as_deref()) != *hash) {
                if profile { eprintln!("rust-demand-part-invalid: {} late {kind} {name}", c.name); }
                return None;
            }
            let files = late.iter().filter(|(_, k, _, _, _)| crate::sip::late_base(*k) == crate::sip::LATE_FILE).map(|(_, _, p, _, _)| (*p).clone()).collect();
            replay_include_sites(&sites, &files);
            for (c, kind, name, _, content) in late { crate::sip::note_late_input(c, kind, name, content.as_deref()); }
            Some(part.key)
        }).collect::<Vec<_>>();
        let valid = keys.iter().map(Option::is_some).collect::<Vec<_>>();
        if profile && reordered {
            eprintln!("rust-demand-parts: reordered load takes {} of {} stored parts ({} moved)", valid.iter().filter(|v| **v).count(), crates.len(), from.iter().enumerate().filter(|(k, j)| k != *j).count());
        }
        // Stale parts are comparison evidence only, never reusable input. Keep
        // their old demand-out/export sets to validate an edited local selection.
        let keys = from.iter().map(|&j| Some(image.parts[j].key)).collect::<Vec<_>>();
        let path = front_graph_path(&self.dir, identity);
        let crates_profile = crates.first().is_some_and(|c| c.cfg.session.runtime.profile);
        let crate_names = crates.iter().map(|c| c.name.clone()).collect::<Vec<_>>();
        let image_dir = self.dir.clone();
        let last = crates.len().saturating_sub(1);
        // (a reordered load takes its new last crate in full: always sound, and nothing waits for
        // the closure, which records what it would defer for the next start)
        let last_selected = reordered || image.files.iter().filter(|f| f.ci == last).all(|f| image.reached.contains(&(last, f.path.clone())));
        Some(crate::crate_image::DemandParts { valid, last_selected, load: std::sync::Arc::new(move || {
            let _profile = crate::load_profile::span(crates_profile, "rust-demand-parts", "load");
            let store = Store::open(&path);
            let opened = demand::OpenStores::new();
            let chunk = keys.len().div_ceil(crate::preload::jobs().max(1)).max(1);
            crate::pool::scope(|scope| {
                let handles = keys.chunks(chunk).zip(crate_names.chunks(chunk)).enumerate().map(|(n, (keys, names))| {
                    let store = &store;
                    let image_dir = &image_dir;
                    let opened = &opened;
                    scope.spawn(move || { keys.iter().zip(names).enumerate().map(|(i, (key, name))| {
                        let key = (*key)?;
                        let (kind, bytes) = store.as_ref()?.get(key)?;
                        if kind != KIND_DEMAND_PART { return None; }
                        let mut images = demand::ReadImages::new(opened);
                        let part = crate::preload::DemandPart::read(key, &bytes, n * chunk + i, &mut |name, key| images.get(image_dir, name, key));
                        if crates_profile && part.is_none() { eprintln!("rust-demand-part-invalid: {name} payload decode"); }
                        part.map(std::sync::Arc::new)
                    }).collect::<Vec<_>>() })
                }).collect::<Vec<_>>();
                handles.into_iter().flat_map(|h| h.join().expect("demand part reader")).collect()
            })
        }) })
    }

    fn crate_image(&self, c: &crate::preload::PreCrate, deps: &[u128]) -> Option<crate::crate_image::CrateImage> {
        self.selected_image(c, deps, None)
    }
    fn previous_files(&self, c: &crate::preload::PreCrate, deps: Option<&[u128]>, proc_fps: &[u128]) -> Option<crate::crate_image::PreviousFiles> {
        self.previous_files_of(c, deps, proc_fps)
    }
    fn retained_proc_macros(&self) -> Vec<(String, u128)> {
        self.retained_proc.lock().unwrap().clone()
    }
    fn crate_image_selected(&self, c: &crate::preload::PreCrate, deps: &[u128], plan: u128, deferred: &[String]) -> Option<crate::crate_image::CrateImage> {
        self.selected_image(c, deps, Some((plan, deferred)))
    }
}
/// Restore a front image's late inputs and include sites. Whole crate images and unchanged-file
/// images both bypass expansion, so the ledger names each included file's includer.
fn replay_front_ledger(st: &Store) -> Option<()> {
    let (kind, b) = st.get(LEDGER_KEY)?;
    if kind != KIND_LEDGER {
        return None;
    }
    let mut d = D { b: &b, p: 0 };
    let n = d.u32()?;
    let mut files = HashSet::default();
    for _ in 0..n {
        let c = d.str()?;
        let k = d.u8()?;
        let name = d.str()?;
        let _hash = d.u128()?;
        crate::sip::note_late_input(c, k, name, crate::crates::late_value_now(c, k, name).as_deref());
        if crate::sip::late_base(k) == crate::sip::LATE_FILE { files.insert(name.to_string()); }
    }
    replay_include_sites(&ledger_include_sites(&b)?, &files);
    Some(())
}
impl Cache {
    /// Certify complete boot inputs even when the crate must be parsed again. Ordinary files
    /// shared with the proc-macro host need images in this world's own crate store as well.
    pub fn record_front_crates(&mut self, prog: &crate::program::Program) {
        self.record_front_crates_until(prog, &|| false);
    }

    /// record_front_crates in a mid-run write: `stop` is asked before each crate still to record;
    /// yes leaves the rest to a later write (false comes back). (A large app's first mid-run write on a
    /// cold start held the owner 100-400 ms here, after its first frame: where a live session's first edits
    /// come.)
    pub fn record_front_crates_until(&mut self, prog: &crate::program::Program, stop: &dyn Fn() -> bool) -> bool {
        for ci in 0..self.crate_path.len() {
            let Some(c) = prog.crates.get(ci) else { continue };
            let key = front_crate_key(prog.syms.str(c.name), c.root_path());
            if self.mode == Mode::ReadOnly || self.has_index(&key) || self.pending_keys.contains(&key) {
                continue;
            }
            if stop() { return false; }
            if let Some(rec) = front_record(prog, ci, |k| self.fps.get(k).copied()) {
                for (_, i, _) in prog.front_files.iter().filter(|(k, _, _)| *k as usize == ci) {
                    let f = &prog.files[*i];
                    let path = &prog.file_paths[*i];
                    let part = f.part.get().and_then(|p| p.image.as_ref());
                    self.push_front_refs(ci as u32, path, f.source_hash(path), f.image.as_ref(), part);
                }
                self.pending_keys.insert(key);
                self.push_pending(ci as u32, NewEntry { key, kind: KIND_FRONT_CRATE, payload: crate::crate_image::encode(&rec) });
            }
        }
        true
    }

    /// Records per-crate `#[link]` attributes and `#[global_allocator]` static locations into each
    /// crate's front store (`KIND_LINK_META`).
    pub fn record_link_meta(&mut self, prog: &crate::program::Program) {
        self.record_link_meta_until(prog, &|| false);
    }

    /// `record_link_meta` in a mid-run write: `stop` is asked before each crate still to record.
    pub fn record_link_meta_until(&mut self, prog: &crate::program::Program, stop: &dyn Fn() -> bool) -> bool {
        if self.mode == Mode::ReadOnly || prog.has_edit_versions() || !file_crates_monotonic(prog) {
            return true;
        }
        for ci in 0..self.crate_path.len() {
            let Some(c) = prog.crates.get(ci) else { continue };
            let key = link_meta_key(prog.syms.str(c.name), c.root_path());
            if self.has_index(&key) || self.pending_keys.contains(&key) {
                continue;
            }
            if stop() { return false; }
            let meta = get_or_scan_crate_link_meta(prog, ci, None);
            self.pending_keys.insert(key);
            self.push_pending(ci as u32, NewEntry { key, kind: KIND_LINK_META, payload: encode_link_meta(&meta) });
        }
        true
    }
}

/// Cached per-crate `#[link]` attributes and `#[global_allocator]` static locations stored under
/// `KIND_LINK_META` in each crate's front store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CrateLinkMeta {
    pub(crate) file_count: u32,
    pub(crate) link_libs: Vec<(String, bool)>,
    pub(crate) allocators: Vec<(u32, u32)>,
}

const LINK_META_VERSION: u8 = 1;

/// In-process memo of per-crate `CrateLinkMeta`, keyed by `(front_graph.identity, crate_index)`.
/// Avoids repeating the scan across boot `link_libraries`, `Cache::open_collected`'s
/// `global_allocator`, domain startup `link_libraries`, and `record_link_meta`.
static LINK_META_MEMO: relax_session::sync::Mutex<Option<HashMap<(u128, u32), CrateLinkMeta>>> = relax_session::sync::Mutex::new(None);

fn link_meta_key(name: &str, root: &str) -> u128 {
    let mut h = Sip128::new();
    h.str("front-link-meta-v1");
    h.u128(crate::dirs::anchors_key());
    h.u32(crate::crate_image::VERSION);
    h.u128(crate::codegen_id::front_id());
    h.str(name);
    h.str(&crate::dirs::anchored(root));
    h.finish128()
}

fn encode_link_meta(meta: &CrateLinkMeta) -> Vec<u8> {
    use crate::crate_image::Codec;
    let mut w = Vec::new();
    LINK_META_VERSION.put(&mut w);
    meta.file_count.put(&mut w);
    (meta.link_libs.len() as u32).put(&mut w);
    for (name, fw) in &meta.link_libs {
        name.put(&mut w);
        (*fw as u8).put(&mut w);
    }
    (meta.allocators.len() as u32).put(&mut w);
    for &(local_ord, item_id) in &meta.allocators {
        local_ord.put(&mut w);
        item_id.put(&mut w);
    }
    w
}

fn decode_link_meta(bytes: &[u8]) -> Option<CrateLinkMeta> {
    use crate::crate_image::{Codec, Decode};
    let mut r = Decode::new(bytes);
    if u8::get(&mut r)? != LINK_META_VERSION { return None; }
    let file_count = u32::get(&mut r)?;
    let n_libs = u32::get(&mut r)? as usize;
    let mut link_libs = Vec::with_capacity(n_libs.min(1024));
    for _ in 0..n_libs {
        let name = String::get(&mut r)?;
        let fw = match u8::get(&mut r)? { 0 => false, 1 => true, _ => return None };
        link_libs.push((name, fw));
    }
    let n_allocs = u32::get(&mut r)? as usize;
    let mut allocators = Vec::with_capacity(n_allocs.min(64));
    for _ in 0..n_allocs {
        let local_ord = u32::get(&mut r)?;
        let item_id = u32::get(&mut r)?;
        allocators.push((local_ord, item_id));
    }
    r.bytes.is_empty().then_some(CrateLinkMeta { file_count, link_libs, allocators })
}

fn file_crates_monotonic(prog: &crate::program::Program) -> bool {
    prog.file_crate.len() == prog.files.len() && prog.file_crate.windows(2).all(|w| w[0] <= w[1])
}

fn crate_file_range(prog: &crate::program::Program, ci: usize) -> std::ops::Range<usize> {
    let fc = &prog.file_crate;
    let start = fc.partition_point(|&k| (k as usize) < ci);
    let end = start + fc[start..].partition_point(|&k| (k as usize) == ci);
    start..end
}

fn scan_crate_link_meta(prog: &crate::program::Program, ci: usize) -> CrateLinkMeta {
    let range = crate_file_range(prog, ci);
    let file_count = (range.end - range.start) as u32;
    let mut link_libs = Vec::new();
    let mut allocators = Vec::new();
    let cfg = prog.crates.get(ci).map(|c| &c.cfg);
    for (local_ord, fi) in range.enumerate() {
        let Some(f) = prog.files.get(fi) else { continue };
        if let Some(cfg) = cfg {
            crate::run::scan_file_link_attrs(prog, fi, f, cfg, &mut link_libs);
        }
        for (item_idx, it) in f.ast.items.iter().enumerate() {
            if !matches!(it.kind, crate::ast::ItemKind::Static(..)) { continue; }
            let item_id = item_idx as u32;
            let Some(&d) = prog.item_defs.get(&(fi as u32, item_id)) else { continue };
            let def = prog.def(d);
            if def.kind == DefKind::Static && def.krate == ci as u32
                && crate::lang_items::has_attr(prog, fi as u32, f.ast.list(it.attrs), "global_allocator")
            {
                allocators.push((local_ord as u32, item_id));
            }
        }
    }
    CrateLinkMeta { file_count, link_libs, allocators }
}

fn get_or_scan_crate_link_meta(prog: &crate::program::Program, ci: usize, collected: Option<&CollectedCache>) -> CrateLinkMeta {
    let range = crate_file_range(prog, ci);
    let expected_files = (range.end - range.start) as u32;
    let graph_id = prog.front_graph.as_ref().map(|g| g.identity);
    if let Some(gid) = graph_id {
        if let Some(hit) = LINK_META_MEMO.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
            .and_then(|m| m.get(&(gid, ci as u32)))
            .filter(|meta| meta.file_count == expected_files)
            .cloned()
        {
            return hit;
        }
    }
    let from_disk = collected.and_then(|cc| cc.front_store(ci)).and_then(|st| {
        let c = prog.crates.get(ci)?;
        let key = link_meta_key(prog.syms.str(c.name), c.root_path());
        match st.get(key) {
            Some((KIND_LINK_META, bytes)) => decode_link_meta(&bytes).filter(|m| m.file_count == expected_files),
            _ => None,
        }
    });
    let meta = match from_disk {
        Some(meta) => {
            if crate::preload::VERIFY.get().is_some() {
                let live = scan_crate_link_meta(prog, ci);
                assert_eq!(meta, live, "KIND_LINK_META mismatch for crate {}", prog.crates.get(ci).map_or("?", |c| prog.syms.str(c.name)));
            }
            meta
        }
        None => scan_crate_link_meta(prog, ci),
    };
    if let Some(gid) = graph_id {
        crate::zone_alloc::kept_with(|| {
            let mut guard = LINK_META_MEMO.lock().unwrap_or_else(|e| e.into_inner());
            guard.get_or_insert_with(HashMap::new).insert((gid, ci as u32), meta.clone());
        });
    }
    meta
}

/// Cached `#[link]` libraries across `crates` (None: every crate), reading `KIND_LINK_META` from
/// `collected` front stores and `LINK_META_MEMO` so warm launches avoid faulting AST item pages.
/// Returns `None` when a live scan is required (`prog` edited or non-monotonic file order).
pub(crate) fn cached_link_attr_libs(
    prog: &crate::program::Program,
    crates: Option<&std::collections::HashSet<u32>>,
    collected: Option<&CollectedCache>,
) -> Option<Vec<(String, bool)>> {
    if prog.has_edit_versions() || !file_crates_monotonic(prog) {
        return None;
    }
    let mut out: Vec<(String, bool)> = Vec::new();
    for ci in 0..prog.crates.len() {
        if crates.is_some_and(|sel| !sel.contains(&(ci as u32))) { continue; }
        let meta = get_or_scan_crate_link_meta(prog, ci, collected);
        for (name, fw) in meta.link_libs {
            if !out.iter().any(|l| l.0 == name && l.1 == fw) {
                out.push((name, fw));
            }
        }
    }
    Some(out)
}

/// Cached `#[global_allocator]` static linked by `root_crate`, matching
/// `crate::jit::global_allocator_linked_by` without touching AST/token/attr arrays on cache hits.
pub(crate) fn cached_global_allocator(
    prog: &crate::program::Program,
    root_crate: u32,
    collected: Option<&CollectedCache>,
) -> Option<DefId> {
    if prog.has_edit_versions() || !file_crates_monotonic(prog) {
        return crate::jit::global_allocator_linked_by(prog, root_crate);
    }
    let mut best: Option<DefId> = None;
    for ci in 0..prog.crates.len() {
        if !prog.crate_sees(root_crate, ci as u32) { continue; }
        let meta = get_or_scan_crate_link_meta(prog, ci, collected);
        if meta.allocators.is_empty() { continue; }
        let range = crate_file_range(prog, ci);
        for &(local_ord, item_id) in &meta.allocators {
            let fi = range.start + local_ord as usize;
            if fi >= range.end {
                return crate::jit::global_allocator_linked_by(prog, root_crate);
            }
            let Some(&d) = prog.item_defs.get(&(fi as u32, item_id)) else {
                return crate::jit::global_allocator_linked_by(prog, root_crate);
            };
            let def = prog.def(d);
            if def.kind != DefKind::Static || def.krate != ci as u32 {
                return crate::jit::global_allocator_linked_by(prog, root_crate);
            }
            best = Some(best.map_or(d, |b| b.min(d)));
        }
    }
    best
}

/// Shared record validation for load-time writes and later cache flushes.
fn front_record(prog: &crate::program::Program, ci: usize, fingerprint: impl Fn(usize) -> Option<u128>) -> Option<crate::crate_image::Record> {
    front_record_from(&FrontRecordView::new(prog, ci, fingerprint)?)
}

/// A completed crate's immutable inputs, independent of Program's growing vectors: metadata
/// and where its files' images are, no parsed arrays. Freeze the shared input ledgers now,
/// not when a worker eventually runs.
struct FrontRecordView {
    session: std::sync::Arc<crate::Session>,
    name: String,
    root: String,
    edition: u16,
    cfg: Vec<String>,
    proc_macro: bool,
    ahead: Vec<u8>,
    probes: Vec<(String, bool)>,
    metadata: Vec<(usize, Vec<u8>)>,
    files: Vec<FrontRecordFile>,
    deps: Option<Vec<(String, String)>>,
    dep_fps: Option<Vec<u128>>,
    fingerprint: Option<u128>,
    selection_hash: u128,
    proc_fps: Option<u128>,
}

struct FrontRecordFile {
    index: usize,
    path: String,
    hash: u128,
    fragment: bool,
    /// the file's image and its lazily parsed part's (None: on the heap)
    image: Option<crate::parser::ImageLoc>,
    part: Option<crate::parser::ImageLoc>,
}

impl FrontRecordView {
    fn new(prog: &crate::program::Program, ci: usize, fingerprint: impl Fn(usize) -> Option<u128>) -> Option<Self> {
        let c = prog.crates.get(ci)?;
        let deps = prog.front_dep_names.get(ci).cloned();
        // each dependency as the crate its (extern alias, crate name) pair binds in c.deps --
        // the crate index the load's fingerprint (stable::loaded_crate_fingerprint) and the
        // preload's image deps use -- not the first crate of that name: a graph can hold two
        // crates of one name (an app: cfg-if 1.0.4 and 1.0.5), and an alias can be both std's and
        // a renamed dependency's (brotli-decompressor's `alloc` = alloc-no-stdlib). Either made the
        // record's fingerprint differ from the load's every run, so no front graph certificate
        // was ever written and each warm load of a large app re-validated its 3,500 files.
        let binds = |alias: &str, name: &str| c.deps.iter().find(|&&(a, k)| prog.syms.str(a) == alias
            && prog.crates.get(k as usize).is_some_and(|d| prog.syms.str(d.name) == name)).map(|&(_, k)| k as usize);
        let dep_fps = deps.as_ref().and_then(|deps|
            deps.iter().map(|(alias, name)| binds(alias, name).and_then(&fingerprint)).collect());
        Some(Self {
            session: prog.session.clone(), name: prog.syms.str(c.name).to_owned(), root: c.root_path().to_owned(),
            edition: c.edition, cfg: c.cfg.set.clone(), proc_macro: c.proc_macro,
            ahead: prog.front_ahead.get(ci).cloned().unwrap_or_default(),
            probes: prog.front_probes.get(ci).cloned().unwrap_or_default(),
            metadata: prog.front_files.iter().filter(|(k, _, _)| *k as usize == ci).map(|(_, i, b)| (*i, b.clone())).collect(),
            files: prog.file_crate.iter().enumerate().filter(|(_, k)| **k as usize == ci).map(|(i, _)| {
                let f = &prog.files[i];
                FrontRecordFile {
                    index: i, path: prog.file_paths[i].clone(), hash: f.source_hash(&prog.file_paths[i]), fragment: prog.front_macro_fragments.contains(&i),
                    image: f.image.clone(), part: f.part.get().and_then(|p| p.image.clone()),
                }
            }).collect(),
            deps, dep_fps, fingerprint: fingerprint(ci), selection_hash: c.context.fingerprint(),
            proc_fps: crate::crate_image::proc_fps(prog.crates.iter().enumerate().filter(|(_, d)| d.proc_macro)
                .map(|(k, d)| (prog.syms.str(d.name).to_owned(), fingerprint(k)))),
        })
    }
}

fn front_record_from(prog: &FrontRecordView) -> Option<crate::crate_image::Record> {
    let _mem = crate::memstat::tag(crate::memstat::Tag::FrontRecord);
    let options = &prog.session.options;
    use crate::crate_image::{decode, FileMeta, Record};
    let name = &prog.name;
    let _profile = crate::load_profile::span(prog.session.runtime.profile, "front-load-record", &name);
    let Some(mut ahead) = decode::<crate::preload::CrateAhead>(&prog.ahead) else { return None };
    ahead.probes.extend(prog.probes.iter().cloned());
    ahead.inputs.sort(); ahead.inputs.dedup();
    ahead.probes.sort(); ahead.probes.dedup();
    let mut files = Vec::new();
    let mut indices = Vec::new();
    let mut valid = true;
    for (i, bytes) in &prog.metadata {
        let Some(f) = decode::<FileMeta>(bytes) else {
            valid = false;
            break;
        };
        let loaded = prog.files.binary_search_by_key(i, |f| f.index).ok().map(|j| &prog.files[j]);
        if loaded.map(|f| &f.path) != Some(&f.path)
            || loaded.map(|pf| pf.hash) != Some(f.hash)
            || files.iter().any(|x: &FileMeta| x.path == f.path)
        {
            valid = false;
            break;
        }
        files.push(f);
        indices.push(*i);
    }
    let actual: Vec<_> = prog.files.iter().filter_map(|f| (!f.fragment).then_some(f.index)).collect();
    let ordered = indices == actual;
    if !ahead.complete || !valid || files.is_empty() || !ordered {
        if crate::preload::trace() {
            let why = if !ahead.complete { "incomplete scan" } else if !valid { "invalid or duplicate file metadata" } else if files.is_empty() { "no files" } else { "loaded files differ from the recorded ones (unknown files)" };
            eprintln!("boot-trace: {}: no crate image recorded: {}", name, why);
            if !ordered {
                for &index in actual.iter().filter(|index| !indices.contains(index)) {
                    let f = &prog.files[prog.files.binary_search_by_key(&index, |f| f.index).unwrap()];
                    eprintln!("boot-trace: {}: unrecorded file {}", name, f.path);
                }
            }
        }
        return None;
    }
    // the dependencies as the next run's preload sees them (not the extern crate aliases
    // the sources add while loading)
    let deps = prog.deps.clone()?;
    let dep_fps = prog.dep_fps.clone()?;
    let mut cfg = prog.cfg.clone();
    cfg.sort();
    let rec = Record {
        name: name.clone(),
        root: prog.root.clone(),
        edition: prog.edition,
        cfg,
        proc_macro: prog.proc_macro,
        deps,
        dep_fps,
        lazy_auto: crate::parser::lazy_auto(),
        parse_options: crate::crate_image::parse_options(options),
        ahead,
        files,
        selection_hash: prog.selection_hash,
        proc_fps: prog.proc_fps,
    };
    let canon = crate::crate_image::canon_deps(rec.deps.iter().map(|x| x.1.clone()).zip(rec.dep_fps.iter().copied()).collect());
    let fp = crate::crate_image::fingerprint(&name, &rec.root, rec.edition, rec.proc_macro, &rec.cfg, rec.file_hashes().into_iter(), &canon, rec.selection_hash);
    if fp != prog.fingerprint? {
        if crate::preload::trace() {
            eprintln!("boot-trace: {}: no crate image recorded: fingerprint differs from the cache's", name);
        }
        return None;
    }
    Some(rec)
}

/// A front image entry of store `st` (index entry `e`, key `key`), mapped for the rest of the
/// process: inline (a demand part's) or a file's image a reference names (front_run.rs). The
/// location is Some for a file's image. `check`: verify the payload checksums now; else
/// structure only here (bounds; the image reader checks every section), the payload proven by
/// Store::get_at (its epoch, or a check at its first read).
fn front_entry(st: &std::sync::Arc<Store>, e: usize, key: u128, check: bool) -> Option<(Option<crate::parser::ImageLoc>, &'static [u8])> {
    let (kind, b) = st.get_mapped_at(e, key)?;
    if check && !st.verify_at(e) {
        return None;
    }
    match kind {
        KIND_FRONT_REF => {
            let (loc, img) = front_run::resolve(st.path.parent()?, b, check)?;
            Some((Some(loc), img))
        }
        KIND_FRONT => {
            pin_front(st);
            // SAFETY: the store (and its mapping) is kept alive above for the rest of the
            // process, and a committed payload never changes (store.rs)
            Some((None, unsafe { std::slice::from_raw_parts(b.as_ptr(), b.len()) }))
        }
        _ => None,
    }
}

/// front_entry with both checksums verified first.
fn checked_front_entry(st: &std::sync::Arc<Store>, e: usize, key: u128) -> Option<&'static [u8]> {
    front_entry(st, e, key, true).map(|x| x.1)
}

/// A file's image (a reference entry), with its location.
fn front_file_entry(st: &std::sync::Arc<Store>, e: usize, key: u128) -> Option<(crate::parser::ImageLoc, &'static [u8])> {
    match front_entry(st, e, key, false)? {
        (Some(loc), img) => Some((loc, img)),
        (None, _) => None,
    }
}

/// Load-time writer of crate records: a crate whose fingerprint is known (its dependencies are
/// complete) gets its record and references to its files' images (written and mapped when
/// each file was published) on a bounded worker pool. Writes use the same append and
/// late-input ledger path as mid-run flushes.
#[derive(Default)]
pub struct ColdFront {
    fps: Vec<Option<u128>>,
    pending: Vec<usize>,
    writers: Option<FrontWriters>,
    /// crates whose record was written
    records: usize,
    /// boot: the crate records are written after the first present, not while the load runs
    /// (`finish_mode` hands them over, see `DeferredFront`)
    hold: bool,
}
impl ColdFront {
    pub fn enabled(options: &crate::options::Options) -> bool {
        matches!(mode_from_env(options), Some(Mode::On | Mode::Verify))
    }

    pub fn loaded(&mut self, prog: &crate::program::Program, krate: u32) {
        if !Self::enabled(&prog.session.options) || !prog.record_front { return; }
        self.hold = true;
        self.loaded_in(prog, krate, crate::dirs::cache_dir());
    }

    fn loaded_in(&mut self, prog: &crate::program::Program, krate: u32, dir: PathBuf) {
        let ci = krate as usize;
        let _profile = crate::load_profile::span(prog.session.runtime.profile, "front-load-crate", prog.syms.str(prog.crates[ci].name));
        self.fps.resize(prog.crates.len(), None);
        if self.fps.get(ci) != Some(&None) { return; }
        // Only a load-completion callback makes a crate eligible: merely having a crate
        // index does not mean its files (or its proc_macro flag) are final yet.
        if !self.pending.contains(&ci) { self.pending.push(ci); }
        loop {
            let mut progress = false;
            let mut i = 0;
            while i < self.pending.len() {
                let ci = self.pending[i];
                if let Some(fp) = crate::stable::loaded_crate_fingerprint(prog, ci, &self.fps) {
                    self.fps[ci] = Some(fp);
                    self.pending.remove(i);
                    self.enqueue(prog, ci, &dir);
                    progress = true;
                } else {
                    i += 1;
                }
            }
            if !progress { break; }
        }
    }

    pub fn finish(&mut self, prog: &mut crate::program::Program) {
        if !Self::enabled(&prog.session.options) || !prog.record_front { return; }
        self.finish_mode(prog, crate::dirs::cache_dir(), true);
    }

    #[cfg(test)]
    pub(crate) fn finish_in(&mut self, prog: &mut crate::program::Program, dir: PathBuf) {
        self.finish_mode(prog, dir, false);
    }

    fn finish_mode(&mut self, prog: &mut crate::program::Program, dir: PathBuf, deferred: bool) {
        let _profile = crate::load_profile::span(prog.session.runtime.profile, "front-load-finish", "main");
        self.fps.resize(prog.crates.len(), None);
        // On-demand/shared crates can miss the driver's completion callbacks; cycles also
        // cannot become ready incrementally. Once loading succeeds, use the authoritative
        // full-program calculation for everything left, just as Cache::open does.
        // A complete incremental set skips the full hash pass; its writes are already
        // queued and normally complete before this final join.
        if self.fps.iter().any(Option::is_none) {
            let remaining: Vec<_> = self.fps.iter().enumerate().filter_map(|(ci, fp)| fp.is_none().then_some(ci)).collect();
            if prog.session.runtime.profile {
                for &ci in &remaining {
                    let c = &prog.crates[ci];
                    let waiting: Vec<_> = c.deps.iter().filter(|(_, k)| *k as usize != ci && self.fps.get(*k as usize).copied().flatten().is_none())
                        .map(|(_, k)| prog.crates.get(*k as usize).map_or("?", |c| prog.syms.str(c.name))).collect();
                    let why = if !self.pending.contains(&ci) { "no completion callback" }
                        else { "dependency pending" };
                    // Buffer diagnostics with the timeline; stderr must not serialize
                    // this measured phase just to explain why a crate is pending.
                    let _profile = crate::load_profile::span(true, "front-record-pending",
                        &format!("{}: {}; waiting for {}", prog.syms.str(c.name), why, waiting.join(", ")));
                }
            }
            let fps = {
                let _profile = crate::load_profile::span(prog.session.runtime.profile, "front-finish-fingerprints", "main");
                crate::stable::crate_fingerprints(prog)
            };
            self.fps = fps.iter().copied().map(Some).collect();
            self.pending.clear();
            for ci in remaining { self.enqueue(prog, ci, &dir); }
        }
        // The boot hands its crate records and the graph over to the writer that runs after the first
        // present (or at a quit): a record is a function of the parse, so a crate is restored for this
        // run's cache open as soon as its record is queued; a run killed before the writer ran leaves
        // no record, which the next run sees as absent (a cold load, never a stale one).
        let mut deferred_writers = None;
        let written = if deferred {
            if let Some(w) = self.writers.take() {
                let queued = w.queued.clone();
                deferred_writers = Some(w);
                queued
            } else { Vec::new() }
        } else {
            let _wait = crate::load_profile::span(prog.session.runtime.profile, "front-record-wait", "main");
            self.writers.take().map_or_else(Vec::new, |mut writers| writers.finish())
        };
        for ci in written {
            // front_restored means a current record, not necessarily a no-parse load.
            prog.front_restored[ci] = true;
            self.records += 1;
        }
        // A partial restore can rebuild its entire suffix from older crate images
        // (for example after reverting an edit), leaving front_ahead empty. The
        // writer still needs this load's fingerprints and whole-plan demand
        // proof. It commits them before the post-present collected certificate.
        let _capture = crate::load_profile::span(prog.session.runtime.profile, "front-load-graph-capture", "main");
        if let Some(job) = FrontGraphWrite::capture(prog, &dir, &self.fps) {
            // The demand plan's record (namespaces, identities, contributions: seconds under
            // load) is prepared now, in the background, not by the first write after present:
            // a run quit soon after present (a quick close, a harness's SIGTERM) left it to the
            // exit, whose graph write then outlived the kill and every relaunch was unrestored.
            // The graph itself is written now too, on that thread: every crate store it
            // certifies was joined above. Waiting for the first write after present lost it
            // to a quit soon after present (the mini's harness: SIGTERM at present + 0.5 s,
            // KILL 5 s later; an app's exit is busy for longer), and a relaunch without the
            // certificate re-parsed every file although each crate's images were on disk.
            // A write that cannot record yet stays queued for the post-present or exit writer.
            if deferred {
                DEFERRED_FRONT.lock().unwrap().push(DeferredFront { writers: deferred_writers.take(), graph: Some(job) });
            } else {
                if let Some(p) = &job.demand {
                    if !crate::owner::is_owner() { let _ = p.settle(); }
                }
                write_front_graph(&job);
            }
        } else if let Some(w) = deferred_writers.take() {
            DEFERRED_FRONT.lock().unwrap().push(DeferredFront { writers: Some(w), graph: None });
        }
    }

    fn enqueue(&mut self, prog: &crate::program::Program, ci: usize, dir: &std::path::Path) {
        let _profile = crate::load_profile::span(prog.session.runtime.profile, "front-record-enqueue", prog.syms.str(prog.crates[ci].name));
        // a crate loaded from its image (or a collected graph): its store has its record and
        // its files' references
        if prog.front_ahead.get(ci).is_some_and(|a| a.is_empty()) {
            if crate::preload::trace() { eprintln!("boot-trace: {}: no crate record: loaded from an image", prog.syms.str(prog.crates[ci].name)); }
            return;
        }
        let Some(view) = FrontRecordView::new(prog, ci, |k| self.fps.get(k).copied().flatten()) else {
            if crate::preload::trace() { eprintln!("boot-trace: {}: no crate record: no view", prog.syms.str(prog.crates[ci].name)); }
            return;
        };
        let path = dir.join(front_store_name(&prog.session.options, &view.name, self.fps[ci].unwrap()));
        let late = crate::sip::late_inputs();
        let marks = front_run::run_marks();
        let hold = self.hold;
        self.writers.get_or_insert_with(|| FrontWriters::new(hold)).enqueue(FrontWrite { ci, view, dir: dir.to_owned(), path, late, marks });
    }

    pub fn report(&self, prog: &crate::program::Program) {
        if !prog.session.options.verbose || !Self::enabled(&prog.session.options) { return; }
        use std::sync::atomic::Ordering::Relaxed;
        use crate::source::{MAPPED_SOURCES, MAPPED_SOURCE_MISMATCH, MAPPED_SOURCE_NOT_FOUND, MAPPED_SOURCE_NO_SNAPSHOT};
        eprintln!("relax front: {} crate records written at load; sources mapped {} mismatch {} not-found {} no-snapshot {}", self.records,
            MAPPED_SOURCES.load(Relaxed), MAPPED_SOURCE_MISMATCH.load(Relaxed), MAPPED_SOURCE_NOT_FOUND.load(Relaxed), MAPPED_SOURCE_NO_SNAPSHOT.load(Relaxed));
    }
}

struct FrontWrite {
    ci: usize,
    view: FrontRecordView,
    dir: PathBuf,
    path: PathBuf,
    late: Vec<(String, u8, String, u128)>,
    /// the images written by the enqueue (the view's references name only those)
    marks: front_run::RunMarks,
}

#[derive(Default)]
struct FrontWriteQueue {
    pending: std::collections::VecDeque<FrontWrite>,
    active: HashSet<PathBuf>,
    closed: bool,
}

/// One bounded group per load, fed without waiting for disk or worker capacity. The queue
/// holds at most one snapshot per eligible crate (metadata and image locations only).
/// Same-path jobs retain submission order; distinct paths use any available worker.
struct FrontWriters {
    queue: std::sync::Arc<(relax_session::sync::Mutex<FrontWriteQueue>, relax_session::sync::Condvar)>,
    workers: Vec<std::thread::JoinHandle<Vec<usize>>>,
    /// held: no worker runs until `start` (the boot's records are written after the first present)
    held: bool,
    /// the crates enqueued (a record is written for each unless its snapshot cannot be recorded)
    queued: Vec<usize>,
}

impl FrontWriters {
    fn new(hold: bool) -> Self {
        let mut writers = Self { queue: std::sync::Arc::new(Default::default()), workers: Vec::new(), held: hold, queued: Vec::new() };
        if !hold { writers.start(); }
        writers
    }

    fn start(&mut self) {
        let low = self.held;
        self.held = false;
        for _ in 0..crate::preload::jobs() {
            let queue = self.queue.clone();
            self.workers.push(crate::run_threads::spawn("run-front-writer", move || { let _z = crate::zone_alloc::compiler_thread();
                // the records written after the first present must not slow the first frames
                if low { makepad_cpu_budget::set_thread_class(makepad_cpu_budget::BACKGROUND); }
                let (queue, wake) = &*queue;
                let mut recorded = Vec::new();
                loop {
                    let job = {
                        let mut q = queue.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if let Some(i) = q.pending.iter().position(|job| !q.active.contains(&job.path)) {
                                let job = q.pending.remove(i).unwrap();
                                q.active.insert(job.path.clone());
                                break job;
                            }
                            if q.closed && q.pending.is_empty() { return recorded; }
                            q = wake.wait(q).unwrap_or_else(|e| e.into_inner());
                        }
                    };
                    let path = job.path.clone();
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || write_front_record(job)));
                    match result {
                        Ok(Ok(Some(ci))) => recorded.push(ci),
                        Ok(Ok(None)) => {}
                        Ok(Err(e)) => {
                            if crate::run::VERBOSE.load(std::sync::atomic::Ordering::Relaxed) {
                                eprintln!("relax front: crate record: {}", e);
                            }
                        }
                        Err(_) => eprintln!("relax front: crate record writer panicked"),
                    }
                    queue.lock().unwrap_or_else(|e| e.into_inner()).active.remove(&path);
                    wake.notify_all();
                }
            }).expect("front record writer"));
        }
    }

    fn enqueue(&mut self, job: FrontWrite) {
        self.queued.push(job.ci);
        self.queue.0.lock().unwrap_or_else(|e| e.into_inner()).pending.push_back(job);
        self.queue.1.notify_one();
    }

    /// The crates whose record was written.
    fn finish(&mut self) -> Vec<usize> {
        if self.held { self.start(); }
        self.queue.0.lock().unwrap_or_else(|e| e.into_inner()).closed = true;
        self.queue.1.notify_all();
        let mut recorded = Vec::new();
        for worker in self.workers.drain(..) {
            match worker.join() {
                Ok(cis) => recorded.extend(cis),
                Err(_) => eprintln!("relax front: crate record writer panicked"),
            }
        }
        recorded
    }
}

impl Drop for FrontWriters {
    fn drop(&mut self) {
        // Early load errors/unwinding must not leave detached writers. No write gate is held
        // while awaiting jobs.
        self.finish();
    }
}

/// A crate's references to its files' images and its record (Some(crate): a record was
/// written), in its crate store.
fn write_front_record(job: FrontWrite) -> Result<Option<usize>, String> {
    let FrontWrite { ci, view: prog, dir, path, late, marks } = job;
    let profile = prog.session.runtime.profile;
    let name = prog.name.as_str();
    let _profile = crate::load_profile::span(profile, "front-record-crate", name);
    // Only files with a unique source key can supply an image.
    let mut counts = HashMap::new();
    for f in &prog.files {
        *counts.entry((f.path.as_str(), f.hash)).or_insert(0usize) += 1;
    }
    let mut entries = Vec::new();
    for f in prog.files.iter().filter(|f| counts.get(&(f.path.as_str(), f.hash)) == Some(&1)) {
        if let Some(loc) = &f.image {
            entries.push(NewEntry { key: Cache::front_key(&f.path, f.hash), kind: KIND_FRONT_REF, payload: front_run::encode_ref(loc) });
        }
        if let Some(loc) = &f.part {
            entries.push(NewEntry { key: Cache::front_part_key(&f.path, f.hash), kind: KIND_FRONT_REF, payload: front_run::encode_ref(loc) });
        }
    }
    let rec = {
        let _profile = crate::load_profile::span(profile, "front-record-encode", name);
        front_record_from(&prog)
    };
    let recorded = rec.is_some();
    if crate::preload::trace() { eprintln!("boot-trace: {}: crate record {} to {}", name, if recorded { "written" } else { "not written" }, path.display()); }
    if let Some(rec) = rec {
        entries.push(NewEntry { key: front_crate_key(&rec.name, &rec.root), kind: KIND_FRONT_CRATE, payload: crate::crate_image::encode(&rec) });
    }
    if entries.is_empty() { return Ok(None); }
    let lock = front_store_lock(&path);
    let _store = lock.lock().unwrap_or_else(|e| e.into_inner());
    let guard = spill_io_read();
    let _profile = crate::load_profile::span(profile, "front-record-write", name);
    // Keep code/old parts, even if the boot record was rejected. Cache::open decides
    // staleness after loading; an early write must not retire still-linkable code.
    Spill { dir, files: vec![(path.clone(), false, entries)], shared: Vec::new(), marks, refresh_claim: None }.write_locked(&guard, &late)?;
    Ok(recorded.then_some(ci))
}

#[cfg(test)]
mod cold_tests {
    use super::*;

    fn assert_fingerprints(cold: &ColdFront, prog: &crate::program::Program) {
        assert_eq!(cold.fps, crate::stable::crate_fingerprints(prog).into_iter().map(Some).collect::<Vec<_>>());
    }



    #[test]
    fn warm_validation_is_by_stat_and_racy_edits_are_caught() {
        isolated_test!(warm_validation_is_by_stat_and_racy_edits_are_caught);
        let mut session = crate::Session::default();
        session.options.source_eager = true;
        let sess = &std::sync::Arc::new(session);
        let dir = std::env::temp_dir().join(format!("relax-stat-graph-{}-{}", std::process::id(), crate::clock::wall_ns()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = crate::cfg::CfgSet::host(sess, &[]);
        let root = dir.join("lib.rs").to_string_lossy().into_owned();
        std::fs::write(&dir.join("Cargo.toml"), "[package]\nname = \"quiet\"\nversion = \"0.1.0\"\n[lib]\npath = \"lib.rs\"\n").unwrap();
        std::fs::write(&root, "mod called; pub use called::value;").unwrap();
        let called = dir.join("called.rs");
        std::fs::write(&called, "pub fn value() -> u32 { 7 }").unwrap();
        // an hour old, as a checkout leaves it: an edit that restores this mtime is racy by its
        // change time alone
        let mtime = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::options().write(true).open(&called).unwrap().set_modified(mtime).unwrap();
        // each recording's time is set a known distance from the files' changes, however long
        // the load before it takes
        let record_at = |ns: u64| RECORD_NOW_NS.store(ns, std::sync::atomic::Ordering::Relaxed);
        let epoch_ns = |t: std::time::SystemTime| t.duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as u64;
        let pre = vec![crate::preload::PreCrate { is_bin: false, harness: false,  name: "quiet".into(), root, edition: 2021, cfg,
            deps: vec![], proc_macro: false, image_deps: vec![], image_dep_names: vec![] }];
        let store = std::env::temp_dir().join(format!("relax-stat-graph-cache-{}-{}", std::process::id(), crate::clock::wall_ns()));
        // `sink`: the files' images are written (a load from images maps them anyway)
        let load = |images: Option<&dyn crate::crate_image::CrateImages>, sink: bool| {
            let mut prog = crate::program::Program::new(sess);
            prog.record_front = true;
            if sink { prog.front_sink = Some(FrontSink::for_dir(&store)); }
            prog.preload_images(pre.clone(), images);
            for c in &pre {
                prog.load_crate(&c.name, &c.root, c.edition, c.cfg.clone(), vec![]).unwrap();
            }
            prog.resolve_imports();
            prog
        };
        // every file changed more than the racy window before the graph is recorded
        record_at(epoch_ns(std::time::SystemTime::now()) + crate::vfs::STAT_RACY_NS + 1_000_000_000);
        let mut cold = load(None, true);
        ColdFront::default().finish_in(&mut cold, store.clone());
        let identity = cold.front_graph.as_ref().unwrap().identity;
        let graph = read_front_graph(&store, identity).unwrap();
        assert!(!graph.stamps.is_empty() && graph.stamps.iter().all(|s| s.is_some()), "quiet inputs carry a stat: {:?}", graph.inputs.iter().zip(&graph.stamps).filter(|x| x.1.is_none()).map(|x| &x.0.0).collect::<Vec<_>>());
        let images = FrontImages { dir: store.clone(), ..Default::default() };
        let warm = load(Some(&images), false);
        assert!(warm.files.iter().all(|f| f.src.is_mapped()));
        assert_eq!(images.content_hashes.load(std::sync::atomic::Ordering::Relaxed), 0, "an unchanged warm start hashes no file");
        // same size, mtime restored: the stat alone differs only in ctime (and the inode when
        // an editor replaces the file), so it is still caught
        std::fs::write(&called, "pub fn value() -> u32 { 8 }").unwrap();
        std::fs::File::options().write(true).open(&called).unwrap().set_modified(mtime).unwrap();
        let edited = load(Some(&images), false);
        // (the edited file is parsed; the unchanged root may take its earlier image: previous_files)
        let parsed = |p: &crate::program::Program| p.files.iter().zip(&p.file_paths).find(|(_, path)| path.ends_with("called.rs")).is_some_and(|(f, _)| !f.src.is_mapped());
        assert!(parsed(&edited), "an edit with the same size and mtime is detected");
        assert!(images.content_hashes.load(std::sync::atomic::Ordering::Relaxed) > 0);
        // a graph recorded within the racy window of the edit (its change time: the mtime is an
        // hour old) carries no stat for that file
        let edit = crate::vfs::file_stat(&called.to_string_lossy()).unwrap();
        assert!(edit.mtime_ns + crate::vfs::STAT_RACY_NS < edit.ctime_ns, "{edit:?}");
        record_at(edit.ctime_ns + crate::vfs::STAT_RACY_NS / 2);
        let mut edited = edited;
        ColdFront::default().finish_in(&mut edited, store.clone());
        let racy = read_front_graph(&store, identity).unwrap();
        let at = racy.inputs.iter().position(|(p, _)| p.ends_with("called.rs")).unwrap();
        assert!(racy.stamps[at].is_none(), "a file changed just before the recording is hashed on every validation");
        std::fs::write(&called, "pub fn value() -> u32 { 9 }").unwrap();
        std::fs::File::options().write(true).open(&called).unwrap().set_modified(mtime).unwrap();
        let again = load(Some(&images), false);
        assert!(parsed(&again), "the racy case: same size, restored mtime");
    }



    #[test]
    fn owner_never_waits_for_a_plan_that_needs_it() {
        isolated_test!(owner_never_waits_for_a_plan_that_needs_it);
        use std::sync::{mpsc, Arc, Mutex};
        let mut session = crate::Session::default();
        session.options.rs_lazy = true;
        let sess = &Arc::new(session);
        let dir = std::env::temp_dir().join(format!("relax-owner-front-plan-{}-{}", std::process::id(), crate::clock::wall_ns()));
        let package = dir.join("host");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(package.join("Cargo.toml"), "[package]\nname = \"test_crate\"\nversion = \"0.1.0\"\n[lib]\npath = \"lib.rs\"\n").unwrap();
        let root = package.join("lib.rs").to_string_lossy().into_owned();
        std::fs::write(&root, "mod late; pub struct FxIn { pub t: f32, pub kick: f32 } pub fn host_scale(t: f32) -> f32 { t * 2.0 } pub fn main() {}").unwrap();
        std::fs::write(package.join("late.rs"), "pub struct Later { pub value: u64 } pub fn later() -> u64 { 3 }").unwrap();
        let cfg = crate::cfg::CfgSet::host(sess, &[]);
        let pre = vec![crate::preload::PreCrate { is_bin: false, harness: false, name: "test_crate".into(), root, edition: 2021, cfg: cfg.clone(),
            deps: vec![], proc_macro: false, image_deps: vec![], image_dep_names: vec![] }];
        let store = dir.join("cache");
        pack::ensure_private_dir(&store).unwrap();
        let mut prog = crate::program::Program::new(sess);
        prog.record_front = true;
        prog.front_sink = Some(FrontSink::for_dir(&store));
        prog.preload(pre.clone());
        prog.load_crate(&pre[0].name, &pre[0].root, 2021, cfg, vec![]).unwrap();
        prog.resolve_imports();
        assert!(prog.errors.is_empty(), "the fixture must load cleanly: {:?}", prog.errors);
        let mut cold = ColdFront::default();
        cold.finish_in(&mut prog, store.clone());
        let identity = prog.front_graph.as_ref().unwrap().identity;
        let fps = cold.fps.clone();
        std::fs::remove_file(front_graph_path(&store, identity)).expect("the fixture must have written its initial graph");

        let contexts = crate::source_context::Context::for_crates(&pre, Arc::default(), sess);
        let plan = Arc::new(crate::preload::DemandPlan::new(&pre, contexts, None, true));
        assert!(plan.ready().is_none(), "the queued graph must start with an unmade plan");
        let (entered_tx, entered_rx) = mpsc::channel();
        let entered_tx = Mutex::new(entered_tx);
        plan.on_early_publish(move || {
            let _ = entered_tx.lock().unwrap().send(());
            crate::owner::call(crate::owner::Class::Program, || ());
        });
        let mut job = FrontGraphWrite::capture(&prog, &store, &fps).unwrap();
        job.demand = Some(plan.clone());
        FRONT_GRAPH_WRITES.lock().unwrap().push(job);

        let (first, planning, settling, said) = crate::owner::call(crate::owner::Class::Program, || {
            let p = plan.clone();
            let planning = std::thread::spawn(move || p.complete());
            entered_rx.recv().expect("the plan must reach its early publication");
            let first = flush_front_graphs();
            // the exit's wait, off the owner: it says what it waits for while the plan waits for the owner
            let (said_tx, said_rx) = mpsc::channel();
            let settling = std::thread::spawn(move || settle_front_plans(Some((std::time::Duration::from_millis(5),
                &mut |p: &crate::preload::DemandPlan, waited: std::time::Duration| { let _ = said_tx.send(front_plan_wait_line(p, waited)); }))));
            let said = said_rx.recv().expect("a settle that waits for the plan must report each period");
            assert!(plan.ready().is_none(), "the report must come while the plan still waits for the owner");
            (first, planning, settling, said)
        });
        let error = first.expect_err("the owner must defer a graph whose plan needs the owner");
        assert!(error.contains("still planning"), "the owner must report the unfinished demand plan: {error}");
        assert!(said.contains("demand plan of `test_crate`") && said.contains("of 1 crates"), "the wait's line must name the plan it waits for: {said}");

        settling.join().expect("the reporting settle must end once the plan is made");
        assert!(front_graph_pending(), "the deferred graph must stay queued until it is flushed");
        assert!(plan.ready().is_some(), "settling off the owner must finish the plan");
        flush_front_graphs().expect("the graph with its finished plan must be writable");
        assert!(!front_graph_pending(), "the successful flush must empty the queue");
        let graph = read_front_graph(&store, identity).expect("the flush must write a readable graph");
        let pending = graph.demand.as_ref().expect("a stored demand proof");
        assert!(pending.image.get().is_none(), "graph certification must leave the planner cold");
        let plan = graph.demand_image().expect("the stored graph must include its demand image");
        assert!(std::sync::Arc::ptr_eq(&plan, &graph.demand_image().unwrap()), "one decode per graph generation");
        planning.join().expect("the planning thread must finish normally");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn collected_boot_excludes_runtime_crates_and_later_boot_queries() {
        isolated_test!(collected_boot_excludes_runtime_crates_and_later_boot_queries);
        let mut session = crate::Session::default();
        session.options.rs_lazy = true;
        let sess = &std::sync::Arc::new(session);
        let dir = std::env::temp_dir().join(format!("relax-collected-modules-{}-{}", std::process::id(), crate::clock::wall_ns()));
        let package = dir.join("host");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(package.join("Cargo.toml"), "[package]\nname = \"test_crate\"\nversion = \"0.1.0\"\n[lib]\npath = \"lib.rs\"\n").unwrap();
        let root = package.join("lib.rs").to_string_lossy().into_owned();
        std::fs::write(&root, "mod late; pub static INITIAL: u32 = 3; pub struct FxIn { pub t: f32, pub kick: f32 } pub fn host_scale(t: f32) -> f32 { t * 2.0 } pub fn main() {}").unwrap();
        std::fs::write(package.join("late.rs"), "pub struct Later { pub value: u64 } pub fn later() -> u64 { 3 }").unwrap();
        let cfg = crate::cfg::CfgSet::host(sess, &[]);
        let pre = vec![crate::preload::PreCrate { is_bin: false, harness: false, name: "test_crate".into(), root, edition: 2021, cfg: cfg.clone(),
            deps: vec![],  proc_macro: false, image_deps: vec![], image_dep_names: vec![] }];
        let store = dir.join("cache");
        // made as a run makes its cache folder, owner-only: a missing one comes from the first
        // lookup's live lock with the umask's mode, and under umask 002 the store refuses it
        pack::ensure_private_dir(&store).unwrap();
        let mut prog = crate::program::Program::new(sess);
        prog.record_front = true;
        prog.front_sink = Some(FrontSink::for_dir(&store));
        prog.preload(pre.clone());
        prog.load_crate(&pre[0].name, &pre[0].root, 2021, cfg.clone(), vec![]).unwrap();
        prog.resolve_imports();
        assert!(prog.errors.is_empty(), "{:?}", prog.errors);
        let deferred = *prog.skipped_files.keys().next().expect("deferred boot module");
        ColdFront::default().finish_in(&mut prog, store.clone());
        let identity = prog.front_graph.as_ref().unwrap().identity;
        let graph = read_front_graph(&store, identity).unwrap();
        assert!(graph.demand_image().is_some());
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let mut unit = Unit::new(prog, tcx, 0);
        let mut cache = Cache::open_in(&unit, Mode::On, dir.join("collected")).unwrap();
        cache.dir = store.clone();
        cache.crate_path = vec![store.join(front_store_name(&sess.options, "test_crate", cache.fps[0]))];
        let boot_defs = unit.prog.defs.len();
        let boot_types = unit.tcx.tys.len();
        let boot_files = unit.prog.file_paths.clone();
        let extras = crate_check_extras(&unit.prog, &[true]);
        assert_eq!(extras, items::crate_check_extras(&unit.prog, &[true]));
        assert_ne!(extras[0], 0, "the static initializer contributes to the saved summary");
        let boot_keys = check_extras_inputs(&unit.prog).expect("immutable boot files");
        assert_eq!(unit.prog.boot_check_extras.get().unwrap()[0], (boot_keys[0], Some(extras[0])));
        cache.preserve_collected_boot(&unit.prog, &unit.tcx);
        assert!(cache.collected_boot.is_some());
        assert!(Store::open(&collected::path(&store, identity)).is_none(), "snapshot must not publish before the normal writer");

        // Use the run-time module fixtures and the same append/resolve/collect path as
        // modules::front, without running JIT code or creating a process-global module.
        let append = |unit: &mut Unit, name: &str| {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/modules/{name}.rs"));
            let d0 = unit.prog.defs.len();
            let i0 = unit.prog.imports.len();
            let host = unit.prog.crates[0].name;
            let krate = unit.prog.load_crate(name, &path.to_string_lossy(), 2021, cfg.clone(), vec![(host, 0)]).unwrap();
            unit.prog.resolve_imports_from(i0);
            let defs: Vec<_> = (d0..unit.prog.defs.len()).map(|i| DefId(i as u32)).collect();
            assert!(unit.tcx.collect_added(&unit.prog, &defs, true).is_empty());
            assert!(unit.prog.errors.is_empty(), "{:?}", unit.prog.errors);
            let frame = defs.iter().copied().find(|d| unit.prog.syms.str(unit.prog.def(*d).name) == "frame").unwrap();
            unit.tcx.tys.intern(TyKind::FnDef(frame, crate::types::List::EMPTY, crate::types::RegionArgsId::EMPTY));
            krate
        };
        assert_eq!(append(&mut unit, "fx_a"), 1);
        assert!(unit.prog.front_graph.is_none(), "single-crate fallback replaces the live preload state");
        // A boot file can be appended after a run-time crate, and its declarations can
        // intern more types. Neither a crate prefix nor a type-count cut describes this.
        let first = unit.prog.load_deferred_module(deferred).unwrap();
        let defs: Vec<_> = (first..unit.prog.defs.len()).map(|i| DefId(i as u32)).collect();
        assert!(unit.tcx.collect_added(&unit.prog, &defs, false).is_empty());
        assert!(defs.iter().all(|d| unit.prog.def(*d).krate == 0));
        cache.preserve_collected_boot(&unit.prog, &unit.tcx);
        assert_eq!(append(&mut unit, "fx_b"), 2);
        assert!(unit.tcx.tys.len() > boot_types);
        let runtime_fn = (boot_defs..unit.prog.defs.len()).map(|i| DefId(i as u32))
            .find(|d| unit.prog.def(*d).krate == 1 && unit.prog.syms.str(unit.prog.def(*d).name) == "frame").unwrap();
        let runtime_slot = unit.fn_id(FnKey::Inst(runtime_fn, vec![]));
        assert!(cache.slot_bytes(&unit, runtime_slot).is_none(), "run-time slots must not enter the boot manifest");
        assert!(matches!(cache.encode_collected(&unit.prog, &unit.tcx, &|| true), CollectedRecord::Yielded));
        cache.record_collected(&unit.prog, &unit.tcx).expect("record boot after run-time modules");
        assert!(matches!(cache.encode_collected(&unit.prog, &unit.tcx, &|| false), CollectedRecord::Current));

        let images = FrontImages { dir: store.clone(), ..Default::default() };
        let (saved, saved_tcx, proof) = images.restore_collected(sess, &pre).expect("restore only the boot");
        assert_eq!(saved.boot_check_extras.get(), unit.prog.boot_check_extras.get());
        assert_eq!(check_extras_inputs(&saved), Some(boot_keys.clone()));
        assert_eq!(crate_check_extras(&saved, &[false]), vec![0]);
        assert_eq!(crate_check_extras(&saved, &[true]), extras);
        assert_eq!(saved.crates.len(), pre.len());
        assert_eq!(saved.defs.len(), boot_defs);
        assert_eq!(saved.file_paths, boot_files);
        assert_eq!(saved_tcx.tys.len(), boot_types);
        assert!(saved_tcx.adts.keys().chain(saved_tcx.impl_self.keys()).all(|d| (d.0 as usize) < boot_defs));
        assert_eq!(saved.boot_files, boot_files.len());
        assert!(saved.skipped_files.contains_key(&deferred));
        let proof = proof.expect("complete boot certificate");
        assert_eq!(proof.ifaces, cache.iface_plain);
        // the stored interfaces are bound-set free: run, check and check --boundary of one program bind
        // different sets and take the same image, folding their own set in (apply_bound)
        let bound = [(0u32, 7u64)];
        assert_ne!(items::apply_bound(&saved, &proof.ifaces, &bound), proof.ifaces);
        assert_eq!(items::apply_bound(&saved, &proof.ifaces, &bound), items::apply_bound(&unit.prog, &cache.iface_plain, &bound));
        assert_eq!(items::apply_bound(&saved, &proof.ifaces, &[]), proof.ifaces);
        assert_eq!(proof.indexes.as_ref().unwrap().stores.len(), pre.len());
        assert!(cache.restore_collected_definitions(&saved, proof.definitions));
        let definitions = cache.mapped_definitions.as_ref().unwrap();
        assert!(definitions.key(DefId(boot_defs as u32)).is_none());
        for i in 0..boot_defs {
            let d = DefId(i as u32);
            assert_eq!(definitions.definition(saved.def(d).krate, definitions.key(d).unwrap()), Some(d));
        }
        let mut warm = Unit::new(saved, saved_tcx, 0);
        assert_eq!(append(&mut warm, "fx_a"), 1, "warm startup loads the module afresh");
        assert_eq!(append(&mut warm, "fx_b"), 2);
        assert_eq!(warm.prog.crates.len(), unit.prog.crates.len());
        assert_eq!(crate_check_extras(&warm.prog, &[true; 3]), items::crate_check_extras(&warm.prog, &[true; 3]));
        warm.prog.file_paths[0].push_str(".moved");
        if let Some(keys) = check_extras_inputs(&warm.prog) {
            assert_ne!(keys[0], boot_keys[0], "a relocated file invalidated the summary");
        }
        let reread = read_front_graph(&store, identity).unwrap();
        assert_eq!(reread.fingerprint, graph.fingerprint, "the stored graph still proves the same boot");
        assert_eq!(crate::crate_image::encode(&reread.demand_image()), crate::crate_image::encode(&graph.demand_image()),
            "run-time preload and collected publication must not alter the boot demand certificate");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The collected program captured under a front read, off the owner thread (run.rs
    /// record_collected). A front writer that comes during the capture stops it at its next
    /// check and takes the lock once the read is released, and nothing is written; a table
    /// changed without the front write (the shape guard) drops the image too; the next capture
    /// records the owner's image byte for byte, and a start restores the program from it.
    #[test]
    fn a_collected_capture_under_a_front_read_gives_way_and_guards_its_shape() {
        isolated_test!(a_collected_capture_under_a_front_read_gives_way_and_guards_its_shape);
        let mut session = crate::Session::default();
        session.options.rs_lazy = true;
        let sess = &std::sync::Arc::new(session);
        let dir = std::env::temp_dir().join(format!("relax-collected-capture-{}-{}", std::process::id(), crate::clock::wall_ns()));
        let package = dir.join("host");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(package.join("Cargo.toml"), "[package]\nname = \"capture\"\nversion = \"0.1.0\"\n[lib]\npath = \"lib.rs\"\n").unwrap();
        let root = package.join("lib.rs").to_string_lossy().into_owned();
        std::fs::write(&root, "pub struct Pair { pub a: u32, pub b: u64 } pub fn sum(p: &Pair) -> u64 { p.a as u64 + p.b } pub fn main() {}").unwrap();
        let cfg = crate::cfg::CfgSet::host(sess, &[]);
        let pre = vec![crate::preload::PreCrate { is_bin: false, harness: false, name: "capture".into(), root, edition: 2021, cfg: cfg.clone(),
            deps: vec![], proc_macro: false, image_deps: vec![], image_dep_names: vec![] }];
        let store = dir.join("cache");
        pack::ensure_private_dir(&store).unwrap();
        let mut prog = crate::program::Program::new(sess);
        prog.record_front = true;
        prog.front_sink = Some(FrontSink::for_dir(&store));
        prog.preload(pre.clone());
        prog.load_crate(&pre[0].name, &pre[0].root, 2021, cfg, vec![]).unwrap();
        prog.resolve_imports();
        assert!(prog.errors.is_empty(), "{:?}", prog.errors);
        ColdFront::default().finish_in(&mut prog, store.clone());
        let identity = prog.front_graph.as_ref().unwrap().identity;
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let unit = Unit::new(prog, tcx, 0);
        let mut cache = Cache::open_in(&unit, Mode::On, dir.join("collected")).unwrap();
        cache.dir = store.clone();
        cache.crate_path = vec![store.join(front_store_name(&sess.options, "capture", cache.fps[0]))];
        let bytes = |payload: &crate::image::Writer<'_>| { let mut b = Vec::new(); payload.write_to(&mut b).unwrap(); b };
        let owners = match cache.encode_collected(&unit.prog, &unit.tcx, &|| false) {
            CollectedRecord::Ready(_, payload) => bytes(&payload),
            _ => panic!("the owner's encode records the program"),
        };
        let inputs = cache.collected_record_inputs();
        let stored = || Store::open(&collected::path(&store, identity)).is_some();

        // a front writer comes during the capture: the capture's next check stops it
        let epoch = crate::jit::front_epoch();
        std::thread::scope(|s| {
            let read = crate::jit::front_read("test capture");
            let writer = s.spawn(|| drop(crate::jit::front_write()));
            let r = inputs.capture(&unit.prog, &unit.tcx, &|| {
                while !crate::preempt::writer_waiting() { std::thread::yield_now(); }
                crate::run::capture_stop()
            });
            assert!(matches!(r, Ok(CollectedRecord::Yielded)), "a waiting front writer stops the capture");
            drop(read);
            writer.join().unwrap();
        });
        assert!(crate::jit::front_epoch() > epoch, "the writer took the front lock");
        assert!(!stored(), "a stopped capture writes nothing");

        // a table changed without the front write while the capture ran
        collected::SHAPE_CHANGED.with(|c| c.set(true));
        let guarded = inputs.capture(&unit.prog, &unit.tcx, &|| false);
        assert!(guarded.as_ref().is_err_and(|why| why.contains("without the front write")), "the shape guard drops the image");
        assert!(!stored());

        // the next capture records the owner's image, and a start restores from it
        let read = crate::jit::front_read("test capture");
        let (dest, payload) = match inputs.capture(&unit.prog, &unit.tcx, &crate::run::capture_stop) {
            Ok(CollectedRecord::Ready(dest, payload)) => (dest, payload),
            _ => panic!("an undisturbed capture records the program"),
        };
        drop(read);
        assert!(bytes(&payload) == owners, "the capture off the owner is the owner's image");
        Cache::commit_collected(None, dest, payload, &|| false).expect("the capture is written");
        let images = FrontImages { dir: store.clone(), ..Default::default() };
        let (saved, saved_tcx, _) = images.restore_collected(sess, &pre).expect("a start restores the captured program");
        assert_eq!((saved.defs.len(), saved.files.len(), saved_tcx.tys.len()), (unit.prog.defs.len(), unit.prog.files.len(), unit.tcx.tys.len()));
        std::mem::forget(unit);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// An app check loads its checked crates again every time (reload_crates). Its first load puts
    /// them, the crates depending on them and the ones of their names last, so the collected image
    /// it records is the one the next check restores: that restore keeps every other crate, and a
    /// check that restored that many records nothing again (run.rs CHECK_RECORDS_COLLECTED).
    #[test]
    fn a_first_app_check_loads_its_checked_crates_last() {
        let sess = &std::sync::Arc::new(crate::Session::default());
        let cfg = crate::cfg::CfgSet::host(sess, &[]);
        let dir = std::env::temp_dir().join(format!("relax-reload-order-{}-{}", std::process::id(), crate::clock::wall_ns()));
        // three padding crates stand where std's are; `app` is checked, `user` depends on it, `app`'s
        // bin shares its name
        let crates: [(&str, &[usize]); 8] = [("pad0", &[]), ("pad1", &[]), ("pad2", &[]), ("app", &[]), ("lib", &[]), ("user", &[3]), ("other", &[4]), ("app", &[4])];
        let pre: Vec<crate::preload::PreCrate> = crates.iter().enumerate().map(|(i, (name, deps))| crate::preload::PreCrate {
            is_bin: false, harness: false,
            name: name.to_string(), root: dir.join(format!("c{i}/lib.rs")).to_string_lossy().into_owned(), edition: 2021, cfg: cfg.clone(),
            deps: deps.iter().map(|&d| (crates[d].0.to_string(), crates[d].0.to_string())).collect(), proc_macro: false,
            image_deps: deps.to_vec(), image_dep_names: deps.iter().map(|&d| (crates[d].0.to_string(), crates[d].0.to_string())).collect(),
        }).collect();
        let images = FrontImages { dir: dir.join("cache"), ..Default::default() };
        assert_eq!(images.load_order(&pre, 3), None, "a run's first load keeps its order");
        assert_eq!(images.reload_prefix(&pre), pre.len());
        images.reload_crates(vec![("app".to_string(), pre[3].root.clone())]);
        let order = images.load_order(&pre, 3).expect("the checked crate and what loads with it go last");
        assert_eq!(order, vec![0, 1, 2, 4, 6, 3, 5, 7]);
        // in the declared order the restore stops at the checked crate; in the new one, after
        // every crate that does not load with it
        assert_eq!(images.reload_prefix(&pre), 3);
        assert_eq!(images.reload_prefix(&crate::preload::reorder(&pre, &order).unwrap()), 5);
    }

    /// An edit keeps the collected graph's crates below the first changed crate (mapped from
    /// the program image) and collects that crate and every crate loaded after it again:
    /// the edited crate's dependents, and clean crates that load after it (a program's
    /// proc-macro and build crates load after the app's).
    #[test]
    fn collected_prefix_keeps_crates_below_the_first_changed_one() {
        isolated_test!(collected_prefix_keeps_crates_below_the_first_changed_one);
        let sess = &std::sync::Arc::new(crate::Session::default());
        let dir = std::env::temp_dir().join(format!("relax-collected-prefix-{}-{}", std::process::id(), crate::clock::wall_ns()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = crate::cfg::CfgSet::host(sess, &[]);
        // three padding crates stand where std's are (a change among those is never a prefix)
        let names = ["pad0", "pad1", "pad2", "low", "mid", "top", "late"];
        let mut pre = Vec::new();
        for (i, name) in names.iter().enumerate() {
            let package = dir.join(name);
            std::fs::create_dir(&package).unwrap();
            let root = package.join("lib.rs").to_string_lossy().into_owned();
            let (text, deps): (String, Vec<usize>) = match *name {
                "low" => ("pub fn value() -> u32 { 7 }".into(), vec![]),
                "mid" => ("pub fn mid() -> u32 { low::value() as u32 + 1 }".into(), vec![3]),
                "top" => ("pub fn top() -> u32 { mid::mid() + 1 }".into(), vec![4]),
                _ => (format!("pub fn f{i}() -> u32 {{ {i} }}"), vec![]),
            };
            std::fs::write(&root, text).unwrap();
            pre.push(crate::preload::PreCrate { is_bin: false, harness: false,  name: name.to_string(), root, edition: 2021, cfg: cfg.clone(),
                deps: deps.iter().map(|&d| (names[d].to_string(), names[d].to_string())).collect(), proc_macro: false,
                image_deps: deps.clone(), image_dep_names: deps.iter().map(|&d| (names[d].to_string(), names[d].to_string())).collect() });
        }
        let store = dir.join("cache");
        pack::ensure_private_dir(&store).unwrap();
        let load = |images: Option<&dyn crate::crate_image::CrateImages>| {
            let mut prog = crate::program::Program::new(sess);
            prog.record_front = true;
            prog.front_sink = Some(FrontSink::for_dir(&store));
            prog.preload_images(pre.clone(), images);
            for c in &pre {
                let deps = c.image_deps.iter().map(|&d| (prog.syms.intern(names[d]), d as u32)).collect();
                prog.load_crate(&c.name, &c.root, c.edition, c.cfg.clone(), deps).unwrap();
            }
            prog.resolve_imports();
            assert!(prog.errors.is_empty(), "{:?}", prog.errors);
            prog
        };
        let images = FrontImages { dir: store.clone(), ..Default::default() };
        // a load that writes its crate records and its graph, not the collected image
        let graph = |images: &FrontImages| {
            let mut prog = load(Some(images));
            ColdFront::default().finish_in(&mut prog, store.clone());
        };
        // a run that loads with these sources and records its collected graph
        let record = |images: &FrontImages| {
            graph(images);
            let prog = load(Some(images));
            let mut tcx = crate::tcx::Tcx::new();
            tcx.collect(&prog);
            let unit = Unit::new(prog, tcx, 0);
            let mut cache = Cache::open_in(&unit, Mode::On, dir.join("collected")).unwrap();
            cache.dir = store.clone();
            cache.crate_path = unit.prog.crates.iter().enumerate().map(|(i, c)|
                store.join(front_store_name(&sess.options, unit.prog.syms.str(c.name), cache.fps[i]))).collect();
            cache.record_collected(&unit.prog, &unit.tcx).expect("record collected graph");
        };
        record(&images);
        let (whole, _, proof) = images.restore_collected(sess, &pre).expect("unchanged sources restore");
        assert_eq!(whole.crates.len(), names.len());
        assert!(proof.is_some());
        assert!(!images.reload_current(), "a whole restore loads nothing again");
        // the flags a load sets on a crate (run.rs: a bin, a `--test` build) are the recipe's: a
        // restored program has them as the cold load does (check.rs reads them for the entry point)
        let mut flagged = pre.clone();
        flagged[5].is_bin = true;
        flagged[6].harness = true;
        let (flags, _, _) = images.restore_collected(sess, &flagged).expect("flags do not change the image");
        let got: Vec<(bool, bool)> = flags.crates.iter().map(|c| (c.is_bin, c.harness)).collect();
        let want: Vec<(bool, bool)> = flagged.iter().map(|c| (c.is_bin, c.harness)).collect();
        assert_eq!(got, want, "a restore keeps each crate's is_bin and harness as the recipe has them");
        // a test's subject loads again for its lints (reload_crates): with nothing changed, what it
        // loads is what the image holds, so the run records nothing again (run.rs COLLECTED_CURRENT);
        // after an edit of it, the image must be recorded again
        images.reload_crates(vec![("late".to_string(), pre[6].root.clone())]);
        assert_eq!(images.restore_collected(sess, &pre).expect("a restore below the reloaded crate").0.crates.len(), 6);
        assert!(images.reload_current(), "an unchanged graph's image holds the reloaded crate as it loads");
        let late = std::fs::read_to_string(&pre[6].root).unwrap();
        std::fs::write(&pre[6].root, "pub fn f6() -> u32 { 60 }").unwrap();
        assert_eq!(images.restore_collected(sess, &pre).expect("a restore below the edited reloaded crate").0.crates.len(), 6);
        assert!(!images.reload_current(), "an edit of the reloaded crate: the image no longer holds it");
        std::fs::write(&pre[6].root, late).unwrap();
        images.reload_crates(Vec::new());
        // a body edit of the top crate: everything below it stays, `top` and the clean `late`
        // after it are collected again
        std::fs::write(&pre[5].root, "pub fn top() -> u32 { mid::mid() + 2 }").unwrap();
        let (kept, _, proof) = images.restore_collected(sess, &pre).expect("prefix restore");
        assert_eq!(kept.crates.len(), 5, "crates below the edited one");
        assert!(proof.is_some_and(|p| p.kept.is_some_and(|(k, _)| k == 5)), "a partial restore keeps only the kept crates' definition tables");
        // a check that restored that prefix writes its graph, not the image (run.rs
        // CHECK_RECORDS_COLLECTED): the image certifies each crate by its fingerprint, so the next
        // edit of `top` keeps the crates below it again, and an edit of a kept crate keeps only
        // the crates below that one
        graph(&images);
        std::fs::write(&pre[5].root, "pub fn top() -> u32 { mid::mid() + 3 }").unwrap();
        assert_eq!(images.restore_collected(sess, &pre).expect("prefix restore after the graph moved on").0.crates.len(), 5);
        graph(&images);
        std::fs::write(&pre[4].root, "pub fn mid() -> u32 { low::value() as u32 + 2 }").unwrap();
        assert_eq!(images.restore_collected(sess, &pre).expect("prefix restore below the edited kept crate").0.crates.len(), 4);
        // the next run after recording the edited sources restores everything again
        record(&images);
        assert_eq!(images.restore_collected(sess, &pre).unwrap().0.crates.len(), names.len());
        // a signature change in a lower crate: it and everything above it are collected again
        std::fs::write(&pre[3].root, "pub fn value() -> u64 { 7 }").unwrap();
        let (kept, _, _) = images.restore_collected(sess, &pre).expect("prefix restore");
        assert_eq!(kept.crates.len(), 3, "only the crates below the changed one");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn load_order_moves_changed_crates_last() {
        isolated_test!(load_order_moves_changed_crates_last);
        let sess = &std::sync::Arc::new(crate::Session::default());
        let dir = std::env::temp_dir().join(format!("relax-load-order-{}-{}", std::process::id(), crate::clock::wall_ns()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = crate::cfg::CfgSet::host(sess, &[]);
        // three padding crates stand where std's are; `late` depends on nothing but loads after `top`
        let names = ["pad0", "pad1", "pad2", "low", "mid", "top", "late"];
        let mut pre = Vec::new();
        for (i, name) in names.iter().enumerate() {
            let package = dir.join(name);
            std::fs::create_dir(&package).unwrap();
            let root = package.join("lib.rs").to_string_lossy().into_owned();
            let (text, deps): (String, Vec<usize>) = match *name {
                "low" => ("pub fn value() -> u32 { 7 }".into(), vec![]),
                "mid" => ("pub fn mid() -> u32 { low::value() as u32 + 1 }".into(), vec![3]),
                "top" => ("pub fn top() -> u32 { mid::mid() + 1 }".into(), vec![4]),
                _ => (format!("pub fn f{i}() -> u32 {{ {i} }}"), vec![]),
            };
            std::fs::write(&root, text).unwrap();
            pre.push(crate::preload::PreCrate { is_bin: false, harness: false,  name: name.to_string(), root, edition: 2021, cfg: cfg.clone(),
                deps: deps.iter().map(|&d| (names[d].to_string(), names[d].to_string())).collect(), proc_macro: false,
                image_deps: deps.clone(), image_dep_names: deps.iter().map(|&d| (names[d].to_string(), names[d].to_string())).collect() });
        }
        let store = dir.join("cache");
        pack::ensure_private_dir(&store).unwrap();
        let load = |pre: &[crate::preload::PreCrate], images: &FrontImages| {
            let mut prog = crate::program::Program::new(sess);
            prog.record_front = true;
            prog.front_sink = Some(FrontSink::for_dir(&store));
            prog.preload_images(pre.to_vec(), Some(images));
            for c in pre {
                let deps = c.image_deps.iter().map(|&d| (prog.syms.intern(&pre[d].name), d as u32)).collect();
                prog.load_crate(&c.name, &c.root, c.edition, c.cfg.clone(), deps).unwrap();
            }
            prog.resolve_imports();
            assert!(prog.errors.is_empty(), "{:?}", prog.errors);
            prog
        };
        let images = FrontImages { dir: store.clone(), ..Default::default() };
        // a run that loads in `pre`'s order and records its collected graph (and with it the order)
        let record = |pre: &[crate::preload::PreCrate]| {
            let mut prog = load(pre, &images);
            ColdFront::default().finish_in(&mut prog, store.clone());
            let prog = load(pre, &images);
            let mut tcx = crate::tcx::Tcx::new();
            tcx.collect(&prog);
            let unit = Unit::new(prog, tcx, 0);
            let mut cache = Cache::open_in(&unit, Mode::On, dir.join("collected")).unwrap();
            cache.dir = store.clone();
            cache.crate_path = unit.prog.crates.iter().enumerate().map(|(i, c)|
                store.join(front_store_name(&sess.options, unit.prog.syms.str(c.name), cache.fps[i]))).collect();
            cache.record_collected(&unit.prog, &unit.tcx).expect("record collected graph");
        };
        let ordered = |pre: &[crate::preload::PreCrate]| -> Vec<crate::preload::PreCrate> {
            match images.load_order(pre, 3) { Some(order) => crate::preload::reorder(pre, &order).unwrap(), None => pre.to_vec() }
        };
        let order_names = |pre: &[crate::preload::PreCrate]| pre.iter().map(|c| c.name.as_str()).collect::<Vec<_>>().join(" ");
        record(&pre);
        // unchanged: the recorded order, everything restored
        let now = ordered(&pre);
        assert_eq!(order_names(&now), order_names(&pre));
        assert_eq!(images.restore_collected(sess, &now).unwrap().0.crates.len(), names.len());
        // an edit of `low`: it and its dependents load last; the restore keeps the crates before it
        std::fs::write(&pre[3].root, "pub fn value() -> u32 { 8 }").unwrap();
        let now = ordered(&pre);
        assert_eq!(order_names(&now), "pad0 pad1 pad2 late low mid top");
        let (kept, _, _) = images.restore_collected(sess, &now).expect("prefix restore");
        assert_eq!(kept.crates.len(), 3, "the crates the stored order keeps in place");
        record(&now);
        // the next edit of `low`: the order holds, and `late` is kept too
        std::fs::write(&pre[3].root, "pub fn value() -> u32 { 9 }").unwrap();
        let again = ordered(&pre);
        assert_eq!(order_names(&again), "pad0 pad1 pad2 late low mid top");
        let (kept, _, _) = images.restore_collected(sess, &again).expect("prefix restore");
        assert_eq!(kept.crates.len(), 4, "every crate the edit cannot reach");
        // a restore of the reordered graph is the same program as loading it
        record(&again);
        let (whole, _, _) = images.restore_collected(sess, &ordered(&pre)).expect("unchanged sources restore");
        assert_eq!(whole.crates.iter().map(|c| whole.syms.str(c.name).to_string()).collect::<Vec<_>>().join(" "), "pad0 pad1 pad2 late low mid top");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cold_forward_dependencies_wait_and_drain() {
        isolated_test!(cold_forward_dependencies_wait_and_drain);
        let sess = &std::sync::Arc::new(crate::Session::default());
        forward_dependencies(sess, false);
    }

    #[test]
    fn cold_forward_dependencies_finish_without_callback() {
        isolated_test!(cold_forward_dependencies_finish_without_callback);
        let sess = &std::sync::Arc::new(crate::Session::default());
        forward_dependencies(sess, true);
    }

    #[test]
    fn cold_self_dependency_finishes_without_blocking_later_crates() {
        isolated_test!(cold_self_dependency_finishes_without_blocking_later_crates);
        let sess = &std::sync::Arc::new(crate::Session::default());
        let dir = std::env::temp_dir().join(format!("relax-cold-cycle-{}-{}", std::process::id(), crate::clock::wall_ns()));
        // the sink's folder, owner-only as a run's cache folder (create_dir_all's is refused under umask 002)
        pack::ensure_private_dir(&dir).unwrap();
        let mut prog = crate::program::Program::new(sess);
        prog.record_front = true;
        prog.front_sink = Some(FrontSink::for_dir(&dir));
        let mut cold = ColdFront::default();
        for name in ["a", "b"] {
            let path = dir.join(format!("{name}.rs")).to_string_lossy().into_owned();
            std::fs::write(&path, "pub fn f() {}").unwrap();
            let krate = prog.load_crate(name, &path, 2021, crate::cfg::CfgSet::host(sess, &[]), vec![]).unwrap();
            if krate == 0 {
                let alias = prog.syms.intern("self_alias");
                prog.crates[0].deps.push((alias, 0));
            }
            cold.loaded_in(&mut prog, krate, dir.clone());
        }
        assert!(cold.pending.is_empty());
        assert!(cold.fps[0].is_some());
        assert!(cold.fps[1].is_some());
        assert_eq!(cold.records, 0);
        // every file is mapped at its publication, before any record
        assert!(prog.files.iter().all(|f| f.src.is_mapped() && f.image.is_some()));
        let fps = crate::stable::crate_fingerprints(&prog);
        assert_eq!(cold.fps[0], Some(fps[0]));
        assert_eq!(cold.fps[1], Some(fps[1]));
        cold.finish_in(&mut prog, dir.clone());
        assert_eq!(cold.fps, fps.into_iter().map(Some).collect::<Vec<_>>());
        assert_fingerprints(&cold, &prog);
        assert!(cold.pending.is_empty());
        assert_eq!(cold.records, 2);
        assert_eq!(prog.front_restored, vec![true; 2]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cold_self_alias_graph_matches_full_fingerprints_before_finish() {
        isolated_test!(cold_self_alias_graph_matches_full_fingerprints_before_finish);
        let sess = &std::sync::Arc::new(crate::Session::default());
        let dir = std::env::temp_dir().join(format!("relax-cold-self-alias-{}-{}", std::process::id(), crate::clock::wall_ns()));
        pack::ensure_private_dir(&dir).unwrap();
        let mut prog = crate::program::Program::new(sess);
        prog.record_front = true;
        prog.front_sink = Some(FrontSink::for_dir(&dir));
        let mut cold = ColdFront::default();
        let names = ["draw", "widgets_core", "family", "app"];
        let sources = [
            "extern crate self as draw; pub fn f() -> u32 { 7 }",
            "extern crate self as widgets_core; extern crate draw as draw_alias; pub fn f() -> u32 { draw_alias::f() }",
            "pub fn f() -> u32 { widgets_core::f() + draw::f() }",
            "pub fn f() -> u32 { family::f() + widgets_core::f() }",
        ];
        let deps: [&[usize]; 4] = [&[], &[0], &[1, 0], &[2, 1]];
        for (ci, name) in names.iter().enumerate() {
            let path = dir.join(format!("{name}.rs")).to_string_lossy().into_owned();
            std::fs::write(&path, sources[ci]).unwrap();
            let deps = deps[ci].iter().map(|&d| (prog.syms.intern(names[d]), d as u32)).collect();
            let krate = prog.load_crate(name, &path, 2021, crate::cfg::CfgSet::host(sess, &[]), deps).unwrap();
            assert_eq!(krate as usize, ci);
            if ci < 2 {
                assert!(prog.crates[ci].deps.iter().any(|&(_, d)| d == krate), "source added its self alias");
            }
            let fps = crate::stable::loaded_crate_fingerprint(&prog, ci, &cold.fps);
            assert_eq!(fps, Some(crate::stable::crate_fingerprints(&prog)[ci]));
            cold.loaded_in(&mut prog, krate, dir.clone());
            assert_fingerprints(&cold, &prog);
            assert!(cold.pending.is_empty(), "{name} and its dependencies queued at completion");
            assert_eq!(cold.records, 0);
        }
        assert!(prog.errors.is_empty(), "{:?}", prog.errors);
        let fps = cold.fps.clone();
        cold.finish_in(&mut prog, dir.clone());
        assert_eq!(cold.fps, fps);
        assert!(prog.files.iter().all(|f| f.src.is_mapped()));
        // every file's crate store refers to its image (with or without a crate record)
        for (i, f) in prog.files.iter().enumerate() {
            let ci = prog.file_crate[i] as usize;
            let st = Store::open(&dir.join(front_store_name(&sess.options, prog.syms.str(prog.crates[ci].name), cold.fps[ci].unwrap()))).unwrap();
            let path = &prog.file_paths[i];
            assert_eq!(st.get(Cache::front_key(path, f.source_hash(path))).map(|x| x.0), Some(KIND_FRONT_REF));
        }
        // Complete consumers before their dependencies too: self aliases do not mask a
        // real missing dependency, and completing the root drains the entire graph.
        let mut again = ColdFront::default();
        for ci in (0..names.len()).rev() {
            again.loaded_in(&mut prog, ci as u32, dir.clone());
            if ci != 0 {
                assert!(again.fps.iter().all(Option::is_none));
            }
        }
        assert_fingerprints(&again, &prog);
        assert!(again.pending.is_empty());
        let fps = cold.fps.clone();
        let records = cold.records;
        cold.finish_in(&mut prog, dir.clone());
        assert_eq!(cold.fps, fps);
        assert_eq!(cold.records, records, "a finished load writes no record twice");
        assert_fingerprints(&cold, &prog);
        // `again` queued its records on writer threads and was never finished: dropping it joins
        // them, so no write lands in the folder while it is removed
        drop(again);
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn forward_dependencies(sess: &std::sync::Arc<crate::Session>, missing_callback: bool) {
        let dir = std::env::temp_dir().join(format!("relax-cold-forward-{}-{}", std::process::id(), crate::clock::wall_ns()));
        pack::ensure_private_dir(&dir).unwrap();
        let cfg = crate::cfg::CfgSet::host(sess, &[]);
        let mut prog = crate::program::Program::new(sess);
        prog.record_front = true;
        prog.front_sink = Some(FrontSink::for_dir(&dir));
        let mut cold = ColdFront::default();
        for (ci, name) in ["a", "b", "c"].into_iter().enumerate() {
            let path = dir.join(format!("{name}.rs")).to_string_lossy().into_owned();
            std::fs::write(&path, format!("pub fn {name}() -> u32 {{ 7 }}")).unwrap();
            // Exercise load_crate's on-demand preload path too.
            let krate = prog.load_crate(name, &path, 2021, cfg.clone(), vec![]).unwrap();
            assert_eq!(krate as usize, ci);
            if ci < 2 {
                let dep_name = if ci == 0 { "b" } else { "c" };
                let alias = prog.syms.intern("alias");
                let alias2 = prog.syms.intern("alias2");
                // Dependencies discovered during load need not have lower indices. Both
                // aliases must contribute the same single canonical dependency hash.
                prog.crates[ci].deps = vec![(alias, krate + 1), (alias2, krate + 1)];
                prog.front_dep_names[ci] = vec![("alias".into(), dep_name.into())];
                assert_eq!(crate::stable::loaded_crate_fingerprint(&prog, ci, &cold.fps), None);
            } else {
                prog.crates[ci].proc_macro = true;
            }
            if ci < 2 || !missing_callback {
                cold.loaded_in(&mut prog, krate, dir.clone());
            }
            if ci < 2 || missing_callback {
                assert!(cold.fps.iter().all(Option::is_none));
            }
        }
        if !missing_callback {
            // Completing c queues b and then a immediately.
            assert!(cold.pending.is_empty());
            assert_fingerprints(&cold, &prog);
        }
        cold.finish_in(&mut prog, dir.clone());
        assert!(cold.pending.is_empty());
        assert_eq!(cold.records, 3);
        assert_eq!(prog.front_restored, vec![true; 3]);
        assert_fingerprints(&cold, &prog);
        // A load with the same files must follow the same readiness rules.
        let mut again = ColdFront::default();
        again.loaded_in(&mut prog, 0, dir.clone());
        again.loaded_in(&mut prog, 1, dir.clone());
        assert!(again.fps.iter().all(Option::is_none));
        again.loaded_in(&mut prog, 2, dir.clone());
        assert_fingerprints(&again, &prog);
        assert!(again.pending.is_empty());
        // its writers write the three records again; they finish before the folder goes
        again.finish_in(&mut prog, dir.clone());
        assert_eq!(again.records, 3);
        // Repeated completion/finalization must not write a crate's record twice.
        cold.loaded_in(&mut prog, 0, dir.clone());
        cold.finish_in(&mut prog, dir.clone());
        assert_eq!(cold.records, 3);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cold_load_maps_at_publication_and_restores_warm() {
        isolated_test!(cold_load_maps_at_publication_and_restores_warm);
        let sess = &std::sync::Arc::new(crate::Session::default());
        let dir = std::env::temp_dir().join(format!("relax-cold-front-{}-{}", std::process::id(), crate::clock::wall_ns()));
        pack::ensure_private_dir(&dir).unwrap();
        let a = dir.join("a.rs").to_string_lossy().into_owned();
        let b = dir.join("b.rs").to_string_lossy().into_owned();
        std::fs::write(&a, "pub fn a() -> u32 { 7 }").unwrap();
        std::fs::write(&b, "pub fn b() -> u32 { 9 }").unwrap();
        let cfg = crate::cfg::CfgSet::host(sess, &[]);
        let pre = || vec![
            crate::preload::PreCrate { is_bin: false, harness: false,  name: "a".into(), root: a.clone(), edition: 2021, cfg: cfg.clone(), deps: vec![], proc_macro: false, image_deps: vec![], image_dep_names: vec![] },
            crate::preload::PreCrate { is_bin: false, harness: false,  name: "b".into(), root: b.clone(), edition: 2021, cfg: cfg.clone(), deps: vec![("alias".into(), "a".into())], proc_macro: true, image_deps: vec![0], image_dep_names: vec![("alias".into(), "a".into())] },
        ];
        let mut prog = crate::program::Program::new(sess);
        prog.record_front = true;
        prog.front_sink = Some(FrontSink::for_dir(&dir));
        prog.preload_images_bounded(pre(), None, true, None);
        let mut cold = ColdFront::default();
        let ca = prog.load_crate("a", &a, 2021, cfg.clone(), vec![]).unwrap();
        // the file left the heap at its publication
        assert!(prog.files[0].src.is_mapped());
        assert_eq!(crate::front::heap_bytes(&prog.files[0]), 0);
        // A failed commit must not certify a crate record.
        let mut failed = ColdFront::default();
        failed.loaded_in(&mut prog, ca, PathBuf::from(&a)); // a source file, not a directory
        failed.finish_in(&mut prog, PathBuf::from(&a));
        assert_eq!(failed.records, 0);
        assert!(!prog.front_restored[0]);
        cold.loaded_in(&mut prog, ca, dir.clone());
        assert_fingerprints(&cold, &prog);
        let alias = prog.syms.intern("alias");
        let alias2 = prog.syms.intern("alias2");
        let cb = prog.load_crate("b", &b, 2021, cfg.clone(), vec![(alias, ca), (alias2, ca)]).unwrap();
        prog.crates[cb as usize].proc_macro = true;
        cold.loaded_in(&mut prog, cb, dir.clone());
        assert_fingerprints(&cold, &prog);
        cold.finish_in(&mut prog, dir.clone());
        assert_eq!(cold.records, 2);
        assert!(prog.files.iter().all(|f| f.src.is_mapped()));
        let images = FrontImages { dir: dir.clone(), ..Default::default() };
        let mut warm = crate::program::Program::new(sess);
        warm.record_front = true;
        warm.preload_images_bounded(pre(), Some(&images), true, None);
        let wa = warm.load_crate("a", &a, 2021, prog.crates[0].cfg.clone(), vec![]).unwrap();
        let alias = warm.syms.intern("alias");
        let wb = warm.load_crate("b", &b, 2021, prog.crates[1].cfg.clone(), vec![(alias, wa)]).unwrap();
        warm.crates[wb as usize].proc_macro = true;
        // restored from the cold run's images: the same image (run store, key) per file
        assert!(warm.files.iter().all(|f| f.src.is_mapped()));
        assert_eq!(warm.files.iter().map(|f| f.image.clone()).collect::<Vec<_>>(), prog.files.iter().map(|f| f.image.clone()).collect::<Vec<_>>());
        assert_fingerprints(&cold, &warm);
        for (a, b) in prog.files.iter().zip(&warm.files) { crate::front::verify_file(a, b); }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// One text, two parses that number it differently (one skipped a body the other parsed in
    /// its tree): their ids name other expressions, so the file's identity in an entry differs
    /// and an entry made from one is never decoded by a program with the other (a warm std entry
    /// named `{closure#802}` of a file whose body this program had in its tree: lowering read past
    /// the tree, "its lazily parsed body part is missing"). The same parse twice: one identity.
    #[test]
    fn a_files_identity_holds_how_its_parse_numbered_it() {
        let sess = &std::sync::Arc::new(crate::Session::default());
        let path = "/numbering/lib.rs";
        let text = b"pub fn f(x: u32) -> u32 { let c = |y: u32| y + x; c(3) }\npub fn g() -> u32 { let d = || 4; d() }\n".to_vec();
        let cfg = crate::cfg::CfgSet::host(sess, &[]);
        let ctx = std::rc::Rc::new(crate::builtins::FileCtx::new("test", path, "test", &cfg));
        let parse = |lazy: bool| {
            let table = std::sync::Arc::new(crate::macros::MacroTable::default());
            let (mut f, _) = crate::parser::parse_owned_ctx(sess, text.clone(), None, 2021,
                Some(crate::macros::MacroScope::new(table)), "test", Some(ctx.clone()), lazy).unwrap();
            crate::program::prepare_file(&mut f, &cfg);
            f
        };
        let (skipped, eager) = (parse(true), parse(false));
        assert!(skipped.lazy.is_some() && eager.lazy.is_none());
        assert_eq!(skipped.numbering(), parse(true).numbering());
        assert_ne!(skipped.numbering(), eager.numbering());
        let ident = |pf: &crate::parser::ParsedFile| file_ident(path, pf.source_hash(path), 7, pf.numbering());
        assert_eq!(skipped.source_hash(path), eager.source_hash(path));
        assert_ne!(ident(&skipped), ident(&eager));
        // a parse whose skipped bodies were parsed before its identity was first taken numbers
        // the file as one whose bodies are not parsed yet: one identity either way
        let parted = parse(true);
        assert!(parted.part(&cfg).is_some());
        assert_eq!(ident(&parted), ident(&skipped));
    }

    #[test]
    fn lazy_part_is_mapped_before_publication_and_restored_warm() {
        isolated_test!(lazy_part_is_mapped_before_publication_and_restored_warm);
        let sess = &std::sync::Arc::new(crate::Session::default());
        let dir = std::env::temp_dir().join(format!("relax-cold-part-{}-{}", std::process::id(), crate::clock::wall_ns()));
        pack::ensure_private_dir(&dir).unwrap();
        let path = dir.join("lib.rs").to_string_lossy().into_owned();
        let text = b"pub fn f(x: u32) -> u32 { let y = x + 3; y * 2 }".to_vec();
        let cfg = crate::cfg::CfgSet::host(sess, &[]);
        let ctx = std::rc::Rc::new(crate::builtins::FileCtx::new("test", &path, "test", &cfg));
        let parse = || {
            let table = std::sync::Arc::new(crate::macros::MacroTable::default());
            let (mut f, _) = crate::parser::parse_owned_ctx(sess, text.clone(), None, 2021,
                Some(crate::macros::MacroScope::new(table)), "test", Some(ctx.clone()), true).unwrap();
            crate::program::prepare_file(&mut f, &cfg);
            assert!(f.lazy.is_some());
            f
        };
        use crate::parser::ImageSink;
        let sink = FrontSink::for_dir(&dir);
        let mut f = parse();
        assert!(sink.file(&path, &mut f).is_some());
        f.sink = Some(sink.clone());
        let part = f.part(&cfg).unwrap();
        // published mapped: the part and its tree never held heap arrays a reader could see
        assert!(part.toks.is_mapped() && part.image.is_some());
        assert_eq!(f.ast.part.get().unwrap().exprs.heap_bytes(), 0);
        // a fresh parse of the same file reads the cold part's image to the same part
        let fresh = parse();
        let fresh_part = fresh.part(&cfg).unwrap();
        assert_eq!(format!("{:?}", part.bodies), format!("{:?}", fresh_part.bodies));
        assert_eq!(part.rules_exp, fresh_part.rules_exp);
        assert_eq!(part.body_origin, fresh_part.body_origin);
        assert_eq!(part.pm_editions, fresh_part.pm_editions);
        assert_eq!(format!("{:?}", &f.ast.part.get().unwrap().exprs[..]), format!("{:?}", &fresh.ast.part.get().unwrap().exprs[..]));
        commit_runs().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod data_tests {
    use super::*;

    static CACHE_UNIT: relax_session::sync::Mutex<()> = relax_session::sync::Mutex::new(());

    thread_local! {
        // Run a nested lookup while an outer lookup owns its link guard, without
        // requiring process-global JIT execution of a static initializer.
        pub(super) static BEFORE_LINK: std::cell::RefCell<Option<Box<dyn FnOnce(&mut Unit)>>> = Default::default();
    }

    /// Every kind of fn key round-trips (encode, decode, the image's skip), and the startup image
    /// arms the slot of each key's first byte as arm_counter arms the decoded key.
    #[test]
    fn round23_fn_keys_roundtrip() {
        isolated_test!(round23_fn_keys_roundtrip);
        use relax_types::instance::{ShimKind, ReifyReason};
        let _unit = CACHE_UNIT.lock().unwrap_or_else(|e| e.into_inner());
        let mut session = crate::Session::default();
        session.options.tier1 = false; session.options.tyck_ahead = false;
        let session = std::sync::Arc::new(session);
        let root = std::env::temp_dir().join(format!("relax-shim-keys-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("lib.rs");
        std::fs::write(&source, "#![no_std] fn method() {} fn owner() { let _ = || 1; let _ = || 2; } extern \"C\" { type Code; } struct Borrowed<'a>(&'a u32); type Alias<'a> = Borrowed<'a>; trait View<'a> {} fn early<'a>(_: &'a u32) where 'a: 'a {}").unwrap();
        let mut prog = crate::program::Program::new(&session);
        prog.load_crate("shim_keys", source.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
        let method = prog.defs.iter().enumerate().find_map(|(i, _)| (prog.name(DefId(i as u32)) == "method").then_some(DefId(i as u32))).unwrap();
        let code = prog.defs.iter().enumerate().find_map(|(i, d)| (d.kind == DefKind::ForeignTy).then_some(DefId(i as u32))).unwrap();
        let closures: Vec<_> = prog.defs.iter().enumerate().filter_map(|(i, d)| (d.kind == DefKind::Closure).then_some(DefId(i as u32))).collect();
        assert_eq!(closures.len(), 2);
        let mut tcx = crate::tcx::Tcx::new(); tcx.collect(&prog);
        let mut u = Unit::new(prog, tcx, 0);
        let mut cache = open_test_cache(&u, &root.join("cache"));
        let callable = u.tcx.tys.intern(TyKind::FnPtr(u.tcx.tys.mk_list(&[u.tcx.tys.usize_]), u.tcx.tys.usize_, crate::types::FnHeader::RUST, 0));
        let mut kinds = vec![ShimKind::VTable(method), ShimKind::FnPtr(method, callable), ShimKind::FnPtrAsPtr(method, callable), ShimKind::FnPtrFromPtr(method, callable)];
        for reason in [None, Some(ReifyReason::FnPtr), Some(ReifyReason::Vtable)] { kinds.push(ShimKind::Reify(method, reason)); }
        for closure in closures { for track_caller in [false, true] { kinds.push(ShimKind::ClosureOnce { call_once: method, closure, track_caller }); } }
        let foreign = u.tcx.tys.intern(TyKind::Foreign(code));
        let pointer = u.tcx.tys.intern(TyKind::Ptr(false, foreign));
        let named = |name| u.prog.defs.iter().enumerate().find_map(|(i, _)| (u.prog.name(DefId(i as u32)) == name).then_some(DefId(i as u32))).unwrap();
        let regions = u.tcx.tys.intern_region_args(&[crate::types::RegionId::ERASED]);
        let borrowed = u.tcx.tys.intern(TyKind::Adt(named("Borrowed"), u.tcx.tys.mk_list(&[]), regions));
        let early = u.tcx.tys.intern(TyKind::FnDef(named("early"), u.tcx.tys.mk_list(&[]), regions));
        let alias = u.tcx.tys.intern(TyKind::Alias(relax_types::consts::IsRigid::No, AliasTy { kind: AliasTyKind::Free { def_id: named("Alias") }, args: u.tcx.tys.mk_list(&[]), regions }));
        let object = u.tcx.tys.intern(TyKind::Dyn(named("View"), crate::types::List::EMPTY, crate::types::List::EMPTY, regions, crate::types::RegionId::ERASED, 0, crate::types::List::EMPTY));
        let reference = u.tcx.tys.intern(TyKind::Ref(false, borrowed, crate::types::RegionId::ERASED));
        let array = u.tcx.tys.intern(TyKind::Array(u.tcx.tys.usize_, u.tcx.tys.const_usize(3)));
        let tuple = u.tcx.tys.intern(TyKind::Tuple(u.tcx.tys.mk_list(&[array, reference])));
        let slice = u.tcx.tys.intern(TyKind::Slice(tuple));
        let mut keys: Vec<FnKey> = kinds.into_iter().map(|kind| FnKey::Shim(crate::jit::ShimInstance { kind, args: vec![callable, pointer, borrowed, early, alias, object, reference, array, tuple, slice] })).collect();
        // an instance, its unverified-mode twin, and the closures of an instance (keyed by their
        // owner's ordinal)
        let owner = named("owner");
        let owner_slot = u.fn_id(FnKey::Inst(owner, vec![]));
        let method_slot = u.fn_id(FnKey::Inst(method, vec![]));
        keys.extend([FnKey::Inst(method, vec![]), FnKey::Plain(method_slot)]);
        let owner_file = u.prog.def(owner).file;
        let owner_closures = cache.item_closures(&u, owner, owner_file).expect("the owner's closures");
        assert_eq!(owner_closures.len(), 2);
        keys.extend(owner_closures.iter().map(|&expr| FnKey::Closure(owner_file, expr, owner_slot)));
        // glue kinds: one byte below 0xFF, else the 0xFF escape and a u32 (constructors of variant
        // 239 and past it); the image's skip_fnkey consumes the escape too (key_crates)
        for g in [crate::jit::GLUE_DROP, 0xFE, 0xFF, crate::jit::GLUE_CTOR + 246, crate::jit::GLUE_CTOR + 70_000] {
            keys.push(FnKey::Glue(g, callable));
        }
        let mut encoded = Vec::new();
        for key in keys {
            let mut bytes = E::default();
            let mut crates = vec![];
            assert!(cache.enc_fnkey(&u, &key, &mut bytes, &mut crates, 0).is_some());
            if matches!(key, FnKey::Closure(..)) {
                assert_eq!(bytes.0[0], KeyKind::Closure as u8, "a closure of an instance is keyed by its ordinal");
            }
            // the startup image arms a slot by its key's first byte (before the key decodes): as
            // arm_counter arms the decoded key (a closure left unarmed ran its image code for good)
            assert_eq!(KeyKind::of(bytes.0[0]).is_some_and(KeyKind::counted), crate::jit::counted_key(&u, &key), "the startup image arms {key:?} as arm_counter does");
            // the image's walk of a key finds the crates its encoder named (Img::key_ok)
            crates.sort_unstable();
            crates.dedup();
            assert_eq!(cache.key_crates(&u, &bytes.0), Some(crates));
            assert!(!encoded.contains(&bytes.0), "colliding fn key");
            encoded.push(bytes.0);
        }
        u.tcx = crate::tcx::Tcx::new();
        for n in 0..23 { u.tcx.tys.const_usize(n); }
        for bytes in encoded {
            let mut decoder = D { b: &bytes, p: 0 };
            let key = unsafe { Linker::new(&mut cache).dec_fnkey(&mut u, &mut decoder, 0) }.unwrap();
            assert_eq!(decoder.p, bytes.len());
            // the image's skip walks exactly the bytes the encoder wrote (a short skip cut thunk keys)
            let mut skipped = D { b: &bytes, p: 0 };
            assert!(image::skip_fnkey(&mut skipped, 0, &mut image::no_atoms).is_some() && skipped.p == bytes.len(), "skip_fnkey stopped at {} of {}", skipped.p, bytes.len());
            let mut again = E::default();
            assert!(cache.enc_fnkey(&u, &key, &mut again, &mut vec![], 0).is_some());
            assert_eq!(bytes, again.0);
            for end in 0..bytes.len() {
                assert!(unsafe { Linker::new(&mut cache).dec_fnkey(&mut u, &mut D { b: &bytes[..end], p: 0 }, 0) }.is_none());
            }
        }
        drop(cache);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Parts preserve note order across edits and belong to the configuration that wrote them.
    #[test]
    fn rt_set_keyed_by_configuration_and_generic_counts() {
        isolated_test!(rt_set_keyed_by_configuration_and_generic_counts);
        let _unit = CACHE_UNIT.lock().unwrap_or_else(|e| e.into_inner());
        let session = std::sync::Arc::new(crate::Session::default());
        let root = std::env::temp_dir().join(format!("relax-rt-set-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("lib.rs");
        let load = |text: &str| {
            std::fs::write(&source, text).unwrap();
            let mut prog = crate::program::Program::new(&session);
            prog.load_crate("rt_set", source.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
            let mut tcx = crate::tcx::Tcx::new();
            tcx.collect(&prog);
            Unit::new(prog, tcx, 0)
        };
        let u = load("#![no_std] pub struct S<T>(T); pub struct R<T>(T);");
        let mut cache = open_test_cache(&u, &root.join("cache"));
        let notes = ["v:3:app::Route#12345678".to_string(), "hs:0123456789abcdef:fn(u32)".to_string()];
        assert!(cache.rt_set_store(&u, 0, &[], &notes[..1], 0));
        assert!(cache.rt_set_store(&u, 0, &[], &notes[1..], 1));
        assert_eq!(cache.rt_set_load(&u, 0).notes, notes, "both parts read back in order");
        let cfg = cache.cfg;
        cache.cfg ^= 1;
        let other = cache.rt_set_load(&u, 0);
        assert!(other.miss.is_empty() && other.marked.is_empty() && other.notes.is_empty(), "another configuration (another compiler or std) reads no set");
        drop(cache);
        let v = load("#![no_std] pub struct S<T, U = u8>(T, U); pub struct R<T>(T);");
        let mut cache = open_test_cache(&v, &root.join("cache"));
        assert_eq!(cache.cfg, cfg, "an edit keeps the configuration");
        assert_eq!(cache.rt_set_load(&v, 0).notes, notes, "notes survive a generic parameter edit");
        drop(cache);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// An instance key is read only as the generics of the fn it names: one a program with other
    /// generics recorded (a parameter added, an `impl Trait` parameter, one of its impl's) decodes
    /// to no key, as a type key of an edited ADT does; a key of an unchanged fn still decodes. The
    /// count the decoder checks (Tcx::fn_generic_count) is the signature's, for every shape here.
    #[test]
    fn an_instance_key_of_other_generics_decodes_to_no_key() {
        isolated_test!(an_instance_key_of_other_generics_decodes_to_no_key);
        let _unit = CACHE_UNIT.lock().unwrap_or_else(|e| e.into_inner());
        let session = std::sync::Arc::new(crate::Session::default());
        let root = std::env::temp_dir().join(format!("relax-inst-arity-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("lib.rs");
        let load = |text: &str| {
            std::fs::write(&source, text).unwrap();
            let mut prog = crate::program::Program::new(&session);
            prog.load_crate("inst_arity", source.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
            let mut tcx = crate::tcx::Tcx::new();
            tcx.collect(&prog);
            Unit::new(prog, tcx, 0)
        };
        let named = |u: &Unit, name: &str| (0..u.prog.defs.len() as u32).map(DefId).find(|&d| u.prog.name(d) == name && matches!(u.prog.def(d).kind, DefKind::Fn | DefKind::AssocFn)).unwrap();
        let tail = "pub trait Tr<P> { fn t<C>(&self, _: C, _: P) {} } pub fn k<const N: usize>() {}";
        let u = load(&format!("#![no_std] pub fn f<T>(_: T) {{}} pub fn g(_: u32) {{}} pub struct S<A>(A); impl<A> S<A> {{ pub fn m<'a, B>(&'a self, _: B) {{}} }} {tail}"));
        let (i, n) = (u.tcx.tys.i32_, u.tcx.tys.intern(TyKind::Const(u.tcx.tys.const_usize(3))));
        let keys = [("f", vec![i]), ("g", vec![]), ("m", vec![i, i]), ("t", vec![i, i, i]), ("k", vec![n])];
        let mut cache = open_test_cache(&u, &root.join("cache"));
        let mut encoded = Vec::new();
        for (name, args) in &keys {
            let def = named(&u, name);
            assert_eq!(u.tcx.fn_generic_count(&u.prog, def), u.tcx.fn_sig(&u.prog, def).map(|s| s.n_generics), "`{name}`: the count is the signature's");
            assert_eq!(u.tcx.fn_generic_count(&u.prog, def), Some(args.len() as u32), "`{name}`'s instance arguments");
            let mut bytes = E::default();
            assert!(cache.enc_fnkey(&u, &FnKey::Inst(def, args.clone()), &mut bytes, &mut vec![], 0).is_some(), "`{name}` encodes");
            encoded.push(bytes.0);
        }
        drop(cache);
        // f takes another parameter, g an `impl Trait` one, m's impl another; t and k are as they were
        let mut v = load(&format!("#![no_std] pub fn f<T, U>(_: T, _: U) {{}} pub fn g(_: impl Copy) {{}} pub struct S<A, Z = u8>(A, Z); impl<A, Z> S<A, Z> {{ pub fn m<'a, B>(&'a self, _: B) {{}} }} {tail}"));
        for (name, _) in &keys {
            let def = named(&v, name);
            assert_eq!(v.tcx.fn_generic_count(&v.prog, def), v.tcx.fn_sig(&v.prog, def).map(|s| s.n_generics), "edited `{name}`: the count is the signature's");
        }
        let mut cache = open_test_cache(&v, &root.join("cache"));
        for ((name, args), bytes) in keys.iter().zip(&encoded) {
            let key = unsafe { Linker::new(&mut cache).dec_fnkey(&mut v, &mut D { b: bytes, p: 0 }, 0) };
            let kept = matches!(*name, "t" | "k");
            match key {
                Some(FnKey::Inst(def, a)) => assert!(kept && v.prog.name(def) == *name && a.len() == args.len(), "`{name}`'s key decoded to {:?} with {} arguments", v.prog.name(def), a.len()),
                other => assert!(!kept && other.is_none(), "`{name}`'s key decoded to {other:?}"),
            }
        }
        drop(cache);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A code store is checked by its ledger: the `env!`/`include!` inputs of its crate's
    /// dependency closure. `r::name::<s::T>` folds `s`'s `env!` constant, and `r` is deeper than
    /// `s` without depending on it: the entry went to `r`'s store, whose ledger does not list
    /// GAP_X, and linked with the old value folded in after it changed. Each run here is one
    /// program over the same cache, the value of GAP_X as `s` reads it noted as its expansion does.
    #[test]
    fn an_instance_over_an_unrelated_crate_misses_when_that_crates_late_input_changes() {
        isolated_test!(an_instance_over_an_unrelated_crate_misses_when_that_crates_late_input_changes);
        let _unit = CACHE_UNIT.lock().unwrap_or_else(|e| e.into_inner());
        let mut session = crate::Session::default();
        session.options.tier1 = false; session.options.tyck_ahead = false;
        let session = std::sync::Arc::new(session);
        let dir = std::env::temp_dir().join(format!("relax-ledger-gap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // (crate, source, dependencies): r reaches depth 2 through x, s has depth 1
        let crates: [(&str, &str, &[&str]); 5] = [
            ("base", "#![no_std] pub trait Tag { const NAME: &'static str; }", &[]),
            ("s", "#![no_std] pub struct T; impl base::Tag for T { const NAME: &'static str = env!(\"GAP_X\"); } pub fn own() -> u32 { 1 }", &["base"]),
            ("x", "#![no_std] pub fn deeper() {}", &["base"]),
            ("r", "#![no_std] #[inline(never)] pub fn name<A: base::Tag>() -> &'static str { A::NAME } pub fn own() -> u32 { x::deeper(); 7 }", &["base", "x"]),
            ("root", "#![no_std] pub fn main() -> &'static str { r::name::<s::T>() }", &["base", "s", "r"]),
        ];
        for (name, text, _) in crates { std::fs::write(dir.join(format!("{name}.rs")), text).unwrap(); }
        let mut prog = crate::program::Program::new(&session);
        let mut index: HashMap<&str, u32> = HashMap::new();
        for (name, _, deps) in crates {
            let deps = deps.iter().map(|d| (prog.syms.intern(d), index[d])).collect();
            let path = dir.join(format!("{name}.rs"));
            index.insert(name, prog.load_crate(name, path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), deps).unwrap());
        }
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let mut u = Unit::new(prog, tcx, 0);
        let def = |u: &Unit, krate: u32, name: &str| (0..u.prog.defs.len() as u32).map(DefId).find(|&d| u.prog.def(d).krate == krate && u.prog.name(d) == name).unwrap();
        let t = u.tcx.tys.intern(TyKind::Adt(def(&u, index["s"], "T"), u.tcx.tys.mk_list(&[]), crate::types::RegionArgsId::EMPTY));
        let (name, r_own, s_own) = (def(&u, index["r"], "name"), def(&u, index["r"], "own"), def(&u, index["s"], "own"));
        let ids = [u.fn_id(FnKey::Inst(name, vec![t])), u.fn_id(FnKey::Inst(r_own, vec![])), u.fn_id(FnKey::Inst(s_own, vec![]))];
        // one run over the cache with GAP_X = `value`, as `s`'s expansion of env! notes it: whether
        // each slot hit (a miss is recorded), and how many records went to a store wider than
        // their deepest crate's. Each starts with sip's late inputs as a fresh process has them
        // (run_end): one run's GAP_X is not a live edit of the run before's (sip::late_moved, whose
        // stores are not written).
        let mut run = |value: &str| -> ([bool; 3], u64) {
            // Safety: no other thread of this test reads or notes late inputs
            unsafe { relax_session::reset_statics() };
            crate::crates::set_crate_env("s", vec![("GAP_X".to_string(), value.to_string())]);
            crate::sip::note_late_input("s", crate::sip::LATE_ENV, "GAP_X", Some(value.as_bytes()));
            let mut cache = open_test_cache(&u, &dir.join("cache"));
            let hit = ids.map(|id| cache.lookup(&mut u, id).is_some());
            for (&id, hit) in ids.iter().zip(hit) {
                if !hit { cache.record(&u, id, &[0xc3], &[], &[]); }
            }
            cache.flush().unwrap();
            (hit, cache.stats.wider_store)
        };
        assert_eq!(run("one"), ([false; 3], 1), "a cold cache: r::name::<s::T> is kept in the store of a crate that sees s (root's)");
        assert_eq!(run("one").0, [true; 3], "GAP_X unchanged: every slot hits");
        let ([name, r_own, s_own], _) = run("two");
        assert!(!s_own, "s's own code misses: s's store's ledger lists GAP_X");
        assert!(!name, "r::name::<s::T> folds GAP_X: it misses and is built again");
        assert!(r_own, "r's own code hits: no late input of s reaches it");
        assert_eq!(run("two").0, [true; 3], "the entries recorded under the new value hit");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The policy for third-party compile-time code (sandbox.rs Policy: bare `relax` Open,
    /// `makepad` Sandboxed) is in the keys of what an expansion reaches: the two binaries of one tree
    /// share the codegen identity, and a registry proc macro expands from other inputs under each.
    /// Code recorded under one policy is not linked under the other; the front's identity (parser
    /// options: its store names, graph and collected identities) and the check verdicts' keys
    /// differ; each policy's own code hits.
    #[test]
    fn code_and_front_stores_of_one_compile_time_policy_are_not_the_others() {
        isolated_test!(code_and_front_stores_of_one_compile_time_policy_are_not_the_others);
        use crate::sandbox::Policy;
        let _unit = CACHE_UNIT.lock().unwrap_or_else(|e| e.into_inner());
        let mut session = crate::Session::default();
        session.options.tier1 = false; session.options.tyck_ahead = false;
        let session = std::sync::Arc::new(session);
        let dir = std::env::temp_dir().join(format!("relax-policy-keys-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.rs"), "#![no_std] pub fn one() -> u32 { 1 }").unwrap();
        let mut prog = crate::program::Program::new(&session);
        prog.load_crate("a", dir.join("a.rs").to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let mut u = Unit::new(prog, tcx, 0);
        let one = (0..u.prog.defs.len() as u32).map(DefId).find(|&d| u.prog.name(d) == "one").unwrap();
        let id = u.fn_id(FnKey::Inst(one, vec![]));
        // one run under `policy`: whether the slot hit (a miss is recorded), the parser options
        // identity and crate a's front store name
        let mut run = |policy: Policy| -> (bool, u128, String, u128) {
            // (this test plays both entry points)
            unsafe { relax_base::compile_time::replace_policy_in_test(policy) };
            let mut cache = open_test_cache(&u, &dir.join("cache"));
            let hit = cache.lookup(&mut u, id).is_some();
            if !hit { cache.record(&u, id, &[0xc3], &[], &[]); }
            cache.flush().unwrap();
            (hit, crate::crate_image::parse_options(&session.options), front_store_name(&session.options, "a", cache.fps[0]), crate::check_reuse::env_key(&u.prog))
        };
        let open = run(Policy::Open);
        assert!(!open.0, "a cold cache");
        let sandboxed = run(Policy::Sandboxed);
        assert!(!sandboxed.0, "code recorded under Open is not linked under Sandboxed");
        assert_ne!(open.1, sandboxed.1, "the parser options identity (front graph and collected identities) holds the policy");
        assert_ne!(open.2, sandboxed.2, "a crate's front store is each policy's own");
        assert_ne!(open.3, sandboxed.3, "so are the check verdicts' keys");
        assert!(run(Policy::Open).0, "Open's own code hits");
        assert!(run(Policy::Sandboxed).0, "Sandboxed's own code hits");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// RELAX_WARM_STRICT fails a validated warm start that misses code a prior run of its cache
    /// recorded (the cold run's ledger row says "recorded"), and names the slot with its key; a
    /// slot no run recorded before (a path this start takes first) is accounting only.
    #[test]
    fn strict_fails_a_lost_recorded_entry_and_not_a_first_run_path() {
        isolated_test!(strict_fails_a_lost_recorded_entry_and_not_a_first_run_path);
        // (before anything reads it: warm::enabled is read once)
        std::env::set_var("RELAX_WARM_STRICT", "1");
        let _unit = CACHE_UNIT.lock().unwrap_or_else(|e| e.into_inner());
        let mut session = crate::Session::default();
        session.options.tier1 = false; session.options.tyck_ahead = false;
        let session = std::sync::Arc::new(session);
        let dir = std::env::temp_dir().join(format!("relax-strict-lost-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.rs"), "#![no_std] pub fn kept() -> u32 { 1 } pub fn fresh() -> u32 { 2 }").unwrap();
        let mut prog = crate::program::Program::new(&session);
        prog.load_crate("a", dir.join("a.rs").to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let mut u = Unit::new(prog, tcx, 0);
        let slot = |u: &mut Unit, name: &str| { let d = (0..u.prog.defs.len() as u32).map(DefId).find(|&d| u.prog.name(d) == name).unwrap(); u.fn_id(FnKey::Inst(d, vec![])) };
        let (kept, fresh) = (slot(&mut u, "kept"), slot(&mut u, "fresh"));
        let cache_dir = dir.join("cache");
        // the cold run: kept runs, its code and its ledger row are recorded
        let mut cache = open_test_cache(&u, &cache_dir);
        assert!(cache.lookup(&mut u, kept).is_none(), "a cold cache");
        cache.record(&u, kept, &[0xc3], &[], &[]);
        cache.flush().unwrap();
        let key = cache.slot_key(&u, kept).unwrap();
        drop(cache);
        // its entry lost on purpose: replaced by an empty one (newest wins; an empty code payload
        // is a miss), its ledger row kept
        let mut cache = open_test_cache(&u, &cache_dir);
        cache.reject_verdict(&u, kept);
        cache.flush().unwrap();
        drop(cache);
        // the warm start, validated (run.rs classify)
        relax_codegen::warm::classify(true);
        let mut cache = open_test_cache(&u, &cache_dir);
        assert!(cache.lookup(&mut u, fresh).is_none(), "fresh never ran: no code of it");
        assert_eq!(relax_codegen::warm::strict_code(0), 0, "a path this start takes first failed the strict run");
        assert!(cache.lookup(&mut u, kept).is_none(), "kept's entry is gone");
        let name = |id| crate::syms::stable_fn_name(&u, id);
        assert_eq!(relax_codegen::warm::lost_slot(&name(kept)), Some((key, key)), "kept is the miss of recorded code, under its key");
        assert_eq!(relax_codegen::warm::lost_slot(&name(fresh)), None, "fresh is no miss of recorded code");
        assert_eq!(relax_codegen::warm::strict_code(0), 1, "a validated warm start that missed recorded code passed the strict run");
        assert_eq!(relax_codegen::warm::strict_code(3), 3, "a failing run keeps its code");
        drop(cache);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The digest gate's tail (gate.rs) crosses runs: an entry recorded from a slot's RIR carries
    /// its digests, which a later run links back -- its own by the identities of what it names, a
    /// context by the position of its slot's key in the entry, its own code as itself -- and so
    /// does the startup image written from that entry.
    #[test]
    fn a_records_digests_link_back_from_its_entry_and_its_image() {
        isolated_test!(a_records_digests_link_back_from_its_entry_and_its_image);
        use crate::gate::{CodeDigest, Dg, NO_SLOT};
        use relax_backend::rir::BodyDigest;
        let _unit = CACHE_UNIT.lock().unwrap_or_else(|e| e.into_inner());
        let mut session = crate::Session::default();
        session.options.tier1 = false; session.options.tyck_ahead = false;
        let session = std::sync::Arc::new(session);
        let dir = std::env::temp_dir().join(format!("relax-gate-tail-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.rs"), "#![no_std] pub fn kept() -> u32 { 1 } pub fn inner() -> u32 { 2 }").unwrap();
        let mut prog = crate::program::Program::new(&session);
        prog.load_crate("a", dir.join("a.rs").to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let mut u = Unit::new(prog, tcx, 0);
        let def = |u: &Unit, name: &str| (0..u.prog.defs.len() as u32).map(DefId).find(|&d| u.prog.name(d) == name).unwrap();
        let (kept_def, inner_def) = (def(&u, "kept"), def(&u, "inner"));
        let (kept, inner) = (u.fn_id(FnKey::Inst(kept_def, vec![])), u.fn_id(FnKey::Inst(inner_def, vec![])));
        let krate = u.prog.def(kept_def).krate;
        // kept's code: its lowering names inner; it took in inner's body (a copy that can wait)
        // and itself (an inlined recursive call, no digest)
        let own = std::sync::Arc::new(BodyDigest { raw: 7, slots: vec![inner], syms: vec![] });
        let copied = std::sync::Arc::new(BodyDigest { raw: 8, slots: vec![], syms: vec![] });
        let mut f = relax_backend::rir::Func::new("kept".into(), 0);
        f.digest = Some(own.clone());
        f.inl_slots = vec![inner, kept];
        f.inl_digest = vec![Some(copied.clone()), None];
        f.inl_waits = vec![true, false];
        u.fns[kept as usize].rir = Some(std::sync::Arc::new(f));
        let cache_dir = dir.join("cache");
        let mut cache = open_test_cache(&u, &cache_dir);
        cache.record(&u, kept, &[0xc3], &[], &[]);
        assert!(cache.record_manifest(&u, krate, &[kept], 1, &|| false));
        cache.flush().unwrap();
        drop(cache);
        // the next run: resolved by identity, as the record was; it loads the manifest as a start does
        let mut cache = open_test_cache(&u, &cache_dir);
        cache.load_manifest(krate);
        assert!(cache.has_startup_manifest(), "the manifest was recorded and loads");
        let want = {
            let mut r = crate::gate::Resolver::new(&u, &mut cache);
            (r.resolve(&Dg::Taken(own)), r.resolve(&Dg::Taken(copied)))
        };
        assert!(want.0.is_some() && want.1.is_some(), "both resolve: {want:?}");
        let check = |d: &CodeDigest, from: &str| {
            let v = |g: &Dg| match g {
                Dg::Resolved(x) => Some(*x),
                _ => None,
            };
            assert_eq!(v(&d.own), want.0, "{from}: its own digest");
            let ctx: Vec<(u32, Option<u128>, bool)> = d.ctx.iter().map(|(s, g, w)| (*s, v(g), *w)).collect();
            assert_eq!(ctx, vec![(inner, want.1, true), (kept, None, false)], "{from}: its contexts");
            assert!(d.ctx.iter().all(|c| c.0 != NO_SLOT));
        };
        assert!(cache.lookup(&mut u, kept).is_some(), "kept links from its entry");
        check(&cache.last_digest.take().expect("the entry's digests"), "the entry");
        assert!(cache.has_startup_image(), "the manifest wrote a startup image");
        check(&cache.image_digest(&u, kept).expect("the image slot's digests"), "the image");
        drop(cache);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A slot whose code makes a trait object names its vtable's made cell. The startup image
    /// holds it: the image's symbol table takes the made cell by the vtable's own symbol, and the
    /// next run's load links that to a made cell of the vtable it links, as a cache link does.
    #[test]
    fn an_image_holds_a_slot_that_makes_a_trait_object() {
        isolated_test!(an_image_holds_a_slot_that_makes_a_trait_object);
        let _unit = CACHE_UNIT.lock().unwrap_or_else(|e| e.into_inner());
        let mut session = crate::Session::default();
        session.options.tier1 = false; session.options.tyck_ahead = false;
        let session = std::sync::Arc::new(session);
        let dir = std::env::temp_dir().join(format!("relax-image-made-cell-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.rs"), "#![no_std] pub fn maker() -> u32 { 1 } pub fn plain() -> u32 { 2 }").unwrap();
        let mut prog = crate::program::Program::new(&session);
        let root = prog.load_crate("a", dir.join("a.rs").to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let mut u = Unit::new(prog, tcx, 0);
        let def = |u: &Unit, name: &str| (0..u.prog.defs.len() as u32).map(DefId).find(|&d| u.prog.name(d) == name).unwrap();
        let (maker, plain) = (u.fn_id(FnKey::Inst(def(&u, "maker"), vec![])), u.fn_id(FnKey::Inst(def(&u, "plain"), vec![])));
        let vtable = u.data(&[0u8; 24], 8, DataKind::Relocs(vec![]));
        u.syms.set_data_name(vtable, format!("{}a::S#00000000:dyn a::T#00000000:-", crate::syms::VTABLE_NAME));
        let vt = u.data_sym(vtable);
        assert!(u.syms.is_vtable_sym(vt), "the fixture's object is a vtable");
        let made = u.syms.made_sym(vt);
        let cache_dir = dir.join("cache");
        let mut cache = open_test_cache(&u, &cache_dir);
        cache.record(&u, maker, &[0, 0, 0, 0, 0, 0, 0, 0, 0xc3], &[RelocAt { at: 0, kind: RelocKind::Pool64, target: Reloc::Sym(made) }], &[]);
        cache.record(&u, plain, &[0xc3], &[], &[]);
        assert!(cache.record_manifest(&u, root, &[maker, plain], 2, &|| false));
        assert_eq!(cache.image_built.as_ref().map(|b| b.1), Some(2), "both slots are placed, the maker with them");
        cache.flush().unwrap();
        drop(cache);
        // the next run loads the manifest as a start does and links the maker's symbols from the image
        let mut cache = open_test_cache(&u, &cache_dir);
        cache.load_manifest(root);
        assert!(cache.has_startup_image(), "the manifest wrote a startup image");
        let syms = cache.image_slot_syms(&mut u, maker).expect("the image holds the maker's slot");
        assert_eq!(syms.len(), 1, "the maker's code names one symbol: {syms:?}");
        let linked = syms[0].expect("the made cell links from the image");
        assert!(matches!(u.syms.kind(linked.id), Some(SymKind::Made(v)) if u.syms.is_vtable_sym(Sym::new(v))), "it links to a vtable's made cell: {:?}", u.syms.kind(linked.id));
        drop(cache);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A slot whose code reads a `#[thread_local]` static names its place (the thread-local's
    /// offset). The startup image holds it, and the next run places the thread-local again from
    /// the image's symbol, with the code's shape, as a cache link does.
    #[test]
    fn an_image_holds_a_slot_that_reads_a_thread_local() {
        isolated_test!(an_image_holds_a_slot_that_reads_a_thread_local);
        let _unit = CACHE_UNIT.lock().unwrap_or_else(|e| e.into_inner());
        let mut session = crate::Session::default();
        session.options.tier1 = false; session.options.tyck_ahead = false;
        let session = std::sync::Arc::new(session);
        let dir = std::env::temp_dir().join(format!("relax-image-thread-local-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.rs"), "#![no_std]\n#![feature(thread_local)]\n#[thread_local] pub static T: u32 = 7;\npub fn reader() -> u32 { 1 }\npub fn plain() -> u32 { 2 }\n").unwrap();
        let mut prog = crate::program::Program::new(&session);
        let root = prog.load_crate("a", dir.join("a.rs").to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let mut u = Unit::new(prog, tcx, 0);
        let def = |u: &Unit, name: &str| (0..u.prog.defs.len() as u32).map(DefId).find(|&d| u.prog.name(d) == name).unwrap();
        let (reader, plain, t) = (u.fn_id(FnKey::Inst(def(&u, "reader"), vec![])), u.fn_id(FnKey::Inst(def(&u, "plain"), vec![])), def(&u, "T"));
        let place = u.thread_local_place(t).expect("T is placed");
        let cache_dir = dir.join("cache");
        let mut cache = open_test_cache(&u, &cache_dir);
        cache.record(&u, reader, &[0, 0, 0, 0, 0, 0, 0, 0, 0xc3], &[RelocAt { at: 0, kind: RelocKind::Pool64, target: Reloc::Sym(place.sym) }], &[]);
        cache.record(&u, plain, &[0xc3], &[], &[]);
        assert!(cache.record_manifest(&u, root, &[reader, plain], 2, &|| false));
        assert_eq!(cache.image_built.as_ref().map(|b| b.1), Some(2), "both slots are placed, the reader with them");
        cache.flush().unwrap();
        drop(cache);
        // the next run loads the manifest as a start does and links the reader's symbols from the image
        let mut cache = open_test_cache(&u, &cache_dir);
        cache.load_manifest(root);
        assert!(cache.has_startup_image(), "the manifest wrote a startup image");
        let syms = cache.image_slot_syms(&mut u, reader).expect("the image holds the reader's slot");
        assert_eq!(syms.len(), 1, "the reader's code names one symbol: {syms:?}");
        let linked = syms[0].expect("the thread-local's place links from the image");
        assert!(matches!(u.syms.kind(linked.id), Some(SymKind::ThreadLocal(d)) if d == t), "it links to T's place: {:?}", u.syms.kind(linked.id));
        drop(cache);
        std::fs::remove_dir_all(dir).unwrap();
    }

    impl Cache {
        fn pending_manifest_payload(&self, root: u32) -> Option<&[u8]> {
            let key = self.manifest_key(root)?;
            let (_, entry) = self.pending.iter().rev().find(|(_, e)| e.kind == KIND_MANIFEST && e.key == key)?;
            Some(&entry.payload)
        }
    }

    fn image_test_start<'a>(dir: &std::path::Path, units: &'a mut Vec<Box<Unit>>) -> (&'a mut Unit, u32) {
        let mut session = crate::Session::default();
        session.options.tier1 = false;
        session.options.tyck_ahead = false;
        let session = std::sync::Arc::new(session);
        let mut prog = crate::program::Program::new(&session);
        let cfg = crate::cfg::CfgSet::host(&session, &[]);
        let dep = prog.load_crate("unchanged", dir.join("unchanged.rs").to_str().unwrap(), 2021, cfg.clone(), vec![]).unwrap();
        let deps = vec![(prog.syms.intern("unchanged"), dep)];
        let app = prog.load_crate("app", dir.join("app.rs").to_str().unwrap(), 2021, cfg, deps).unwrap();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        // Dropping any Unit stops key queries for every later start in the process.
        units.push(Unit::new(prog, tcx, 0));
        (units.last_mut().unwrap(), app)
    }

    fn image_test_slot(u: &Unit, name: &str) -> u32 {
        let def = (0..u.prog.defs.len() as u32).map(DefId).find(|&d| u.prog.name(d) == name).unwrap();
        u.fn_id(FnKey::Inst(def, vec![]))
    }

    fn image_test_record(dir: &std::path::Path, u: &Unit, app: u32, order: &[u32]) {
        let mut cache = open_test_cache(u, &dir.join("cache"));
        for &id in order {
            cache.record(u, id, &[0xc3], &[], &[]);
        }
        assert!(cache.record_manifest(u, app, order, order.len(), &|| false));
        assert_eq!(cache.image_built.as_ref().map(|b| b.1), Some(order.len()));
        cache.flush().unwrap();
    }

    fn image_test_prelink(dir: &std::path::Path, u: &mut Unit, app: u32) -> (Box<CacheCell>, Vec<u32>) {
        let mut cache = open_test_cache(u, &dir.join("cache"));
        cache.load_manifest(app);
        u.cache = Some(Box::new(CacheCell::new(cache)));
        let mut order = Vec::new();
        let placed = unsafe { prelink_unit(u, &mut |u, slots| {
            for s in slots {
                u.fns[s.id as usize].compiled = true;
                order.push(s.id);
            }
        }) };
        assert_eq!(placed, order.len());
        (u.cache.take().unwrap(), order)
    }

    #[test]
    fn rekeyed_startup_image_refreshes_and_next_start_rekeys_zero() {
        isolated_test!(rekeyed_startup_image_refreshes_and_next_start_rekeys_zero);
        let _unit = CACHE_UNIT.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("relax-image-rekey-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let source = "#![no_std]\nextern crate unchanged;\npub fn app_fn() -> u32 { unchanged::stable_fn() + 1 }\npub fn edited_fn() -> u32 { 10 }\n";
        std::fs::write(dir.join("unchanged.rs"), "#![no_std]\npub fn stable_fn() -> u32 { 1 }\n").unwrap();
        std::fs::write(dir.join("app.rs"), source).unwrap();
        let mut units = Vec::new();
        let (u, app) = image_test_start(&dir, &mut units);
        let order = ["stable_fn", "app_fn", "edited_fn"].map(|name| image_test_slot(u, name));
        image_test_record(&dir, u, app, &order);

        let commented = format!("{source}\n// trailing comment\n");
        std::fs::write(dir.join("app.rs"), &commented).unwrap();
        let (u, app) = image_test_start(&dir, &mut units);
        let (mut cache, order) = image_test_prelink(&dir, u, app);
        assert_eq!(order.len(), 3);
        assert_eq!(cache.stats.prelink_rekeyed, 2, "both app slots re-key after the comment edit");
        assert_eq!(cache.image_rekeyed, 2);
        assert!(cache.image_needs_refresh());
        cache.manifest_done = true;
        cache.manifest_len = order.len();
        assert!(cache.image_refresh_due(), "a completed mid-run manifest must refresh");
        assert!(cache.record_manifest(u, app, &order, order.len(), &|| false));
        cache.flush().unwrap();
        assert_eq!(cache.image_built.as_ref().map(|b| b.1), Some(3));
        assert!(!cache.image_refresh_due());
        assert!(!cache.image_needs_refresh());
        assert!(cache.linked_crates.is_empty());
        drop(cache);

        let (u, app) = image_test_start(&dir, &mut units);
        let (cache, order) = image_test_prelink(&dir, u, app);
        assert_eq!(order.len(), 3);
        assert_eq!(cache.stats.prelink_rekeyed, 0, "the next start uses the refreshed fingerprints");
        assert_eq!(cache.stats.prelink_changed, 0);
        assert!(!cache.image_needs_refresh());
        drop(cache);

        std::fs::write(dir.join("app.rs"), commented.replace("{ 10 }", "{ 20 }")).unwrap();
        let (u, app) = image_test_start(&dir, &mut units);
        let (mut cache, mut order) = image_test_prelink(&dir, u, app);
        assert_eq!(order.len(), 2);
        assert_eq!(cache.stats.prelink_rekeyed, 1);
        assert_eq!(cache.stats.prelink_changed, 1);
        let edited = image_test_slot(u, "edited_fn");
        assert!(!u.fns[edited as usize].compiled, "the previous body stayed lazy");
        cache.record(u, edited, &[0x90, 0xc3], &[], &[]);
        u.fns[edited as usize].compiled = true;
        order.push(edited);
        assert!(cache.record_manifest(u, app, &order, order.len(), &|| false));
        cache.flush().unwrap();
        drop(cache);

        let (u, app) = image_test_start(&dir, &mut units);
        let (mut cache, order) = image_test_prelink(&dir, u, app);
        assert_eq!(order.len(), 3);
        assert_eq!(cache.stats.prelink_rekeyed, 0);
        assert_eq!(cache.stats.prelink_changed, 0);
        let edited = image_test_slot(u, "edited_fn");
        let key = cache.slot_key(u, edited).expect("the edited body's key");
        assert_eq!(cache.linked_key.get(&edited), Some(&key));
        drop(cache);
        drop(units);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Cold image with 40 dependency slots and two app slots, then a comment edit to the app.
    fn exit_image_fixture(units: &mut Vec<Box<Unit>>) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("relax-image-exit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut dep = String::from("#![no_std]\n");
        for i in 0..40 { dep.push_str(&format!("pub fn f{i}() -> u32 {{ {i} }}\n")); }
        let app_src = "#![no_std]\nextern crate unchanged;\npub fn a0() -> u32 { 0 }\npub fn a1() -> u32 { 1 }\n";
        std::fs::write(dir.join("unchanged.rs"), dep).unwrap();
        std::fs::write(dir.join("app.rs"), app_src).unwrap();
        let (u, app) = image_test_start(&dir, units);
        let mut order: Vec<_> = (0..40).map(|i| image_test_slot(u, &format!("f{i}"))).collect();
        order.extend(["a0", "a1"].map(|name| image_test_slot(u, name)));
        image_test_record(&dir, u, app, &order);
        std::fs::write(dir.join("app.rs"), format!("{app_src}\n// trailing comment\n")).unwrap();
        dir
    }

    #[test]
    fn rekeyed_startup_image_refreshes_at_exit_keeping_unchanged_slots() {
        isolated_test!(rekeyed_startup_image_refreshes_at_exit_keeping_unchanged_slots);
        let _unit = CACHE_UNIT.lock().unwrap_or_else(|e| e.into_inner());
        let mut units = Vec::new();
        let dir = exit_image_fixture(&mut units);
        let (u, app) = image_test_start(&dir, &mut units);
        let (mut cache, order) = image_test_prelink(&dir, u, app);
        assert_eq!(order.len(), 42);
        assert_eq!(cache.stats.prelink_rekeyed, 2);
        assert!(cache.slot_keys.len() < 40);
        assert_eq!(cache.linked_crates.len(), 40);
        crate::preempt::stop_all();
        assert!(cache.record_manifest(u, app, &order, order.len(), &|| false));
        cache.flush().unwrap();
        assert_eq!(cache.image_built.as_ref().map(|b| b.1), Some(42));
        assert!(cache.linked_crates.is_empty());
        drop(cache);

        let (u, app) = image_test_start(&dir, &mut units);
        let (cache, order) = image_test_prelink(&dir, u, app);
        assert_eq!(order.len(), 42);
        assert_eq!(cache.stats.prelink_rekeyed, 0);
        assert_eq!(cache.stats.prelink_changed, 0);
        assert!(cache.manifest_key_crates.is_none(), "the manifest carries the edited sources' fingerprint");
        drop(cache);

        let path = dir.join("unchanged.rs");
        let dep = std::fs::read_to_string(&path).unwrap();
        std::fs::write(path, format!("{dep}\n// dependency edit\n")).unwrap();
        let (u, app) = image_test_start(&dir, &mut units);
        let (cache, order) = image_test_prelink(&dir, u, app);
        assert!(cache.has_startup_image());
        assert!(cache.startup_manifest_valid());
        assert_eq!(order.len(), 0, "every slot depends on the edited crate and re-keying is stopped");
        assert_eq!(cache.stats.prelink_changed, 42);
        assert_eq!(cache.stats.prelink_failed, 0);
        drop(cache);
        drop(units);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rekeyed_startup_image_refreshes_once_across_concurrent_exits() {
        isolated_test!(rekeyed_startup_image_refreshes_once_across_concurrent_exits);
        let _unit = CACHE_UNIT.lock().unwrap_or_else(|e| e.into_inner());
        let mut units = Vec::new();
        let dir = exit_image_fixture(&mut units);
        let mut start = || {
            let (u, app) = image_test_start(&dir, &mut units);
            let (cache, order) = image_test_prelink(&dir, u, app);
            assert_eq!(order.len(), 42);
            assert_eq!(cache.stats.prelink_rekeyed, 2);
            (cache, app, order)
        };
        let (mut a, app_a, order_a) = start();
        let (mut b, app_b, order_b) = start();
        let (mut c, app_c, order_c) = start();
        crate::preempt::stop_all();
        assert!(a.record_manifest(&units[1], app_a, &order_a, order_a.len(), &|| false));
        assert_eq!(a.image_built.as_ref().map(|b| b.1), Some(42));
        assert!(a.refresh_claim.is_some());
        let skip = |cache: &mut Cache, u: &Unit, app, order: &[u32]| {
            assert!(cache.record_manifest(u, app, order, order.len(), &|| false));
            assert_eq!(cache.image_reads.load(std::sync::atomic::Ordering::Relaxed), 0);
            assert!(cache.image_built.is_none());
            assert!(cache.pending_manifest_payload(app).is_none());
        };
        skip(&mut b, &units[2], app_b, &order_b);
        a.flush().unwrap();
        assert!(a.refresh_claim.is_none());
        skip(&mut c, &units[3], app_c, &order_c);
        drop((a, b, c));
        drop(units);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Minimal `Cache` for claim/spill tests: no `Unit`, no `Program`, no thread pools,
    /// so the test needs neither `isolated_test!` nor `CACHE_UNIT`.
    fn claim_test_cache(cache_dir: &std::path::Path, store_path: &std::path::Path, fp: u128, manifest_store_gen: u64) -> Cache {
        Cache {
            verbose: false,
            mode: Mode::On,
            dir: cache_dir.to_path_buf(),
            stores: Vec::new(),
            has_stored_code: false,
            warm_code_boot: false,
            warm_ahead_boot: false,
            crate_path: Vec::new(),
            stale: Vec::new(),
            depth: vec![0],
            key_crate: HashMap::new(),
            cur_crate: 0,
            index: KeyMap::default(),
            mapped_index: None,
            fps: vec![fp],
            crate_names: vec!["app".to_string()],
            crate_closure: vec![vec![1]],
            anchors_key: 0,
            sealed: vec![false],
            sealed_key: 0,
            sealed_keys: HashSet::new(),
            machine_dirs: Vec::new(),
            shared: None,
            shared_path: vec![None],
            shared_stale: vec![false],
            shared_keys: HashSet::new(),
            checkout_text: CheckoutText::default(),
            cur_sealed: false,
            cur_shared: false,
            iface: Vec::new(),
            boot_iface: Vec::new(),
            iface_plain: Vec::new(),
            view: vec![1],
            late: vec![0],
            late_view: vec![0],
            late_memo: HashMap::new(),
            deps: None,
            bound: Vec::new(),
            keys_moved: 0,
            keys_moved_crates: Vec::new(),
            layout_edited: Vec::new(),
            name_memo: HashMap::new(),
            body_names: HashMap::new(),
            digests: Vec::new(),
            def_bodies: HashMap::new(),
            seen_body_keys: HashMap::new(),
            seen_bodies: None,
            seen_of: HashMap::new(),
            code_path: vec![store_path.to_path_buf()],
            code_stale: vec![false],
            cert_rejected: HashSet::new(),
            verdict_rejected: HashSet::new(),
            slot_crates: HashMap::new(),
            const_stale: HashSet::new(),
            const_live: HashSet::new(),
            const_body_keys: HashMap::new(),
            front_stores_of: Vec::new(),
            front_stores_n: 0,
            enc_defs: None,
            enc_closure_items: None,
            crate_by_ident: HashMap::new(),
            crate_ident: Vec::new(),
            cfg: 1,
            pending: Vec::new(),
            pending_bytes: 0,
            pending_keys: HashSet::new(),
            recording_pending: false,
            front_reserved: HashSet::new(),
            front_files: Vec::new(),
            foreign_canon: None,
            def_maps: HashMap::new(),
            crate_defs: Vec::new(),
            crate_defs_scan: None,
            def_map_partial: None,
            def_maps_appended: Vec::new(),
            crate_defs_n: 0,
            module_defs_n: 0,
            def_keys: HashMap::new(),
            mapped_definitions: None,
            collected_boot: None,
            collected_boot_types: None,
            collected_committed: false,
            file_ids: HashMap::new(),
            file_ids_n: 0,
            file_hash: HashMap::new(),
            file_idents: Vec::new(),
            data_addr: HashMap::new(),
            const_copy: HashMap::new(),
            data_key: HashMap::new(),
            data_crates: HashMap::new(),
            data_why: HashMap::new(),
            linked: HashSet::new(),
            missed: HashSet::new(),
            linking: HashSet::new(),
            linking_data: HashSet::new(),
            manifest: Vec::new(),
            manifest_present: 0,
            manifest_missing: 0,
            manifest_uncached: 0,
            manifest_keys: HashMap::new(),
            manifest_key_crates: None,
            manifest_old_keys: Vec::new(),
            manifest_present_cached: 0,
            image: None,
            image_ids: None,
            image_rewrite: false,
            manifest_done: false,
            manifest_len: 0,
            image_slots: 0,
            image_stale: 0,
            image_rekeyed: 0,
            manifest_main: 0,
            written_ids: None,
            image_built: None,
            replaced: Vec::new(),
            loaded_bits: std::sync::OnceLock::new(),
            startup_ids: std::sync::OnceLock::new(),
            image_kept: None,
            image_resume: None,
            image_reads: std::sync::atomic::AtomicUsize::new(0),
            image_starts_over: 0,
            rec_tier: HashMap::new(),
            code_scratch: Vec::new(),
            manifest_root: Some(0),
            manifest_store_gen,
            refresh_claim: None,
            linked_key: HashMap::new(),
            linked_crates: HashMap::new(),
            slot_keys: HashMap::new(),
            key_waits: false,
            ordinal_in_edits: false,
            last_callees: Vec::new(),
            last_tier1: None,
            last_kept: Vec::new(),
            last_digest: None,
            cur_inl: Vec::new(),
            last_o2: false,
            last_provisional: None,
            last_base: false,
            base_linked: HashSet::new(),
            last_standin_o3: false,
            standin_o3_linked: HashSet::new(),
            fnkey_bytes: HashMap::new(),
            pending_verdicts: HashMap::new(),
            slot_by_bytes: Default::default(),
            closure_fps: HashMap::new(),
            ty_written: Vec::new(),
            ty_written_spare: Vec::new(),
            ty_read: Vec::new(),
            ty_read_spare: Vec::new(),
            closure_ords: HashMap::new(),
            stats: CacheStats::default(),
            why_unencodable: HashMap::new(),
            last_why: "",
        }
    }

    #[test]
    fn rekeyed_startup_image_refreshes_keeping_claim_across_spill_during_yield() {
        let dir = std::env::temp_dir().join(format!("relax-refresh-claim-{}-{}", std::process::id(), crate::pack::nonce()));
        let cache_dir = dir.join("cache");
        pack::ensure_private_dir(&cache_dir).unwrap();
        let store_path = cache_dir.join("app-0000000000000000.rcs");
        crate::store::append(&store_path, vec![NewEntry { key: LEDGER_KEY, kind: KIND_LEDGER, payload: Vec::new() }], false).unwrap();
        let gen0 = crate::store::header_generation(&store_path).expect("initial store generation");

        let mut a = claim_test_cache(&cache_dir, &store_path, 0xaaaa, gen0);
        let mut b = claim_test_cache(&cache_dir, &store_path, 0xaaaa, gen0);
        let key = a.manifest_key(0).expect("manifest key");
        let sources_key = a.manifest_sources_key(key);
        let lock_path = cache_dir.join("refresh").join(format!("{key:032x}.lock"));

        // (i) A claims the refresh, re-entry keeps the claim, and sibling B is excluded by the lock.
        assert!(a.claim_rekey_refresh(0, key), "first claimant acquires the refresh lock");
        assert!(a.refresh_claim.as_ref().is_some_and(|(k, _)| *k == sources_key));
        assert!(a.claim_rekey_refresh(0, key), "re-entering with the same manifest key keeps the claim");
        assert!(!b.claim_rekey_refresh(0, key), "sibling skips while claimant holds the lock");
        assert!(b.refresh_claim.is_none());

        // (ii) An ordinary entry and a manifest tail (KIND_MANIFEST under manifest_tail_key)
        // spilled before the refreshed manifest must not take the claim.
        a.record_borrowck(1, StoredVerdict::Clean);
        a.push_pending(0, NewEntry { key: a.manifest_tail_key(key), kind: KIND_MANIFEST, payload: vec![1] });
        let spill = a.spill_take().expect("ordinary + tail entries spill during yield");
        assert!(spill.refresh_claim.is_none(), "non-manifest spill must not take the refresh claim");
        assert!(a.refresh_claim.is_some());
        spill.write().unwrap();
        assert_ne!(crate::store::header_generation(&store_path), Some(gen0), "intervening spill bumped store generation");
        assert!(a.refresh_claim.is_some());

        // (iii) Sibling B still skips after the intervening spill bumps the store generation.
        assert!(!b.claim_rekey_refresh(0, key), "sibling still skips via lock after intervening spill");
        assert!(b.refresh_claim.is_none());

        // (iv) The spill carrying manifest_sources_key(key) takes the claim and keeps excluding B
        // until write() commits manifest_sources_key on disk and drops the lock.
        let mut sources = E::default();
        sources.u128(a.sources_fp());
        a.push_pending(0, NewEntry { key, kind: KIND_MANIFEST, payload: vec![2] });
        a.push_pending(0, NewEntry { key: sources_key, kind: KIND_MANIFEST, payload: sources.0 });
        let manifest_spill = a.spill_take().expect("manifest spill");
        assert!(manifest_spill.refresh_claim.is_some(), "manifest spill must carry the refresh claim");
        assert!(a.refresh_claim.is_none());
        assert!(!b.claim_rekey_refresh(0, key), "sibling stays excluded while manifest spill is unwritten");
        manifest_spill.write().unwrap();

        // (v) After manifest_spill.write(), the OS lock is released, B skips via on-disk
        // manifest_sources_key (not a stuck lock), and a run with newer sources_fp can claim.
        {
            let f = std::fs::File::options().read(true).write(true).open(&lock_path).unwrap();
            assert!(f.try_lock().is_ok(), "manifest spill write must release the lock file");
        }
        assert!(!b.claim_rekey_refresh(0, key), "sibling skips via committed manifest_sources_key");
        assert!(b.refresh_claim.is_none());
        let mut newer = claim_test_cache(&cache_dir, &store_path, 0xbbbb, gen0);
        assert!(newer.claim_rekey_refresh(0, key), "a run with newer sources_fp claims once lock is released");

        // (vi) Claiming a different manifest key drops the previous key's lock first.
        let other_key = key ^ 1;
        assert!(newer.claim_rekey_refresh(0, other_key), "claiming a different key succeeds");
        assert!(newer.refresh_claim.as_ref().is_some_and(|(k, _)| *k == newer.manifest_sources_key(other_key)));
        {
            let f = std::fs::File::options().read(true).write(true).open(&lock_path).unwrap();
            assert!(f.try_lock().is_ok(), "claiming another key releases the previous key's lock");
        }

        drop((a, b, newer));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_image_build_that_gave_way_resumes_where_it_stopped() {
        isolated_test!(an_image_build_that_gave_way_resumes_where_it_stopped);
        use std::cell::Cell;
        use std::sync::atomic::Ordering::Relaxed;
        let _unit = CACHE_UNIT.lock().unwrap_or_else(|e| e.into_inner());
        let mut session = crate::Session::default();
        session.options.tier1 = false; session.options.tyck_ahead = false;
        let session = std::sync::Arc::new(session);
        let dir = std::env::temp_dir().join(format!("relax-manifest-resume-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut source = String::from("#![no_std]\n");
        for i in 0..40 { source.push_str(&format!("pub fn f{i}() -> u32 {{ {i} }}\n")); }
        let path = dir.join("a.rs");
        std::fs::write(&path, source).unwrap();
        let mut prog = crate::program::Program::new(&session);
        let root = prog.load_crate("a", path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let u = Unit::new(prog, tcx, 0);
        let ids: Vec<_> = (0..40).map(|i| {
            let name = format!("f{i}");
            let def = (0..u.prog.defs.len() as u32).map(DefId).find(|&d| u.prog.name(d) == name).unwrap();
            u.fn_id(FnKey::Inst(def, vec![]))
        }).collect();
        // Each symbol queues two objects and adds a thunk to the symbol table. The eighth
        // step falls inside a drain and the sixteenth at the start of a symbol.
        let relocs: Vec<_> = ids.iter().take(6).map(|&id| {
            let entry = u.entry(id);
            let thunk = u.syms.intern(SymKind::Thunk(id), entry);
            let leaf = u.data(&entry.to_le_bytes(), 8, DataKind::Relocs(vec![(0, thunk)]));
            let object = u.data(&leaf.to_le_bytes(), 8, DataKind::Relocs(vec![(0, u.data_sym(leaf))]));
            [RelocAt { at: 0, kind: RelocKind::Pool64, target: Reloc::Sym(u.data_sym(object)) }]
        }).collect();
        let fresh = |name: &str| {
            let mut cache = open_test_cache(&u, &dir.join(name));
            for (i, &id) in ids.iter().enumerate() {
                if let Some(reloc) = relocs.get(i) {
                    cache.record(&u, id, &[0, 0, 0, 0, 0, 0, 0, 0, 0xc3], reloc, &[]);
                } else {
                    cache.record(&u, id, &[0xc3], &[], &[]);
                }
            }
            cache
        };
        let record = |cache: &mut Cache, stop: &dyn Fn() -> bool| {
            let before = cache.image_reads.load(Relaxed);
            let done = cache.record_manifest(&u, root, &ids, ids.len(), stop);
            (done, cache.image_reads.load(Relaxed) - before)
        };
        let calls = Cell::new(0usize);
        let mut reference = fresh("reference");
        let (done, reads) = record(&mut reference, &|| { calls.set(calls.get() + 1); false });
        assert!(done && reads > 0, "the reference must build an image");
        assert_eq!(reference.image_built.as_ref().map(|b| b.1), Some(40), "all slots were placed");
        let payload = reference.pending_manifest_payload(root).expect("the reference manifest");
        let mut repeat = fresh("repeat");
        assert_eq!(record(&mut repeat, &|| false), (true, reads), "one-go reference reads");
        assert_eq!(repeat.pending_manifest_payload(root), Some(payload), "one-go reference bytes");

        for g in 1..=calls.get() {
            let mut cache = fresh(&g.to_string());
            let checked = Cell::new(0usize);
            let (done, first) = record(&mut cache, &|| {
                checked.set(checked.get() + 1);
                checked.get() == g
            });
            assert!(!done, "check {g} must interrupt the first try");
            let (done, second) = record(&mut cache, &|| false);
            assert!(done, "the retry after check {g} must finish");
            assert_eq!(cache.pending_manifest_payload(root), Some(payload), "manifest bytes after check {g}");
            assert_eq!(first + second, reads, "image reads across check {g}");
        }
        // A slot replaced between the tries (an O2 build of the last slot, placed last): a build
        // that has not placed it goes on and chooses its entry again; one that placed it would
        // hold older code for 1 of its 40 slots (over 1%) and starts over. Either way the manifest
        // is the one a build in one go makes of the same final state.
        let last = *ids.last().unwrap();
        let o2 = [0x90, 0xc3];
        let mut replaced_ref = fresh("reference-replaced");
        replaced_ref.record_o2(&u, last, &o2, &[], &[]);
        assert!(record(&mut replaced_ref, &|| false).0, "the replaced reference builds");
        let replaced_payload = replaced_ref.pending_manifest_payload(root).expect("the replaced reference manifest").to_vec();
        assert_ne!(&replaced_payload[..], payload, "the O2 code is in the image");
        let (mut resumed, mut restarted) = (0, 0);
        for g in 1..=calls.get() {
            let mut cache = fresh(&format!("replaced-{g}"));
            let checked = Cell::new(0usize);
            let (done, _) = record(&mut cache, &|| {
                checked.set(checked.get() + 1);
                checked.get() == g
            });
            assert!(!done, "check {g} must interrupt the first try (replaced)");
            let placed = cache.image_resume_placed(last);
            cache.record_o2(&u, last, &o2, &[], &[]);
            assert!(record(&mut cache, &|| false).0, "the retry after check {g} and a replacement must finish");
            assert_eq!(cache.pending_manifest_payload(root), Some(&replaced_payload[..]), "manifest bytes after check {g} and a replacement");
            match placed {
                Some(true) => { assert_eq!(cache.image_starts_over, 1, "check {g}: the replaced slot was placed: the build starts over"); restarted += 1; }
                Some(false) => { assert_eq!(cache.image_starts_over, 0, "check {g}: the replaced slot was not placed: the build goes on"); resumed += 1; }
                None => {}
            }
        }
        assert!(resumed > 0 && restarted > 0, "both cases ran: {resumed} went on, {restarted} started over");
        // At exit (the preemption stop) a slot's key is its memo, so the image an exit builds
        // holds only the slots its run keyed. One that keyed 2 of the 40 slots its loaded image
        // has makes no keys and no image, and ends as the guard after a build would; an image
        // kept from a try that gave way mid-run, where a key is not always memoised, is no such
        // bound: it is written though the exit has no key memoised at all.
        // (its 40 entries recorded, the keys their records made forgotten: a run that linked them)
        let mut few = fresh("exit-few");
        few.slot_keys.clear();
        few.image_slots = ids.len();
        for &id in &ids[..2] {
            assert!(few.slot_key(&u, id).is_some(), "a key made before the exit");
        }
        let mut kept = (1..=calls.get()).find_map(|g| {
            let mut cache = fresh(&format!("exit-kept-{g}"));
            let checked = Cell::new(0usize);
            let (done, _) = record(&mut cache, &|| { checked.set(checked.get() + 1); checked.get() == g });
            (!done && cache.image_kept.as_ref().is_some_and(|k| k.1 as usize == ids.len())).then_some(cache)
        }).expect("a try that gives way after its build keeps its image of all 40 slots");
        kept.slot_keys.clear();
        kept.image_slots = ids.len();
        // (this test's process is this test alone: isolated_test)
        crate::preempt::stop_all();
        let reads = few.image_reads.load(Relaxed);
        assert!(few.record_manifest(&u, root, &ids, ids.len(), &|| false), "the exit's record ends");
        assert_eq!(few.image_reads.load(Relaxed), reads, "an exit that keyed 2 of the loaded image's 40 slots builds no image");
        assert!(few.manifest_done && few.manifest_len == ids.len(), "it is done with the manifest, as the guard leaves it");
        assert!(few.image_kept.is_none() && few.image_resume.is_none(), "it keeps no image and no resume, as the guard leaves them");
        assert!(few.pending_manifest_payload(root).is_none(), "the loaded manifest stays");
        assert!(kept.record_manifest(&u, root, &ids, ids.len(), &|| false), "the exit's record with a kept image ends");
        assert!(kept.image_kept.is_none(), "the kept image was taken");
        assert!(kept.pending_manifest_payload(root).is_some(), "the kept image of 40 slots is written though the exit keyed none");
        drop(kept);
        drop(few);
        drop(replaced_ref);
        drop(repeat);
        drop(reference);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A proc macro's read of cargo's `[env]` (macro_reg::call_krate_env past the crate's own
    /// variables) is a late input of the invoking crate (sip LATE_CONFIG_ENV), present or absent:
    /// the crate's code store is stale when that configuration's value changes, and not when only
    /// the process environment has the variable (a confined macro never sees it). Each run is one
    /// program over the same cache, its macro's read made as a confined expansion makes it.
    #[test]
    fn a_macros_read_of_cargos_env_config_checks_its_crates_store() {
        isolated_test!(a_macros_read_of_cargos_env_config_checks_its_crates_store);
        let _unit = CACHE_UNIT.lock().unwrap_or_else(|e| e.into_inner());
        let mut session = crate::Session::default();
        session.options.tier1 = false; session.options.tyck_ahead = false;
        let session = std::sync::Arc::new(session);
        let dir = std::env::temp_dir().join(format!("relax-config-env-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("s.rs"), "#![no_std] pub fn own() -> u32 { 1 }").unwrap();
        let mut prog = crate::program::Program::new(&session);
        prog.load_crate("s", dir.join("s.rs").to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let mut u = Unit::new(prog, tcx, 0);
        let own = (0..u.prog.defs.len() as u32).map(DefId).find(|&d| u.prog.name(d) == "own").unwrap();
        let id = u.fn_id(FnKey::Inst(own, vec![]));
        const K: &str = "RELAX_CONFIG_ENV_TEST_K";
        // one run with `[env]` K = `config`: whether s::own hit (a miss is recorded)
        let mut run = |config: Option<&str>| -> bool {
            // Safety: no other thread of this test reads or notes late inputs
            unsafe { relax_session::reset_statics() };
            crate::crates::set_config_env(config.map(|v| (K.to_string(), v.to_string())).into_iter().collect());
            let call = crate::macro_reg::with_call_krate("s");
            assert_eq!(crate::macro_reg::call_krate_env(K).as_deref(), config, "the macro reads [env]'s value");
            drop(call);
            let mut cache = open_test_cache(&u, &dir.join("cache"));
            let hit = cache.lookup(&mut u, id).is_some();
            if !hit { cache.record(&u, id, &[0xc3], &[], &[]); }
            cache.flush().unwrap();
            hit
        };
        assert!(!run(Some("one")), "a cold cache");
        assert!(run(Some("one")), "the same [env] value: s's store holds");
        assert!(!run(Some("two")), "another [env] value: s's store is stale");
        assert!(!run(None), "K gone from [env]: stale again (an absent read is noted too)");
        // (this test's process is this test alone: isolated_test)
        std::env::set_var(K, "from the shell");
        assert!(run(None), "the process environment is not an input of a confined macro");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Only a run whose third-party compile-time code is confined (Policy::Sandboxed) has the
    /// shared code stores (shared_code), and it reads and writes them; an Open run, or one with its
    /// own cache dir, has none. Checkouts a (Open), b and c (Sandboxed) of one program over one cargo
    /// home, sealed registry crate dep, whose confined macro read `[env]` K (sip LATE_CONFIG_ENV):
    /// an Open run neither writes nor links shared code, a Sandboxed run writes dep's entries and
    /// another checkout links them (a verify finds them the same: the constant their code names is
    /// keyed by the sealed key on both sides), K is checked by value (a mismatch or K absent neither
    /// uses nor changes the shared store), and K in the process environment is not an input.
    #[test]
    fn only_runs_with_confined_compile_time_code_use_the_shared_stores() {
        isolated_test!(only_runs_with_confined_compile_time_code_use_the_shared_stores);
        use crate::sandbox::Policy;
        let _unit = CACHE_UNIT.lock().unwrap_or_else(|e| e.into_inner());
        let mut session = crate::Session::default();
        session.options.tier1 = false; session.options.tyck_ahead = false;
        let session = std::sync::Arc::new(session);
        let top = std::env::temp_dir().join(format!("relax-confined-shared-{}", std::process::id()));
        let (cargo, std_dir, home) = (top.join("cargo"), top.join("std"), top.join("home/code"));
        let registry = cargo.join("registry/src/index");
        let write = |path: &std::path::Path, text: &str| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write(&registry.join("dep-1.0.0/src/lib.rs"), "#![no_std] pub fn twice(x: u32) -> u32 { x * 2 } pub fn three() -> u32 { 3 }");
        let (a, b, c) = (top.join("a"), top.join("b"), top.join("c"));
        for ws in [&a, &b, &c] {
            write(&ws.join("src/lib.rs"), "#![no_std] pub fn main() -> u32 { dep::twice(1) + dep::three() }");
        }
        let shared = |policy: Policy, own_dir: bool| shared_code(policy, own_dir, || Ok(home.clone()));
        assert!(shared(Policy::Open, false).is_none() && shared(Policy::Sandboxed, false).map(|s| s.dir) == Some(home.clone()) && shared(Policy::Sandboxed, true).is_none(),
            "an Open run and a run with its own cache dir have no shared store");
        // slots dep::twice, dep::three, app::main
        let load = |ws: &std::path::Path| {
            let mut prog = crate::program::Program::new(&session);
            let d = prog.load_crate("dep", registry.join("dep-1.0.0/src/lib.rs").to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
            let deps = vec![(prog.syms.intern("dep"), d)];
            prog.load_crate("app", ws.join("src/lib.rs").to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), deps).unwrap();
            let mut tcx = crate::tcx::Tcx::new();
            tcx.collect(&prog);
            let u = Unit::new(prog, tcx, 0);
            let def = |krate: &str, name: &str| (0..u.prog.defs.len() as u32).map(DefId).find(|&x| u.prog.syms.str(u.prog.crates[u.prog.def(x).krate as usize].name) == krate && u.prog.name(x) == name).unwrap();
            let ids = [("dep", "twice"), ("dep", "three"), ("app", "main")].map(|(k, n)| u.fn_id(FnKey::Inst(def(k, n), vec![])));
            // a constant each slot's code names (a data object: keyed by the sealed key in a shared store)
            let k = u.data(b"a constant", 1, DataKind::Bytes);
            let k = u.data_sym(k);
            (u, ids, k)
        };
        // every unit made before any runs (a unit's drop stops the key queries of later ones)
        let (mut ua, a_ids, a_k) = load(&a);
        let (mut ub, b_ids, b_k) = load(&b);
        let (mut uc, c_ids, c_k) = load(&c);
        const CODE: [u8; 9] = [0, 0, 0, 0, 0, 0, 0, 0, 0xc3];
        let named = |k: Sym| [RelocAt { at: 0, kind: RelocKind::Pool64, target: Reloc::Sym(k) }];
        const K: &str = "RELAX_SHARED_CONFIG_ENV_TEST_K";
        // checkout `ws`'s cache under `policy`, dep's macro having read `[env]` K = `config`
        let open = |u: &Unit, ws: &std::path::Path, policy: Policy, config: Option<&str>| -> Cache {
            // Safety: no other thread of this test reads or notes late inputs
            unsafe { relax_session::reset_statics() };
            // (this test plays both entry points)
            unsafe { relax_base::compile_time::replace_policy_in_test(policy) };
            crate::crates::set_config_env(config.map(|v| (K.to_string(), v.to_string())).into_iter().collect());
            let call = crate::macro_reg::with_call_krate("dep");
            assert_eq!(crate::macro_reg::call_krate_env(K).as_deref(), config, "dep's macro reads [env]'s value");
            drop(call);
            let mut from = OpenFrom::of(u);
            from.anchors = Some(crate::dirs::Anchors::of(&[
                ("run", ws.join("target/relax").to_str().unwrap()), ("cargo", cargo.to_str().unwrap()), ("ws", ws.to_str().unwrap()),
            ], std_dir.to_str().unwrap()));
            from.shared = shared(policy, false);
            let mut cache = Cache::open_from(&from, Mode::ReadOnly, ws.join("target/relax"), None).unwrap();
            cache.mode = Mode::On;
            cache
        };
        // one run: which slots hit (a miss is recorded, its code naming constant `k`) and
        // [recorded, sealed records, shared records, shared hits]
        let run = |u: &mut Unit, ids: &[u32; 3], k: Sym, ws: &std::path::Path, policy: Policy, config: Option<&str>| -> ([bool; 3], [u64; 4]) {
            let mut cache = open(u, ws, policy, config);
            let hit = ids.map(|id| cache.lookup(u, id).is_some());
            for (&id, hit) in ids.iter().zip(hit) {
                if !hit { cache.record(u, id, &CODE, &named(k), &[]); }
            }
            cache.flush().unwrap();
            let st = &cache.stats;
            (hit, [st.recorded, st.sealed_records, st.shared_records, st.shared_hits])
        };
        // the shared stores and their bytes (their builds' live locks aside)
        let stores = || -> Vec<(std::path::PathBuf, Vec<u8>)> {
            let mut v: Vec<_> = std::fs::read_dir(home.join("cache")).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.is_file())
                .map(|p| { let bytes = std::fs::read(&p).unwrap(); (p, bytes) }).collect();
            v.sort();
            v
        };
        let one = Some("one");
        let opened = run(&mut ua, &a_ids, a_k, &a, Policy::Open, one);
        assert!(opened == ([false; 3], [3, 2, 0, 0]) && stores().is_empty(), "an Open run writes nothing shared: {opened:?}");
        let wrote = run(&mut ub, &b_ids, b_k, &b, Policy::Sandboxed, one);
        assert!(wrote == ([false; 3], [3, 2, 2, 0]) && !stores().is_empty(), "a Sandboxed run writes its sealed entries: {wrote:?}");
        assert_eq!(run(&mut ua, &a_ids, a_k, &a, Policy::Open, one), ([true; 3], [0, 0, 0, 0]), "an Open run links nothing shared");
        assert_eq!(run(&mut uc, &c_ids, c_k, &c, Policy::Sandboxed, one), ([true, true, false], [1, 0, 0, 2]), "a second Sandboxed checkout links them");
        // (a verify of them compares in their store's namespace: their constant is keyed alike)
        let mut cache = open(&uc, &c, Policy::Sandboxed, one);
        let verified: Vec<_> = c_ids[..2].iter().map(|&id| (cache.lookup(&mut uc, id).is_some(), cache.verify_entry(&uc, id, &CODE, &named(c_k)))).collect();
        assert_eq!(verified, [(true, Some(true)); 2], "a second Sandboxed checkout links them, and a verify finds them the same");
        drop(cache);
        let before = stores();
        for other in [Some("two"), None] {
            let (hit, st) = run(&mut uc, &c_ids, c_k, &c, Policy::Sandboxed, other);
            assert!(hit[..2] == [false, false] && st[1..] == [2, 0, 0] && stores() == before,
                "an `[env]` value a confined macro read is checked by value; a mismatch neither uses nor changes the shared store ({other:?}: {hit:?} {st:?})");
        }
        assert_eq!(run(&mut ub, &b_ids, b_k, &b, Policy::Sandboxed, one), ([true; 3], [0, 0, 0, 2]),
            "an `[env]` value a confined macro read is checked by value; a mismatch neither uses nor changes the shared store (b with K=one still hits)");
        // (this test's process is this test alone: isolated_test)
        std::env::set_var(K, "from the shell");
        assert_eq!(run(&mut ub, &b_ids, b_k, &b, Policy::Sandboxed, one), ([true; 3], [0, 0, 0, 2]), "the process environment is not an input of a confined macro");
        drop((ua, ub, uc));
        std::fs::remove_dir_all(top).unwrap();
    }

    /// Two checkouts `a` and `b` of one program over one cargo home, each with its own run dir,
    /// opened with their own anchors (OpenFrom::anchors) in the order a, b, b edited, b, a. Which
    /// crates are sealed (no checkout owns their code): a registry package; not one with a build
    /// script's OUT_DIR, nor one depending on it, nor a path dependency, nor a registry package
    /// when the cargo home lies in the checkout. With no shared store nothing is shared: b's first
    /// run hits none of a's code, each sees its own edit, and a's reopen records nothing. Code made
    /// from sealed crates alone whose constant holds the checkout's path (dep::twice here) is never
    /// recorded: its key names no checkout, while a path in std's folder or the registry is the
    /// root's even where the checkout's folder name begins it. Over a shared store (OpenFrom::shared, the same order
    /// again on fresh run dirs) b's first run links the code a made from sealed crates alone and
    /// records none of it; code naming a type of the checkout stays in the checkout's store; later
    /// runs record nothing; a std elsewhere reads none of the shared code; and `a` moved (its run
    /// dir with it) links only the shared code, nothing that holds a path.
    #[test]
    fn two_checkouts_share_only_the_code_of_their_sealed_crates() {
        isolated_test!(two_checkouts_share_only_the_code_of_their_sealed_crates);
        let _unit = CACHE_UNIT.lock().unwrap_or_else(|e| e.into_inner());
        let mut session = crate::Session::default();
        session.options.tier1 = false; session.options.tyck_ahead = false;
        let session = std::sync::Arc::new(session);
        let top = std::env::temp_dir().join(format!("relax-two-checkouts-{}", std::process::id()));
        let (cargo, std_dir) = (top.join("cargo"), top.join("std"));
        let registry = cargo.join("registry/src/index");
        let write = |path: &std::path::Path, text: &str| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write(&registry.join("dep-1.0.0/src/lib.rs"), "#![no_std] pub fn twice() -> u32 { 2 } pub fn same<T>(t: T) -> T { t }");
        write(&registry.join("gen-1.0.0/src/lib.rs"), "#![no_std] pub fn made() -> u32 { 3 }");
        write(&registry.join("above-1.0.0/src/lib.rs"), "#![no_std] pub fn more() -> u32 { gen::made() }");
        crate::crates::set_crate_env("gen", vec![("OUT_DIR".to_string(), top.join("a/target/relax/build/gen-0/out").to_string_lossy().into_owned())]);
        let app = |n: u32| format!("#![no_std] pub struct Local; pub fn main() -> u32 {{ dep::twice(); above::more(); util::local(); {n} }} pub fn keep() -> Local {{ dep::same(Local) }}");
        // a2: where `a` is moved to at the end (the same sources, loaded before any runs)
        let (a, b, a2) = (top.join("a"), top.join("b"), top.join("a2"));
        for ws in [&a, &b, &a2] {
            write(&ws.join("util/src/lib.rs"), "#![no_std] pub fn local() -> u32 { 4 }");
            write(&ws.join("src/lib.rs"), &app(1));
        }
        // (crate, root, dependencies); the slots of each run, and a constant holding the
        // checkout's path that dep::twice's code names (as a macro of the environment makes one)
        let load = |ws: &std::path::Path| {
            let crates: [(&str, std::path::PathBuf, &[&str]); 5] = [
                ("dep", registry.join("dep-1.0.0/src/lib.rs"), &[]),
                ("gen", registry.join("gen-1.0.0/src/lib.rs"), &[]),
                ("above", registry.join("above-1.0.0/src/lib.rs"), &["gen"]),
                ("util", ws.join("util/src/lib.rs"), &[]),
                ("app", ws.join("src/lib.rs"), &["dep", "above", "util"]),
            ];
            let mut prog = crate::program::Program::new(&session);
            let mut index: HashMap<&str, u32> = HashMap::new();
            for (name, path, deps) in crates {
                let deps = deps.iter().map(|d| (prog.syms.intern(d), index[d])).collect();
                index.insert(name, prog.load_crate(name, path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), deps).unwrap());
            }
            let mut tcx = crate::tcx::Tcx::new();
            tcx.collect(&prog);
            let u = Unit::new(prog, tcx, 0);
            let def = |u: &Unit, krate: &str, name: &str| (0..u.prog.defs.len() as u32).map(DefId).find(|&d| u.prog.def(d).krate == index[krate] && u.prog.name(d) == name).unwrap();
            let local = u.tcx.tys.intern(TyKind::Adt(def(&u, "app", "Local"), u.tcx.tys.mk_list(&[]), crate::types::RegionArgsId::EMPTY));
            let u32_ = u.tcx.tys.u32_;
            let keys = [("dep", "twice", None), ("dep", "same", Some(u32_)), ("dep", "same", Some(local)), ("gen", "made", None), ("above", "more", None), ("util", "local", None), ("app", "main", None), ("app", "keep", None)]
                .map(|(krate, name, arg)| FnKey::Inst(def(&u, krate, name), arg.into_iter().collect()));
            let ids = keys.map(|k| u.fn_id(k));
            let path = u.data(ws.join("src/lib.rs").to_str().unwrap().as_bytes(), 1, DataKind::Bytes);
            let path = u.data_sym(path);
            (u, ids, path, index)
        };
        // every unit made before any runs (a unit's drop stops the key queries of later ones)
        let (mut ua, a_ids, a_path, index) = load(&a);
        let (mut ub, b_ids, b_path, _) = load(&b);
        write(&b.join("src/lib.rs"), &app(2));
        let (mut ub2, b2_ids, b2_path, _) = load(&b);
        let (mut ua2, a2_ids, a2_path, _) = load(&a2);
        let anchors = |ws: &std::path::Path, cargo: &std::path::Path, std_dir: &std::path::Path| crate::dirs::Anchors::of(&[
            ("run", ws.join("target/relax").to_str().unwrap()), ("cargo", cargo.to_str().unwrap()), ("ws", ws.to_str().unwrap()),
        ], std_dir.to_str().unwrap());
        // checkout `ws`'s cache in run dir `dir` (relative to it) over shared store folder `shared`
        let open = |u: &Unit, ws: &std::path::Path, dir: &str, shared: Option<&std::path::Path>, std_dir: &std::path::Path| {
            let mut from = OpenFrom::of(u);
            from.anchors = Some(anchors(ws, &cargo, std_dir));
            from.shared = shared.map(|dir| SharedCode { dir: dir.to_path_buf(), stale: Vec::new() });
            let mut cache = Cache::open_from(&from, Mode::ReadOnly, ws.join(dir), None).unwrap();
            cache.mode = Mode::On;
            cache
        };
        // one run of checkout `ws`: which slots hit (a miss is recorded: dep::twice's code names
        // the constant `path`), what it recorded, how much of that was made from sealed crates
        // alone and went to the shared store, what it linked from there, and how much sealed
        // code was not recorded for the path in its data
        let run = |u: &mut Unit, ids: &[u32; 8], path: Sym, ws: &std::path::Path, dir: &str, shared: Option<&std::path::Path>| -> ([bool; 8], [u64; 5]) {
            let mut cache = open(u, ws, dir, shared, &std_dir);
            let hit = ids.map(|id| cache.lookup(u, id).is_some());
            for (i, (&id, hit)) in ids.iter().zip(hit).enumerate() {
                let named = [RelocAt { at: 0, kind: RelocKind::Pool64, target: Reloc::Sym(path) }];
                if !hit { cache.record(u, id, &[0, 0, 0, 0, 0, 0, 0, 0, 0xc3], if i == 0 { &named[..] } else { &[][..] }, &[]); }
            }
            cache.flush().unwrap();
            let st = &cache.stats;
            (hit, [st.recorded, st.sealed_records, st.shared_records, st.shared_hits, st.checkout_text])
        };
        let cold = open(&ua, &a, "target/relax", None, &std_dir);
        let sealed: Vec<(&str, bool)> = ["dep", "gen", "above", "util", "app"].iter().map(|c| (*c, cold.sealed[index[c] as usize])).collect();
        assert_eq!(sealed, [("dep", true), ("gen", false), ("above", false), ("util", false), ("app", false)],
            "sealed: the registry package; not one with OUT_DIR, one depending on it, a path dependency or the workspace");
        assert_eq!(cold.stats.sealed_crates, 1);
        drop(cold);
        let n = ua.prog.crates.len();
        let inside = sealed_crates(&ua.prog, n, &anchors(&top, &cargo, &std_dir), &dep_closures(&ua.prog, n));
        assert!(!inside[index["dep"] as usize], "a cargo home inside the checkout is the checkout's: its packages are not sealed");
        // the spellings of a's folders a data object could hold: each is found, another folder is not;
        // a folder with non-ASCII characters has no reliable list (it seals nothing)
        let text = CheckoutText::of(&anchors(&a, &cargo, &std_dir)).unwrap();
        let at = a.to_str().unwrap();
        let wide = format!("{at}/src/lib.rs").encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<u8>>();
        for spelling in [format!("x{at}/src"), at.to_uppercase(), at.replace('/', "\\"), format!("\\\\?\\{}", at.replace('/', "\\")), resolved_spelling(at), "\0ws\0src".into()] {
            assert!(text.found_in(spelling.as_bytes()), "{spelling:?} is a spelling of a's folder");
        }
        assert!(text.found_in(&wide), "a's folder in UTF-16");
        assert!(!text.found_in(b.to_str().unwrap().as_bytes()) && !text.found_in(cargo.to_str().unwrap().as_bytes()), "b's folder and the cargo home are not a's");
        assert!(CheckoutText::of(&anchors(&top.join("caf\u{e9}"), &cargo, &std_dir)).is_none(), "a non-ASCII folder has no reliable spelling list");
        // a checkout whose folder's name begins a shared root's (`s` beside std at `std`, `c` beside
        // the cargo home `cargo`): a path in the root is the root's; text that continues the
        // checkout's folder past the root, or a path in the checkout, is the checkout's; a std
        // inside the checkout is the checkout's
        let (s, c) = (top.join("s"), top.join("c"));
        let in_std = format!("{}/core/src/lib.rs", std_dir.to_str().unwrap());
        let in_registry = format!("{}/dep-1.0.0/src/lib.rs", registry.to_str().unwrap());
        let s_text = CheckoutText::of(&anchors(&s, &cargo, &std_dir)).unwrap();
        assert!(!s_text.found_in(in_std.as_bytes()) && !s_text.found_in(in_std.to_uppercase().as_bytes()), "a path in std is std's, not checkout s's");
        assert!(s_text.found_in(format!("{}x", s.to_str().unwrap()).as_bytes()), "checkout s's folder with text after it (concat! without a separator) is s's");
        assert!(s_text.found_in(format!("{}/src/lib.rs", s.to_str().unwrap()).as_bytes()), "a path in checkout s is s's");
        let c_text = CheckoutText::of(&anchors(&c, &cargo, &std_dir)).unwrap();
        assert!(!c_text.found_in(in_registry.as_bytes()), "a path in the cargo home's registry is the registry's, not checkout c's");
        assert!(c_text.found_in(format!("{}/config.toml", cargo.to_str().unwrap()).as_bytes()), "the cargo home outside its registry and git folders is no shared root");
        assert!(CheckoutText::of(&anchors(&top, &cargo, &std_dir)).unwrap().found_in(in_std.as_bytes()), "a std inside the checkout is the checkout's");
        let own = "target/relax";
        // (dep::twice holds the path: it misses in every run)
        let rest = [false, true, true, true, true, true, true, true];
        assert_eq!(run(&mut ua, &a_ids, a_path, &a, own, None), ([false; 8], [7, 1, 0, 0, 1]), "a's first run records every slot but dep::twice, dep::same::<u32> from sealed crates alone");
        assert_eq!(run(&mut ub, &b_ids, b_path, &b, own, None), ([false; 8], [7, 1, 0, 0, 1]), "b's first run hits none of a's code (no shared store)");
        let edited = run(&mut ub2, &b2_ids, b2_path, &b, own, None);
        assert_eq!(edited, ([false, true, true, true, true, true, false, true], [1, 0, 0, 0, 1]), "b sees its own edit: main misses and is recorded, the rest hits");
        assert_eq!(run(&mut ub2, &b2_ids, b2_path, &b, own, None), (rest, [0, 0, 0, 0, 1]), "b's edited code hits");
        assert_eq!(run(&mut ua, &a_ids, a_path, &a, own, None), (rest, [0, 0, 0, 0, 1]), "a's reopen hits its own code, b's edit unseen, and records nothing");
        // the same over a shared store, on fresh run dirs
        let (home, fresh) = (top.join("home/code"), "target/relax-shared");
        let home = Some(home.as_path());
        assert_eq!(run(&mut ua, &a_ids, a_path, &a, fresh, home), ([false; 8], [7, 1, 1, 0, 1]), "a's first run shares dep::same::<u32>");
        let first = [false, true, false, false, false, false, false, false];
        assert_eq!(run(&mut ub, &b_ids, b_path, &b, fresh, home), (first, [6, 0, 0, 1, 1]),
            "b's first run links dep::same::<u32> from the shared store and records the rest in its own (dep::same::<Local> names b's type)");
        assert_eq!(run(&mut ub2, &b2_ids, b2_path, &b, fresh, home), ([false, true, true, true, true, true, false, true], [1, 0, 0, 1, 1]), "b sees its own edit over the shared store");
        assert_eq!(run(&mut ub2, &b2_ids, b2_path, &b, fresh, home), (rest, [0, 0, 0, 1, 1]), "b's next run records nothing");
        assert_eq!(run(&mut ua, &a_ids, a_path, &a, fresh, home), (rest, [0, 0, 0, 1, 1]), "a's reopen hits its own code and the shared code, and records nothing");
        // another std's sealed key: its code of sealed crates is keyed anew, the shared store unread
        let mut other = open(&ua, &a, fresh, home, &top.join("std2"));
        let hit = a_ids.map(|id| other.lookup(&mut ua, id).is_some());
        assert_eq!((hit, other.stats.shared_hits), ([false, false, true, true, true, true, true, true], 0), "under another std the sealed slots miss, a's own code hits");
        drop(other);
        // `a` moved to a2, its run dirs with it: the shared code hits; a's own code is keyed by
        // the checkout and misses; nothing that holds a path was recorded to hit. (Copied, not
        // renamed: this process holds its build and pass locks in a's store folders until it
        // exits (store.rs HELD, PASSES), and Windows renames no folder holding an open file.)
        fn copy(from: &std::path::Path, to: &std::path::Path) {
            std::fs::create_dir_all(to).unwrap();
            for e in std::fs::read_dir(from).unwrap() {
                let (e, to) = { let e = e.unwrap(); let to = to.join(e.file_name()); (e, to) };
                if e.file_type().unwrap().is_dir() { copy(&e.path(), &to) } else { std::fs::copy(e.path(), to).unwrap(); }
            }
        }
        std::fs::remove_dir_all(&a2).unwrap();
        copy(&a, &a2);
        assert_eq!(run(&mut ua2, &a2_ids, a2_path, &a2, fresh, home), (first, [6, 0, 0, 1, 1]), "the moved checkout links only the shared code");
        // short of room on its volume, prune evicts the shared store (used by no running pass, nor
        // by a run of this process now): the next run compiles that code again and shares it, a
        // miss and no failure
        let shared_dir = top.join("home/code");
        for e in std::fs::read_dir(shared_dir.join("cache")).unwrap().flatten().filter(|e| e.path().is_file()) {
            std::fs::File::options().write(true).open(e.path()).unwrap().set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600)).unwrap();
        }
        let (before, after) = prune_shared_with(&shared_dir, &HashSet::new(), &HashSet::new(), Some(u64::MAX));
        assert!(before > 0 && after == 0, "prune took the shared store ({before} -> {after} bytes)");
        assert_eq!(run(&mut ua2, &a2_ids, a2_path, &a2, fresh, home), ([false, false, true, true, true, true, true, true], [1, 1, 1, 0, 1]),
            "after the eviction dep::same::<u32> misses, is compiled again and shared again; a2's own code hits");
        drop((ua, ub, ub2, ua2));
        std::fs::remove_dir_all(top).unwrap();
    }

    /// A shared store's ledger is merged with the one on disk under the store's lock (SharedMerge,
    /// store::append_ledgered). The merge alone: a disk entry of a crate this program lacks is kept,
    /// one of a crate it has with another value refuses the batch, and so does an included file
    /// under a checkout (a registry file does not). Then checkouts a and b (DEP_MODE=one) and c
    /// (DEP_MODE=two) over one shared store, dep reading DEP_MODE and a file of its own: b links
    /// a's dep code and dep's borrowck verdict and records none of it; c neither uses nor changes
    /// the store (its dep code and verdict are its own) and a hits after it as before; and a and c
    /// writing in turn after both validated an empty store: c's batch is refused and lands in c's
    /// own store, where c's next run finds it, while a's next run links the shared code.
    #[test]
    fn shared_stores_share_code_whose_late_inputs_agree() {
        isolated_test!(shared_stores_share_code_whose_late_inputs_agree);
        let _unit = CACHE_UNIT.lock().unwrap_or_else(|e| e.into_inner());
        let mut session = crate::Session::default();
        session.options.tier1 = false; session.options.tyck_ahead = false;
        let session = std::sync::Arc::new(session);
        let top = std::env::temp_dir().join(format!("relax-shared-ledger-{}", std::process::id()));
        let (cargo, std_dir) = (top.join("cargo"), top.join("std"));
        let registry = cargo.join("registry/src/index");
        let write = |path: &std::path::Path, text: &str| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let note = registry.join("dep-1.0.0/src/note.txt");
        write(&registry.join("dep-1.0.0/src/lib.rs"), "#![no_std] pub fn mode() -> &'static str { env!(\"DEP_MODE\") } pub fn note() -> &'static str { include_str!(\"note.txt\") } pub fn twice(x: u32) -> u32 { x * 2 }");
        write(&note, "a note");
        let note = note.to_str().unwrap().to_string();
        let (env, file) = (crate::sip::LATE_ENV, crate::sip::LATE_FILE);
        let (one, two) = (crate::sip::late_hash(Some(b"one")), crate::sip::late_hash(Some(b"two")));

        // the merge alone
        let (dep_id, lacked) = (ident_hex(1), ident_hex(7));
        let merge = |run: Vec<(String, u8, String, u128)>, value: u128| SharedMerge {
            run,
            names: [(dep_id.clone(), "dep".to_string())].into_iter().collect(),
            late: [(("dep".to_string(), env, "DEP_MODE".to_string()), value)].into_iter().collect(),
            machine: vec![cargo.to_str().unwrap().to_string(), std_dir.to_str().unwrap().to_string()],
            verbose: false,
        };
        let disk = encode_ledger([(lacked.clone(), env, "S_MODE".to_string(), one), (dep_id.clone(), env, "DEP_MODE".to_string(), one)].iter());
        let merged = merge(vec![(dep_id.clone(), env, "DEP_MODE".to_string(), one), (dep_id.clone(), file, note.clone(), crate::sip::late_hash(Some(b"a note")))], one).merge(Some(&disk));
        let merged = decode_ledger(&merged.expect("equal values merge")).unwrap();
        assert!(merged.iter().any(|e| e.0 == lacked), "a crate this program lacks keeps its ledger entries");
        assert!(merged.iter().any(|e| e.2 == note), "this run's inputs the disk lacks are added (a file of the registry is a shared input)");
        assert!(merge(vec![(dep_id.clone(), env, "DEP_MODE".to_string(), two)], two).merge(Some(&disk)).is_none(), "another value of an input on disk refuses the batch");
        let inside = top.join("a/data.txt").to_str().unwrap().to_string();
        assert!(merge(vec![(dep_id.clone(), file, inside, one)], one).merge(None).is_none(), "an included file under a checkout refuses the batch");

        // three checkouts over one shared store
        let app = "#![no_std] pub fn main() -> u32 { dep::mode(); dep::note(); dep::twice(1) }";
        let (a, b, c) = (top.join("a"), top.join("b"), top.join("c"));
        for ws in [&a, &b, &c] {
            write(&ws.join("src/lib.rs"), app);
        }
        // a process's late inputs as dep's expansion notes them, DEP_MODE = `mode`
        let inputs = |mode: &str| {
            // Safety: no other thread of this test reads or notes late inputs
            unsafe { relax_session::reset_statics() };
            crate::crates::set_crate_env("dep", vec![("DEP_MODE".to_string(), mode.to_string())]);
            crate::sip::note_late_input("dep", env, "DEP_MODE", Some(mode.as_bytes()));
            crate::sip::note_late_input("dep", file, &note, Some(b"a note"));
        };
        let load = |ws: &std::path::Path, mode: &str| {
            inputs(mode);
            let mut prog = crate::program::Program::new(&session);
            let d = prog.load_crate("dep", registry.join("dep-1.0.0/src/lib.rs").to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
            let deps = vec![(prog.syms.intern("dep"), d)];
            prog.load_crate("app", ws.join("src/lib.rs").to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), deps).unwrap();
            let mut tcx = crate::tcx::Tcx::new();
            tcx.collect(&prog);
            let u = Unit::new(prog, tcx, 0);
            let def = |krate: &str, name: &str| (0..u.prog.defs.len() as u32).map(DefId).find(|&x| u.prog.syms.str(u.prog.crates[u.prog.def(x).krate as usize].name) == krate && u.prog.name(x) == name).unwrap();
            let ids = [("dep", "mode"), ("dep", "note"), ("dep", "twice"), ("app", "main")].map(|(k, n)| u.fn_id(FnKey::Inst(def(k, n), vec![])));
            (u, ids)
        };
        // every unit made before any runs (a unit's drop stops the key queries of later ones)
        let (mut ua, a_ids) = load(&a, "one");
        let (mut ub, b_ids) = load(&b, "one");
        let (mut uc, c_ids) = load(&c, "two");
        let open = |u: &Unit, ws: &std::path::Path, dir: &str, shared: &std::path::Path| {
            let mut from = OpenFrom::of(u);
            from.anchors = Some(crate::dirs::Anchors::of(&[
                ("run", ws.join(dir).to_str().unwrap()), ("cargo", cargo.to_str().unwrap()), ("ws", ws.to_str().unwrap()),
            ], std_dir.to_str().unwrap()));
            from.shared = Some(SharedCode { dir: shared.to_path_buf(), stale: Vec::new() });
            let mut cache = Cache::open_from(&from, Mode::ReadOnly, ws.join(dir), None).unwrap();
            cache.mode = Mode::On;
            cache
        };
        // the slots' lookups (a miss is recorded) and dep::twice's borrowck verdict (found, or recorded)
        let fill = |cache: &mut Cache, u: &mut Unit, ids: &[u32; 4]| -> ([bool; 4], bool) {
            let hit = ids.map(|id| cache.lookup(u, id).is_some());
            for (&id, hit) in ids.iter().zip(hit) {
                if !hit { cache.record(u, id, &[0xc3], &[], &[]); }
            }
            let vk = cache.borrowck_key(u, ids[2]).unwrap();
            let verdict = cache.borrowck_stored(vk).is_some();
            if !verdict { cache.record_borrowck(vk, StoredVerdict::Clean); }
            (hit, verdict)
        };
        // one run: hits, verdict found, [shared records, shared hits, kept out]
        let run = |u: &mut Unit, ids: &[u32; 4], ws: &std::path::Path, mode: &str, dir: &str, shared: &std::path::Path| {
            inputs(mode);
            let mut cache = open(u, ws, dir, shared);
            let (hit, verdict) = fill(&mut cache, u, ids);
            cache.flush().unwrap();
            let st = &cache.stats;
            (hit, verdict, [st.shared_records, st.shared_hits, st.shared_kept_out])
        };
        let home = top.join("home/code");
        let own = "target/relax";
        assert_eq!(run(&mut ua, &a_ids, &a, "one", own, &home), ([false; 4], false, [3, 0, 0]), "a's first run shares dep's three fns");
        assert_eq!(run(&mut ub, &b_ids, &b, "one", own, &home), ([true, true, true, false], true, [0, 3, 0]), "b links dep's code and verdict from the shared store and records none of it");
        assert_eq!(run(&mut uc, &c_ids, &c, "two", own, &home), ([false; 4], false, [0, 0, 0]), "c, with another DEP_MODE, neither reads the shared store nor writes it");
        assert_eq!(run(&mut ua, &a_ids, &a, "one", own, &home), ([true; 4], true, [0, 3, 0]), "a hits the shared code after c as before");
        // a and c both open an empty shared store, then write in turn
        let (home2, fresh) = (top.join("home2/code"), "target/relax-turns");
        inputs("one");
        let mut ca = open(&ua, &a, fresh, &home2);
        fill(&mut ca, &mut ua, &a_ids);
        inputs("two");
        let mut cc = open(&uc, &c, fresh, &home2);
        fill(&mut cc, &mut uc, &c_ids);
        inputs("one");
        ca.flush().unwrap();
        inputs("two");
        cc.flush().unwrap();
        assert_eq!((ca.stats.shared_records, ca.stats.shared_kept_out, cc.stats.shared_kept_out), (3, 0, 3), "the second writer, with another DEP_MODE, is refused: its dep code goes to its own store");
        drop((ca, cc));
        assert_eq!(run(&mut ua, &a_ids, &a, "one", fresh, &home2), ([true; 4], true, [0, 3, 0]), "a links the shared code the first writer left");
        assert_eq!(run(&mut uc, &c_ids, &c, "two", fresh, &home2), ([true; 4], true, [0, 0, 0]), "c finds its refused batch in its own store");
        drop((ua, ub, uc));
        std::fs::remove_dir_all(top).unwrap();
    }

    /// A warm start: a key names a coroutine's type, and the body that defines the coroutine is
    /// never type-checked (its code is cached). The decoded type is a coroutine all the same: the
    /// key says so (enc_ty 29 or 30), where Tcx::coroutines was filled by that type check alone and an
    /// instance over the type failed to normalize (`<F as Future>::Output`: no solution).
    #[test]
    fn coroutine_type_key_marks_its_coroutine() {
        isolated_test!(coroutine_type_key_marks_its_coroutine);
        use crate::types::{ClosureArgs, FnHeader, List, RegionArgsId};
        let _unit = CACHE_UNIT.lock().unwrap_or_else(|e| e.into_inner());
        let mut session = crate::Session::default();
        session.options.tier1 = false; session.options.tyck_ahead = false;
        let session = std::sync::Arc::new(session);
        let root = std::env::temp_dir().join(format!("relax-coroutine-key-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("lib.rs");
        std::fs::write(&source, "#![no_std] fn method<T>() {} fn owner() { let _ = || 1u32; let _ = async { 2u32 }; }").unwrap();
        let mut prog = crate::program::Program::new(&session);
        prog.load_crate("coroutine_key", source.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
        let mut tcx = crate::tcx::Tcx::new(); tcx.collect(&prog);
        let mut u = Unit::new(prog, tcx, 0);
        let named = |name| u.prog.defs.iter().enumerate().find_map(|(i, _)| (u.prog.name(DefId(i as u32)) == name).then_some(DefId(i as u32))).unwrap();
        let (method, owner) = (named("method"), named("owner"));
        let file = u.prog.def(owner).file;
        let exprs = crate::program::closure_exprs(&u.prog, owner);
        assert_eq!(exprs.len(), 2, "the closure, then the async block");
        // the two types as the type check of `owner` makes them, the async block's marked a coroutine
        let closure_ty = |tcx: &crate::tcx::Tcx, expr: u32| {
            let tys = &tcx.tys;
            let sig = tys.intern(TyKind::FnPtr(List::EMPTY, tys.u32_, FnHeader::RUST, 0));
            let parent = tys.intern(TyKind::FnDef(owner, List::EMPTY, RegionArgsId::EMPTY));
            tys.intern(TyKind::Closure(file, expr, ClosureArgs {
                parent_args: parent, closure_kind_ty: tys.prim(crate::program::Prim::I8), closure_sig_as_fn_ptr_ty: sig, tupled_upvars_ty: tys.unit,
            }))
        };
        u.tcx.coroutines.insert((file, exprs[1]), ());
        let mut cache = open_test_cache(&u, &root.join("cache"));
        let mut keys = Vec::new();
        for expr in &exprs {
            let ty = closure_ty(&u.tcx, *expr);
            let mut e = E::default();
            assert!(cache.enc_fnkey(&u, &FnKey::Inst(method, vec![ty]), &mut e, &mut vec![], 0).is_some());
            keys.push(e.0);
        }
        assert_ne!(keys[0][..], keys[1][..]);
        // the next run: declarations collected, no body checked
        let mut fresh = crate::tcx::Tcx::new(); fresh.collect(&u.prog);
        u.tcx = fresh;
        assert!(!u.tcx.coroutines.contains(&(file, exprs[1])));
        let env = crate::tcx::TypingEnv::fully_monomorphized(&u.prog);
        for (bytes, coroutine) in keys.iter().zip([false, true]) {
            let mut d = D { b: bytes, p: 0 };
            let key = unsafe { Linker::new(&mut cache).dec_fnkey(&mut u, &mut d, 0) }.unwrap();
            assert_eq!(d.p, bytes.len());
            let FnKey::Inst(_, args) = &key else { panic!("an instance key") };
            assert_eq!(args[..], [closure_ty(&u.tcx, exprs[coroutine as usize])]);
            assert_eq!(u.tcx.is_coroutine(args[0]), coroutine, "a decoded {} type", if coroutine { "coroutine's" } else { "closure's" });
            // a query that asks (Tcx::needs_drop: a coroutine always has its state to drop)
            assert_eq!(u.tcx.needs_drop(&u.prog, env, args[0]), coroutine);
            // the image's skip walks the bytes the encoder wrote, and this run writes the same key
            let mut skipped = D { b: bytes, p: 0 };
            assert!(image::skip_fnkey(&mut skipped, 0, &mut image::no_atoms).is_some() && skipped.p == bytes.len(), "skip_fnkey stopped at {} of {}", skipped.p, bytes.len());
            let mut again = E::default();
            assert!(cache.enc_fnkey(&u, &key, &mut again, &mut vec![], 0).is_some());
            assert_eq!(*bytes, again.0);
        }
        drop(cache);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn round27_cached_native_const_array_pointer_words() {
        isolated_test!(round27_cached_native_const_array_pointer_words);
        let _unit = CACHE_UNIT.lock().unwrap_or_else(|e| e.into_inner());
        let mut session = crate::Session::default();
        session.options.tier1 = false; session.options.tyck_ahead = false;
        let session = std::sync::Arc::new(session);
        let root = std::env::temp_dir().join(format!("relax-array-pointers-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("lib.rs");
        std::fs::write(&source, "#![no_std] const N: usize = 2; fn array() -> [*const u8; N] { loop {} }").unwrap();
        let mut prog = crate::program::Program::new(&session);
        prog.load_crate("array_pointers", source.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
        let def = DefId(prog.defs.iter().position(|d| prog.syms.str(d.name) == "array").unwrap() as u32);
        let mut tcx = crate::tcx::Tcx::new(); tcx.collect(&prog);
        let u = Unit::new(prog, tcx, 0);
        let ty = u.tcx.fn_sig(&u.prog, def).unwrap().ret;
        let TyKind::Array(_, n) = u.tcx.tys.kind(ty) else { panic!("array return type") };
        assert!(n.try_to_target_usize(&u.tcx.tys).is_none(), "fixture must retain the declared alias");
        let target = u.data(b"target", 1, DataKind::Bytes);
        let sym = u.data_sym(target);
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&target.to_ne_bytes());
        bytes.extend_from_slice(&target.to_ne_bytes());
        let address = u.data(&bytes, 8, DataKind::Typed(ty));
        let Some(SymKind::Data(index)) = u.syms.kind(u.data_sym(address).id) else { panic!("data symbol") };
        assert_eq!(crate::syms::obj_pointer_words(&u, index), Some(vec![(0, sym), (8, sym)]));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn round27_bound_regions_cache_roundtrip_and_reuse() {
        isolated_test!(round27_bound_regions_cache_roundtrip_and_reuse);
        use crate::types::{RegionId, RegionKind, BoundVar, FnHeader, ClosureArgs};
        let _unit = CACHE_UNIT.lock().unwrap_or_else(|e| e.into_inner());
        let mut session = crate::Session::default();
        session.options.tier1 = false; session.options.tyck_ahead = false;
        let session = std::sync::Arc::new(session);
        let root = std::env::temp_dir().join(format!("relax-bound-cache-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("lib.rs");
        std::fs::write(&source, "#![no_std] fn method<T>() {} fn owner() { let _ = || 1; } struct Borrowed<'a>(&'a u32); type Alias<'a> = Borrowed<'a>; trait View<'a> { type Output; } trait Fn<Args> { type FnOutput; }").unwrap();
        let mut prog = crate::program::Program::new(&session);
        prog.load_crate("bound_keys", source.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
        let mut tcx = crate::tcx::Tcx::new(); tcx.collect(&prog);
        let mut u = Unit::new(prog, tcx, 0);
        let named = |name| u.prog.defs.iter().enumerate().find_map(|(i, _)| (u.prog.name(DefId(i as u32)) == name).then_some(DefId(i as u32))).unwrap();
        let method = named("method");
        let tys = &u.tcx.tys;
        let bound = tys.intern_region(RegionKind::ReBound(0, BoundVar(0)));
        let outer = tys.intern_region(RegionKind::ReBound(1, BoundVar(1)));
        let reference = tys.intern(TyKind::Ref(false, tys.u32_, bound));
        let erased = tys.intern(TyKind::Ref(false, tys.u32_, RegionId::ERASED));
        let static_ref = tys.intern(TyKind::Ref(false, tys.u32_, tys.intern_region(RegionKind::ReStatic)));
        let hr = tys.intern(TyKind::FnPtr(tys.mk_list(&[reference]), tys.unit, FnHeader::RUST, 1));
        let plain = tys.intern(TyKind::FnPtr(tys.mk_list(&[erased]), tys.unit, FnHeader::RUST, 0));
        let static_fn = tys.intern(TyKind::FnPtr(tys.mk_list(&[static_ref]), tys.unit, FnHeader::RUST, 0));
        assert_eq!(tys.erase_regions(static_fn), plain);
        // Source fn(&u32) has the same late-bound region as for<'a> fn(&'a u32).
        // An already-erased, unbound signature is instead `plain`.
        let vacuous = tys.intern(TyKind::FnPtr(tys.mk_list(&[erased]), tys.unit, FnHeader::RUST, 1));
        let outer_ref = tys.intern(TyKind::Ref(false, tys.u32_, outer));
        let inner = tys.intern(TyKind::FnPtr(tys.mk_list(&[reference, outer_ref]), outer_ref, FnHeader::RUST, 1));
        let nested = tys.intern(TyKind::FnPtr(tys.mk_list(&[]), inner, FnHeader::RUST, 2));
        let regions = tys.intern_region_args(&[bound]);
        let object = tys.intern(TyKind::Dyn(named("View"), tys.mk_list(&[reference]), tys.mk_list(&[(named("Output"), outer_ref, 1)]), regions, outer, 1, crate::types::List::EMPTY));
        let fn_object = tys.intern(TyKind::Dyn(named("Fn"), tys.mk_list(&[tys.intern(TyKind::Tuple(tys.mk_list(&[reference])))]), tys.mk_list(&[(named("FnOutput"), tys.unit, 0)]), crate::types::RegionArgsId::EMPTY, RegionId::ERASED, 1, crate::types::List::EMPTY));
        let owner = named("owner");
        let closure = tys.intern(TyKind::Closure(u.prog.def(owner).file, crate::program::closure_exprs(&u.prog, owner)[0], ClosureArgs {
            parent_args: tys.unit, closure_kind_ty: tys.u8_, closure_sig_as_fn_ptr_ty: hr, tupled_upvars_ty: tys.unit,
        }));
        let borrowed = tys.intern(TyKind::Adt(named("Borrowed"), tys.mk_list(&[]), regions));
        let fndef = tys.intern(TyKind::FnDef(method, tys.mk_list(&[hr]), regions));
        let alias = tys.intern(TyKind::Alias(crate::consts::IsRigid::No, AliasTy { kind: AliasTyKind::Free { def_id: named("Alias") }, args: tys.mk_list(&[]), regions }));
        let ct = tys.intern_const(crate::consts::ConstKind::Alias(crate::consts::IsRigid::No, crate::consts::AliasConst {
            kind: crate::consts::AliasConstKind::Anon { def_id: method }, args: vec![crate::consts::GenericArg::Lifetime(outer)].into(),
        }));
        let constant = tys.intern(TyKind::Const(ct));
        let fixtures = [hr, plain, vacuous, nested, object, fn_object, closure, borrowed, fndef, alias, constant];
        let mut cache = open_test_cache(&u, &root.join("cache"));
        for kind in [RegionKind::ReStatic, RegionKind::ReEarlyParam(0), RegionKind::ReVar(0),
            RegionKind::RePlaceholder { universe: crate::types::UniverseIndex(1), var: BoundVar(0) }, RegionKind::ReError] {
            assert!(cache.enc_region(&u, tys.intern_region(kind), &mut E::default()).is_none());
        }
        assert!(cache.dec_region(&u, &mut D { b: &[2], p: 0 }).is_none());
        let mut encodings = Vec::new();
        let mut slots = Vec::new();
        for ty in fixtures {
            let mut e = E::default();
            assert!(cache.enc_ty(&u, ty, &mut e, &mut vec![], 0).is_some());
            assert!(!encodings.contains(&e.0), "colliding binder keys");
            let mut d = D { b: &e.0, p: 0 };
            assert_eq!(cache.dec_ty(&u, &mut d, 0), Some(ty));
            assert_eq!(d.p, e.0.len());
            for end in 0..e.0.len() {
                assert!(cache.dec_ty(&u, &mut D { b: &e.0[..end], p: 0 }, 0).is_none());
            }
            encodings.push(e.0);
            let id = u.fn_id(FnKey::Inst(method, vec![ty]));
            assert!(cache.lookup(&mut u, id).is_none());
            cache.record(&u, id, &[0xc3], &[], &[]);
            slots.push(id);
        }
        assert_eq!(cache.stats.recorded, fixtures.len() as u64);
        // and the program's item graph (cache/deps.rs), recorded with the first key
        assert_eq!(cache.flush().unwrap(), fixtures.len() + 1);
        drop(cache);
        let mut warm = open_test_cache(&u, &root.join("cache"));
        for id in slots {
            let Some((code, _, _)) = warm.lookup(&mut u, id) else {
                panic!("cold entry must hit after reopening the disk cache");
            };
            assert_eq!(code, [0xc3]);
        }
        assert_eq!(warm.stats.hits, fixtures.len() as u64);
        assert_eq!(warm.stats.link_fail, 0);
        drop(warm);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn native_const_cache_roundtrip() {
        isolated_test!(native_const_cache_roundtrip);
        use relax_types::consts::{Const, ConstKind, ScalarInt, ValTree};
        let mut session = crate::Session::default();
        // These fixtures serialize types without executing code. Unit::drop's
        // tier-1 shutdown retains a process-wide lock until process exit.
        session.options.tier1 = false;
        session.options.tyck_ahead = false;
        let sess = &std::sync::Arc::new(session);
        let _unit = CACHE_UNIT.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!("relax-native-const-cache-{}", std::process::id()));
        let mut u = Unit::new(crate::program::Program::new(sess), crate::tcx::Tcx::new(), 0);
        let mut cache = open_test_cache(&u, &root);
        let tys = &u.tcx.tys;
        let wide_ty = tys.intern(TyKind::Int(crate::program::Prim::U128));
        let wide = Const::new_value(tys, ValTree::from_scalar_int(tys,
            ScalarInt::try_from_uint((1u128 << 127) + 23, 16).unwrap()), wide_ty);
        let byte = Const::new_value(tys, ValTree::from_scalar_int(tys,
            ScalarInt::try_from_uint(17, 1).unwrap()), tys.u8_);
        let aggregate = Const::new_value(tys, ValTree::from_branches(tys, &[wide, byte]),
            tys.intern(TyKind::Tuple(tys.mk_list(&[wide_ty, tys.u8_]))));
        let array = tys.mk_array(tys.u8_, tys.const_usize(u64::MAX));
        let types = [array, tys.intern(TyKind::Const(aggregate))];
        let expected = [crate::stable::type_hash(&u.prog, &u.tcx, array),
            crate::stable::type_hash(&u.prog, &u.tcx, types[1])];
        let mut encodings = Vec::new();
        for ty in types {
            let mut e = E(Vec::new());
            assert!(cache.enc_ty(&u, ty, &mut e, &mut Vec::new(), 0).is_some());
            encodings.push(e.0);
        }
        // Arena indices must not be the persisted representation.
        u.tcx = crate::tcx::Tcx::new();
        for n in 0..19 { u.tcx.tys.const_usize(n); }
        for (i, bytes) in encodings.iter().enumerate() {
            let mut d = D { b: bytes, p: 0 };
            let decoded = cache.dec_ty(&mut u, &mut d, 0).unwrap();
            assert_eq!(d.p, bytes.len());
            assert_eq!(crate::stable::type_hash(&u.prog, &u.tcx, decoded), expected[i]);
            for end in 0..bytes.len() {
                let mut truncated = D { b: &bytes[..end], p: 0 };
                assert!(cache.dec_ty(&mut u, &mut truncated, 0).is_none());
            }
        }
        let error = u.tcx.tys.intern_const(ConstKind::Error);
        assert!(cache.enc_const(&u, error, &mut E(Vec::new()), &mut Vec::new(), 0).is_none());
        drop(cache);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn native_opaque_def_cache_roundtrip() {
        isolated_test!(native_opaque_def_cache_roundtrip);
        let mut session = crate::Session::default();
        // These fixtures serialize types without executing code. Unit::drop's
        // tier-1 shutdown retains a process-wide lock until process exit.
        session.options.tier1 = false;
        session.options.tyck_ahead = false;
        let sess = &std::sync::Arc::new(session);
        let _unit = CACHE_UNIT.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!("relax-opaque-def-cache-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("lib.rs");
        std::fs::write(&source, b"#![no_std] trait Tr {} fn owner() -> (impl Tr, impl Tr) { loop {} }").unwrap();
        let mut prog = crate::program::Program::new(sess);
        prog.load_crate("opaque_defs", source.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(sess, &[]), vec![]).unwrap();
        let mut definitions = Vec::new();
        for (i, d) in prog.defs.iter().enumerate() { if d.kind == DefKind::OpaqueTy { definitions.push(DefId(i as u32)); } }
        assert_eq!(definitions.len(), 2);
        let mut u = Unit::new(prog, crate::tcx::Tcx::new(), 0);
        let mut cache = open_test_cache(&u, &root.join("cache"));
        let mut encodings = Vec::new();
        let mut hashes = Vec::new();
        for def_id in definitions {
            let ty = u.tcx.tys.intern(TyKind::Alias(relax_types::consts::IsRigid::No,
                AliasTy { kind: AliasTyKind::Opaque { def_id }, args: u.tcx.tys.mk_list(&[]), regions: crate::types::RegionArgsId::EMPTY }));
            let hash = crate::stable::type_hash(&u.prog, &u.tcx, ty);
            assert!(!hashes.contains(&hash)); hashes.push(hash);
            let mut e = E(Vec::new());
            assert!(cache.enc_ty(&u, ty, &mut e, &mut vec![], 0).is_some());
            assert!(!encodings.contains(&e.0));
            let mut d = D { b: &e.0, p: 0 };
            assert_eq!(cache.dec_ty(&mut u, &mut d, 0), Some(ty));
            assert_eq!(d.p, e.0.len());
            encodings.push(e.0);
        }
        drop(cache); std::fs::remove_dir_all(root).unwrap();
    }

    fn open_test_cache(u: &Unit, root: &std::path::Path) -> Cache {
        // ReadOnly avoids a pruning thread; tests explicitly enable in-memory recording.
        let mut c = Cache::open_in(u, Mode::ReadOnly, root.to_path_buf()).unwrap();
        c.mode = Mode::On;
        c
    }

    #[test]
    fn a_run_time_crates_definitions_keep_the_definition_maps() {
        isolated_test!(a_run_time_crates_definitions_keep_the_definition_maps);
        let _unit = CACHE_UNIT.lock().unwrap_or_else(|e| e.into_inner());
        let mut session = crate::Session::default();
        session.options.tier1 = false;
        session.options.tyck_ahead = false;
        let sess = &std::sync::Arc::new(session);
        let root = std::env::temp_dir().join(format!("relax-defmaps-{}", std::process::id()));
        pack::ensure_private_dir(&root).unwrap();
        let source = root.join("fixture.rs");
        let module_path = root.join("module.rs");
        let other_path = root.join("other.rs");
        std::fs::write(&source, "pub fn f() {}\nfn main() {}\n").unwrap();
        std::fs::write(&module_path, "pub fn g() {}\n").unwrap();
        // (more definitions than a map's step in tests: its map is built in several steps)
        std::fs::write(&other_path, (0..10).map(|i| format!("pub fn o{i}() {{}}\n")).collect::<String>()).unwrap();
        let mut prog = crate::program::Program::new(sess);
        let fixture = prog.load_crate("fixture", source.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(sess, &[]), Vec::new()).unwrap();
        let other = prog.load_crate("other", other_path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(sess, &[]), Vec::new()).unwrap();
        let f = DefId(prog.defs.iter().position(|d| prog.syms.str(d.name) == "f").unwrap() as u32);
        let o3 = DefId(prog.defs.iter().position(|d| prog.syms.str(d.name) == "o3").unwrap() as u32);
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let mut u = Unit::new(prog, tcx, 0);
        let mut c = open_test_cache(&u, &root);
        let mut e = E::default();
        c.enc_def(&u, f, &mut e, &mut Vec::new());
        let mut other_e = E::default();
        c.enc_def(&u, o3, &mut other_e, &mut Vec::new());
        // the crates' lists are made in steps, and a map built in steps keeps its progress over a
        // stop and gives way to another crate's: under a stop that always says yes each call scans
        // a step of the lists, and the one that ends them keys a step of the other crate's map
        let (mut scanned, mut calls) = (0, 0);
        while c.crate_defs.is_empty() {
            assert_eq!(c.map_crate_defs(&u, other, &|| true), Ok(false), "a stop leaves the lists or the map in steps");
            let now = c.crate_defs_scan.as_ref().map_or(u.prog.defs.len(), |s| s.1);
            assert!(now > scanned, "each call scans a step of the lists before it gives way ({now} after {scanned})");
            (scanned, calls) = (now, calls + 1);
        }
        assert!(calls > 1, "the lists of {} definitions are made in steps", u.prog.defs.len());
        assert!(c.def_map_partial.as_ref().is_some_and(|p| p.0 == other && p.2 > 0), "the steps so far are kept");
        assert_eq!(c.dec_def(&u, &mut D { b: &e.0, p: 0 }), Some(f), "the program definition must decode before a module loads");
        let maps = (c.crate_defs_n, c.def_maps.len());
        assert_eq!(maps, (u.prog.defs.len(), 1), "the first decode must build the program crate's definition map");
        assert!(c.def_map_partial.is_none(), "another crate's decode puts the map in steps back");
        assert_eq!(c.dec_def(&u, &mut D { b: &other_e.0, p: 0 }), Some(o3), "the other crate's map is built whole after a stop");
        let maps = (c.crate_defs_n, c.def_maps.len());

        u.prog.load_crate("module", module_path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(sess, &[]), Vec::new()).unwrap();
        let g = DefId(u.prog.defs.iter().position(|d| u.prog.syms.str(d.name) == "g").unwrap() as u32);
        assert!(u.prog.def(g).krate as usize >= c.crate_ident.len(), "the run-time module must have no cache identity");
        assert_eq!(c.dec_def(&u, &mut D { b: &e.0, p: 0 }), Some(f), "the program definition must still decode after a module loads");
        assert_eq!((c.crate_defs_n, c.def_maps.len()), maps, "loading a run-time module must keep the definition maps");
        let mut module_e = E::default();
        c.enc_def(&u, g, &mut module_e, &mut Vec::new());
        assert_eq!(c.dec_def(&u, &mut D { b: &module_e.0, p: 0 }), None, "a run-time module's definition must not decode from a cache key");

        // the first map found nothing listed to take anew (it scans no definitions for that), and
        // a run-time module's definitions belong to no crate the cache names
        assert!(c.def_maps_appended.is_empty(), "the first map and a run-time module's load drop no map: {:?}", c.def_maps_appended);
        // A live edit adds definitions to a crate the cache can name: one under a new name, and a
        // copy of f.
        let mut renamed = *u.prog.def(f);
        renamed.name = u.prog.syms.intern("h");
        u.prog.defs.push(renamed);
        let h = DefId(u.prog.defs.len() as u32 - 1);
        let twin = *u.prog.def(f);
        u.prog.defs.push(twin);
        let twin = DefId(u.prog.defs.len() as u32 - 1);
        let mut h_e = E::default();
        c.enc_def(&u, h, &mut h_e, &mut Vec::new());
        let mut twin_e = E::default();
        c.enc_def(&u, twin, &mut twin_e, &mut Vec::new());
        assert_eq!(c.dec_def(&u, &mut D { b: &h_e.0, p: 0 }), Some(h), "the added definition decodes");
        assert_eq!(c.crate_defs_n, u.prog.defs.len(), "adding a program definition must rebuild the definition maps");
        assert_eq!(c.module_defs_n, 0, "rebuilding the definition maps must reset the module definition count");
        assert_eq!(c.def_maps_appended, vec![fixture], "only the crate the definitions were added to loses its map");
        assert!(c.def_maps.contains_key(&other), "the other crate's map is kept, not built again");
        // every lookup as a cache that builds every map from the whole program finds it
        pack::ensure_private_dir(&root.join("full")).unwrap();
        let mut full = open_test_cache(&u, &root.join("full"));
        // each call scans or keys a step before it can give way: under a stop that always says
        // yes the lists and the other crate's map are still made, a step a call (and the map
        // decodes as one built whole)
        let mut at = (0, 0);
        while full.map_crate_defs(&u, other, &|| true) == Ok(false) {
            let now = (full.crate_defs_scan.as_ref().map_or(usize::MAX, |s| s.1), full.def_map_partial.as_ref().map_or(0, |p| p.2));
            assert!(now > at, "a call resumed at a step's end scans or keys before it gives way ({now:?} after {at:?})");
            at = now;
        }
        assert!(full.def_maps.contains_key(&other), "the map in steps is built under a stop that always says yes");
        for (what, b) in [("f", &e.0), ("o3", &other_e.0), ("h", &h_e.0), ("f's copy", &twin_e.0), ("g", &module_e.0)] {
            assert_eq!(c.dec_def(&u, &mut D { b, p: 0 }), full.dec_def(&u, &mut D { b, p: 0 }), "{what}: as a full rebuild decodes it");
        }
        drop(full);
        drop(c);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn fnhdr_cache_roundtrip() {
        isolated_test!(fnhdr_cache_roundtrip);
        use crate::types::{Abi, FnHeader, Safety};
        let sess = &std::sync::Arc::new(crate::Session::default());
        let root = std::env::temp_dir().join(format!("relax-fnhdr-cache-{}", std::process::id()));
        let mut u = Unit::new(crate::program::Program::new(sess), crate::tcx::Tcx::new(), 0);
        let mut cache = open_test_cache(&u, &root);
        let mut encodings = Vec::new();
        for abi in [Abi::Rust, Abi::RustCall, Abi::C, Abi::CUnwind, Abi::System, Abi::SystemUnwind, Abi::RelaxIntrinsic, Abi::SysV64, Abi::SysV64Unwind, Abi::Win64, Abi::Win64Unwind] {
            for safety in [Safety::Safe, Safety::Unsafe] {
                for c_variadic in [false, true] {
                    let header = FnHeader { safety, abi, c_variadic };
                    let ty = u.tcx.tys.intern(TyKind::FnPtr(u.tcx.tys.mk_list(&[u.tcx.tys.bool_]), u.tcx.tys.unit, header, 0));
                    let mut e = E(Vec::new());
                    assert!(cache.enc_ty(&u, ty, &mut e, &mut Vec::new(), 0).is_some());
                    assert!(!encodings.contains(&e.0));
                    let mut d = D { b: &e.0, p: 0 };
                    assert_eq!(cache.dec_ty(&mut u, &mut d, 0), Some(ty));
                    assert_eq!(d.p, e.0.len());
                    encodings.push(e.0);
                }
            }
        }
        drop(cache);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A type tree writes a repeated subtree once (TY_BACKREF): a type 12 levels deep, each level
    /// holding the one below three times, stays small instead of 3^12 copies and decodes to the
    /// same type. A repeated type shorter than a back-reference is written again, so an encoding
    /// never grows by one, and each element of a list is a tree of its own: its bytes are the same
    /// wherever it is written.
    #[test]
    fn a_repeated_subtype_is_written_once_and_reads_back() {
        isolated_test!(a_repeated_subtype_is_written_once_and_reads_back);
        let sess = &std::sync::Arc::new(crate::Session::default());
        let root = std::env::temp_dir().join(format!("relax-ty-backref-{}", std::process::id()));
        let u = Unit::new(crate::program::Program::new(sess), crate::tcx::Tcx::new(), 0);
        let mut cache = open_test_cache(&u, &root);
        let tys = &u.tcx.tys;
        let tuple = |v: &[TyId]| tys.intern(TyKind::Tuple(tys.mk_list(v)));
        let enc = |cache: &mut Cache, t: TyId| {
            let mut e = E::default();
            assert!(cache.enc_ty(&u, t, &mut e, &mut Vec::new(), 0).is_some());
            e.0
        };
        let mut ty = tuple(&[tys.u8_, tys.i32_]);
        for _ in 0..12 {
            ty = tuple(&[ty, tys.intern(TyKind::Slice(ty)), ty]);
        }
        let b = enc(&mut cache, ty);
        assert!(b.len() < 1024, "{} bytes for a 13-level tree", b.len());
        let mut d = D { b: &b, p: 0 };
        assert_eq!(cache.dec_ty(&u, &mut d, 0), Some(ty), "the tree reads back");
        assert_eq!(d.p, b.len());
        let (same, other) = (tuple(&[tys.u8_, tys.u8_]), tuple(&[tys.u8_, tys.u32_]));
        assert_eq!(enc(&mut cache, same).len(), enc(&mut cache, other).len(), "a back-reference to a type shorter than it");
        let pair = tuple(&[ty, ty]);
        let mut e = E::default();
        assert!(cache.enc_tys(&u, &[ty, pair, ty], &mut e, &mut Vec::new(), 0).is_some());
        assert_eq!(cache.dec_tys(&u, &mut D { b: &e.0, p: 0 }, 0), Some(vec![ty, pair, ty]), "the list reads back");
        assert_eq!(e.0.windows(b.len()).filter(|w| *w == &b[..]).count(), 3, "each element a tree of its own, its first type in full");
        drop(cache);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A relocation list writes each callee key once and names it again by its position
    /// (RELOC_KEY_REF); its reader makes what it needs of each key once, and a reference past the
    /// keys written does not read.
    #[test]
    fn a_callee_key_is_written_once_per_relocation_list() {
        let keys = [b"key-one".to_vec(), b"key-two".to_vec()];
        let (mut e, mut keyed, mut encoded) = (E::default(), HashMap::new(), 0);
        for (tag, x) in [(20, 0u32), (21, 1), (25, 0), (21, 1)] {
            assert!(write_callee(&mut e, tag, x, &mut keyed, || {
                encoded += 1;
                Some(keys[x as usize].clone())
            }));
        }
        let (mut d, mut seen, mut firsts, mut read) = (D { b: &e.0, p: 0 }, Vec::new(), 0, Vec::new());
        for _ in 0..4 {
            let tag = d.u8().unwrap();
            let key = read_callee(&mut d, tag, &mut seen, |b| {
                firsts += 1;
                Some(b)
            });
            read.push((callee_tag(tag), key.unwrap()));
        }
        assert_eq!(read, [(20u8, &keys[0][..]), (21, &keys[1][..]), (25, &keys[0][..]), (21, &keys[1][..])]);
        assert_eq!((encoded, firsts, d.p), (2, 2, e.0.len()), "each key encoded and read once");
        let mut past = E::default();
        past.u32(2);
        assert!(read_callee(&mut D { b: &past.0, p: 0 }, 20 + RELOC_KEY_REF, &mut seen, Some).is_none(), "a reference past the keys written");
    }

    #[test]
    fn dyn_auto_traits_cache_roundtrip() {
        isolated_test!(dyn_auto_traits_cache_roundtrip);
        let sess = &std::sync::Arc::new(crate::Session::default());
        let root = std::env::temp_dir().join(format!("relax-dyn-auto-cache-{}", std::process::id()));
        pack::ensure_private_dir(&root).unwrap();
        let source = root.join("fixture.rs");
        std::fs::write(&source, "#![no_std] trait Principal {} auto trait First {} auto trait Second {}").unwrap();
        let mut prog = crate::program::Program::new(sess);
        prog.load_crate("fixture", source.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(sess, &[]), Vec::new()).unwrap();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let mut u = Unit::new(prog, tcx, 0);
        let def = |name: &str| DefId(u.prog.defs.iter().position(|d| u.prog.syms.str(d.name) == name).unwrap() as u32);
        let (principal, first, second) = (def("Principal"), def("First"), def("Second"));
        let mut cache = open_test_cache(&u, &root);
        let mut encodings = Vec::new();
        for autos in [vec![], vec![first], vec![first, second]] {
            let ty = u.tcx.tys.intern(TyKind::Dyn(principal, Default::default(), Default::default(), crate::types::RegionArgsId::EMPTY, crate::types::RegionId::ERASED, 0, u.tcx.tys.mk_list(&autos)));
            let mut e = E(Vec::new());
            assert!(cache.enc_ty(&u, ty, &mut e, &mut Vec::new(), 0).is_some());
            assert!(!encodings.contains(&e.0));
            let mut d = D { b: &e.0, p: 0 };
            assert_eq!(cache.dec_ty(&mut u, &mut d, 0), Some(ty));
            assert_eq!(d.p, e.0.len());
            encodings.push(e.0);
        }
        drop(cache);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn bound_region_types_cache_roundtrip() {
        isolated_test!(bound_region_types_cache_roundtrip);
        use crate::types::{BoundVar, FnHeader, RegionArgsId, RegionId, RegionKind};
        let sess = &std::sync::Arc::new(crate::Session::default());
        let root = std::env::temp_dir().join(format!("relax-bound-cache-{}", std::process::id()));
        pack::ensure_private_dir(&root).unwrap();
        let source = root.join("fixture.rs");
        std::fs::write(&source, "#![no_std] trait Principal {} struct Holder<'a>(&'a u8);").unwrap();
        let mut prog = crate::program::Program::new(sess);
        prog.load_crate("fixture", source.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(sess, &[]), Vec::new()).unwrap();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let mut u = Unit::new(prog, tcx, 0);
        let def = |name: &str| DefId(u.prog.defs.iter().position(|d| u.prog.syms.str(d.name) == name).unwrap() as u32);
        let (principal, holder) = (def("Principal"), def("Holder"));
        let mut cache = open_test_cache(&u, &root);
        let tys = &u.tcx.tys;
        let b0 = tys.intern_region(RegionKind::ReBound(0, BoundVar(0)));
        let b1 = tys.intern_region(RegionKind::ReBound(0, BoundVar(1)));
        let r = |m, t, r| tys.intern(TyKind::Ref(m, t, r));
        // `fn(&u8)`, `fn(&u8, &u8)` with one and with two bound regions, `fn(&dyn Principal)`,
        // `fn(Holder<'_>) -> &u8`, and the same shapes unbound (`fn(&'static u8)` erased)
        let dyn_bound = tys.intern(TyKind::Dyn(principal, Default::default(), Default::default(), RegionArgsId::EMPTY, b0, 0, Default::default()));
        let holder_bound = tys.intern(TyKind::Adt(holder, crate::types::List::EMPTY, tys.intern_region_args(&[b0])));
        let shapes = [
            (vec![r(false, tys.u8_, b0)], tys.unit, 1),
            (vec![r(false, tys.u8_, b0), r(true, tys.u8_, b0)], tys.unit, 1),
            (vec![r(false, tys.u8_, b0), r(false, tys.u8_, b1)], tys.unit, 2),
            (vec![r(false, dyn_bound, b0)], tys.unit, 1),
            (vec![holder_bound], r(false, tys.u8_, b0), 1),
            (vec![r(false, tys.u8_, RegionId::ERASED)], tys.unit, 0),
        ];
        let mut encodings = Vec::new();
        for (ps, ret, n) in shapes {
            let ty = u.tcx.tys.intern(TyKind::FnPtr(u.tcx.tys.mk_list(&ps), ret, FnHeader::RUST, n));
            // inside another type too (`Vec<fn(&mut Cx)>`'s glue keys)
            let outer = u.tcx.tys.intern(TyKind::Tuple(u.tcx.tys.mk_list(&[ty, u.tcx.tys.bool_])));
            for t in [ty, outer] {
                let mut e = E(Vec::new());
                assert!(cache.enc_ty(&u, t, &mut e, &mut Vec::new(), 0).is_some());
                assert!(!encodings.contains(&e.0));
                let mut d = D { b: &e.0, p: 0 };
                assert_eq!(cache.dec_ty(&mut u, &mut d, 0), Some(t));
                assert_eq!(d.p, e.0.len());
                encodings.push(e.0);
            }
        }
        drop(cache);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn front_record_requires_own_store() {
        isolated_test!(front_record_requires_own_store);
        let sess = &std::sync::Arc::new(crate::Session::default());
        let root = std::env::temp_dir().join(format!("relax-front-store-{}", std::process::id()));
        let u = Unit::new(crate::program::Program::new(sess), crate::tcx::Tcx::new(), 0);
        let mut c = open_test_cache(&u, &root);
        c.crate_path = vec![root.join("first.rcs"), root.join("second.rcs")];
        let path = "same.rs";
        let pf = crate::parser::parse_owned(sess, b"fn value() {}".to_vec(), 2021).unwrap();
        let hash = pf.source_hash(path);
        let key = Cache::front_key(path, hash);
        let loc = crate::parser::ImageLoc { store: "front_run-0000000000000000.rcs".into(), key: 7 };
        assert_eq!(c.push_front_refs(0, path, hash, Some(&loc), None), 1);
        assert_eq!(c.push_front_refs(0, path, hash, Some(&loc), None), 0, "queued once");
        assert!(c.has_front_key_in_crate(0, key));
        assert!(!c.has_front_key_in_crate(1, key), "another crate's pending reference is insufficient");

        let entries = c.pending.drain(..).map(|(_, e)| e).collect();
        crate::store::append(&c.crate_path[0], entries, true).unwrap();
        let st = std::sync::Arc::new(Store::open(&c.crate_path[0]).unwrap());
        let ix = st.index.binary_search_by_key(&key, |e| e.key).unwrap();
        c.index.insert(key, (0, ix as u32));
        c.add_store(st);
        assert!(c.has_front_key_in_crate(0, key));
        assert!(!c.has_front_key_in_crate(1, key), "another crate's indexed reference is insufficient");
        c.push_pending(1, NewEntry { key, kind: KIND_FRONT_CRATE, payload: Vec::new() });
        assert!(!c.has_front_key_in_crate(1, key), "the entry must be KIND_FRONT_REF");
        assert_eq!(c.push_front_refs(1, path, hash, Some(&loc), None), 1);
        assert!(c.has_front_key_in_crate(1, key));
        drop(c);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn owner_verdict_rejects_body_and_dependency_edits() {
        isolated_test!(owner_verdict_rejects_body_and_dependency_edits);
        let sess = &std::sync::Arc::new(crate::Session::default());
        let (root, mut prog, _) = front_fixture(sess, "owner-verdict");
        let owner = DefId(prog.defs.iter().position(|d| d.krate == 2 && d.kind == DefKind::Fn).unwrap() as u32);
        let snapshot = OwnerVerdicts::new(42, crate::stable::crate_fingerprints(&prog), vec![0; prog.crates.len()], 0, None);
        let (key, stored) = snapshot.lookup(&prog, owner, 0);
        assert_eq!(stored, None);
        let key = key.unwrap();
        let path = root.join("verdicts.rcs");
        // an Unchecked verdict (the check completed without certifying the body) round-trips too
        let unchecked = StoredVerdict::Unchecked("unresolved trait property".into());
        let upath = root.join("unchecked.rcs");
        crate::store::append(&upath, vec![NewEntry { key, kind: KIND_BORROWCK, payload: enc_verdict(&unchecked) }], true).unwrap();
        let ustores = vec![std::sync::Arc::new(Store::open(&upath).unwrap())];
        let snapshot = OwnerVerdicts::new(42, crate::stable::crate_fingerprints(&prog), vec![0; prog.crates.len()], 0, ustores.first().cloned());
        assert_eq!(snapshot.lookup(&prog, owner, 0), (Some(key), Some(unchecked)));
        drop(ustores);
        crate::store::append(&path, vec![NewEntry { key, kind: KIND_BORROWCK, payload: enc_verdict(&StoredVerdict::Clean) }], true).unwrap();
        let stores = vec![std::sync::Arc::new(Store::open(&path).unwrap())];
        let snapshot = OwnerVerdicts::new(42, crate::stable::crate_fingerprints(&prog), vec![0; prog.crates.len()], 0, stores.first().cloned());
        assert_eq!(snapshot.lookup(&prog, owner, 0), (Some(key), Some(StoredVerdict::Clean)));
        // a changed interface fingerprint (e.g. another set of bound crates under the owner's crate) never reuses it
        let mut other = vec![0u128; prog.crates.len()];
        other[2] = 1;
        let (k2, v2) = OwnerVerdicts::new(42, crate::stable::crate_fingerprints(&prog), other, 0, stores.first().cloned()).lookup(&prog, owner, 0);
        assert_ne!(k2, Some(key));
        assert_eq!(v2, None);
        // another epoch (the program was collected again) or another compiler build never reuses it
        assert_eq!(snapshot.lookup(&prog, owner, 1), (None, None));
        assert_eq!(OwnerVerdicts::new(43, crate::stable::crate_fingerprints(&prog), vec![0; prog.crates.len()], 0, stores.first().cloned()).lookup(&prog, owner, 0).1, None);
        // Change a dependency body while preserving all paths and definition ids.
        let file = prog.defs.iter().find(|d| d.krate == 0 && d.kind == DefKind::Fn).unwrap().file as usize;
        prog.files[file] = std::sync::Arc::new(crate::parser::parse_owned(sess, b"pub fn value() -> u32 { 9 }".to_vec(), 2021).unwrap());
        let snapshot = OwnerVerdicts::new(42, crate::stable::crate_fingerprints(&prog), vec![0; prog.crates.len()], 0, stores.first().cloned());
        let (changed, stored) = snapshot.lookup(&prog, owner, 0);
        assert_ne!(changed, Some(key));
        assert_eq!(stored, None);
        // An edit to the owner itself also invalidates the verdict.
        let file = prog.def(owner).file as usize;
        prog.files[file] = std::sync::Arc::new(crate::parser::parse_owned(sess, b"pub fn value() -> u32 { 11 }".to_vec(), 2021).unwrap());
        let snapshot = OwnerVerdicts::new(42, crate::stable::crate_fingerprints(&prog), vec![0; prog.crates.len()], 0, stores.first().cloned());
        let (edited, stored) = snapshot.lookup(&prog, owner, 0);
        assert_ne!(edited, changed);
        assert_eq!(stored, None);
        drop(stores);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn tier_probes_read_past_variable_length_names_and_skip_tombstones() {
        let dir = std::env::temp_dir().join(format!("relax-tier-prefix-{}-{}", std::process::id(), crate::clock::wall_ns()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("crate-0000000000000001.rcs");
        let mut entries = Vec::new();
        for (i, name) in ["f".into(), "long::name::".repeat(80)].iter().enumerate() {
            let mut e = E::default();
            e.u32(ENTRY_VERSION);
            e.str(name);
            e.u8(TIER_O2);
            entries.push(NewEntry { key: i as u128, kind: KIND_CODE, payload: e.0 });
        }
        entries.push(NewEntry { key: 2, kind: KIND_CODE, payload: Vec::new() });
        crate::store::append(&path, entries, false).unwrap();
        let store = Store::open(&path).unwrap();
        assert_eq!(stored_tier(&store, 0, 0), Some(TIER_O2));
        assert_eq!(stored_tier(&store, 1, 1), Some(TIER_O2));
        assert_eq!(stored_tier(&store, 2, 2), None);
        let mut cache = claim_test_cache(&dir, &path, 0, 0);
        assert!(!cache.has_code_entries());
        cache.add_store(std::sync::Arc::new(store));
        assert!(cache.has_code_entries(), "a store added after opening can supply code");
        for i in 0..3 { cache.index.insert(i, (0, i as u32)); }
        let sum = cache.entry_sum(1).unwrap();
        assert!(cache.image_tier_current(1, sum, TIER_O2));
        assert!(cache.image_tier_current(1, sum ^ 1, TIER_O2));
        assert!(!cache.image_tier_current(1, sum ^ 1, TIER_BASE), "a higher-tier replacement stays lazy");
        assert!(!cache.image_tier_current(2, cache.entry_sum(2).unwrap(), TIER_O2));
        assert!(!cache.image_tier_current(3, 0, TIER_O2));
        drop(cache);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Two impls in two `const _` blocks of one file (serde-derive's shape), or in one fn body,
    /// each with a method of one name: their borrow-check verdicts are stored apart. They had one
    /// key, so a stored Clean verdict for one skipped the other's check on the next warm run and
    /// its borrow error was gone (relax review B-M1).
    #[test]
    fn sibling_impls_keep_borrowck_verdicts_of_their_own() {
        let sess = &std::sync::Arc::new(crate::Session::default());
        let root = std::env::temp_dir().join(format!("relax-siblings-{}-{}", std::process::id(), crate::clock::wall_ns()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("siblings.rs").to_string_lossy().into_owned();
        std::fs::write(&path, "trait Grow { fn grow(&mut self) -> usize; }\nstruct C(usize);\nstruct D(usize);\n\
            const _: () = { impl Grow for C { fn grow(&mut self) -> usize { self.0 } } };\n\
            const _: () = { impl Grow for D { fn grow(&mut self) -> usize { self.0 + 1 } } };\n\
            fn in_one_body() { struct A; struct B; impl A { fn touch(&self) {} } impl B { fn touch(&self) {} } }\n").unwrap();
        let mut prog = crate::program::Program::new(sess);
        prog.load_crate("siblings", &path, 2021, crate::cfg::CfgSet::host(sess, &[]), Vec::new()).unwrap();
        let snapshot = OwnerVerdicts::new(42, crate::stable::crate_fingerprints(&prog), vec![0; prog.crates.len()], 0, None);
        for name in ["grow", "touch"] {
            let methods: Vec<DefId> = (0..prog.defs.len() as u32).map(DefId).filter(|&d| prog.def(d).kind == DefKind::AssocFn && prog.def(prog.def(d).parent).kind == DefKind::Impl && prog.syms.str(prog.def(d).name) == name).collect();
            assert_eq!(methods.len(), 2, "the two impls' `{name}` methods");
            let keys: Vec<u128> = methods.iter().map(|&d| snapshot.lookup(&prog, d, 0).0.expect("a verdict key")).collect();
            assert_ne!(keys[0], keys[1], "the two `{name}` methods have one borrow-check verdict key");
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Two impls one macro makes, `impl Raw<{ 1 + 1 }>` and `impl Raw<{ 2 + 2 }>`: the anonymous
    /// constants of their headers have code-cache keys of their own, so neither takes the other's
    /// stored value (makepad PR #1530 saw one width reuse the other's). Named by their impl
    /// (stable::def_ident), whose header text and twin ordinal tell them apart.
    #[test]
    fn macro_twin_impls_key_their_header_constants_apart() {
        let sess = &std::sync::Arc::new(crate::Session::default());
        let root = std::env::temp_dir().join(format!("relax-twin-consts-{}-{}", std::process::id(), crate::clock::wall_ns()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("twins.rs").to_string_lossy().into_owned();
        std::fs::write(&path, "struct Raw<const N: usize>;\nmacro_rules! width { ($n:expr) => { impl Raw<{ $n }> { fn width() -> usize { $n } } }; }\n\
            width!(1 + 1);\nwidth!(2 + 2);\n").unwrap();
        let mut prog = crate::program::Program::new(sess);
        prog.load_crate("twins", &path, 2021, crate::cfg::CfgSet::host(sess, &[]), Vec::new()).unwrap();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let consts: Vec<DefId> = (0..prog.defs.len() as u32).map(DefId).filter(|&d| prog.def(d).kind == DefKind::AnonConst && prog.def(prog.def(d).parent).kind == DefKind::Impl).collect();
        assert_eq!(consts.len(), 2, "the two impls' header constants");
        let (mut memo, mut files) = (HashMap::new(), HashMap::new());
        let keys: Vec<u128> = consts.iter().map(|&d| def_key_in(&prog, &tcx, &[], &mut memo, &mut files, d)).collect();
        assert_ne!(keys[0], keys[1], "the two header constants have one code-cache key");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn bound_crates_mark_only_the_interfaces_that_reach_them() {
        isolated_test!(bound_crates_mark_only_the_interfaces_that_reach_them);
        let sess = &std::sync::Arc::new(crate::Session::default());
        // crates: 0 macro_impl <- 1 mac <- 2 dependent (each depends on the one before)
        let (root, prog, _) = front_fixture(sess, "bound-ifaces");
        let digests = items::file_digests(&prog);
        let fps = crate::stable::crate_fingerprints(&prog);
        let plain = items::crate_ifaces(&prog, &fps, &digests);
        let with = |b: &[(u32, u64)]| items::apply_bound(&prog, &plain, b);
        assert_eq!(with(&[]), plain);
        // crate 1 bound: it and what depends on it (crate 2) change; crate 0, below it, does not
        let b1 = with(&[(1, 99)]);
        assert_eq!(b1[0], plain[0]);
        assert_ne!(b1[1], plain[1]);
        assert_ne!(b1[2], plain[2]);
        // crate 2 bound: only itself
        let b2 = with(&[(2, 99)]);
        assert_eq!((b2[0], b2[1]), (plain[0], plain[1]));
        assert_ne!(b2[2], plain[2]);
        // another source identity of the bound crate differs
        assert_ne!(with(&[(1, 100)])[2], b1[2]);
        // the boundary-crossing set is global: crate 1 bound in two programs, crate 2 (which depends on
        // it) bound in only one of them -- crate 1's types cross or not depending on crate 2's fns, so
        // crate 1's fingerprint (and everything above it) must differ, while crate 0 below stays shared
        let (only1, both) = (with(&[(1, 99)]), with(&[(1, 99), (2, 5)]));
        assert_eq!(only1[0], both[0]);
        assert_ne!(only1[1], both[1], "a bound crate depending on another changes that one's view");
        assert_ne!(only1[2], both[2]);
        // order of the list does not matter
        assert_eq!(with(&[(1, 99), (2, 5)]), with(&[(2, 5), (1, 99)]));
        // a bound crate that nothing reaches does not touch an unrelated crate: crate 0 is below all
        assert_eq!(with(&[(2, 5)])[0], plain[0]);
        std::fs::remove_dir_all(root).unwrap();
    }

    fn front_fixture(sess: &std::sync::Arc<crate::Session>, tag: &str) -> (PathBuf, crate::program::Program, Vec<crate::preload::PreCrate>) {
        let root = std::env::temp_dir().join(format!("relax-front-{tag}-{}-{}", std::process::id(), crate::clock::wall_ns()));
        // owner-only, as open_test_cache's root has to be (create_dir_all's is not under umask 002)
        pack::ensure_private_dir(&root).unwrap();
        let cfg = crate::cfg::CfgSet::host(sess, &[]);
        let mut prog = crate::program::Program::new(sess);
        prog.record_front = true;
        // the cache folder of open_test_cache(.., &root): files are mapped at publication
        prog.front_sink = Some(FrontSink::for_dir(&root.join("cache")));
        let mut pre: Vec<crate::preload::PreCrate> = Vec::new();
        for (ci, name) in ["macro_impl", "mac", "dependent"].into_iter().enumerate() {
            let path = root.join(format!("{name}.rs")).to_string_lossy().into_owned();
            std::fs::write(&path, "pub fn value() -> u32 { 7 }").unwrap();
            let deps: Vec<(String, String)> = if ci == 0 { vec![] } else { vec![(pre[ci - 1].name.clone(), pre[ci - 1].name.clone())] };
            pre.push(crate::preload::PreCrate {
                is_bin: false, harness: false,
                name: name.into(), root: path, edition: 2021, cfg: cfg.clone(), deps: deps.clone(), proc_macro: ci == 1,
                image_deps: if ci == 0 { vec![] } else { vec![ci - 1] }, image_dep_names: deps,
            });
        }
        // recorded as a cold run records: the whole graph preloaded under its demand plan, so a
        // warm load (which plans the same graph) selects the same parts of each crate
        prog.preload_images_bounded(pre.clone(), None, true, None);
        for (ci, c) in pre.iter().enumerate() {
            let loaded_deps = c.deps.iter().map(|(alias, _)| (prog.syms.intern(alias), ci as u32 - 1)).collect();
            prog.load_crate(&c.name, &c.root, 2021, cfg.clone(), loaded_deps).unwrap();
            prog.front_dep_names[ci] = c.deps.clone();
            prog.crates[ci].proc_macro = c.proc_macro;
        }
        (root, prog, pre)
    }

    #[test]
    fn front_record_writes_host_files_into_own_stores() {
        isolated_test!(front_record_writes_host_files_into_own_stores);
        let options = &crate::options::Options::default();
        let sess = &std::sync::Arc::new(crate::Session::default());
        let (root, mut prog, pre) = front_fixture(sess, "host");
        // Files parsed again (lazily) and published with their images: their lazy parts are
        // written and mapped at publication too, and travel with the main images.
        use crate::parser::ImageSink;
        let sink = FrontSink::for_dir(&root.join("cache"));
        for i in 0..2 {
            let path = prog.file_paths[i].clone();
            let cfg = prog.crates[i].cfg.clone();
            let ctx = std::rc::Rc::new(crate::builtins::FileCtx::new(&pre[i].name, &path, &pre[i].name, &cfg));
            let (mut pf, used) = crate::parser::parse_owned_ctx(sess, std::fs::read(&path).unwrap(), None, 2021,
                Some(crate::macros::MacroScope::new(prog.macros.clone())), &pre[i].name, Some(ctx), true).unwrap();
            let prep = crate::program::prepare_file(&mut pf, &cfg);
            prog.front_files[i].2 = crate::crate_image::file_meta(&path, &pre[i].name, &pf, &used.unwrap(), &prep, false);
            assert!(sink.file(&path, &mut pf).is_some());
            pf.sink = Some(sink.clone());
            prog.files[i] = std::sync::Arc::new(pf);
            assert!(prog.files[i].part(&cfg).unwrap().toks.is_mapped());
        }
        let u = Unit::new(prog, crate::tcx::Tcx::new(), 0);
        let mut c = open_test_cache(&u, &root);
        c.record_front_crates(&u.prog);
        let pending = c.pending.len();
        c.record_front_crates(&u.prog);
        assert_eq!(c.pending.len(), pending, "recording is idempotent");
        c.spill_take().unwrap().write().unwrap();
        let images = FrontImages { dir: c.dir.clone(), ..Default::default() };
        for (ci, p) in pre.iter().enumerate() {
            let deps: Vec<_> = p.image_deps.iter().map(|&d| c.fps[d]).collect();
            let why = std::cell::Cell::new("");
            let image = images.candidate(options, p, &deps, &c.crate_path[ci], &why, None).unwrap_or_else(|| panic!("{}: {}", p.name, why.get()));
            assert!(!image.fp_only, "{}", p.name);
            assert_eq!(image.fingerprint, c.fps[ci]);
            let restored = &image.files[0].1.parsed.as_ref().unwrap().0;
            crate::front::verify_file(&u.prog.files[ci], restored);
            if ci < 2 { assert!(restored.part.get().unwrap().toks.is_mapped()); }
        }
        // Identical length is insufficient: even one changed source byte rejects the record.
        std::fs::write(&pre[0].root, "pub fn value() -> u32 { 8 }").unwrap();
        let why = std::cell::Cell::new("");
        assert!(images.candidate(options, &pre[0], &[], &c.crate_path[0], &why, None).is_none());
        assert_eq!(why.get(), "input files changed");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The exit writes references through Cache::flush: another process must find every image
    /// they name in the run store's committed index (read from disk, as a new process would).
    #[test]
    fn flushed_references_name_committed_images() {
        isolated_test!(flushed_references_name_committed_images);
        use crate::parser::ImageSink;
        let sess = &std::sync::Arc::new(crate::Session::default());
        let (root, mut prog, pre) = front_fixture(sess, "flush");
        let sink = FrontSink::for_dir(&root.join("cache"));
        // a lazily parsed file whose part is written after the load, like a body parsed at run time
        let path = prog.file_paths[0].clone();
        let cfg = prog.crates[0].cfg.clone();
        let ctx = std::rc::Rc::new(crate::builtins::FileCtx::new(&pre[0].name, &path, &pre[0].name, &cfg));
        let (mut pf, used) = crate::parser::parse_owned_ctx(sess, std::fs::read(&path).unwrap(), None, 2021,
            Some(crate::macros::MacroScope::new(prog.macros.clone())), &pre[0].name, Some(ctx), true).unwrap();
        let prep = crate::program::prepare_file(&mut pf, &cfg);
        prog.front_files[0].2 = crate::crate_image::file_meta(&path, &pre[0].name, &pf, &used.unwrap(), &prep, false);
        assert!(sink.file(&path, &mut pf).is_some());
        pf.sink = Some(sink.clone());
        prog.files[0] = std::sync::Arc::new(pf);
        assert!(prog.files[0].part(&cfg).unwrap().image.is_some());
        let u = Unit::new(prog, crate::tcx::Tcx::new(), 0);
        let mut c = open_test_cache(&u, &root);
        c.record_front_crates(&u.prog);
        c.flush().unwrap();
        let mut checked = 0;
        for (ci, store) in c.crate_path.iter().enumerate() {
            let st = Store::open(store).unwrap();
            for (i, path) in u.prog.file_paths.iter().enumerate().filter(|(i, _)| u.prog.file_crate[*i] as usize == ci) {
                let hash = u.prog.files[i].source_hash(path);
                for key in [Cache::front_key(path, hash), Cache::front_part_key(path, hash)] {
                    let Some((kind, b)) = st.get(key) else { continue };
                    assert_eq!(kind, KIND_FRONT_REF);
                    let (name, image) = front_run::decode_ref(&b).unwrap();
                    let run = Store::open(&c.dir.join(name)).expect("the run store's committed index");
                    assert_eq!(run.get(image).map(|x| x.0), Some(KIND_FRONT), "{path}: a reference to an uncommitted image");
                    checked += 1;
                }
            }
        }
        assert_eq!(checked, 4, "3 files and 1 part");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A mid-run write indexes the code its spills wrote for the startup manifest, but the owner
    /// thread never opens their stores: the cache writer opens them first (`open_written`), and an
    /// unopened write makes the manifest wait. A store written again after it was opened is
    /// opened again for its earlier keys and its new ones. The exit's manifest never waits: it
    /// opens what is left itself.
    #[test]
    fn written_code_is_indexed_only_from_stores_opened_off_the_owner() {
        isolated_test!(written_code_is_indexed_only_from_stores_opened_off_the_owner);
        let sess = &std::sync::Arc::new(crate::Session::default());
        let (root, prog, _) = front_fixture(sess, "written");
        let u = Unit::new(prog, crate::tcx::Tcx::new(), 0);
        let mut c = open_test_cache(&u, &root);
        let (first, second) = (0x51u128 << 64 | 1, 0x52u128 << 64 | 2);
        let spill = |c: &mut Cache, key: u128| {
            c.pending.push((0, NewEntry { key, kind: KIND_CODE, payload: vec![7; 16] }));
            c.spill_take().unwrap().write().unwrap();
        };
        spill(&mut c, first);
        assert!(!c.index_written(false), "an unopened write must make the manifest wait");
        assert!(!c.has_index(&first), "the owner must not open a written store itself");
        open_written(&c.dir);
        spill(&mut c, second);
        open_written(&c.dir);
        assert!(c.index_written(false), "every write was opened");
        assert!(c.has_index(&first) && c.has_index(&second), "a store opened again keeps its earlier keys");
        let third = 0x53u128 << 64 | 3;
        spill(&mut c, third);
        assert!(c.index_written(true) && c.has_index(&third), "the exit opens an unopened write itself");
        drop(c);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn front_record_rejects_unexplained_files_and_metadata_changes() {
        isolated_test!(front_record_rejects_unexplained_files_and_metadata_changes);
        let sess = &std::sync::Arc::new(crate::Session::default());
        let (root, mut prog, _) = front_fixture(sess, "invalid");
        let fps = crate::stable::crate_fingerprints(&prog);
        assert!(front_record(&prog, 0, |k| fps.get(k).copied()).is_some());
        prog.file_crate.push(0);
        prog.file_paths.push(prog.file_paths[0].clone());
        prog.files.push(prog.files[0].clone());
        let fps = crate::stable::crate_fingerprints(&prog);
        assert!(front_record(&prog, 0, |k| fps.get(k).copied()).is_none());
        prog.file_crate.pop();
        prog.file_paths.pop();
        prog.files.pop();
        prog.files[0] = std::sync::Arc::new(crate::parser::parse_owned(sess, b"pub fn value() -> u32 { 8 }".to_vec(), 2021).unwrap());
        let fps = crate::stable::crate_fingerprints(&prog);
        assert!(front_record(&prog, 0, |k| fps.get(k).copied()).is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn front_record_missing_image_still_restores_dependents() {
        isolated_test!(front_record_missing_image_still_restores_dependents);
        let options = &crate::options::Options::default();
        let sess = &std::sync::Arc::new(crate::Session::default());
        let (root, prog, pre) = front_fixture(sess, "missing");
        let u = Unit::new(prog, crate::tcx::Tcx::new(), 0);
        let mut c = open_test_cache(&u, &root);
        c.record_front_crates(&u.prog);
        // A valid record without its arrays still certifies sources and dependencies.
        c.pending.retain(|(ci, e)| *ci != 0 || e.kind != KIND_FRONT_REF);
        c.spill_take().unwrap().write().unwrap();
        let images = FrontImages { dir: c.dir.clone(), ..Default::default() };
        let why = std::cell::Cell::new("");
        let image = images.candidate(options, &pre[0], &[], &c.crate_path[0], &why, None).unwrap();
        assert!(image.fp_only);
        assert_eq!(why.get(), "file image missing");
        let mut warm = crate::program::Program::new(sess);
        warm.record_front = true;
        warm.preload_images_bounded(pre, Some(&images), true, None);
        for (ci, c) in u.prog.crates.iter().enumerate() {
            let deps = c.deps.iter().map(|&(alias, dep)| (warm.syms.intern(u.prog.syms.str(alias)), dep)).collect();
            warm.load_crate(u.prog.syms.str(c.name), c.root_path(), c.edition, c.cfg.clone(), deps).unwrap();
            warm.crates[ci].proc_macro = c.proc_macro;
        }
        assert_eq!(warm.front_restored, vec![true; 3]);
        assert!(!warm.files[0].src.is_mapped());
        assert!(warm.files[1..].iter().all(|f| f.src.is_mapped()));
        assert_eq!(crate::stable::crate_fingerprints(&warm), c.fps);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn front_sources_have_distinct_keys_and_images() {
        let sess = &std::sync::Arc::new(crate::Session::default());
        let path = "same.rs";
        let first = b"fn value() -> u32 { 1 }";
        let second = b"fn value() -> u32 { 2 }";
        let mut a = crate::parser::parse_owned(sess, first.to_vec(), 2021).unwrap();
        let mut b = crate::parser::parse_owned(sess, second.to_vec(), 2021).unwrap();
        let ha = a.source_hash(path);
        let hb = b.source_hash(path);
        assert_eq!(ha, crate::crate_image::file_hash(path, first));
        assert_ne!(ha, hb);
        assert_ne!(Cache::front_key(path, ha), Cache::front_key(path, hb));
        assert_ne!(Cache::front_part_key(path, ha), Cache::front_part_key(path, hb));
        assert_ne!(Cache::front_key(path, ha), Cache::front_part_key(path, ha));

        fn image(pf: &crate::parser::ParsedFile) -> &'static [u8] {
            let bytes = crate::front::encode(pf);
            // Match the store's guaranteed 8-byte payload alignment.
            let words = Box::leak(vec![0u64; bytes.len().div_ceil(8)].into_boxed_slice());
            let mapped = unsafe { std::slice::from_raw_parts_mut(words.as_mut_ptr().cast::<u8>(), bytes.len()) };
            mapped.copy_from_slice(&bytes);
            mapped
        }
        let ia = image(&a);
        let ib = image(&b);
        let images = HashMap::from([(Cache::front_key(path, ha), ia), (Cache::front_key(path, hb), ib)]);
        assert_eq!(images.len(), 2);
        // Equal source and array lengths must not let a different literal through.
        assert!(!crate::front::apply(path, &mut b, ia));
        assert!(!b.src.is_mapped());
        assert_eq!(&b.src[..], second);
        assert!(crate::front::apply(path, &mut a, images[&Cache::front_key(path, ha)]));
        assert!(crate::front::apply(path, &mut b, images[&Cache::front_key(path, hb)]));

        let mut expanded = crate::parser::parse_owned(sess, first.to_vec(), 2021).unwrap();
        expanded.src.extend_from_slice(b" expansion text");
        assert_eq!(expanded.source_hash(path), ha);
        assert!(!crate::front::apply(path, &mut expanded, ia));

    }

    /// A unit's constant-load reader reads that unit's data, whatever units the process makes
    /// after it. The proc-macro world's unit, made after the program's on a warm macOS start, took
    /// over a process-wide reader: the program's O2 builds folded its loads against the world's
    /// symbol tables, so a constant slice's length (unicode-segmentation's word_cat_table) became
    /// 0 in code the disk cache then kept -- an app's warm run panicked in its first draw.
    #[test]
    fn ro_reader_reads_its_own_unit() {
        isolated_test!(ro_reader_reads_its_own_unit);
        let sess = &std::sync::Arc::new(crate::Session::default());
        let root = std::env::temp_dir().join(format!("relax-ro-unit-{}", std::process::id()));
        pack::ensure_private_dir(&root).unwrap();
        let source = root.join("fixture.rs");
        std::fs::write(&source, "fn main() {}\n").unwrap();
        let unit = || {
            let mut prog = crate::program::Program::new(sess);
            prog.load_crate("fixture", source.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(sess, &[]), Vec::new()).unwrap();
            let mut tcx = crate::tcx::Tcx::new();
            tcx.collect(&prog);
            Unit::new(prog, tcx, 0)
        };
        // the program: a constant slice's (pointer, length) words, as const evaluation leaves them
        let a = unit();
        let table = a.data(&[7u8; 1085], 1, DataKind::Bytes);
        let mut words = table.to_le_bytes().to_vec();
        words.extend_from_slice(&1085u64.to_le_bytes());
        let fat = a.data(&words, 8, DataKind::Relocs(vec![(0, a.data_sym(table))]));
        let fat_sym = a.data_sym(fat);
        let reader = a.ro_reader().unwrap();
        assert!(matches!(reader.read(Sym { id: fat_sym.id, off: 8 }, 8), relax_backend::passes::RoRead::Bytes(1085)));
        // a second unit (the proc-macro world), whose same symbol ids name zeroed objects
        let b = unit();
        for _ in 0..4 {
            b.data(&[0u8; 16], 8, DataKind::Bytes);
        }
        assert!(matches!(reader.read(Sym { id: fat_sym.id, off: 8 }, 8), relax_backend::passes::RoRead::Bytes(1085)));
        assert!(matches!(a.ro_reader().unwrap().read(Sym { id: fat_sym.id, off: 8 }, 8), relax_backend::passes::RoRead::Bytes(1085)));
        drop(b);
        assert!(matches!(reader.read(Sym { id: fat_sym.id, off: 8 }, 8), relax_backend::passes::RoRead::Bytes(1085)));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A constant moves to a per-domain block only through its pointer words; a copy that does
    /// move holds the value, so the cache names it as the copy of the constant's data (tag 10),
    /// never as a fresh block. unicode-segmentation's
    /// `word_cat_table` (a `&[(char, char, WordCat)]`) has integer words that, in some runs, equal
    /// an address inside the compile domain's block: the raw word scan copied it into a writable
    /// block, word_category's cache entry named that block as tag 8 (a fresh zeroed block per
    /// link), and each warm launch of an app then read the table's length as 0 in its first draw.
    #[test]
    fn rehome_follows_pointer_words_and_cached_copies_keep_their_value() {
        isolated_test!(rehome_follows_pointer_words_and_cached_copies_keep_their_value);
        let sess = &std::sync::Arc::new(crate::Session::default());
        let root = std::env::temp_dir().join(format!("relax-rehome-{}", std::process::id()));
        pack::ensure_private_dir(&root).unwrap();
        let source = root.join("fixture.rs");
        std::fs::write(&source, "static S: u64 = 7;\nfn main() {}\n").unwrap();
        let mut prog = crate::program::Program::new(sess);
        prog.load_crate("fixture", source.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(sess, &[]), Vec::new()).unwrap();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let mut u = Unit::new(prog, tcx, 0);
        let s_def = DefId(u.prog.defs.iter().position(|d| u.prog.syms.str(d.name) == "S").unwrap() as u32);
        let mut c = open_test_cache(&u, &root);
        let u64_ty = u.tcx.tys.u64_;
        let inside = u.syms.dom0() + 64;

        // integers (a [u64; 4] by its type) one of which equals an address inside the block
        let arr = u.tcx.tys.intern(TyKind::Array(u64_ty, u.tcx.tys.const_usize(4)));
        let mut words = Vec::new();
        for w in [1u64, inside, 1085, 3] {
            words.extend_from_slice(&w.to_le_bytes());
        }
        let ints = u.data(&words, 8, DataKind::Typed(arr));
        assert_eq!(crate::domain::rehome_const(&u, ints), ints, "an integer is not a pointer into the block");

        // a real reference to a static: copied per domain, and that copy is not stored
        let s = u.static_sym(s_def);
        let r = u.tcx.tys.intern(TyKind::Ref(false, u64_ty, crate::types::RegionId::ERASED));
        let refs = u.data(&u.syms.addr(s).to_le_bytes(), 8, DataKind::Typed(r));
        let copy = crate::domain::rehome_const(&u, refs);
        assert_ne!(copy, refs);
        let copy_sym = *u.syms.rw_syms.lock().unwrap().get(&copy).unwrap();
        assert_eq!(u.syms.const_copies.lock().unwrap().get(&copy_sym.id), Some(&refs));
        // named as the copy of `refs` (tag 10), and linked as a copy holding the value -- not as
        // a fresh, zeroed block
        let holder = u.data(&copy.to_le_bytes(), 8, DataKind::Relocs(vec![(0, copy_sym)]));
        let key = c.data_entry(&u, index(&u, holder)).unwrap();
        let entries: Vec<_> = c.pending.drain(..).map(|(_, e)| e).collect();
        let path = root.join("data.rcs");
        crate::store::append(&path, entries, true).unwrap();
        let store = std::sync::Arc::new(Store::open(&path).unwrap());
        for (i, ix) in store.index.iter().enumerate() {
            c.index.insert(ix.key, (0, i as u32));
        }
        c.add_store(store);
        let linked = c.link_data(&mut u, key).unwrap();
        let word = unsafe { *(linked as *const u64) };
        assert!(word != 0 && word != refs && word != copy, "a new copy of the constant");
        assert_eq!(unsafe { *(word as *const u64) }, u.syms.addr(s), "the copy holds the value");
        let _ = std::fs::remove_dir_all(&root);
    }

    fn index(u: &Unit, a: u64) -> u32 {
        match u.syms.kind(u.data_sym(a).id).unwrap() {
            SymKind::Data(i) => i,
            _ => unreachable!(),
        }
    }

    #[test]
    fn data_relocations_round_trip() {
        isolated_test!(data_relocations_round_trip);
        let sess = &std::sync::Arc::new(crate::Session::default());
        let root = std::env::temp_dir().join(format!("relax-data-relocs-{}", std::process::id()));
        pack::ensure_private_dir(&root).unwrap();
        let source = root.join("fixture.rs");
        std::fs::write(&source, r#"
            extern "C" {
                #[link_name = "abs"] fn abs_a(x: i32) -> i32;
                #[link_name = "abs"] fn abs_b(x: i32) -> i32;
            }
            static VALUE: u64 = 7;
            static PAIR: [u64; 2] = [1, 2];
            fn function() {}
        "#).unwrap();
        let mut prog = crate::program::Program::new(sess);
        prog.load_crate("fixture", source.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(sess, &[]), Vec::new()).unwrap();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let mut u = Unit::new(prog, tcx, 0);
        let def = |name: &str| DefId(u.prog.defs.iter().position(|d| u.prog.syms.str(d.name) == name).unwrap() as u32);
        let (abs_a, abs_b, value, function, pair) = (def("abs_a"), def("abs_b"), def("VALUE"), def("function"), def("PAIR"));
        let mut c = open_test_cache(&u, &root);
        let ptr_ty = u.tcx.tys.intern(TyKind::Ptr(false, u.tcx.tys.intern(TyKind::Bool)));
        let typed = |u: &Unit, v: u64| u.data(&v.to_le_bytes(), 8, DataKind::Typed(ptr_ty));

        // Only reserved pointer sentinels are plain integers. A real heap allocation and
        // runtime-only storage must never be captured as process-specific bytes.
        for v in [0, 1, 8, u64::MAX, u64::MAX - 1] {
            let a = typed(&u, v);
            assert!(c.data_entry(&u, index(&u, a)).is_some());
        }
        let heap = Box::new(42u64);
        for v in [&*heap as *const u64 as u64, u.rw_data(8, 8)] {
            let a = typed(&u, v);
            assert!(c.data_entry(&u, index(&u, a)).is_none());
            assert_eq!(c.last_why, "data object: pointer words");
        }

        let child = u.data(b"child", 1, DataKind::Bytes);
        u.syms.set_data_name(child, "test:child".to_string());
        let target = Sym { id: u.data_sym(child).id, off: 2 };
        let rt = u.syms.find_rt("memcpy").unwrap();
        let a = typed(&u, u.syms.addr(rt));
        assert_eq!(crate::syms::obj_pointer_words(&u, index(&u, a)).unwrap(), vec![(0, rt)]);
        assert!(c.data_entry(&u, index(&u, a)).is_some());

        let foreign = u.foreign_sym(abs_b).unwrap();
        let a = typed(&u, u.syms.addr(foreign));
        assert_eq!(crate::syms::obj_pointer_words(&u, index(&u, a)).unwrap(), vec![(0, foreign)]);
        let foreign_key = c.data_entry(&u, index(&u, a)).unwrap();
        u.syms.foreign_defs.lock().unwrap().insert(foreign.id, abs_a);
        let a = typed(&u, u.syms.addr(foreign));
        assert_eq!(c.data_entry(&u, index(&u, a)), Some(foreign_key));
        let static_sym = u.static_sym(value);
        let id = u.fn_id(FnKey::Inst(function, Vec::new()));
        let thunk = u.syms.intern(SymKind::Thunk(id), u.entry(id));
        for sym in [static_sym, thunk] {
            let a = typed(&u, u.syms.addr(sym));
            assert_eq!(crate::syms::obj_pointer_words(&u, index(&u, a)).unwrap(), vec![(0, sym)]);
            assert!(c.data_entry(&u, index(&u, a)).is_some());
        }

        // a pointer into a static is the static plus an offset; one past its end may be the
        // next block's start and is not attributed
        let pair_sym = u.static_sym(pair);
        let at = u.syms.addr(pair_sym);
        let a = typed(&u, at + 8);
        assert_eq!(crate::syms::obj_pointer_words(&u, index(&u, a)).unwrap(), vec![(0, Sym { id: pair_sym.id, off: 8 })]);
        assert!(c.data_entry(&u, index(&u, a)).is_some());
        let a = typed(&u, at + 16);
        assert!(crate::syms::obj_pointer_words(&u, index(&u, a)).is_none());

        // a shared pointer into a promoted block an initializer's code wrote: the block's bytes
        // (pointers relocated) by its type; a `*mut` to it, and an untyped block, stay unattributed
        let block_ty = u.tcx.tys.intern(TyKind::Array(ptr_ty, u.tcx.tys.const_usize(2)));
        let block = u.rw_sym(16, 8, Some(block_ty));
        let b = u.syms.addr(block);
        unsafe {
            *(b as *mut u64) = u.syms.addr(static_sym);
            *((b + 8) as *mut u64) = 0;
        }
        let a = typed(&u, b + 8);
        let words = crate::syms::obj_pointer_words(&u, index(&u, a)).unwrap();
        assert_eq!(words.len(), 1);
        assert_eq!(words[0].1.off, 8);
        let copy = match u.syms.kind(words[0].1.id) { Some(SymKind::Data(i)) => i, k => panic!("{:?}", k) };
        assert_eq!(crate::syms::obj_pointer_words(&u, copy).unwrap(), vec![(0, static_sym)]);
        assert!(c.data_entry(&u, index(&u, a)).is_some());
        let mut_ty = u.tcx.tys.intern(TyKind::Ptr(true, u.tcx.tys.intern(TyKind::Bool)));
        let a = u.data(&(b + 8).to_le_bytes(), 8, DataKind::Typed(mut_ty));
        assert!(crate::syms::obj_pointer_words(&u, index(&u, a)).is_none());
        let untyped = u.syms.addr(u.rw_sym(16, 8, None));
        let a = typed(&u, untyped);
        assert!(crate::syms::obj_pointer_words(&u, index(&u, a)).is_none());

        // Packed offsets and an explicit symbol+addend survive linking without reverse
        // lookup. Names keep equal-content objects distinct and survive re-encoding.
        let mut bytes = vec![0x5a; 42];
        let relocs = vec![(1, target), (9, rt), (17, static_sym), (25, thunk), (33, foreign)];
        for (off, sym) in &relocs {
            bytes[*off as usize..*off as usize + 8].copy_from_slice(&u.syms.addr(*sym).to_le_bytes());
        }
        let a = u.data(&bytes, 1, DataKind::Relocs(relocs.clone()));
        u.syms.set_data_name(a, "test:parent".to_string());
        let key = c.data_entry(&u, index(&u, a)).unwrap();
        let b = u.data(&bytes, 1, DataKind::Relocs(relocs));
        u.syms.set_data_name(b, "test:other".to_string());
        assert_ne!(c.data_entry(&u, index(&u, b)).unwrap(), key);
        let entries: Vec<_> = c.pending.drain(..).map(|(_, e)| e).collect();
        let expected = entries.iter().find(|e| e.key == key).unwrap().payload.clone();
        let path = root.join("data.rcs");
        crate::store::append(&path, entries, true).unwrap();
        let store = std::sync::Arc::new(Store::open(&path).unwrap());
        for (i, ix) in store.index.iter().enumerate() {
            c.index.insert(ix.key, (0, i as u32));
        }
        c.add_store(store);
        let linked = c.link_data(&mut u, key).unwrap();
        assert_ne!(linked, a);
        let linked_idx = index(&u, linked);
        assert_eq!(u.syms.obj_name(linked_idx).as_deref(), Some("test:parent"));
        let linked_ptrs = crate::syms::obj_pointer_words(&u, linked_idx).unwrap();
        assert_eq!(linked_ptrs[0].0, 1);
        assert_eq!(linked_ptrs[0].1.off, 2);
        assert_eq!(&linked_ptrs[1..], &[(9, rt), (17, static_sym), (25, thunk), (33, foreign)]);
        assert!(matches!(crate::syms::read_obj(&u, Sym { id: u.data_sym(linked).id, off: 1 }, 8), relax_backend::passes::RoRead::Ptr(s) if s == linked_ptrs[0].1));
        // Force recording instead of returning a memoized key / existing disk entry / this run's
        // record of it for the crate.
        c.index.clear();
        c.pending_keys.clear();
        c.data_crates.clear();
        assert_eq!(c.data_entry(&u, linked_idx), Some(key));
        assert_eq!(c.pending.iter().find(|(_, e)| e.key == key).unwrap().1.payload, expected);
        drop(c);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod nounwind_tests {
    use super::*;

    #[test]
    fn entries_keep_false_and_true_answers_before_code() {
        let mut e = E::default();
        e.u8(0);
        // no inlined slots, no pending ones
        e.u32(0);
        e.u32(0);
        let start = e.0.len();
        e.u32(2);
        e.bytes(b"may unwind instance"); e.u8(0);
        e.bytes(b"nounwind instance"); e.u8(1);
        let end = e.0.len();
        // the dependency certificate (none)
        e.u32(0);
        e.u128(0);
        e.u32(0);
        e.bytes(b"machine code");
        let mut d = D { b: &e.0, p: 0 };
        assert_eq!(skip_build_inputs(&mut d), Some((start, end)));
        assert_eq!(d.bytes(), Some(&b"machine code"[..]));
        for len in start..end {
            let mut d = D { b: &e.0[..len], p: 0 };
            assert!(skip_build_inputs(&mut d).is_none());
        }
    }
}

/// A link operation holds no cache borrow across calls into the Unit. The owner thread
/// serializes each cache access, while initializer evaluation may re-enter with a
/// separate Linker. The boxed cache remains installed (and at a stable address).
struct Linker {
    cache: *mut Cache,
}

impl Linker {
    /// The caller is on the owner thread and keeps the cache alive for this operation.
    unsafe fn new(cache: *mut Cache) -> Self { Self { cache } }

    /// Only borrow for an individual map/codec operation, never across Unit callbacks.
    fn cache(&mut self) -> &mut Cache { unsafe { &mut *self.cache } }

    fn with_stored_code<R>(&mut self, key: u128, read: impl FnOnce(&mut Self, u32, &[u8]) -> R) -> Option<R> {
        let (p, i) = self.cache().index_at(key)?;
        let pack = self.cache().stores[p as usize].clone();
        let mut scratch = std::mem::take(&mut self.cache().code_scratch);
        let result = pack.checked_code_at(i as usize, key, &mut scratch).map(|bytes| read(self, p, bytes));
        let slot = &mut self.cache().code_scratch;
        if scratch.capacity() > slot.capacity() { *slot = scratch; }
        result
    }

    fn dec_fnkey(&mut self, u: &mut Unit, d: &mut D, depth: u32) -> Option<FnKey> {
        if depth > 32 {
            return None;
        }
        Some(match KeyKind::of(d.u8()?)? {
            KeyKind::Inst => {
                let def = self.cache().dec_def(u, d)?;
                let args = self.cache().dec_tys(u, d, 0)?;
                // a key a program with other generics recorded (an edited fn, as dec_ty's ADTs): no
                // instance of this program, so no key
                if u.tcx.fn_generic_count(&u.prog, def).is_some_and(|n| n as usize != args.len()) {
                    return None;
                }
                FnKey::Inst(def, args)
            }
            KeyKind::ClosureInFile => {
                let file = self.cache().dec_file(u, d)?;
                let expr = d.u32()?;
                if !self.cache().closure_fp_agrees(u, file, expr, d.u64()?) { return None; }
                // a parent the startup image names: its slot, decoded or not
                let parent = match self.image_slot_at(u, d) {
                    Some(p) => p,
                    None => {
                        let pk = self.dec_fnkey(u, d, depth + 1)?;
                        u.fn_id(pk)
                    }
                };
                FnKey::Closure(file, expr, parent)
            }
            KeyKind::Closure => {
                let ord = d.u32()?;
                let fp = d.u64()?;
                let parent = match self.image_slot_at(u, d) {
                    Some(p) => p,
                    None => {
                        let pk = self.dec_fnkey(u, d, depth + 1)?;
                        u.fn_id(pk)
                    }
                };
                let owner = *key_defs(u, &u.fns[parent as usize].key).first()?;
                let (file, expr) = self.cache().closure_at(u, owner, ord, fp)?;
                FnKey::Closure(file, expr, parent)
            }
            KeyKind::Glue => {
                let g = match d.u8()? {
                    0xFF => d.u32()?,
                    b => b as u32,
                };
                FnKey::Glue(g, self.cache().dec_ty(u, d, 0)?)
            }
            KeyKind::Shim => {
                use relax_types::instance::{ShimKind, ReifyReason};
                let tag = d.u8()?;
                let def = self.cache().dec_def(u, d)?;
                let kind = match tag {
                    0 => ShimKind::VTable(def),
                    1 => ShimKind::Reify(def, match d.u8()? { 0 => None, 1 => Some(ReifyReason::FnPtr), 2 => Some(ReifyReason::Vtable), _ => return None }),
                    2 => ShimKind::FnPtr(def, self.cache().dec_ty(u, d, 0)?),
                    3 => ShimKind::ClosureOnce { call_once: def, closure: self.cache().dec_def(u, d)?, track_caller: match d.u8()? { 0 => false, 1 => true, _ => return None } },
                    4 => ShimKind::FnPtrAsPtr(def, self.cache().dec_ty(u, d, 0)?),
                    5 => ShimKind::FnPtrFromPtr(def, self.cache().dec_ty(u, d, 0)?),
                    _ => return None,
                };
                FnKey::Shim(crate::jit::ShimInstance { kind, args: self.cache().dec_tys(u, d, 0)? })
            }
            // SPEC-V: an unverified-mode twin, keyed by its base (a base the startup image names: its slot)
            KeyKind::Twin => {
                let base = match self.image_slot_at(u, d) {
                    Some(b) => b,
                    None => {
                        let bk = self.dec_fnkey(u, d, depth + 1)?;
                        u.fn_id(bk)
                    }
                };
                FnKey::Plain(base)
            }
            // a sandboxed twin of this unit's domain (none before its sandbox is set up: a startup
            // image's key of one stays lazy), registered as its base's twin
            KeyKind::Sandbox => {
                let dom = d.str()?;
                if !crate::sandbox::ready(u) || dom != crate::sandbox::domain(u) {
                    return None;
                }
                let base = match self.image_slot_at(u, d) {
                    Some(b) => b,
                    None => {
                        let bk = self.dec_fnkey(u, d, depth + 1)?;
                        u.fn_id(bk)
                    }
                };
                unsafe { crate::sandbox::twin(u, base) };
                FnKey::Sandbox(base)
            }
            // a constant-evaluation twin, keyed by its base (a base the startup image names: its slot)
            KeyKind::Ctfe => {
                let base = match self.image_slot_at(u, d) {
                    Some(b) => b,
                    None => {
                        let bk = self.dec_fnkey(u, d, depth + 1)?;
                        u.fn_id(bk)
                    }
                };
                FnKey::Ctfe(base)
            }
        })
    }

    fn slot_of_bytes(&mut self, u: &mut Unit, b: &[u8]) -> Option<u32> {
        // a key of the startup image: its slot (image.rs)
        if let Some(s) = self.cache().image_ids.as_ref().and_then(|i| i.slot_of(b)) {
            return Some(s);
        }
        // exact bytes as the key (a fast hash, compared in full: never a wrong slot)
        if let Some(&s) = self.cache().slot_by_bytes.get(b) {
            return Some(s);
        }
        let mut d = D { b, p: 0 };
        let k = self.dec_fnkey(u, &mut d, 0)?;
        let s = u.fn_id(k);
        self.cache().slot_by_bytes.insert(b.into(), s);
        Some(s)
    }

    /// Retain the encoded target's identity: reverse lookup by address loses aliases and
    /// cannot describe every linked symbol. Data folding must see the same target as cold code.
    /// `rw`: the writable blocks the entry's earlier symbols made, by ordinal (enc_sym).
    fn link_symbol(&mut self, u: &mut Unit, d: &mut D, rw: &mut Vec<Sym>) -> Option<Sym> {
        let tag = d.u8()?;
        let mut s = match tag {
            // runtime helpers the lowering interns on first use (divrem128 and the like) are interned here the
            // same way: a warm start links the entry before any lowering has asked for them
            1 => { let n = d.str()?; match u.syms.find_rt(n) { Some(s) => s, None => crate::lower::intern_lazy_rt(u, n)? } }
            2 => {
                let k = d.u128()?;
                let a = self.link_data(u, k)?;
                u.data_sym(a)
            }
            3 => {
                let def = self.cache().dec_def(u, d)?;
                // a static, or a section bound (sections.rs)
                if u.prog.def(def).kind != DefKind::Static && !u.is_section_bound(def) {
                    return None;
                }
                let s = u.static_sym(def);
                if u.syms.value(s) == 0 || crate::jit::static_deferred(def) {
                    return None;
                }
                s
            }
            4 => {
                let def = self.cache().dec_def(u, d)?;
                u.foreign_sym(def)?
            }
            // 5 was an asm! stub of an older loader: an entry naming one is not used
            5 => return None,
            6 => {
                let file = self.cache().dec_file(u, d)?;
                let pos = d.u32()?;
                let msg = d.str()?;
                u.site_sym(file, pos, msg)
            }
            7 => {
                let id = match self.image_slot_at(u, d) {
                    Some(id) => id,
                    None => {
                        let t = crate::jit::wall_ns();
                        let key = self.dec_fnkey(u, d, 0)?;
                        let id = u.fn_id(key);
                        THUNK_DECODED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        THUNK_DECODE_NS.fetch_add(crate::jit::wall_ns() - t, std::sync::atomic::Ordering::Relaxed);
                        id
                    }
                };
                u.syms.intern(SymKind::Thunk(id), u.entry(id))
            }
            12 => {
                let id = match self.image_slot_at(u, d) {
                    Some(id) => id,
                    None => {
                        let key = self.dec_fnkey(u, d, 0)?;
                        u.fn_id(key)
                    }
                };
                crate::jit::loop_counter_sym(u, id)
            }
            8 => {
                let sz = d.u64()?;
                let al = d.u64()?;
                let ord = d.u32()? as usize;
                if ord == rw.len() {
                    rw.push(u.rw_sym(sz, al, None));
                }
                *rw.get(ord)?
            }
            11 => {
                let shape = d.u8()?;
                let def = self.cache().dec_def(u, d)?;
                if u.prog.def(def).kind != DefKind::Static {
                    return None;
                }
                let pl = u.thread_local_place(def)?;
                if tls_shape(&pl) != shape {
                    return None;
                }
                pl.sym
            }
            // the per-domain copy of constant data object `k` (domain.rs const_copy): one copy
            // per object this run, as the cold run had one per constant
            10 => {
                let k = d.u128()?;
                let a = self.link_data(u, k)?;
                let c = match self.cache().const_copy.get(&k) {
                    Some(&c) => c,
                    None => {
                        let c = crate::domain::const_copy(u, a);
                        if c == a {
                            return None;
                        }
                        self.cache().const_copy.insert(k, c);
                        c
                    }
                };
                // the code addresses it as a domain symbol, as it did the cold run's copy
                *u.syms.rw_syms.lock().unwrap_or_else(|x| x.into_inner()).get(&c)?
            }
            9 => {
                let name = d.str()?;
                let value = provided_value(u, name)?;
                u.syms.intern(SymKind::Provided(name.to_string()), value)
            }
            // sandboxed code's values (enc_sym): this run's, placed as the transform places them
            14..=18 if !crate::sandbox::ready(u) => return None,
            14 => {
                let FnKey::Sandbox(base) = self.dec_fnkey(u, d, 0)? else { return None };
                let t = unsafe { crate::sandbox::twin(u, base) };
                crate::sandbox::note_linked_ref(u, t);
                unsafe { crate::sandbox::thunk_sym(u, t) }.ok()?
            }
            15 => {
                let inner = self.link_symbol(u, d, rw)?;
                unsafe { crate::sandbox::place_sym(u, inner.id) }.ok()?
            }
            16 => {
                let inner = self.link_symbol(u, d, rw)?;
                unsafe { crate::sandbox::tls_offset_sym(u, inner.id) }.ok()?
            }
            17 => crate::sandbox::table_sym(u),
            18 => {
                let name = d.str()?;
                crate::sandbox::host_sym(u, name)?
            }
            19 => u.syms.note(d.str()?.to_string()),
            28 => {
                let vt = self.link_symbol(u, d, rw)?;
                if !u.syms.is_vtable_sym(vt) {
                    return None;
                }
                u.syms.made_sym(vt)
            }
            _ => return None,
        };
        s.off = d.u64()? as i64;
        Some(s)
    }

    fn link_data(&mut self, u: &mut Unit, key: u128) -> Option<u64> {
        if let Some(a) = self.cache().data_addr.get(&key) {
            return Some(*a);
        }
        if !self.cache().linking_data.insert(key) { return None; }
        let _link = LinkGuard { cache: self.cache, key, data: true };
        let (kind, payload) = { let c = self.cache(); let (k, p) = c.get_checked(key)?; (k, p.into_owned()) };
        if kind != KIND_DATA {
            return None;
        }
        let mut d = D { b: &payload, p: 0 };
        if d.u32()? != ENTRY_VERSION {
            return None;
        }
        let align = d.u64()?;
        let name = match d.u8()? {
            0 => None,
            1 => Some(d.str()?.to_string()),
            _ => return None,
        };
        let mut bytes = d.bytes()?.to_vec();
        let n = d.u32()? as usize;
        let mut ptrs = Vec::new();
        let mut end = 0;
        let mut rw = Vec::new();
        for _ in 0..n {
            let o = d.u32()?;
            let at = o as usize;
            if at < end || at.checked_add(8)? > bytes.len() {
                return None;
            }
            let s = self.link_symbol(u, &mut d, &mut rw)?;
            bytes[at..at + 8].copy_from_slice(&u.syms.addr(s).to_le_bytes());
            ptrs.push((o, s));
            end = at + 8;
        }
        if d.p != payload.len() {
            return None;
        }
        // an object that is no vtable and points at one (a constant holding a `&dyn`): the trait
        // object exists, though no code made it this run (Syms::made_cell)
        let made: Vec<Sym> = if name.as_deref().is_some_and(|n| n.starts_with(crate::syms::VTABLE_NAME)) { Vec::new() } else { ptrs.iter().map(|p| p.1).filter(|&t| u.syms.is_vtable_sym(t)).collect() };
        let a = u.data(&bytes, align, DataKind::Relocs(ptrs));
        if let Some(name) = name {
            u.syms.set_data_name(a, name);
        }
        for t in made {
            u.syms.set_made(t);
        }
        self.cache().data_addr.insert(key, a);
        Some(a)
    }

    pub fn lookup(&mut self, u: &mut Unit, id: u32) -> Option<LinkedCode> {
        if !self.cache().linking.insert(id) {
            relax_codegen::warm::reason(id, "cache lookup already in progress");
            return None;
        }
        let _link = LinkGuard { cache: self.cache, key: id as u128, data: false };
        if self.cache().missed.contains(&id) {
            return None;
        }
        let t0 = crate::jit::wall_ns();
        let Some(key0) = self.cache().slot_key(u, id) else {
            relax_codegen::warm::reason(id, "unstorable:fn key");
            warm_count::add(warm_count::NO_KEY, 1);
            return None;
        };
        let key = key0;
        if self.cache().layout_edit_reaches(id) {
            relax_codegen::warm::reason(id, "a live edit changed the layout of a struct its crates see");
            self.cache().missed.insert(id);
            self.cache().stats.misses += 1;
            trace_lookup(u, id, "miss:layout edit");
            return None;
        }
        let mut r = None;
        let mut found = false;
        self.with_stored_code(key, |link, p, payload| {
            // a slot its code took in changed: not this run's code (compiled and recorded anew)
            // (an undecodable payload is link_entry's failure, as before)
            if link.cert_valid(u, payload) == Some(false) {
                link.cache().cert_rejected.insert(key);
                link.cache().stats.cert_rejects += 1;
                warm_count::add(warm_count::INVALIDATED, 1);
                trace_lookup(u, id, "cert:stale");
            } else {
                found = true;
                trace_lookup(u, id, "hit");
                r = link.link_entry(u, id, payload);
                if r.is_some() && link.cache().is_shared_store(p) {
                    link.cache().stats.shared_hits += 1;
                }
            }
        });
        // SPEC-V: a body with no entry of its own whose unverified-mode twin has one (an earlier
        // session ran the twin: its callers' code was lowered before their verdicts) runs the
        // twin's stored code, as borrow_twin lends a twin's code within a session: the same body,
        // built for unverified callers, sound for every caller. Verified code recorded since
        // (a caller's O2/O3 rebuild) calls the base directly; without this its first call compiled
        // the base on the program's thread, then the base's callees, one session deeper each time.
        // It tiers up from here like any linked entry (its O3 build is recorded under its own key).
        if !found && matches!(u.fns[id as usize].key, FnKey::Inst(..) | FnKey::Closure(..)) && u.fns[id as usize].build_err.is_none() {
            if let Some((tk, _, _)) = self.cache().code_key_bytes(u, &FnKey::Plain(id)) {
                let linked = self.with_stored_code(tk, |link, _, payload| {
                    if link.cert_valid(u, payload) == Some(false) { return None; }
                    link.link_entry(u, id, payload)
                }).flatten();
                if let Some(x) = linked {
                    trace_keyed(u, id, "hit:twin", Some(tk));
                    warm_count::add(warm_count::TWIN_ENTRY, 1);
                    self.cache().stats.hits += 1;
                    warm_count::add(warm_count::HIT, 1);
                    if std::mem::take(&mut self.cache().last_base) {
                        self.cache().base_linked.insert(id);
                    }
                    if std::mem::take(&mut self.cache().last_standin_o3) {
                        self.cache().standin_o3_linked.insert(id);
                    }
                    self.cache().linked.insert(id);
                    self.cache().linked_key.insert(id, tk);
                    self.cache().stats.link_ns += crate::jit::wall_ns() - t0;
                    return Some(x);
                }
            }
        }
        if !found {
            if relax_codegen::warm::enabled() {
                let (reason, recorded) = self.cache().miss_reason(u, id, key0);
                warm_count::add(match recorded { Some(old) if old != key0 => warm_count::KEY_CHANGED, Some(_) => warm_count::ENTRY_GONE, None => warm_count::NOT_RECORDED }, 1);
                relax_codegen::warm::reason(id, &reason);
                // code a prior run of this cache recorded, which this start did not find: the
                // strict verdict (warm::strict_code). An entry its certificate refused was found
                // (an input it took in changed), and a live edit gives what it reaches new keys.
                let refused = self.cache().cert_rejected.contains(&key);
                if let Some(old) = recorded.filter(|_| !refused && crate::reload::program_edits() == 0) {
                    relax_codegen::warm::recorded_miss(id, &crate::syms::stable_fn_name(u, id), key0, old);
                }
            }
            self.cache().missed.insert(id);
            self.cache().stats.misses += 1;
            if !self.cache().cert_rejected.contains(&key) {
                warm_count::add(warm_count::NO_ENTRY, 1);
            }
            trace_lookup(u, id, "miss");
            self.cache().cold_linked_start(u);
            return None;
        }
        self.cache().stats.link_ns += crate::jit::wall_ns() - t0;
        match r {
            Some(x) => {
                self.cache().stats.hits += 1;
                warm_count::add(warm_count::HIT, 1);
                if std::mem::take(&mut self.cache().last_base) {
                    self.cache().base_linked.insert(id);
                }
                if std::mem::take(&mut self.cache().last_standin_o3) {
                    self.cache().standin_o3_linked.insert(id);
                }
                self.cache().linked.insert(id);
                self.cache().linked_key.insert(id, key);
                Some(x)
            }
            None => {
                self.cache().missed.insert(id);
                self.cache().stats.link_fail += 1;
                warm_count::add(warm_count::LINK_FAIL, 1);
                trace_lookup(u, id, "linkfail");
                relax_codegen::warm::reason(id, "cached entry could not decode/link");
                None
            }
        }
    }

    /// cert_valid of the code entry `key` (None: no such code entry, or it does not decode).
    pub(super) fn entry_cert_valid(&mut self, u: &mut Unit, key: u128) -> Option<bool> {
        self.with_stored_code(key, |link, _, payload| link.cert_valid(u, payload))?
    }

    /// Whether every slot a code entry's certificate names still has the recorded key. None:
    /// the payload does not decode.
    fn cert_valid(&mut self, u: &mut Unit, payload: &[u8]) -> Option<bool> {
        let t0 = relax_session::clock::cpu_ns();
        let r = self.cert_valid_inner(u, payload);
        self.cache().stats.cert_check_ns += relax_session::clock::cpu_ns() - t0;
        r
    }

    fn cert_valid_inner(&mut self, u: &mut Unit, payload: &[u8]) -> Option<bool> {
        let mut d = D { b: payload, p: 0 };
        if d.u32()? != ENTRY_VERSION {
            return None;
        }
        d.str()?;
        let (_, nounwind_end) = skip_build_inputs(&mut d)?;
        let mut d = D { b: payload, p: nounwind_end };
        let nc = d.u32()? as usize;
        let mut idents = Vec::with_capacity(nc.min(64));
        for _ in 0..nc { idents.push(d.u128()?); }
        let fps = d.u128()?;
        if self.cache().cert_fps(&idents) == Some(fps) {
            return Some(true);
        }
        let n = d.u32()?;
        for _ in 0..n {
            let b = d.bytes()?;
            let want = d.u128()?;
            // (a slot of the crates unchanged since the manifest keeps its recorded key)
            if let Some(k) = self.cache().recorded_key(b) {
                if k != want { return Some(false); }
                continue;
            }
            let Some(s) = self.slot_of_bytes(u, b) else { return Some(false) };
            if self.cache().slot_key(u, s) != Some(want) {
                return Some(false);
            }
        }
        Some(true)
    }

    /// Links one code entry (sets `last_callees`, `last_tier1`).
    fn link_entry(&mut self, u: &mut Unit, id: u32, payload: &[u8]) -> Option<(Vec<u8>, Vec<(u32, u64)>, Vec<RelocAt>)> {
        #[cfg(test)]
        {
            let hook = data_tests::BEFORE_LINK.with(|hook| hook.borrow_mut().take());
            if let Some(hook) = hook { hook(u); }
        }
        let mut callees = Vec::new();
        // the slots hot sites call through their body words (Reloc::Body): reached with this code
        let mut bypassed = Vec::new();
        let mut data = Vec::new();
        let mut d = D { b: payload, p: 0 };
        if d.u32()? != ENTRY_VERSION {
            return None;
        }
        let _name = d.str()?;
        let tier = d.u8()?;
        let is_o3 = tier == TIER_O3;
        let is_standin_o3 = tier == (TIER_O3 | TIER_PROVISIONAL);
        let ni = d.u32()? as usize;
        let mut inl = Vec::with_capacity(ni);
        for _ in 0..ni {
            let b = d.bytes()?;
            inl.push(self.slot_of_bytes(u, b)?);
        }
        // the pending slots (provisional code: recorded, not used at the link; O3 code: the
        // callees it kept as calls, registered at its install), the nounwind inputs and the
        // dependency certificate (checked by cert_valid before)
        let mut kept = Vec::new();
        for _ in 0..d.u32()? {
            let b = d.bytes()?;
            if is_o3 {
                if let Some(c) = self.slot_of_bytes(u, b) { kept.push(c); }
            }
        }
        skip_nounwind_and_cert(&mut d)?;
        let code = d.bytes()?;
        if is_o3 || is_standin_o3 { cached_code_len(code, tier)?; }
        let code = code.to_vec();
        let n = d.u32()? as usize;
        let mut relocs = Vec::with_capacity(n);
        let mut rw = Vec::new();
        // the slot of each callee key the list wrote, in order (a RELOC_KEY_REF names one)
        let mut keyed = Vec::new();
        for _ in 0..n {
            let o = d.u32()? as usize;
            let kind = kind_of(d.u8()?)?;
            let tag = d.b.get(d.p).copied()?;
            // the relocation keeps what it names (a slot, a symbol): the install records the
            // code's references from these (jit CodeRefs), as it does for code built this run
            let target = match tag {
                t if is_callee_tag(t) => {
                    d.u8()?;
                    let sid = read_callee(&mut d, tag, &mut keyed, |b| self.slot_of_bytes(u, b))?;
                    let sid = {
                        let c = self.cache();
                        u.twin_link_target(id, sid, |b| c.has_stored_entry(u, b))
                    };
                    match callee_tag(tag) {
                        20 => {
                            callees.push(sid);
                            Reloc::Slot(sid)
                        }
                        25 => {
                            callees.push(sid);
                            Reloc::Call(sid)
                        }
                        RELOC_BODY => {
                            callees.push(sid);
                            bypassed.push(sid);
                            Reloc::Body(sid)
                        }
                        _ => Reloc::Thunk(sid),
                    }
                }
                22 => {
                    d.u8()?;
                    Reloc::TlsKey
                }
                23 => {
                    d.u8()?;
                    Reloc::TlsSlow
                }
                24 => {
                    d.u8()?;
                    Reloc::Resume
                }
                _ => {
                    let s = self.link_symbol(u, &mut d, &mut rw)?;
                    if kind != RelocKind::Note {
                        let v = u.syms.value(s);
                        if u.syms.data_at(v).is_some() {
                            data.push(v);
                        }
                    }
                    Reloc::Sym(s)
                }
            };
            if o >= code.len() {
                return None;
            }
            if let Some(w) = dump_filter().filter(|_| self.cache().verbose) {
                if _name.contains(w) {
                    if let (RelocKind::Note, Reloc::Sym(s)) = (kind, target) {
                        eprintln!("relax cache: link {} {}", _name, crate::syms::describe(u, s));
                    } else {
                        eprintln!("relax cache: link {} at {} {:?} tag {} = {:#x}", _name, o, kind, tag, u.env.reloc_value(target));
                    }
                }
            }
            relocs.push(RelocAt { at: o as u32, kind, target });
        }
        if let Some(w) = dump_filter().filter(|_| self.cache().verbose) {
            if _name.contains(w) {
                let hex: String = code.iter().map(|b| format!("{:02x}", b)).collect();
                eprintln!("relax cache: code {} {}", _name, hex);
            }
        }
        let raw = crate::jit::PcMap::decode(d.bytes()?);
        let nf = d.u32()? as usize;
        let mut files = Vec::with_capacity(nf);
        for _ in 0..nf {
            // a file version this run has not loaded: its positions are unknown (u32::MAX),
            // never another file's (file 0 printed std's cmp.rs:1:1 for inlined code)
            files.push(self.cache().dec_file(u, &mut d).unwrap_or(u32::MAX));
        }
        // the digest gate's tail, last (gate.rs): noted with the code at its install
        let digest = crate::gate::decode(&d.b[d.p..], id, &|i| inl.get(i as usize).copied());
        self.cache().last_digest = digest;
        let pc = raw.into_iter().map(|(o, p)| (o, (*files.get(relax_backend::rir::pos_file(p) as usize).unwrap_or(&u32::MAX) as u64) << 32 | (p & 0xffff_ffff) | (p & !relax_backend::rir::pos_plain(u64::MAX)))).collect();
        self.cache().last_callees = callees;
        // trait objects this code makes: the vtables it names (an impl's removal checks their makers)
        for &a in &data {
            if u.syms.is_vtable(a) {
                u.note_vtable_maker(a, id);
            }
        }
        if !u.aux { crate::harness::reach::note(id, inl.iter().chain(&bypassed).copied()); }
        if !is_o3 {
            // the slots this code took in run inside it: a replacement that calls one instead
            // (an O3 build missing its body) has it built before its swap (jit prebuild_callees);
            // O3 entries register theirs at install (cached_tier1)
            for &c in &inl {
                if c != id && (c as usize) < u.fns.len() {
                    crate::jit::note_inlined_copy(u, c, id);
                }
            }
        }
        self.cache().last_tier1 = if is_o3 { Some(inl) } else { None };
        self.cache().last_kept = kept;
        // (O2 code or provisional stand-in O3: no O2 downgrade for it this run; stand-in O3 is
        // verified code so it stays out of unverified LINKED_PROVISIONAL, while keeping its call
        // counter armed via `standin_o3_linked` so hot calls still promote to full PGO O3)
        self.cache().last_o2 = tier & !TIER_PROVISIONAL == TIER_O2 || is_standin_o3;
        self.cache().last_base = tier & !TIER_PROVISIONAL == TIER_BASE;
        self.cache().last_standin_o3 = is_standin_o3;
        self.cache().last_provisional = (!is_standin_o3 && tier & TIER_PROVISIONAL != 0).then(|| tier_level(tier));
        Some((code, pc, relocs))
    }
}

/// Whether any of this run's code came from the disk cache, by a lookup or the startup image (on
/// the owner thread).
pub(crate) unsafe fn linked_code(up: *mut Unit) -> bool {
    (&*up).cache.as_ref().is_some_and(|c| !(&*c.get()).linked.is_empty())
}

/// Before a const edit commits (on the owner thread): the item graph of the running text, and each
/// changed const's closure in it (None: no node of its own -- a sysroot crate's, one a macro made).
pub(crate) unsafe fn const_closures(up: *mut Unit, consts: &[DefId]) -> Vec<(DefId, Option<u128>)> {
    let Some(c) = (&*up).cache.as_ref().map(|c| c.get()) else { return Vec::new() };
    let u = &*up;
    let c = &mut *c;
    // a const in a file version an earlier edit made that left the keys where they were (a body
    // edit), or in a module file an edit added: the graph has no node of it until the keys follow
    // the running text, now
    let g = c.deps_graph(u);
    if consts.iter().any(|&d| !g.has_file(&u.prog, u.prog.def(d).file)) {
        c.keys_follow_text(u);
    }
    let g = c.deps_graph(u);
    let out: Vec<(DefId, Option<u128>)> = consts.iter().map(|&d| (d, g.def_closure(&u.prog, d))).collect();
    if crate::reload::reload_trace() {
        for &(d, k) in &out {
            if k.is_some() { continue; }
            let def = u.prog.def(d);
            eprintln!("reload-trace: const {} has no node: file {} {:?} (boot files {}, in the graph's files {}, edit-added {:?}), crate {} in the graph {}",
                u.prog.def_path(d), def.file, u.prog.file_paths.get(def.file as usize), u.prog.boot_files, g.has_file(&u.prog, def.file),
                u.prog.edit_added_files(), def.krate, g.in_graph(&u.prog, d));
        }
    }
    out
}

/// Whether definition `d` is in a file the boot's selection skipped (loaded after the boot): the
/// item graph has no node of it, and the code keys take that file's text in whole.
pub(crate) fn in_skipped_file(prog: &crate::program::Program, d: DefId) -> bool {
    items::outside_boot_text(prog, prog.def(d).file)
}

/// What a const edit's re-key found.
pub(crate) struct Rekeyed {
    /// the linked slots a new run of this text would not link: their key changed, or that of a
    /// slot their code took in
    pub(crate) readers: Vec<u32>,
    /// the changed consts whose closure is what it was: keys cannot show their readers (what
    /// changed is outside the text: an included file)
    pub(crate) blind: Vec<DefId>,
}

/// After a const edit committed (on the owner thread): the keys follow the text, and the linked
/// slots are compared with them. `before`: `const_closures`.
pub(crate) unsafe fn rekey_after_const_edit(up: *mut Unit, before: &[(DefId, Option<u128>)]) -> Rekeyed {
    let Some(c) = (&*up).cache.as_ref().map(|c| c.get()) else { return Rekeyed { readers: Vec::new(), blind: Vec::new() } };
    let c = &mut *c;
    c.keys_follow_text(&*up);
    let g = c.deps_graph(&*up);
    let blind = before.iter().filter(|(d, was)| was.is_none() || g.def_closure(&(*up).prog, *d) == *was).map(|(d, _)| *d).collect();
    Rekeyed { readers: c.linked_readers(&mut *up), blind }
}

/// A live edit changed a struct's field list in `files`: see `Cache::layout_edited`. It stays when
/// the edit is rolled back: what then compiles anew is only compiled more often than needed.
pub(crate) unsafe fn layout_edit_committed(up: *mut Unit, files: impl Iterator<Item = u32>) {
    let Some(c) = (&*up).cache.as_ref().map(|c| c.get()) else { return };
    let c = &mut *c;
    let seeing = (&*up).prog.crates_seeing_files(files);
    if c.layout_edited.len() < seeing.len() {
        c.layout_edited.resize(seeing.len(), false);
    }
    for (k, v) in seeing.into_iter().enumerate() {
        c.layout_edited[k] |= v;
    }
}

/// A const edit's text went away (refused at the gate, rolled back): the keys follow it back.
pub(crate) unsafe fn rekey_after_revert(up: *mut Unit) {
    if let Some(c) = (&*up).cache.as_ref().map(|c| c.get()) {
        (&mut *c).keys_follow_text(&*up);
    }
}

/// A crate is about to stop being edited (its files have the boot text again): when a const edit
/// moved the keys, they follow the text now, while the crate is still walked as edited (an item
/// edit's interface would stay in them otherwise).
pub(crate) unsafe fn rekey_if_moved(up: *mut Unit) {
    if let Some(c) = (&*up).cache.as_ref().map(|c| c.get()) {
        if (*c).keys_moved != 0 { (&mut *c).keys_follow_text(&*up); }
    }
}

impl Cache {
    /// Whether a struct's live edit reaches this slot's crates (unknown crates: it may).
    fn layout_edit_reaches(&self, id: u32) -> bool {
        !self.layout_edited.is_empty() && self.slot_crates.get(&id).is_none_or(|v| v.iter().any(|&c| self.layout_edited.get(c as usize).is_none_or(|e| *e)))
    }

    /// The program's text changed under the code keys: from here on a slot's key is the one a new
    /// run of this text computes, so a late reader's lookup never finds code of the old value
    /// and what compiles from here is recorded under what it was made from. Keys are made from
    /// the item graph and the crates' interfaces, memoized per slot and definition: all follow,
    /// over the graph of the text before (only the crates that can see an edit are walked).
    fn keys_follow_text(&mut self, u: &Unit) {
        let t0 = std::time::Instant::now();
        let prog = &u.prog;
        let ncr = self.iface_plain.len();
        let boot = prog.boot_files.min(prog.files.len());
        let before = self.deps_graph(u);
        if self.digests.len() < prog.files.len() {
            self.digests.resize(prog.files.len(), None);
        }
        // the crates a session's edits reach, a refused one's too: its text just went away
        let edited = crate::reload::edited_crates();
        let seeing = prog.crates_seeing_files(edited.iter().filter_map(|c| prog.file_crate.iter().position(|x| x == c).map(|f| f as u32)));
        let atomic = deps::atomic_crates(prog, ncr);
        let want = |digests: &[Option<std::sync::Arc<items::FileDigest>>], skip: &dyn Fn(u32) -> bool| -> Vec<usize> {
            (0..boot).filter(|&f| digests[f].is_none() && prog.file_crate.get(f).is_some_and(|&c| !atomic.get(c as usize).copied().unwrap_or(true) && !skip(c))).collect()
        };
        let need = want(&self.digests, &|c| !seeing.get(c as usize).copied().unwrap_or(false));
        items::file_digests_of(prog, &need, &mut self.digests);
        // the modules live edits added (their files were loaded after the boot): text of the
        // program now as much as the boot files are, under the index each was loaded at
        let added: Vec<(u32, u32)> = prog.edit_added_files().into_iter()
            .filter(|&(f, _)| prog.file_crate.get(f as usize).is_some_and(|&c| !atomic.get(c as usize).copied().unwrap_or(true)))
            .collect();
        let added_at: Vec<u32> = added.iter().map(|x| x.0).collect();
        let len = added.iter().map(|x| x.0 as usize + 1).max().unwrap_or(0).max(boot);
        // the text now, per file of the graph
        let mut parsed: Vec<std::sync::Arc<crate::parser::ParsedFile>> = prog.files[..len].to_vec();
        let mut versions: HashMap<u32, u32> = HashMap::new();
        for (&b, &n) in prog.current_versions() {
            if (b as usize) < boot {
                parsed[b as usize] = prog.files[n as usize].clone();
                versions.insert(n, b);
            }
        }
        // (one an edit added and no edit changed since is its own version)
        for &(f, n) in &added {
            parsed[f as usize] = prog.files[n as usize].clone();
            versions.insert(n, f);
        }
        for &n in versions.keys() { let _ = self.digest_of(u, n as usize); }
        let view = |digests: &[Option<std::sync::Arc<items::FileDigest>>]| -> Vec<Option<std::sync::Arc<items::FileDigest>>> {
            let mut v = digests[..len].to_vec();
            for (&n, &b) in &versions { v[b as usize] = digests[n as usize].clone(); }
            v
        };
        let known = |c: usize| if seeing.get(c).copied().unwrap_or(false) { None } else { self.iface_plain.get(c).copied() };
        let mut plain = items::crate_ifaces_keeping(prog, &self.fps, &view(&self.digests), &added_at, &known);
        plain.truncate(ncr);
        let clean = deps::Deps::clean_crates(prog, &parsed, &added_at, &plain, Some(&before));
        let need = want(&self.digests, &|c| clean.get(c as usize).copied().unwrap_or(false));
        items::file_digests_of(prog, &need, &mut self.digests);
        let valid = before.built_from();
        let built = crate::zone_alloc::slots_with(|| deps::Deps::build(prog, &parsed, &added_at, &view(&self.digests), &plain, valid, Some(&before)));
        let mut g = match built {
            Some(g) => g,
            None => {
                // the alias or macro names changed: every crate is walked
                let need = want(&self.digests, &|_| false);
                items::file_digests_of(prog, &need, &mut self.digests);
                crate::zone_alloc::slots_with(|| deps::Deps::build(prog, &parsed, &added_at, &view(&self.digests), &plain, valid, None)).expect("a graph built from scratch")
            }
        };
        g.file_versions = versions;
        if self.verbose {
            eprintln!("relax cache: keys follow the edit: item graph over {} nodes walked {} in {:.1} ms", g.nodes_n, g.walked, t0.elapsed().as_secs_f64() * 1e3);
        }
        self.deps = Some(crate::zone_alloc::slots_with(|| std::sync::Arc::new(g)));
        self.iface = items::apply_bound(prog, &plain, &self.bound);
        self.iface_plain = plain;
        // and the text of the files the boot skipped, as it is now
        let mut late = items::late_texts(prog, &mut self.late_memo);
        late.truncate(ncr);
        if late != self.late {
            self.late_view = items::late_views(prog, &late);
            self.late_view.truncate(ncr);
            self.late = late;
        }
        self.name_memo.clear();
        self.body_names.clear();
        self.def_bodies.clear();
        self.seen_body_keys.clear();
        self.slot_keys.clear();
        self.const_body_keys.clear();
        self.keys_moved += 1;
        self.keys_moved_crates = seeing;
    }

    /// The linked slots a new run of the text now would not link: its lookup finds another key, or
    /// the entry's certificate names a slot with another key. A slot's patched code was lowered by
    /// this run: its reads are in `const_readers`.
    fn linked_readers(&mut self, u: &mut Unit) -> Vec<u32> {
        let t0 = std::time::Instant::now();
        let mut ids: Vec<u32> = self.linked.iter().copied().filter(|&id| u.fns[id as usize].patch_gen == 0).collect();
        ids.sort_unstable();
        let (n, mut by_key, mut by_cert) = (ids.len(), 0usize, 0usize);
        let mut keys: HashMap<Vec<u8>, Option<u128>> = HashMap::new();
        let mut readers = Vec::new();
        // a certificate's slot decodes to the closures of the text now: an edit version's, named
        // as the boot named them (ordinal_in_edits)
        self.ordinal_in_edits = true;
        let waits = self.key_waits;
        for id in ids {
            let Some(&entry) = self.linked_key.get(&id) else { readers.push(id); continue };
            let same = self.slot_key(u, id) == Some(entry) || {
                // the code of its unverified twin's entry (Linker::lookup, SPEC-V)
                matches!(u.fns[id as usize].key, FnKey::Inst(..) | FnKey::Closure(..)) && self.code_key_bytes(u, &FnKey::Plain(id)).is_some_and(|k| k.0 == entry)
            };
            if !same {
                by_key += 1;
                readers.push(id);
            } else if self.entry_holds(u, entry, &mut keys) != Some(true) {
                by_cert += 1;
                readers.push(id);
            }
        }
        self.ordinal_in_edits = false;
        self.key_waits = waits;
        if self.verbose {
            eprintln!("relax cache: re-key: {} of {} linked slots read the edit ({} by key, {} by what their code took in; {} keys of those) in {:.1} ms", readers.len(), n, by_key, by_cert, keys.len(), t0.elapsed().as_secs_f64() * 1e3);
        }
        readers
    }

    /// Whether every slot code entry `key`'s certificate names has the key it recorded. None: the
    /// entry is gone or does not decode. `keys`: the keys of the slots asked about so far.
    fn entry_holds(&mut self, u: &mut Unit, key: u128, keys: &mut HashMap<Vec<u8>, Option<u128>>) -> Option<bool> {
        unsafe { Linker::new(self) }.with_stored_code(key, |link, _, payload| {
            let mut d = D { b: payload, p: 0 };
            if d.u32()? != ENTRY_VERSION { return None; }
            d.str()?;
            let (_, nounwind_end) = skip_build_inputs(&mut d)?;
            let mut d = D { b: payload, p: nounwind_end };
            let nc = d.u32()? as usize;
            for _ in 0..nc { d.u128()?; }
            d.u128()?;
            for _ in 0..d.u32()? {
                let b = d.bytes()?;
                let want = d.u128()?;
                if !keys.contains_key(b) {
                    let now = link.dec_fnkey(u, &mut D { b, p: 0 }, 0).and_then(|k| link.cache().const_body_key(u, &k)).map(|k| k.0);
                    keys.insert(b.to_vec(), now);
                }
                if keys[b] != Some(want) { return Some(false); }
            }
            Some(true)
        })?
    }
}

/// Re-entrant cache lookup; the caller is on the owner thread.
pub(crate) unsafe fn lookup_unit(up: *mut Unit, id: u32) -> Option<LinkedCode> {
    let Some(cache) = (&*up).cache.as_ref().map(|c| c.get()) else { return None };
    Linker::new(cache).lookup(&mut *up, id)
}

struct LinkGuard { cache: *mut Cache, key: u128, data: bool }
impl Drop for LinkGuard {
    fn drop(&mut self) {
        // Same owner thread call and cache lifetime as the owning Linker, including unwinding.
        let c = unsafe { &mut *self.cache };
        if self.data { c.linking_data.remove(&self.key); }
        else { c.linking.remove(&(self.key as u32)); }
    }
}

/// Whether a cache entry is being linked (on the owner thread: by this thread).
pub(crate) fn linking(u: &Unit) -> bool {
    u.cache.as_ref().is_some_and(|c| { let c = unsafe { &*c.get() }; !c.linking.is_empty() || !c.linking_data.is_empty() })
}

pub(crate) unsafe fn slot_for_bytes_unit(up: *mut Unit, bytes: &[u8]) -> Option<u32> {
    let cache = (&*up).cache.as_ref()?.get();
    Linker::new(cache).slot_of_bytes(&mut *up, bytes)
}

impl Cache {
    /// The value entry of a constant (including generated array lengths) or static: keyed by its
    /// identity alone (one entry per value; a newer one replaces it), certified by what the value
    /// was computed from (`ConstCert`, checked by `const_entry`). Also the crate whose store the
    /// entry goes to and the crates the identity names.
    fn const_key(&mut self, u: &Unit, def: DefId, args: &[TyId]) -> Option<(u128, u32, Vec<u32>)> {
        // Fingerprints describe startup inputs. Live edits can change a value's
        // transitive initializer dependencies before the next patch is installed.
        if !crate::reload::edited_crates().is_empty() { return None; }
        let mut e = E::default();
        let mut crates = Vec::new();
        if self.enc_fnkey(u, &FnKey::Inst(def, args.to_vec()), &mut e, &mut crates, 0).is_none() { return None; }
        if crates.iter().any(|&c| c as usize >= self.crate_ident.len()) { return None; }
        crates.sort_unstable();
        crates.dedup();
        let mut h = Sip128::new();
        h.str("const-value-v2");
        // the worktree: payloads still hold its absolute paths (Target B removes this per payload)
        h.u128(self.anchors_key);
        h.u128(self.cfg);
        h.write(&e.0);
        let dom = self.store_crate(&crates)?;
        Some((h.finish128(), dom, crates))
    }

    /// The code key, crates and identity bytes of body `key` (memo for the run)
    fn const_body_key(&mut self, u: &Unit, key: &FnKey) -> Option<(u128, Vec<u32>, Vec<u8>)> {
        if let Some(k) = self.const_body_keys.get(key) {
            return k.clone();
        }
        let outer = std::mem::replace(&mut self.key_waits, false);
        let k = self.code_key_bytes(u, key);
        if !self.key_waits { self.const_body_keys.insert(key.clone(), k.clone()); }
        self.key_waits |= outer;
        k
    }

    /// A value entry's certificate: complete (u8), the crates of its fast path (their idents and
    /// a hash of their whole fingerprints now: while it is the same, nothing the bodies are made
    /// of changed), and for a complete one each body by its identity with its code key. An
    /// incomplete certificate (the value ran code, or read one that did) holds only by the fast
    /// path over the crates its identity names (whose fingerprints cover their dependencies).
    /// With it, every crate it names.
    fn const_cert_bytes(&mut self, u: &Unit, own: &[u32], cert: &crate::jit::ConstCert) -> Option<(Vec<u8>, Vec<u32>)> {
        let mut complete = cert.complete;
        let mut items: Vec<(Vec<u8>, u128)> = Vec::new();
        let mut crates: Vec<u32> = own.to_vec();
        let mut idents: Vec<u128> = Vec::new();
        if complete {
            for k in &cert.keys {
                match self.const_body_key(u, k) {
                    Some((key, cr, bytes)) => {
                        crates.extend(cr);
                        items.push((bytes, key));
                    }
                    None => { complete = false; break; }
                }
            }
        }
        if complete {
            items.extend(cert.items.iter().cloned());
            idents.extend(cert.idents.iter().copied());
            items.sort_unstable();
            items.dedup();
        } else {
            items.clear();
        }
        for &c in &crates { idents.push(*self.crate_ident.get(c as usize)?); }
        idents.sort_unstable();
        idents.dedup();
        let mut e = E::default();
        e.u8(complete as u8);
        e.u32(idents.len() as u32);
        for &i in &idents { e.u128(i); }
        e.u128(self.cert_fps(&idents)?);
        e.u32(items.len() as u32);
        for (b, k) in items {
            e.bytes(&b);
            e.u128(k);
        }
        let named = idents.iter().map(|i| self.crate_by_ident.get(i).copied()).collect::<Option<Vec<u32>>>()?;
        Some((e.0, named))
    }

    pub fn record_const(&mut self, u: &Unit, def: DefId, args: &[TyId], addr: u64, cert: &crate::jit::ConstCert) -> Option<()> {
        if self.mode == Mode::ReadOnly { return None; }
        let (key, krate, own) = self.const_key(u, def, args)?;
        if self.pending_keys.contains(&key) || (self.has_index(&key) && !self.const_stale.contains(&key)) { return Some(()); }
        let SymKind::Data(idx) = u.syms.kind(u.data_sym(addr).id)? else { return None; };
        // A recursive compile can inspect this object before its initializer finishes.
        self.data_key.retain(|&(i, _), _| i != idx);
        self.data_why.remove(&idx);
        // the value was evaluated from bodies of crates the key's store crate may not see: the
        // store of one that sees them all (store_crate); the value's data goes there too
        let (mut payload, mut named) = self.const_cert_bytes(u, &own, cert)?;
        let krate = if self.sees_all(krate, &named) { krate } else {
            named.push(krate);
            self.store_crate(&named)?
        };
        let previous = self.cur_crate;
        self.cur_crate = krate;
        let data = self.data_entry(u, idx);
        self.cur_crate = previous;
        payload.extend_from_slice(&data?.to_le_bytes());
        self.pending_keys.insert(key);
        self.const_live.insert(key);
        self.push_pending(krate, NewEntry { key, kind: KIND_CONST, payload });
        Some(())
    }

    /// Value entry `payload`'s data key, when its certificate holds (fast path, or every body it
    /// names has the code key it had), with the certificate a reader takes in. None: it does
    /// not hold or does not decode.
    fn const_entry(&mut self, u: &mut Unit, payload: &[u8]) -> Option<(u128, crate::jit::ConstCert)> {
        let mut d = D { b: payload, p: 0 };
        let complete = d.u8()? == 1;
        let nc = d.u32()? as usize;
        let mut idents = Vec::with_capacity(nc.min(64));
        for _ in 0..nc { idents.push(d.u128()?); }
        let fps = d.u128()?;
        let fast = self.cert_fps(&idents) == Some(fps);
        if !fast && !complete { return None; }
        let n = d.u32()? as usize;
        let mut items = Vec::with_capacity(n.min(256));
        for _ in 0..n {
            let b = d.bytes()?;
            let want = d.u128()?;
            if !fast {
                let now = match self.recorded_key(b) {
                    Some(k) => k,
                    None => {
                        let key = unsafe { Linker::new(self) }.dec_fnkey(u, &mut D { b, p: 0 }, 0)?;
                        self.const_body_key(u, &key)?.0
                    }
                };
                if now != want { return None; }
            }
            items.push((b.to_vec(), want));
        }
        let data = u128::from_le_bytes(d.b.get(d.p..d.p + 16)?.try_into().ok()?);
        (d.p + 16 == payload.len()).then(|| (data, crate::jit::ConstCert { keys: Vec::new(), items, idents, complete }))
    }
}

/// Hydrate a completed immutable value, including relocations, with the cache
/// available to any initializer needed to resolve its symbols. The evaluation reading it (if
/// any) takes in its certificate; this run keeps it for later readers.
pub(crate) unsafe fn const_value(up: *mut Unit, def: DefId, args: &[TyId]) -> Option<u64> {
    let c = (&*up).cache.as_ref()?.get();
    let (key, _, _) = (&mut *c).const_key(&*up, def, args)?;
    let payload = {
        let (kind, payload) = (&*c).get(key)?;
        if kind != KIND_CONST { return None; }
        // (the store's mapping outlives this lookup: the payload is read before any write)
        std::slice::from_raw_parts(payload.as_ptr(), payload.len())
    };
    let Some((data, cert)) = (&mut *c).const_entry(&mut *up, payload) else {
        (&mut *c).const_stale.insert(key);
        return None;
    };
    let a = Linker::new(c).link_data(&mut *up, data)?;
    (&mut *c).const_live.insert(key);
    crate::jit::cert_take_in(&cert);
    let u = &mut *up;
    crate::zone_alloc::kept_with(|| u.const_certs.insert((def, args.to_vec()), cert));
    Some(a)
}

impl Cache {
    fn outcome_key(&self, u: &Unit, id: u32) -> u128 {
        let mut h = Sip128::new();
        h.str("warm-outcome");
        h.u128(self.cfg);
        h.str(&crate::syms::stable_fn_name(u, id));
        h.finish128()
    }

    /// Optional diagnostic ledger: retain cold evidence for the strict run's
    /// taxonomy. An ordinary cache without this evidence reports uncertainty.
    fn remember_outcome(&mut self, u: &Unit, id: u32, code_key: Option<u128>, reason: &str) {
        if !relax_codegen::warm::enabled() || self.mode == Mode::ReadOnly { return; }
        let key = self.outcome_key(u, id);
        if !self.pending_keys.insert(key) { return; }
        let krate = match u.fns[id as usize].key {
            FnKey::Inst(d, _) => u.prog.def(d).krate,
            _ => self.cur_crate,
        };
        let mut e = E::default();
        e.u128(code_key.unwrap_or(0));
        e.str(reason);
        self.push_pending(krate, NewEntry { key, kind: KIND_WARM_OUTCOME, payload: e.0 });
    }

    /// Why slot `id`'s lookup under `code_key` found no code, from the cold run's ledger, and the
    /// key a prior run recorded its code under when one did.
    fn miss_reason(&self, u: &Unit, id: u32, code_key: u128) -> (String, Option<u128>) {
        let outcome = self.get(self.outcome_key(u, id)).and_then(|(kind, bytes)| {
            if kind != KIND_WARM_OUTCOME { return None; }
            let mut d = D { b: &bytes, p: 0 };
            Some((d.u128()?, d.str()?.to_owned()))
        });
        match outcome {
            Some((old, reason)) if reason == "recorded" && old != code_key => ("cold record exists; lookup key changed".to_owned(), Some(old)),
            Some((old, reason)) if reason == "recorded" => ("cold record exists; code entry unavailable".to_owned(), Some(old)),
            Some((_, reason)) => (reason, None),
            None => ("no standalone cold lookup/record observed; precise cause unresolved".to_owned(), None),
        }
    }
}

#[cfg(test)]
mod prune_tests {
    use super::*;

    /// `makepad clean -p`: the app crate's stores and its program's graph stores (every
    /// generation); the shared crates' stores and another app's graph stay.
    #[test]
    fn app_store_files_are_the_apps_own() {
        isolated_test!(app_store_files_are_the_apps_own);
        let dir = std::env::temp_dir().join(format!("relax-appfiles-{}-{}", std::process::id(), crate::clock::wall_ns()));
        std::fs::create_dir_all(&dir).unwrap();
        let put = |name: &str, kind: u32, payload: Vec<u8>| -> PathBuf {
            let p = dir.join(name);
            crate::store::append(&p, vec![NewEntry { key: 7, kind, payload }], false).unwrap();
            p
        };
        let graph = |identity: u128, app: &str| crate::crate_image::encode(&crate::crate_image::GraphImage {
            head: crate::crate_image::GraphHead { identity, crates: vec![(("core".into(), "/s/core/lib.rs".into(), false), 1), ((app.into(), format!("/w/{app}/main.rs"), false), 2)], inputs: Vec::new(), stamps: Vec::new(), probes: Vec::new() }, demand_image: None,
        });
        let own = put("calc_app-0000000000000001.rcs", KIND_DATA, vec![1]);
        let own_gen = crate::store::gen_path(&own, 1);
        std::fs::copy(&own, &own_gen).unwrap();
        let shared = put("core-0000000000000002.rcs", KIND_DATA, vec![2]);
        let longer = put("calc_app_extra-0000000000000003.rcs", KIND_DATA, vec![3]);
        let g_own = put("front_graph-0000000000000004.rcs", KIND_FRONT_GRAPH, graph(11, "calc_app"));
        let g_other = put("front_graph-0000000000000005.rcs", KIND_FRONT_GRAPH, graph(12, "other_app"));
        let c_own = collected::path(&dir, 11);
        std::fs::copy(&g_own, &c_own).unwrap();
        let c_other = collected::path(&dir, 12);
        std::fs::copy(&g_other, &c_other).unwrap();
        let mut want = vec![own.clone(), own_gen.clone(), g_own.clone(), c_own.clone()];
        want.sort();
        assert_eq!(app_store_files(&dir, "calc_app"), want);
        for p in [own, own_gen, shared, longer, g_own, g_other, c_own, c_other] {
            std::fs::remove_file(p).unwrap();
        }
        // the folder also holds this process's live lock (store::hold_build)
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A running pass `token` that touched the stores `names` in store folder `dir`, as
    /// store::open_pass records one: running while the returned lock lives.
    fn other_pass(dir: &std::path::Path, token: &str, names: &[&str]) -> std::fs::File {
        let passes = dir.join("passes");
        std::fs::create_dir_all(&passes).unwrap();
        std::fs::write(passes.join(token), names.iter().map(|n| format!("{n}\n")).collect::<String>()).unwrap();
        let held = std::fs::File::create(passes.join(format!("{token}.held"))).unwrap();
        held.lock_shared().unwrap();
        held
    }

    /// Prune: with room on the volume only a store no run used for UNUSED_FOR goes; short of room
    /// the least recently used go first, never this run's nor one a running pass touched, however
    /// old its stamp; an ended pass's record goes and protects nothing; evicted.log says what went
    /// and why; a rewritten store's older generation goes.
    #[test]
    fn a_runs_and_a_running_pass_stores_stay_and_stale_ones_go_first() {
        isolated_test!(a_runs_and_a_running_pass_stores_stay_and_stale_ones_go_first);
        let root = std::env::temp_dir().join(format!("relax-prune-{}-{}", std::process::id(), crate::clock::wall_ns()));
        let dir = root.join("cache");
        std::fs::create_dir_all(&dir).unwrap();
        let day = 24 * 3600;
        let store = |name: &str, age_s: u64| -> PathBuf {
            let p = dir.join(name);
            crate::store::append(&p, vec![NewEntry { key: 1, kind: KIND_DATA, payload: vec![7; 4096] }], true).unwrap();
            let t = std::time::SystemTime::now() - std::time::Duration::from_secs(age_s);
            std::fs::File::options().write(true).open(&p).unwrap().set_modified(t).unwrap();
            p
        };
        // this run's stores carry the oldest stamps, and still are never evicted
        let used = [store("bitflags-0000000000000001.rcs", 9 * day), store("memchr-0000000000000002.rcs", 3 * day)];
        let stale_old = store("bitflags-00000000000000aa.rcs", 2 * day);
        let stale_new = store("memchr-00000000000000bb.rcs", day);
        // touched by another pass that still runs (a `check -p` package checked an hour ago)
        let pass_used = store("amp-00000000000000cc.rcs", 3600);
        let unused = store("unused-00000000000000ee.rcs", 8 * day);
        let pass = other_pass(&dir, "4242", &["amp-00000000000000cc.rcs"]);
        let live: HashSet<PathBuf> = used.iter().cloned().collect();
        let all: u64 = [&used[0], &used[1], &stale_old, &stale_new, &pass_used, &unused].iter().map(|p| std::fs::metadata(p).unwrap().len()).sum();
        // room on the volume: only what no run used for a week goes (not this run's, 9 days old)
        let (before, after) = prune(&root, &live, &HashSet::new(), &[], Some(0));
        assert_eq!(before, all);
        assert!(!unused.exists(), "no run used it for 8 days");
        assert!(used.iter().all(|p| p.exists()) && stale_old.exists() && stale_new.exists() && pass_used.exists());
        // short of a byte: the least recently used one not in use goes
        prune(&root, &live, &HashSet::new(), &[], Some(1));
        assert!(!stale_old.exists());
        assert!(stale_new.exists());
        // short of everything: every unused store goes; the run's own and the running pass's stay
        let (_, after_all) = prune(&root, &live, &HashSet::new(), &[], Some(u64::MAX));
        assert!(!stale_new.exists());
        assert!(used.iter().all(|p| p.exists()), "this run's");
        assert!(pass_used.exists(), "a running pass's");
        assert!(after_all < after);
        // the pass ends: its record goes at the next prune, and its stores may go
        drop(pass);
        prune(&root, &live, &HashSet::new(), &[], Some(0));
        assert!(!dir.join("passes/4242").exists() && !dir.join("passes/4242.held").exists(), "an ended pass's record goes");
        assert!(pass_used.exists(), "with room, used an hour ago: it stays");
        prune(&root, &live, &HashSet::new(), &[], Some(u64::MAX));
        assert!(!pass_used.exists());
        let log = std::fs::read_to_string(dir.join("evicted.log")).unwrap();
        let line = |n: &str| log.lines().find(|l| l.contains(n)).unwrap_or_else(|| panic!("{n} in evicted.log:\n{log}")).to_string();
        assert!(line("unused-00000000000000ee.rcs").ends_with("no run used it for 8 days"), "{log}");
        assert!(line("bitflags-00000000000000aa.rcs").ends_with("asked to free 1 bytes"), "{log}");
        assert!(line("amp-00000000000000cc.rcs").contains(&format!("pid {} pass {}:", std::process::id(), crate::store::pass_token())), "{log}");
        // a rewritten store's older generation goes at the next prune (also a store this run
        // uses), unless this run itself reads that generation file
        let stale_gen = store("serde-00000000000000dd.rcs", 60);
        std::fs::copy(&stale_gen, crate::store::gen_path(&stale_gen, 1)).unwrap();
        let used_gen = crate::store::gen_path(&used[0], 1);
        std::fs::copy(&used[0], &used_gen).unwrap();
        let used_gen1 = crate::store::gen_path(&used[1], 1);
        std::fs::copy(&used[1], &used_gen1).unwrap();
        let open: HashSet<PathBuf> = [used[0].clone()].into_iter().collect();
        prune(&root, &live, &open, &[], Some(0));
        assert!(!stale_gen.exists() && crate::store::gen_path(&stale_gen, 1).exists());
        assert!(used[0].exists() && used_gen.exists());
        assert!(!used[1].exists() && used_gen1.exists());
        // the folder also holds this process's live lock (store::hold_build) and pass record
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Store sets: a program's run names its store per role; a crate store the previous run's set
    /// named that the program's set no longer names (an edit changed the crate's fingerprint, a
    /// crate left the program) goes unless another program's set or a graph's demand parts name it
    /// -- once no running pass uses it, also at a later prune (the retiring list); a run store
    /// no store refers to goes; a store no set ever named stays (age and room decide).
    #[test]
    fn replaced_crate_stores_retire_by_store_sets() {
        isolated_test!(replaced_crate_stores_retire_by_store_sets);
        let root = std::env::temp_dir().join(format!("relax-sets-{}-{}", std::process::id(), crate::clock::wall_ns()));
        let dir = root.join("cache");
        let seed = root.join("writer");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&seed).unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        let stamp = |p: &PathBuf, t: std::time::SystemTime| std::fs::File::options().write(true).open(p).unwrap().set_modified(t).unwrap();
        let store = |name: &str, entries: Vec<NewEntry>| -> PathBuf {
            let p = dir.join(name);
            // Stores left by a previous process of this build. This prune has no writer lock.
            crate::store::append(&seed.join(name), entries, true).unwrap();
            std::fs::rename(seed.join(name), &p).unwrap();
            stamp(&p, old);
            p
        };
        let data = || vec![NewEntry { key: 1, kind: KIND_DATA, payload: vec![7; 64] }];
        let reference = |run: &str| vec![NewEntry { key: 2, kind: KIND_FRONT_REF, payload: front_run::encode_ref(&crate::parser::ImageLoc { store: run.into(), key: 9 }) }];
        let run_kept = store("front_run-00000000000000a1.rcs", data());
        let run_dead = store("front_run-00000000000000a2.rcs", data());
        let code_v1 = store("widgets-0000000000000001.rcs", data());
        let code_v2 = store("widgets-0000000000000011.rcs", data());
        let front_v1 = store("widgets-0000000000000021.rcs", reference("front_run-00000000000000a1.rcs"));
        let front_v2 = store("widgets-0000000000000031.rcs", data());
        let removed = store("removed-0000000000000004.rcs", data());
        let shared_v1 = store("shared-0000000000000005.rcs", data());
        let shared_v2 = store("shared-0000000000000015.rcs", data());
        let unnamed = store("unnamed-0000000000000006.rcs", data());
        // a retained demand part still takes images from the old front store of `parted`
        let parted_v1 = store("parted-0000000000000007.rcs", data());
        let parted_v2 = store("parted-0000000000000017.rcs", data());
        let graph = store("front_graph-0000000000000008.rcs", vec![NewEntry { key: 3, kind: KIND_DEMAND_STORES, payload: b"parted-0000000000000007.rcs\n".to_vec() }]);
        let graph_v1 = store("front_graph-0000000000000018.rcs", data());
        let collected_v1 = store("collected_graph-0000000000000019.rcs", data());
        let collected_v2 = store("collected_graph-0000000000000009.rcs", data());
        let me = crate::store::this_build();
        let prog = program_store_set(0x5eed, 1, true, vec![]);
        let other = program_store_set(0x5eed, 2, false, vec![]);
        let sets = dir.join("sets");
        pack::ensure_private_dir(&sets).unwrap();
        std::fs::write(sets.join(format!("{me:016x}-{prog:016x}")), "code w widgets-0000000000000001.rcs\nfront w widgets-0000000000000021.rcs\ncode r removed-0000000000000004.rcs\ncode s shared-0000000000000005.rcs\nfront p parted-0000000000000007.rcs\ngraph front_graph-0000000000000018.rcs\ncollected collected_graph-0000000000000019.rcs\n").unwrap();
        // The same program in the other parser mode still uses the old `shared`.
        std::fs::write(sets.join(format!("{me:016x}-{other:016x}")), "code s shared-0000000000000005.rcs\n").unwrap();
        let roles: std::collections::BTreeMap<String, String> = [("code w", "widgets-0000000000000011.rcs"), ("front w", "widgets-0000000000000031.rcs"),
            ("code s", "shared-0000000000000015.rcs"), ("front p", "parted-0000000000000017.rcs"), ("graph", "front_graph-0000000000000008.rcs"),
            ("collected", "collected_graph-0000000000000009.rcs")].into_iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
        let live: HashSet<PathBuf> = [code_v2.clone(), front_v2.clone(), parted_v2.clone(), graph.clone()].into_iter().collect();
        // a replaced store another running pass uses stays for now
        let pass = other_pass(&dir, "4243", &["removed-0000000000000004.rcs"]);
        prune(&root, &live, &HashSet::new(), &[(prog, roles.clone())], Some(0));
        assert!(!code_v1.exists() && !front_v1.exists(), "replaced crate stores go");
        assert!(!graph_v1.exists() && !collected_v1.exists() && graph.exists() && collected_v2.exists(), "only the replaced graphs go");
        assert!(parted_v1.exists(), "a demand part takes images from it");
        assert!(removed.exists(), "a running pass uses it");
        assert!(shared_v1.exists(), "another program's set names it");
        assert!(code_v2.exists() && front_v2.exists() && shared_v2.exists());
        assert!(unnamed.exists(), "never named: age and room decide");
        assert!(!run_kept.exists() && !run_dead.exists(), "run stores: go once no store refers to them (front_v1 went)");
        let set = std::fs::read_to_string(sets.join(format!("{me:016x}-{prog:016x}"))).unwrap();
        assert_eq!(set, "code s shared-0000000000000015.rcs\ncode w widgets-0000000000000011.rcs\ncollected collected_graph-0000000000000009.rcs\nfront p parted-0000000000000017.rcs\nfront w widgets-0000000000000031.rcs\ngraph front_graph-0000000000000008.rcs\n");
        assert_eq!(std::fs::read_to_string(sets.join(format!("{me:016x}.retiring"))).unwrap(), "parted-0000000000000007.rcs\nremoved-0000000000000004.rcs\n");
        // later: the pass that used the retiring store ended, and it goes; the other program dropping `shared` too lets it go
        drop(pass);
        std::fs::write(sets.join(format!("{me:016x}-{other:016x}")), "code s shared-0000000000000015.rcs\n").unwrap();
        let roles2 = roles.clone();
        prune(&root, &live, &HashSet::new(), &[(prog, roles)], Some(0));
        assert!(!removed.exists());
        assert!(shared_v1.exists(), "dropped by the other program without a run of it here: not on the list");
        // the part was encoded again against the new store: the old one goes
        crate::store::append(&graph, vec![NewEntry { key: 3, kind: KIND_DEMAND_STORES, payload: b"parted-0000000000000017.rcs\n".to_vec() }], true).unwrap();
        stamp(&graph, old);
        prune(&root, &live, &HashSet::new(), &[(prog, roles2)], Some(0));
        assert!(!parted_v1.exists());
        assert_eq!(std::fs::read_to_string(sets.join(format!("{me:016x}.retiring"))).unwrap(), "");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn retired_runs_follow_cross_build_references_and_keep_only_committed_bytes() {
        isolated_test!(retired_runs_follow_cross_build_references_and_keep_only_committed_bytes);
        use crate::store::{Appended, RunStore};
        let root = std::env::temp_dir().join(format!("relax-prune-runs-{}-{}", std::process::id(), pack::nonce()));
        let (dir, seed) = (root.join("cache"), root.join("writer"));
        for d in [&dir, &seed] { pack::ensure_private_dir(d).unwrap(); }
        let source = RunStore::create(&seed, RUN_STORE_FAMILY, 2).unwrap();
        let append = |key, bytes: &[u8]| match source.append(key, KIND_FRONT, bytes.len(), &|out| out.write_all(bytes)) {
            Appended::Done(key, _) => key,
            _ => panic!("write a run image"),
        };
        let me = crate::store::this_build();
        let (idle, other) = (me ^ 1, me ^ 2);
        let snapshot = |id, build| {
            let p = dir.join(format!("front_run-{id:016x}.rcs"));
            std::fs::copy(&source.path, &p).unwrap();
            crate::store::set_build_for_test(&p, build);
            p
        };
        let image = append(1, b"committed");
        let empty = snapshot(1, idle);
        source.commit().unwrap();
        let end = source.path.metadata().unwrap().len();
        append(2, b"uncommitted");
        let len = source.path.metadata().unwrap().len();
        assert!(end < len);
        let (kept, orphan, mine, running, live, open, pass, locked) = (
            snapshot(2, idle), snapshot(3, idle), snapshot(4, me), snapshot(5, other),
            snapshot(6, idle), snapshot(7, idle), snapshot(8, idle), snapshot(9, idle),
        );
        let owner = dir.join("crate-0000000000000001.rcs");
        let seed_owner = seed.join(owner.file_name().unwrap());
        let loc = crate::parser::ImageLoc { store: kept.file_name().unwrap().to_str().unwrap().into(), key: image };
        crate::store::append(&seed_owner, vec![NewEntry { key: 1, kind: KIND_FRONT_REF, payload: front_run::encode_ref(&loc) }], false).unwrap();
        std::fs::copy(&seed_owner, &owner).unwrap();
        crate::store::set_build_for_test(&owner, other);
        crate::store::hold_build(&dir);
        // Simulate a sibling process of this same build holding its own shared lock on live/<me>.
        let me_sibling = std::fs::OpenOptions::new().read(true).write(true).open(dir.join("live").join(format!("{me:016x}"))).unwrap();
        me_sibling.lock_shared().unwrap();
        let other_lock = std::fs::File::create(dir.join("live").join(format!("{other:016x}"))).unwrap();
        other_lock.lock_shared().unwrap();
        let pass_lock = other_pass(&dir, "4245", &[pass.file_name().unwrap().to_str().unwrap()]);
        let writer = |p: &PathBuf| {
            let f = std::fs::File::options().read(true).write(true).open(p).unwrap();
            f.lock().unwrap();
            f
        };
        let (owner_lock, run_lock) = (writer(&owner), writer(&locked));
        assert!(!crate::store::delete_checked(&owner), "eviction must leave a referrer with an active writer");
        let live_set = [live.clone()].into_iter().collect();
        let open_set = [open.clone()].into_iter().collect();
        let prune_runs = || prune(&root, &live_set, &open_set, &[], Some(0));
        let (before, after) = prune_runs();
        assert!(orphan.exists(), "a writer may publish a reference to this run");
        assert!(!empty.exists(), "a writer that crashed without a commit left no usable image");
        assert_eq!(kept.metadata().unwrap().len(), end);
        assert_eq!(orphan.metadata().unwrap().len(), end);
        for p in [&mine, &running, &live, &open, &pass, &locked] {
            assert_eq!(p.metadata().unwrap().len(), len, "protected run {}", p.display());
        }
        assert_eq!(before - after, end + 2 * (len - end), "the empty run and two tails");
        drop(owner_lock);
        assert_eq!(prune_runs(), (after, after - end));
        assert!(!orphan.exists(), "retry the reference scan after the writer exits");
        let mapped = Store::open_unmarked(&kept).unwrap();
        assert_eq!(mapped.get_checked(image).unwrap().1, b"committed", "another build's reference resolves after trimming");
        drop((mapped, run_lock, pass_lock, other_lock));
        let old = std::time::SystemTime::now() - 2 * OTHER_UNUSED_FOR;
        std::fs::File::options().write(true).open(&owner).unwrap().set_modified(old).unwrap();
        let owner_len = owner.metadata().unwrap().len();
        let (before, after) = prune_runs();
        assert!(!locked.exists() && !pass.exists() && !running.exists(), "released guards permit reclamation");
        assert!(!owner.exists() && !kept.exists(), "the final owner ages out and its image goes in the same prune");
        assert_eq!(before - after, 3 * len + owner_len + end);
        assert!(mine.exists(), "while a sibling process of this build holds live/<me>, mine stays");
        drop(me_sibling);
        #[cfg(unix)]
        {
            // Even while this process still holds its own `hold_build(&dir)`, once no sibling
            // process runs it reclaims unreferenced `front_run` stores of its own build.
            let (before_mine, after_mine) = prune_runs();
            assert!(!mine.exists(), "sole process of this build reclaims its own unreferenced front_run");
            assert_eq!(before_mine - after_mine, len);
        }
        drop(source);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A shared code folder is kept by use alone (prune_shared): two checkouts of one program that
    /// name different views of a crate (their store sets would retire each other's store) keep both
    /// stores, and no store set is written there; with room every build's stores stay; short of
    /// room the least recently used go first, never this run's or a running build's.
    #[test]
    fn a_shared_code_folder_is_pruned_by_use_alone() {
        isolated_test!(a_shared_code_folder_is_pruned_by_use_alone);
        let root = std::env::temp_dir().join(format!("relax-shared-prune-{}-{}", std::process::id(), crate::clock::wall_ns()));
        let dir = root.join("cache");
        std::fs::create_dir_all(&dir).unwrap();
        let store = |name: &str, age_s: u64, build: Option<u64>| -> PathBuf {
            let p = dir.join(name);
            crate::store::append(&p, vec![NewEntry { key: 1, kind: KIND_DATA, payload: vec![7; 4096] }], true).unwrap();
            if let Some(b) = build {
                crate::store::set_build_for_test(&p, b);
            }
            let t = std::time::SystemTime::now() - std::time::Duration::from_secs(age_s);
            std::fs::File::options().write(true).open(&p).unwrap().set_modified(t).unwrap();
            p
        };
        let me = crate::store::this_build();
        let (idle, alive) = (me ^ 0x1111, me ^ 0x2222);
        let view_a = store("dep-00000000000000a1.rcs", 3000, None);
        let view_b = store("dep-00000000000000b1.rcs", 2000, None);
        let other = store("core-00000000000000c1.rcs", 4000, Some(idle));
        let running = store("core-00000000000000d1.rcs", 5000, Some(alive));
        let used = store("std-00000000000000e1.rcs", 6000, None);
        let lock = std::fs::File::create(dir.join("live").join(format!("{alive:016x}"))).unwrap();
        lock.lock_shared().unwrap();
        let live: HashSet<PathBuf> = [used.clone()].into_iter().collect();
        let name = |p: &PathBuf| p.file_name().unwrap().to_string_lossy().into_owned();
        // checkouts a, b, a of one program (one program identity), each naming its view of dep
        for view in [&view_a, &view_b, &view_a] {
            let roles: std::collections::BTreeMap<String, String> = [("code dep".to_string(), name(view))].into_iter().collect();
            crate::store::note_program(0x5eed, &roles);
            prune_shared_with(&root, &live, &HashSet::new(), Some(0));
        }
        assert!(view_a.exists() && view_b.exists(), "neither checkout's view of dep retires the other's");
        assert!(!dir.join("sets").exists(), "no store sets in a shared folder");
        assert!(other.exists() && running.exists() && used.exists(), "with room every build's stores stay");
        prune_shared_with(&root, &live, &HashSet::new(), Some(1));
        assert!(!other.exists(), "short of room the least recently used store not in use goes first");
        assert!(view_a.exists() && view_b.exists());
        prune_shared_with(&root, &live, &HashSet::new(), Some(u64::MAX));
        assert!(!view_a.exists() && !view_b.exists(), "down to what is in use");
        assert!(used.exists() && running.exists(), "this run's store and a running build's stay");
        drop(lock);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Another build's stores stay until no run of it used them for OTHER_UNUSED_FOR -- a read of
    /// this build (a crate's front images are looked for in every store of the crate) stamps none
    /// of them, so they age out however often later builds read them -- or until the volume needs
    /// their room, as this build's do: least recently used first, never while a process of that
    /// build runs (it holds that build's live lock, store::hold_build) nor while a running pass
    /// uses them. A build with no store left loses its sets and lock file.
    #[test]
    fn other_builds_stores_stay_until_unused_for_a_day_or_their_room_is_needed() {
        isolated_test!(other_builds_stores_stay_until_unused_for_a_day_or_their_room_is_needed);
        let root = std::env::temp_dir().join(format!("relax-retire-{}-{}", std::process::id(), crate::clock::wall_ns()));
        let dir = root.join("cache");
        std::fs::create_dir_all(&dir).unwrap();
        let store = |name: &str, age_s: u64, build: Option<u64>| -> PathBuf {
            let p = dir.join(name);
            crate::store::append(&p, vec![NewEntry { key: 1, kind: KIND_DATA, payload: vec![7; 4096] }], true).unwrap();
            if let Some(b) = build {
                crate::store::set_build_for_test(&p, b);
            }
            let t = std::time::SystemTime::now() - std::time::Duration::from_secs(age_s);
            std::fs::File::options().write(true).open(&p).unwrap().set_modified(t).unwrap();
            p
        };
        let me = crate::store::this_build();
        let (idle, alive) = (me ^ 0x1111, me ^ 0x2222);
        let mine_old = store("core-0000000000000001.rcs", 3000, None);
        let mine_used = store("alloc-0000000000000002.rcs", 3600, None);
        let other_old = store("core-00000000000000a1.rcs", 3600, Some(idle));
        // written before headers named their build
        let unnamed = store("std-00000000000000a2.rcs", 4000, Some(0));
        let other_running = store("core-00000000000000b1.rcs", 5000, Some(alive));
        let other_stamped = store("core-00000000000000c1.rcs", 60, Some(me ^ 0x4444));
        // stores of an older store format: no build of this one reads them, so with room too they
        // go once no run stamped them for UNNAMED_KEPT, a run store as well
        let older = |name: &str, age_s: u64| -> PathBuf {
            let p = store(name, age_s, None);
            let mut b = std::fs::read(&p).unwrap();
            b[4..8].copy_from_slice(&(crate::store::FORMAT - 1).to_le_bytes());
            std::fs::write(&p, b).unwrap();
            std::fs::File::options().write(true).open(&p).unwrap().set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(age_s)).unwrap();
            p
        };
        let (older_idle, older_run, older_stamped) = (older("serde-00000000000000d1.rcs", 1200), older("front_run-00000000000000d2.rcs", 1200), older("serde-00000000000000d3.rcs", 60));
        assert_eq!((crate::store::build_of(&older_idle), crate::store::format_of(&older_idle)), (None, Some(crate::store::FORMAT - 1)));
        // a pass of that build runs and uses it
        let pass = other_pass(&dir, "4244", &["core-00000000000000c1.rcs"]);
        assert_eq!(crate::store::build_of(&mine_old), Some(me));
        assert_eq!(crate::store::build_of(&other_running), Some(alive));
        // a process of build `alive` (its lock, as hold_build takes it)
        std::fs::create_dir_all(dir.join("live")).unwrap();
        let lock = std::fs::File::create(dir.join("live").join(format!("{alive:016x}"))).unwrap();
        lock.lock_shared().unwrap();
        // an ended build's lock file and sets with no stores left; one with stores keeps them
        let ended = dir.join("live").join(format!("{:016x}", me ^ 0x3333));
        std::fs::File::create(&ended).unwrap();
        std::fs::File::create(dir.join("live").join(format!("{idle:016x}"))).unwrap();
        let sets = dir.join("sets");
        pack::ensure_private_dir(&sets).unwrap();
        let (ended_set, idle_set) = (sets.join(format!("{:016x}-{:016x}", me ^ 0x3333, 1)), sets.join(format!("{idle:016x}-{:016x}", 1)));
        std::fs::write(&ended_set, "").unwrap();
        std::fs::write(&idle_set, "").unwrap();
        // unused for two days: another build's store this build reads (a cross-build front lookup
        // opens it and marks it used), this build's own, and a running build's
        // (copied to a name this process never wrote: a store it wrote is its own already, and
        // only a store's first use in a process stamps it)
        let day = 24 * 3600;
        let unseen = |name: &str, build: Option<u64>| -> PathBuf {
            let made = store(&format!("{name}-ffffffffffffffff.rcs"), 0, build);
            let p = dir.join(format!("{name}-00000000000000e1.rcs"));
            std::fs::write(&p, std::fs::read(&made).unwrap()).unwrap();
            std::fs::remove_file(&made).unwrap();
            std::fs::File::options().write(true).open(&p).unwrap().set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(2 * day)).unwrap();
            p
        };
        let (other_read, mine_read) = (unseen("core", Some(idle)), unseen("alloc", None));
        let other_aged_running = store("core-00000000000000e3.rcs", 2 * day, Some(alive));
        let age = |p: &PathBuf| std::fs::metadata(p).unwrap().modified().unwrap().elapsed().unwrap_or_default().as_secs();
        for p in [&other_read, &mine_read] {
            let st = crate::store::Store::open_unmarked(p).expect("the store opens");
            st.mark_used();
        }
        assert!(age(&other_read) >= 2 * day - 60, "a read of this build leaves another build's stamp as it was");
        assert!(age(&mine_read) < 60, "a store of this build is stamped used");
        let live: HashSet<PathBuf> = [mine_used.clone()].into_iter().collect();
        prune(&root, &live, &HashSet::new(), &[], Some(0));
        assert!(!other_read.exists(), "another build's store no run of it used for a day goes, with room too, though this build read it");
        assert!(mine_read.exists() && other_aged_running.exists(), "this build's stays for UNUSED_FOR; a running build's always");
        assert!(std::fs::read_to_string(dir.join("evicted.log")).unwrap().contains("core-00000000000000e1.rcs 0 MB, last used 48 h ago: another build's, no run used it for 48 h"));
        assert!(!older_idle.exists() && !older_run.exists(), "an older format's idle stores go, with room too");
        assert!(older_stamped.exists(), "one a run stamped within UNNAMED_KEPT stays");
        assert!(std::fs::read_to_string(dir.join("evicted.log")).unwrap().contains("serde-00000000000000d1.rcs 0 MB, last used 0 h ago: an older store format"));
        assert!(other_old.exists() && unnamed.exists() && other_running.exists() && other_stamped.exists(), "with room every build's stores stay");
        assert!(idle_set.exists(), "and what names them");
        assert!(mine_old.exists() && mine_used.exists());
        assert!(dir.join("live").join(format!("{me:016x}")).exists(), "this process holds its build's lock");
        assert!(!ended_set.exists(), "an ended build's sets go with its last store");
        #[cfg(unix)]
        assert!(!ended.exists(), "and its lock file");
        // short of room, the least recently used go first, whichever build wrote them
        prune(&root, &live, &HashSet::new(), &[], Some(1));
        assert!(!unnamed.exists(), "the oldest not running goes first");
        assert!(other_old.exists() && mine_old.exists());
        assert!(other_running.exists(), "older, but its build runs");
        // down to what is in use: this run's, a running pass's, a running build's
        prune(&root, &live, &HashSet::new(), &[], Some(u64::MAX));
        assert!(!other_old.exists() && !mine_old.exists());
        assert!(!idle_set.exists(), "prune took that build's last store: its sets go");
        assert!(mine_used.exists() && other_stamped.exists() && other_running.exists());
        // that build's process and the pass end: prune may take their stores now
        drop((lock, pass));
        prune(&root, &live, &HashSet::new(), &[], Some(u64::MAX));
        assert!(!other_running.exists() && !other_stamped.exists() && !other_aged_running.exists());
        #[cfg(unix)]
        assert!(!dir.join("live").join(format!("{alive:016x}")).exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn superseded_inactive_builds_aged_mine_runs_and_stale_generations_are_reclaimed() {
        isolated_test!(superseded_inactive_builds_aged_mine_runs_and_stale_generations_are_reclaimed);
        use crate::store::RunStore;
        let root = std::env::temp_dir().join(format!("relax-prune-superseded-{}-{}", std::process::id(), pack::nonce()));
        let (dir, seed) = (root.join("cache"), root.join("seed"));
        for d in [&dir, &seed] { pack::ensure_private_dir(d).unwrap(); }
        let stamp = |p: &PathBuf, age_s: u64| {
            let t = std::time::SystemTime::now() - std::time::Duration::from_secs(age_s);
            std::fs::File::options().write(true).open(p).unwrap().set_modified(t).unwrap();
        };
        let mk_store = |name: &str, age_s: u64, build: u64, entries: Vec<NewEntry>| -> PathBuf {
            let p = dir.join(name);
            crate::store::append(&p, entries, true).unwrap();
            crate::store::set_build_for_test(&p, build);
            stamp(&p, age_s);
            p
        };
        let data = || vec![NewEntry { key: 1, kind: KIND_DATA, payload: vec![7; 4096] }];
        let me = crate::store::this_build();
        let (b_fresh, b1, b2, b3, b4, alive) = (me ^ 0x101, me ^ 0x102, me ^ 0x103, me ^ 0x104, me ^ 0x105, me ^ 0x106);

        // Create a committed front_run seed so snapshots look like real RunStores.
        let run_seed = RunStore::create(&seed, RUN_STORE_FAMILY, 2).unwrap();
        let img_key = match run_seed.append(1, KIND_FRONT, 9, &|out| out.write_all(b"committed")) {
            crate::store::Appended::Done(k, _) => k,
            _ => panic!("write run image"),
        };
        run_seed.commit().unwrap();
        let mk_run = |name: &str, age_s: u64, build: u64| -> PathBuf {
            let p = dir.join(name);
            std::fs::copy(&run_seed.path, &p).unwrap();
            crate::store::set_build_for_test(&p, build);
            stamp(&p, age_s);
            p
        };

        let s_fresh = mk_store("core-0000000000000101.rcs", 60, b_fresh, data());
        let s_b1 = mk_store("core-0000000000000102.rcs", 1200, b1, data());
        let s_b2 = mk_store("core-0000000000000103.rcs", 1800, b2, data());
        let s_b3 = mk_store("core-0000000000000104.rcs", 2400, b3, data());
        let b4_run = mk_run("front_run-0000000000000105.rcs", 3000, b4);
        let loc = crate::parser::ImageLoc { store: b4_run.file_name().unwrap().to_str().unwrap().into(), key: img_key };
        let s_b4 = mk_store("core-0000000000000105.rcs", 3000, b4, vec![
            NewEntry { key: 2, kind: KIND_FRONT_REF, payload: front_run::encode_ref(&loc) },
        ]);
        let s_alive = mk_store("core-0000000000000106.rcs", 4000, alive, data());

        // Sets and live lock files for superseded build b4, plus running lock for alive.
        let sets = dir.join("sets");
        pack::ensure_private_dir(&sets).unwrap();
        let b4_set = sets.join(format!("{b4:016x}-0000000000000001"));
        std::fs::write(&b4_set, "").unwrap();
        std::fs::create_dir_all(dir.join("live")).unwrap();
        let b4_live = dir.join("live").join(format!("{b4:016x}"));
        std::fs::File::create(&b4_live).unwrap();
        let alive_lock = std::fs::File::create(dir.join("live").join(format!("{alive:016x}"))).unwrap();
        alive_lock.lock_shared().unwrap();

        // Simulate a sibling process of `me` running while `me` has an aged unreferenced front_run
        // (> UNNAMED_KEPT) and a fresh unreferenced front_run (< UNNAMED_KEPT).
        crate::store::hold_build(&dir);
        let me_sibling = std::fs::OpenOptions::new().read(true).write(true).open(dir.join("live").join(format!("{me:016x}"))).unwrap();
        me_sibling.lock_shared().unwrap();
        let mine_aged = mk_run("front_run-0000000000000201.rcs", 1200, me);
        let mine_fresh = mk_run("front_run-0000000000000202.rcs", 30, me);

        prune(&root, &HashSet::new(), &HashSet::new(), &[], Some(0));

        assert!(s_fresh.exists() && s_b1.exists(), "newest MAX_OTHER_BUILDS (2) inactive other builds stay");
        assert!(s_alive.exists(), "running other build stays regardless of age");
        assert!(!s_b2.exists() && !s_b3.exists() && !s_b4.exists(), "superseded inactive builds beyond MAX_OTHER_BUILDS go");
        assert!(!b4_run.exists(), "front_run owned only by a superseded build goes in the same prune");
        assert!(!b4_set.exists(), "superseded build's sets go with its last store");
        #[cfg(unix)]
        assert!(!b4_live.exists(), "superseded build's live lock file goes with its last store");
        assert!(std::fs::read_to_string(dir.join("evicted.log")).unwrap().contains("another superseded build's"));
        assert!(!mine_aged.exists(), "unreferenced aged front_run of this build goes even while a sibling runs");
        assert!(mine_fresh.exists(), "fresh front_run of this build stays while a sibling runs");

        // Mid-run generation retirement: retire_replaced_unused removes older generations while
        // keeping the latest generation and any older generation currently open in this process.
        let gen0 = dir.join("genpkg-0000000000000001.rcs");
        let gen1 = dir.join("genpkg-0000000000000001.rcs.1");
        let gen2 = dir.join("genpkg-0000000000000001.rcs.2");
        crate::store::append(&gen0, data(), true).unwrap();
        std::fs::copy(&gen0, &gen1).unwrap();
        std::fs::copy(&gen0, &gen2).unwrap();
        // A separate store whose gen 0 IS opened/mapped in this process must keep gen 0.
        let open0 = dir.join("openpkg-0000000000000002.rcs");
        let open1 = dir.join("openpkg-0000000000000002.rcs.1");
        let open2 = dir.join("openpkg-0000000000000002.rcs.2");
        crate::store::append(&open0, data(), true).unwrap();
        let _mapped_open0 = Store::open(&open0).unwrap();
        std::fs::copy(&open0, &open1).unwrap();
        std::fs::copy(&open0, &open2).unwrap();
        retire_replaced_unused(&dir);
        assert!(!gen0.exists() && !gen1.exists() && gen2.exists(), "older unused generations go while latest stays");
        assert!(open0.exists() && !open1.exists() && open2.exists(), "mapped older generation stays while unmapped middle generation goes");

        drop((me_sibling, alive_lock, run_seed));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn link_meta_cache_matches_live_scan_and_allocators() {
        isolated_test!(link_meta_cache_matches_live_scan_and_allocators);
        let mut session = crate::Session::default();
        session.options.tier1 = false;
        session.options.tyck_ahead = false;
        let session = std::sync::Arc::new(session);
        let top = std::env::temp_dir().join(format!("relax-link-meta-{}-{}", std::process::id(), pack::nonce()));
        let write = |p: &std::path::Path, text: &str| {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        };
        write(&top.join("dep/src/lib.rs"), concat!(
            "#![no_std]\n",
            "#[link(name = \"dep_c_lib\")]\n",
            "extern \"C\" { pub fn dep_sym(); }\n",
            "#[link(name = \"dep_empty_fw\", kind = \"framework\")]\n",
            "extern \"C\" {}\n",
            "#[cfg(never_true_cfg)]\n",
            "#[link(name = \"inactive_lib\")]\n",
            "extern \"C\" { pub fn inactive_sym(); }\n",
        ));
        write(&top.join("app/src/lib.rs"), concat!(
            "#![no_std]\n",
            "pub struct MyAlloc;\n",
            "#[global_allocator]\n",
            "static ALLOC: MyAlloc = MyAlloc;\n",
            "#[link(name = \"app_c_lib\")]\n",
            "extern \"C\" { pub fn app_sym(); }\n",
            "pub fn main() {}\n",
        ));
        let mut prog = crate::program::Program::new(&session);
        let cfg = crate::cfg::CfgSet::host(&session, &[]);
        let dep = prog.load_crate("dep", top.join("dep/src/lib.rs").to_str().unwrap(), 2021, cfg.clone(), vec![]).unwrap();
        let deps = vec![(prog.syms.intern("dep"), dep)];
        let app = prog.load_crate("app", top.join("app/src/lib.rs").to_str().unwrap(), 2021, cfg, deps).unwrap();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let u = Unit::new(prog, tcx, 0);

        // Live ground truth
        let live_all = crate::run::link_attr_libs_live(&u.prog, None);
        assert_eq!(live_all, vec![
            ("dep_c_lib".to_string(), false),
            ("dep_empty_fw".to_string(), true),
            ("app_c_lib".to_string(), false),
        ]);
        let live_alloc = crate::jit::global_allocator_linked_by(&u.prog, app);
        assert!(live_alloc.is_some(), "expected #[global_allocator] static in app");
        assert_eq!(crate::jit::global_allocator_linked_by(&u.prog, dep), None);

        // Record KIND_LINK_META into front stores and flush to disk
        let cache_root = top.join("cache_root");
        let mut c = Cache::open_in(&u, Mode::On, cache_root.clone()).unwrap();
        c.record_link_meta(&u.prog);
        c.flush().unwrap();
        let store_paths = c.crate_path.clone();
        drop(c);

        // Verify KIND_LINK_META round-trip from disk front stores matches live scan 100%
        let stores: Vec<std::sync::Arc<Store>> = store_paths.iter().map(|p| std::sync::Arc::new(Store::open(p).expect("front store exists"))).collect();
        let cc = CollectedCache {
            indexes: None,
            stores,
            definitions: &[],
            fps: vec![0; u.prog.crates.len()],
            ifaces: vec![0; u.prog.crates.len()],
            defs: u.prog.defs.len(),
            files: u.prog.files.len(),
            kept: None,
        };
        assert_eq!(cached_link_attr_libs(&u.prog, None, Some(&cc)), Some(live_all.clone()));
        let only_dep: std::collections::HashSet<u32> = [dep].into_iter().collect();
        assert_eq!(cached_link_attr_libs(&u.prog, Some(&only_dep), Some(&cc)), Some(vec![
            ("dep_c_lib".to_string(), false),
            ("dep_empty_fw".to_string(), true),
        ]));
        assert_eq!(cached_global_allocator(&u.prog, app, Some(&cc)), live_alloc);
        assert_eq!(cached_global_allocator(&u.prog, dep, Some(&cc)), None);
        // Re-opening cache must see KIND_LINK_META already indexed and queue nothing new
        let mut c2 = Cache::open_in(&u, Mode::On, cache_root).unwrap();
        c2.record_link_meta(&u.prog);
        assert!(c2.pending.is_empty(), "warm record_link_meta must be a no-op");
        drop((c2, cc, u));
        std::fs::remove_dir_all(&top).unwrap();
    }
}

/// (trace) thunk symbols whose fn key was not an image key: decoded, and the time
pub(crate) static THUNK_DECODED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub(crate) static THUNK_DECODE_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Entries recorded so far, in every store (a reader that saw no new one need not ask the owner
/// for `pending_bytes` again: run.rs spill_cache).
pub static RECORDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    warm_count::reset_statics();
    reset(&WRITTEN, relax_session::sync::Mutex::new(Vec::new()));
    reset(&OPENED, relax_session::sync::Mutex::new(Vec::new()));
    reset(&TRACE, relax_session::sync::Mutex::new(None));
    reset(&FRONT_GRAPH_WRITES, relax_session::sync::Mutex::new(Vec::new()));
    reset(&DEFERRED_FRONT, relax_session::sync::Mutex::new(Vec::new()));
    reset(&THUNK_DECODED, std::sync::atomic::AtomicU64::new(0));
    reset(&THUNK_DECODE_NS, std::sync::atomic::AtomicU64::new(0));
    reset(&SPILL_SLOWEST, relax_session::sync::Mutex::new(None));
    // the next run's entry sets it again (run.rs cmd_run_inner); the stores this one found stale
    // go with it
    reset(&SHARED_CODE, relax_session::sync::Mutex::new(None));
    reset(&LINK_META_MEMO, relax_session::sync::Mutex::new(None));
}

/// The mappings of the stores: last of what a run held, since what the run's tables are views of
/// lives in them (`run_end`).
pub(crate) unsafe fn reset_stores() {
    front_run::reset_statics();
    relax_session::reset_static(&FRONT_STORES, relax_session::sync::Mutex::new(Vec::new()));
}

/// The hash of `Cache::file_check_key`: a file of the crate whose check key is `crate_key`.
pub(crate) fn file_check_key(crate_key: u128, path: &str) -> u128 {
    let mut h = Sip128::new();
    h.str("run-typeck-file");
    h.u128(crate_key);
    h.str(path);
    h.finish128()
}
