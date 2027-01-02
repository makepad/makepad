//! `makepad check` reuses the verdict of every checked crate whose inputs did not change since a
//! check that passed: its diagnostics, as that check printed them, without checking the crate
//! again (as cargo check keeps an unchanged crate's metadata).
//!
//! A crate's key (`Reuse::open_in`) is what its check's output rests on: the Relax build and its
//! options, every `RELAX_*` variable (the command line's lint flags among them), the checked
//! crates and the root, the crate as rustc is invoked on it (name, root, edition, cfg with the
//! features, binary or not, test harness, its dependencies by alias) and the text of every file of
//! it; and of each crate of its dependency closure, the text of its whole closure when it is a
//! proc-macro crate (its code makes the expansions), its identity when its interface stands for it
//! (a checked crate, or another one can edit: `interface_stands_for`), and else its text (std, a
//! published crate). The file hashes are the front's
//! (ParsedFile::source_hash: the graph certificate's memo on a warm start).
//!
//! Inputs outside the crate key travel with the verdict and are checked before it is used:
//! the interface of each such crate of the closure (cache/items.rs: its items outside the fn
//! bodies that are holes; a file the load skipped by its text), and what a type check reads
//! beyond it (items.rs `check_extra`: the statics with their initializers, and the file's places
//! where a constant can read a position), as one always node per file; the macro inputs outside
//! the source that the crate and its closure read (include_str!, include!, env!: session sip.rs
//! late inputs, which lazily parsed bodies read after the load); and the text of every other crate
//! a stored diagnostic points into. So a body edit in a dependency checks that dependency again
//! when it is checked, and no crate above it.
//!
//! An interface that changed is compared by node (`KIND_TABLE` holds each such crate's
//! interface as the nodes of the code cache's item graph, cache/deps.rs check_nodes, those of the
//! fragments its item macros expanded into among them): what a crate's check takes from another
//! crate reaches it through a name its text or its macro expansions write (the verdict holds them:
//! cache.rs text_names), or through a node that names such a name (deps.rs: name resolution finds
//! an item only under a name written; a type's layout, a signature, a constant's value come from
//! the pieces of the items named, whose own names reach what they are made of; trait selection
//! finds an impl under its self type's names, and one that applies to types its self type does
//! not name -- a blanket impl, one for a primitive, a reference or an alias -- also under its
//! trait's name, its items' names, its trait's arguments' names and its trait's items' names). So
//! the names under which a changed, added or removed node is found are dirty, and so, transitively,
//! are those of every node whose piece names a dirty name, in whichever crate (a check of a crate
//! that sees two others finds an impl of one for a type the other's items name) (`Dirty`). A
//! verdict stands while its crate's text writes no dirty name. What a name cannot show is coarse:
//! a changed always node (inner attributes, glob and `as _` imports, an item macro outside a
//! module, one defining an impl or a macro where no name finds it, a skipped file) or a changed
//! head (the crate's dependencies by alias) checks every crate that can see it again; a node
//! invoking a macro whose expansion it does not have is dirty when a crate it can see owns a dirty
//! node. A doc comment is in no piece: editing one checks only its crate again.
//!
//! A verdict (`KIND_CRATE`) is the crate's diagnostics as the check rendered them, each with where
//! the sort places it (check_order.rs: its stage and its group, by path) and whether only a check
//! whose required analyses passed reports it (`LATE`) or only one whose well-formedness checks ran
//! (`WF`). Only a check with no error, and nothing accepted only in relaxed Rust, stores verdicts.
//! Its key is its crate key and the values of the late inputs it rests on. The crate key holds
//! those inputs' names (`KIND_LATE`), so a check whose inputs return to earlier values finds that
//! verdict again.
//! A check replays the hits' diagnostics among its own (the sort merges them, one of each text)
//! and runs the per-crate passes on the other crates only (check.rs); the cross-crate checks
//! (duplicate symbols, the allocator and lang items, the entry point, and in the check of a build
//! monomorphization) and the check-wide gates still see every crate.
//!
//! When every crate hits and a passing check of the same keys stored its run record (`KIND_RUN`:
//! it printed no signature error, of any crate), the check prints the stored diagnostics right
//! after the load (run.rs), before declaration collection: nothing a check prints in between
//! rests on anything but the keys' inputs and those errors.
//!
//! Such a check also stores what it printed as its early record (`Early`), under a key known
//! before the load: the command line, the unit graph and the load's graph certificate (the inputs
//! and module probes the front's images rest on). The next check of that command line whose
//! certificate is current prints it right after the build scripts, with no load at all.
//!
//! File keys use anchored paths (dirs.rs:
//! `\0ws\0src/lib.rs`), and so the payloads store the places their diagnostics name (`Stow`). A copy
//! of the tree elsewhere can share a verdict when the graph node also agrees (a node may bind a
//! checkout through its root or compile environment). A path that reaches the output
//! otherwise stays in it: a late input's value (`env!("CARGO_MANIFEST_DIR")`) is in its verdict's
//! key, and a payload that names the checkout in any other way is stored as it is, bound to its
//! worktree.
use crate::cache::CheckNode;
use crate::check_order::{Entry, GroupAt, Out, Phase, Stage};
use crate::crates::CrateEnv;
use crate::program::{DefId, DefKind, Program, NO_DEF};
use crate::sip::Sip128;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const VERSION: u32 = 11;
const KIND_CRATE: u32 = 1;
const KIND_RUN: u32 = 2;
/// a checked crate's interface by node (`Table`), under its identity and interface hash
const KIND_TABLE: u32 = 3;
/// a whole check's output under a key known before the load (`Early`)
const KIND_EARLY: u32 = 4;
/// a checked crate's late inputs (crate, kind, name), under its crate key: which values its verdict's key holds
const KIND_LATE: u32 = 5;
/// a fresh crate's stored body verdicts (check_bodies.rs), under its body base key
const KIND_BODIES: u32 = 6;
/// a check of this environment and checked set stored every verdict and its run record
/// (`store_warm_for_env`: the next check's load keeps the unchanged checked crates)
const KIND_ENV_WARM: u32 = 7;
// Borrowed summary payloads need uncompressed kinds in the shared store writer
// (cache::compressible_kind also applies to the check store).
const KIND_CRATE_FACTS: u32 = 0x100;
const KIND_IFACE: u32 = 0x101;
/// Clean target std bodies, with the late inputs observed by their dependency closure.
const KIND_STD_CLEAN: u32 = 0x102;
/// a file's interface digest and check extra (`Digests`), under its parse and its crate's places
const KIND_FILE_DIGEST: u32 = 0x103;
/// The crates whose file digests the store keeps one by one: an edit of one file of such a crate
/// computes that file's digest alone.
const FILE_DIGEST_FILES: usize = 8;
/// a late lint: printed only when the required analyses passed (check_order.rs Stage::required)
pub(crate) const LATE: u8 = 1;
/// reported by the well-formedness checks, which run only when nothing failed before them
pub(crate) const WF: u8 = 2;

/// A stored diagnostic.
struct Stored { phase: Phase, step: u8, flags: u8, seq: u32, group: GroupAt, text: String }

/// A decoded verdict.
struct Verdict {
    /// (node key or legacy crate name, kind, name, content hash): the late inputs it rests on
    late: Vec<(String, u8, String, u128)>,
    /// (crate identity, its text): the other crates its diagnostics point into
    refs: Vec<(u128, u128)>,
    /// (crate identity, its interface): the crates of its closure keyed by interface, as it was
    /// checked
    deps: Vec<(u128, u128)>,
    /// the names the crate's text and its macro expansions write, sorted (cache.rs text_names)
    names: Vec<u64>,
    entries: Vec<Stored>,
}

/// A checked crate's interface by node (deps.rs CheckNode), as a stored verdict above it saw it:
/// its head (identity, dependencies by alias) and its nodes, sorted by piece.
struct Table {
    head: u128,
    nodes: Vec<TNode>,
}

/// A node of a `Table`: its piece, NODE_* flags, the names it is found under, a trait impl's
/// trait and the other names that find it when it applies to types its self type does not name
/// (CheckNode::wide).
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct TNode {
    piece: u128,
    flags: u8,
    keys: Vec<u64>,
    wide: Vec<u64>,
}

/// reached by every node of the crates that can see it (CheckNode::always; a skipped file)
const NODE_ALWAYS: u8 = 1;
/// a trait impl whose self type's head is a named path (CheckNode::named_head)
const NODE_NAMED_HEAD: u8 = 2;

impl Table {
    /// A crate's table from its `head` and its nodes now.
    fn of(head: u128, nodes: &[CheckNode]) -> Table {
        let mut nodes: Vec<TNode> = nodes.iter().map(|x| TNode {
            piece: x.piece,
            flags: if x.always { NODE_ALWAYS } else { 0 } | if x.named_head { NODE_NAMED_HEAD } else { 0 },
            keys: x.keys.clone(),
            wide: x.wide.clone(),
        }).collect();
        nodes.sort_unstable();
        Table { head, nodes }
    }
}

/// What of the file at `path` no name shows (`tag`: which part, `hash`: its content), as a node
/// every crate that can see the file rests on.
fn always_node(tag: &str, path: &str, hash: u128) -> CheckNode {
    let mut h = Sip128::new();
    h.str(tag);
    h.str(&crate::dirs::anchored(path));
    h.u128(hash);
    CheckNode { piece: h.finish128(), keys: Vec::new(), names: Vec::new(), wide: Vec::new(), named_head: true, trait_def: false, always: true, coarse: false }
}

/// How a constant of one crate can read its own position (items.rs `places_crates` makes it;
/// `check_extra` and check_bodies.rs ask it). `line!()` and `column!()` expand to their value's
/// text, which the interface and the body hashes hold. Beyond them a constant reads its line and
/// column only through:
/// - `core::panic::Location::caller` or `core::intrinsics::caller_location` (the identifier
///   `caller` or `caller_location`), outside the expansion of a built-in panic;
/// - a `#[track_caller] const fn` outside the sysroot that reads the location it is handed or
///   hands it on (`names`, with every `use .. as` name for one);
/// - with no name written at all (`coarse`): a `#[track_caller] const fn` of a trait or a trait
///   impl, or a trait method call under `const_trait_impl`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CratePlaces {
    /// The places of each whole file of the crate are hashed: the crate or one below it defines a
    /// `#[track_caller] const fn` in a trait or a trait impl, or enables `const_trait_impl` with a
    /// tracked const fn in reach.
    pub(crate) coarse: bool,
    /// Sorted, without duplicates, raw identifiers without their `r#`: the names beyond `caller`
    /// and `caller_location` that read a position in this crate.
    pub(crate) names: Vec<Box<str>>,
}

impl CratePlaces {
    /// Whether the identifier `ident` (without `r#`) can read a position in this crate.
    #[inline]
    pub(crate) fn matches_ident(&self, ident: &str) -> bool {
        ident == "caller" || ident == "caller_location" || self.names.binary_search_by(|s| s.as_ref().cmp(ident)).is_ok()
    }
}

/// Crate-local inputs to the caller-location fixpoint. Names are stored as text:
/// symbols and crate indices may differ on the next load.
#[derive(Default)]
pub(crate) struct CrateFacts {
    pub(crate) coarse_local: bool,
    pub(crate) tracked_local: bool,
    pub(crate) const_trait_impl_feature: bool,
    pub(crate) fns: Vec<TrackedConstFn>,
    pub(crate) renames: Vec<(Box<str>, Box<str>)>,
    pub(crate) attrs: u8,
}

pub(crate) struct TrackedConstFn {
    pub(crate) name: Box<str>,
    pub(crate) observes: bool,
    pub(crate) body_idents: Vec<Box<str>>,
}

impl CrateFacts {
    pub(crate) const HAS_EXPORT_SYM: u8 = 1;
    pub(crate) const HAS_GLOBAL_ALLOCATOR: u8 = 2;
    pub(crate) const HAS_PANIC_HANDLER: u8 = 4;

    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut w = W(vec![self.attrs, self.coarse_local as u8, self.tracked_local as u8, self.const_trait_impl_feature as u8]);
        w.u32(self.fns.len() as u32);
        for f in &self.fns {
            w.str(&f.name);
            w.0.push(f.observes as u8);
            w.u32(f.body_idents.len() as u32);
            for name in &f.body_idents { w.str(name); }
        }
        w.u32(self.renames.len() as u32);
        for (orig, to) in &self.renames { w.str(orig); w.str(to); }
        w.0
    }

    pub(crate) fn decode(bytes: &[u8]) -> Option<Self> {
        let mut r = R(bytes);
        let mut facts = Self { attrs: r.u8()?, coarse_local: r.boolean()?, tracked_local: r.boolean()?,
            const_trait_impl_feature: r.boolean()?, ..Self::default() };
        for _ in 0..r.u32()? {
            let name = r.str()?.into();
            let observes = r.boolean()?;
            let mut body_idents = Vec::new();
            for _ in 0..r.u32()? { body_idents.push(r.str()?.into()); }
            facts.fns.push(TrackedConstFn { name, observes, body_idents });
        }
        for _ in 0..r.u32()? { facts.renames.push((r.str()?.into(), r.str()?.into())); }
        r.0.is_empty().then_some(facts)
    }
}

/// The crates Relax's own sysroot holds.
pub(crate) fn sysroot_crate(prog: &crate::program::Program, c: usize) -> bool {
    matches!(prog.syms.str(prog.crates[c].name), "core" | "alloc" | "std" | "proc_macro" | "test")
}

pub(crate) fn files_by_crate(prog: &Program) -> Vec<Vec<usize>> {
    let mut by_crate = vec![Vec::new(); prog.crates.len()];
    for (f, &c) in prog.file_crate.iter().take(prog.files.len()).enumerate() {
        if let Some(v) = by_crate.get_mut(c as usize) { v.push(f); }
    }
    by_crate
}

/// The complete file list of one crate at open, including its macro expansions.
pub(crate) struct CrateFiles {
    ident: u128,
    sysroot: bool,
    files: Vec<usize>,
}

impl CrateFiles {
    pub(crate) fn index(prog: &Program) -> Vec<Self> {
        files_by_crate(prog).into_iter().enumerate().map(|(c, files)| Self { ident: ident(prog, c as u32), sysroot: sysroot_crate(prog, c), files }).collect()
    }
}

/// The ordered immutable parse images, including item-macro fragments. The per-crate
/// file index makes certifying the whole graph a single pass over its file metadata.
/// The crate identity covers its name, root, edition, proc-macro flag and cfg.
pub(crate) fn crate_parse_key(prog: &Program, c: &CrateFiles) -> Option<u128> {
    if prog.has_edit_versions() || prog.files.len() != prog.file_paths.len() || prog.files.len() != prog.file_crate.len() { return None; }
    let mut h = Sip128::new();
    h.str("relax-check-crate-facts");
    h.u32(VERSION);
    h.u128(c.ident);
    h.u8(c.sysroot as u8);
    h.u64(c.files.len() as u64);
    for &f in &c.files {
        let pf = &prog.files[f];
        let image = pf.image.as_ref()?;
        h.str(&crate::dirs::anchored(&prog.file_paths[f]));
        h.u8(prog.front_macro_fragments.contains(&f) as u8);
        h.str(&image.store);
        h.u128(image.key);
        if let Some(part) = pf.part.get() {
            if part.next.get().is_some() { return None; }
            let image = part.image.as_ref()?;
            h.u8(1);
            h.str(&image.store);
            h.u128(image.key);
        } else { h.u8(0); }
        h.u32(pf.src_len);
        h.u8(pf.token_input as u8);
        h.u64(pf.line_origins.0.len() as u64);
        for &(at, line, col) in &pf.line_origins.0 { h.u32(at); h.u32(line); h.u32(col); }
    }
    Some(h.finish128())
}

fn places_hash(places: &CratePlaces) -> u128 {
    let mut h = Sip128::new();
    h.str("relax-check-places");
    h.u8(places.coarse as u8);
    h.u64(places.names.len() as u64);
    for name in &places.names { h.str(name); }
    h.finish128()
}

/// The store key of file `f`'s digest and check extra (`KIND_FILE_DIGEST`): what
/// `crate_parse_key` holds of the file, its crate's identity (`ident`) and places. A file parsed
/// with no parse image (a load from source) is keyed by its text with its expansions' (the text
/// the digest reads: `src` holds the expansions after the authored bytes) and where they were
/// called from; None for one whose lazily parsed bodies have no image (a parse of this process).
fn file_digest_key(prog: &Program, f: usize, ident: u128, places: &CratePlaces) -> Option<u128> {
    if prog.has_edit_versions() || f >= prog.file_paths.len() { return None; }
    let pf = &prog.files[f];
    let mut h = Sip128::new();
    h.str("relax-check-file-digest");
    h.u32(VERSION);
    h.u128(ident);
    h.str(&crate::dirs::anchored(&prog.file_paths[f]));
    h.u8(prog.front_macro_fragments.contains(&f) as u8);
    match &pf.image {
        Some(image) => {
            h.u8(1);
            h.str(&image.store);
            h.u128(image.key);
        }
        None => {
            h.u8(0);
            h.u64(pf.src.len() as u64);
            h.write(&pf.src[..]);
            for (elo, ehi, call) in pf.exp_map.iter() { h.u32(elo); h.u32(ehi); h.u32(call); }
        }
    }
    if let Some(part) = pf.part.get() {
        if part.next.get().is_some() { return None; }
        let image = part.image.as_ref()?;
        h.u8(1);
        h.str(&image.store);
        h.u128(image.key);
    } else { h.u8(0); }
    h.u32(pf.src_len);
    h.u8(pf.token_input as u8);
    h.u64(pf.line_origins.0.len() as u64);
    for &(at, line, col) in &pf.line_origins.0 { h.u32(at); h.u32(line); h.u32(col); }
    h.u128(places_hash(places));
    Some(h.finish128())
}

/// Where `Digests` keeps file digests: the check store (none: each computed), the summaries to
/// write, whether a compaction keeps the hits (`keep`) and whether the check writes.
struct DigestStore<'a> {
    store: Option<&'a crate::store::Store>,
    summaries: &'a mut Summaries,
    keep: bool,
    write: bool,
}

fn iface_cache_key(parse: u128, head: u128, places: &CratePlaces, skipped: &[(String, u128)]) -> u128 {
    let mut h = Sip128::new();
    h.str("relax-check-iface-cache");
    h.u32(VERSION);
    h.u128(parse);
    h.u128(head);
    h.u128(places_hash(places));
    let mut skipped: Vec<_> = skipped.iter().map(|(p, hash)| (crate::dirs::anchored(p), hash)).collect();
    skipped.sort_unstable();
    h.u64(skipped.len() as u64);
    for (p, hash) in skipped { h.str(&p); h.u128(*hash); }
    h.finish128()
}

/// A file of a checked crate that a checked crate depends on, now: its path, the file (None: the
/// load skipped it; its text hash stands for its interface), its interface hash.
struct CurFile {
    path: String,
    file: Option<usize>,
    iface: u128,
    /// the file's check extra (items.rs `check_extra`); 0 for a skipped file
    extra: u128,
}

/// The app checker finishes first. Commit its records and the std verdict together,
/// so compaction can retain the current std entry and a failing app can still seed one.
#[derive(Default)]
struct CheckWrite {
    entries: Vec<crate::pack::NewEntry>,
    compact: bool,
    complete: bool,
}

/// A checked crate's body verdict base (`Reuse::body_base`): the blob's store key, and the
/// interfaces its bodies are checked against now -- the crate's own, and (identity, interface) of
/// each interface-keyed crate of its closure, sorted.
pub(crate) struct BodyBase {
    pub(crate) key: u128,
    pub(crate) iface: u128,
    pub(crate) deps: Vec<(u128, u128)>,
}

/// One check's reuse: the checked crates' keys, the hits and their diagnostics.
pub(crate) struct Reuse {
    path: PathBuf,
    store: Option<crate::store::Store>,
    after_std: Option<CheckWrite>,
    /// All observed late reads are tracked (body verdicts may be read/written).
    tracked: bool,
    /// Body and summary writes are certified: no untracked late input exists.
    write: bool,
    /// Verdicts and their summaries may be written: every untracked read is a hosted proc
    /// macro's mark, so each crate's own late list decides whether it is certified.
    verdict_write: bool,
    /// by crate: it or a crate below it read an untracked late input
    closure_untracked: Vec<bool>,
    /// parallel to `checked`: this crate, a proc-macro dep, or a text-keyed dep ran an untracked macro
    verdict_untracked: Vec<bool>,
    checked: Vec<u32>,
    /// parallel to `checked`
    keys: Vec<u128>,
    /// parallel to `checked`: a stored verdict's key, 0 when none
    vkeys: Vec<u128>,
    hit: Vec<bool>,
    /// a hit's verdict as stored (a rewrite of the store keeps it)
    raw: Vec<Option<Vec<u8>>>,
    /// a hit's late input names as stored (a rewrite keeps them, including restored hits)
    late_names: Vec<Option<Vec<u8>>>,
    closures: Vec<Vec<u32>>,
    /// by crate: in some checked crate's closure and keyed there by its interface (checked, or
    /// `interface_stands_for`; no proc macro crate)
    iface_of: Vec<bool>,
    /// by crate: how a constant in it can read a position (items.rs places_crates)
    places: Vec<CratePlaces>,
    stored: Vec<Stored>,
    run_key: u128,
    run_hit: bool,
    /// by crate: identity, text
    idents: Vec<u128>,
    texts: Vec<u128>,
    /// Cached attribute bits by crate; a missing fact must visit the crate's items.
    attr_masks: Vec<u8>,
    defs_at_open: usize,
    /// Immutable parse certificates at open, before checking materializes any lazy parts.
    parse_keys: Vec<Option<u128>>,
    /// By crate: its head and, for `iface_of` crates, its interface hash.
    heads: Vec<u128>,
    ifaces: Vec<u128>,
    summaries: Summaries,
    table_stored: Vec<bool>,
    /// by file: the digests of `cur`'s files (their nodes: CheckNode)
    digests: Digests,
    /// by crate: its interface's table now, once made (`Dirty::of`, `record`)
    tables: Vec<Option<Table>>,
    /// parallel to `checked`: (identity, interface) of the crates of its closure keyed by
    /// interface, now
    deps: Vec<Vec<(u128, u128)>>,
    /// parallel to `checked`: a hit whose verdict was checked against interfaces that changed since
    /// (stored again with today's)
    restore: Vec<bool>,
    drop_all: bool,
    /// run.rs: no signature error was printed (a run record may be stored)
    pub(crate) sig_clean: bool,
    pub(crate) t_keys: std::time::Duration,
    /// files the load skipped: of the checked crates, of the others
    pub(crate) skipped: (usize, usize),
    /// every crate's files, (path, content hash): the texts the keys rest on (Early::record)
    files: Vec<(String, u128)>,
    sources: LateSources,
    /// the hits' late inputs
    late: Vec<(String, u8, String, u128)>,
    /// `record` stored a verdict of every crate that did not hit, and the run record: the next
    /// check of the same inputs reuses all (`Early`: its output can be stored now)
    complete: bool,
    /// the diagnostics of the verdicts `record` stored
    recorded: Vec<Stored>,
    /// Verify mode: no verdict is looked up or stored; the stored body verdicts are compared with
    /// the bodies' checks (check_bodies.rs)
    verify: bool,
    /// the key parts every crate's key holds: the environment, the checked set
    env: u128,
    set: u128,
    /// body verdict blobs (key, payload) to store with this check's other entries, and the ones
    /// read and still current (kept when the store starts again from this check's)
    bodies_new: Vec<(u128, Vec<u8>)>,
    bodies_keep: Vec<(u128, Vec<u8>)>,
    /// the tables of the interfaces those blobs were checked against, to store with them
    /// (`body_dirty` compares a later interface with them)
    bodies_tables: Vec<crate::pack::NewEntry>,
    /// this checkout's anchors (the stored payloads' places are read under them), and its
    /// spellings when the check stores (`Stow`)
    anchors: crate::dirs::Anchors,
    checkout: Option<crate::cache::CheckoutText>,
}

/// What a check's crates' keys rest on beyond the crates: the Relax build and options, the policy
/// for third-party compile-time code, the
/// variables that steer the check (every `RELAX_*` one but run.rs RUN_STATE_VARS and
/// RUN_LOCATING_VARS, `RUN_RESOURCE_VARS`, the store's mode RELAX_CACHE: how the verdicts are used,
/// not what they rest on, so a Verify or read-only check finds what an ordinary one stored, and the
/// store's own
/// `RELAX_CHECK_REUSE_*` ones: its traces and its tests' store, child and hooks, which must find
/// what a check without them stored).
/// How a check runs, not what it rests on: the threads it checks on (`RELAX_JOBS`: the check and
/// the boot hand every pass's results back in item order) and whom the run works for
/// (`RELAX_RUN_OWNER`: a build farm's job or lease, which names it in the build-script claims it
/// holds), the `check -p` command it is one package's check of (`RELAX_CHECK_GROUP`: that
/// command's pid, its pass: store.rs), and whether a check server answers it and how long one
/// waits (serve_rpc.rs: `RELAX_AUTO_SERVE`, `RELAX_NO_SERVE`, `RELAX_SERVE_IDLE_MIN`), and whether
/// it says what it cost (`RELAX_CHECK_REMARKS`). So a store
/// one lease filled, on any number of cores, serves the next, and one `check -p` serves the next.
/// Only the variables named here leave the keys: any other `RELAX_*` one, one the keys do not know
/// among them, checks again (a cold check is safe, a stale verdict is not).
pub(crate) const RUN_RESOURCE_VARS: [&str; 7] = ["RELAX_JOBS", "RELAX_RUN_OWNER", "RELAX_CHECK_GROUP", "RELAX_AUTO_SERVE", "RELAX_NO_SERVE", "RELAX_SERVE_IDLE_MIN", "RELAX_CHECK_REMARKS"];

pub(crate) fn env_key(prog: &Program) -> u128 {
    session_env_key(&prog.session)
}

/// `env_key` of a session before any program loads (serve_rpc.rs: a check server answers only a
/// check of the environment it was started under).
pub(crate) fn session_env_key(session: &crate::Session) -> u128 {
    let mut h = Sip128::new();
    h.str("relax-check-env");
    h.u32(VERSION);
    h.u128(crate::codegen_id::id());
    h.u128(session.options.fingerprint());
    // the policy for third-party compile-time code: what a check of expanded code rests on
    // (crate_image::parse_options)
    h.u8((crate::sandbox::policy() == crate::sandbox::Policy::Sandboxed) as u8);
    let mut vars: Vec<(String, String)> = std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.to_string_lossy().into_owned())))
        .filter(|(k, _)| k.starts_with("RELAX_") && k != "RELAX_CACHE" && !k.starts_with("RELAX_CHECK_REUSE_") && !crate::run::RUN_STATE_VARS.contains(&k.as_str()) && !crate::run::RUN_LOCATING_VARS.contains(&k.as_str()) && !RUN_RESOURCE_VARS.contains(&k.as_str()))
        // the mount table as vfs describes it for keys: a folder mount's root, not the checkout it
        // reads (vfs.rs SHARE: a second checkout of the same text checks nothing again)
        .map(|(k, v)| if k == "RELAX_VFS" { (k, crate::vfs::mounts_key_text()) } else { (k, v) })
        .collect();
    vars.sort_unstable();
    h.u32(vars.len() as u32);
    let trace = std::env::var_os("RELAX_CHECK_REUSE_TRACE").is_some();
    for (k, v) in vars {
        if trace { eprintln!("check-reuse-trace: env {k} {:032x}", crate::sip::hash_bytes(v.as_bytes())); }
        h.str(&k);
        h.str(&v);
    }
    h.finish128()
}

/// Features under which a fn body no signature marks is read from another crate: a hidden type
/// defined through a type alias or an associated type (its auto traits leak to the callers), and
/// the methods of a const trait impl, which a caller's constant evaluates. The interface leaves
/// such a body out (items.rs holes).
const BODY_READING_FEATURES: [&str; 3] = ["type_alias_impl_trait", "impl_trait_in_assoc_type", "const_trait_impl"];

/// Whether unchecked crate `c` enters the keys of the crates above it by its interface, as a
/// checked one does, not by its text: a body edit in it then checks nothing above it. Not for std
/// and published crates (they do not change: their text costs less to key than their interface),
/// nor in the check of a build, whose monomorphization reads generic bodies
/// (Options::post_mono), nor for a crate with a feature under which a caller reads a plain body
/// (BODY_READING_FEATURES). Proc macro crates are the callers' (their code makes the expansions).
fn interface_stands_for(prog: &Program, c: u32) -> bool {
    !prog.session.options.post_mono
        && !crate::check::std_crate(prog, c)
        && !crate::check::published_root(prog.crates[c as usize].root_path())
        && !BODY_READING_FEATURES.iter().any(|f| prog.crates[c as usize].features(prog).has(f))
}

/// The store groups checks by their preload recipe. Individual verdicts also bind the
/// fully resolved node, including compile environment and transitive dependencies.
pub(crate) fn ident(prog: &Program, c: u32) -> u128 {
    prog.crates[c as usize].node().unwrap_or_else(|| recipe_ident(prog, c))
}

fn recipe_ident(prog: &Program, c: u32) -> u128 {
    let ci = &prog.crates[c as usize];
    crate::crate_image::fingerprint_head(prog.syms.str(ci.name), ci.root_path(), ci.edition, ci.proc_macro, &ci.cfg.set).finish128()
}

/// The files the load skipped: (crate, path, content hash). They have no parse: their text is
/// their input (the selection read them already).
fn skipped_files(prog: &Program, only: Option<u32>) -> Vec<(u32, String, u128)> {
    prog.skipped_files.iter().filter_map(|(m, (path, ..))| {
        let c = prog.mods.get(*m as usize)?.krate;
        if only.is_some_and(|k| k != c) { return None; }
        // (an unreadable file: its absence is the input)
        Some((c, path.clone(), crate::vfs::read(path).map_or(0, |src| crate::crate_image::file_hash(path, &src))))
    }).collect()
}

/// Each crate's files: (path, content hash) by path, with the `skipped` ones.
fn crate_files(prog: &Program, skipped: &[(u32, String, u128)]) -> Vec<Vec<(String, u128)>> {
    let mut files: Vec<Vec<(String, u128)>> = vec![Vec::new(); prog.crates.len()];
    for f in 0..prog.files.len() {
        if prog.front_macro_fragments.contains(&f) { continue; }
        let (Some(&c), Some(path)) = (prog.file_crate.get(f), prog.file_paths.get(f)) else { continue };
        let Some(v) = files.get_mut(c as usize) else { continue };
        v.push((path.clone(), prog.files[f].source_hash(path)));
    }
    for (c, path, h) in skipped {
        if let Some(v) = files.get_mut(*c as usize) { v.push((path.clone(), *h)); }
    }
    for v in &mut files { v.sort_unstable(); v.dedup(); }
    files
}

/// Keep the file membership at open. A deferred module loaded during checking must
/// not turn a skipped-file node into a parsed node in a table for the earlier interface.
struct Digests {
    crates: Vec<CrateFiles>,
    skipped: Vec<Vec<(String, u128)>>,
    ready: Vec<bool>,
    cur: Vec<Vec<CurFile>>,
    by_file: Vec<Option<std::sync::Arc<crate::cache::FileDigest>>>,
    open_files: usize,
    /// By file at open, before the check parses any lazy body (`file_digest_key`): the store key
    /// of the digest of each file of a crate whose digests are stored by file (`keyed`).
    keys: Vec<Option<u128>>,
}

impl Digests {
    fn new(prog: &Program, crates: Vec<CrateFiles>, skipped: &[(u32, String, u128)]) -> Self {
        let n = prog.crates.len();
        let mut by_crate = vec![Vec::new(); n];
        for (c, path, hash) in skipped { by_crate[*c as usize].push((path.clone(), *hash)); }
        Self { crates, skipped: by_crate, ready: vec![false; n],
            cur: (0..n).map(|_| Vec::new()).collect(), by_file: vec![None; prog.files.len()], open_files: prog.files.len(), keys: Vec::new() }
    }

    /// The file digest keys of `crates`' files (those of `FILE_DIGEST_FILES` files or more), at open.
    fn keyed(&mut self, prog: &Program, crates: impl Iterator<Item = usize>, places: &[CratePlaces]) {
        self.keys = vec![None; prog.files.len()];
        for c in crates {
            let cf = &self.crates[c];
            if cf.files.len() < FILE_DIGEST_FILES { continue; }
            for &f in &cf.files { if let Some(k) = self.keys.get_mut(f) { *k = file_digest_key(prog, f, cf.ident, &places[c]); } }
        }
    }

    /// The digests of `crates`' files, each crate's once. A crate of `FILE_DIGEST_FILES` files or
    /// more takes those of its unchanged files from `ds` (an edit computes the edited ones) and
    /// stores the ones it computes.
    fn ensure_crate_digests(&mut self, prog: &Program, crates: &[u32], places: &[CratePlaces], ds: DigestStore<'_>) {
        let missing: Vec<_> = crates.iter().map(|&c| c as usize).filter(|&c| !self.ready[c]).collect();
        if missing.is_empty() { return; }
        let want: Vec<_> = missing.iter().flat_map(|&c| self.crates[c].files.iter().copied()).collect();
        // (file, store key) of the files a crate's digests are stored by; their hits
        let keyed: HashMap<usize, u128> = if ds.store.is_none() && !ds.write { HashMap::new() } else {
            want.iter().filter_map(|&f| Some((f, (*self.keys.get(f)?)?))).collect()
        };
        let mut stored: HashMap<usize, (std::sync::Arc<crate::cache::FileDigest>, u128)> = HashMap::new();
        for (&f, &key) in &keyed {
            if let Some((d, extra)) = ds.summaries.read(ds.store, Some(key), KIND_FILE_DIGEST, ds.keep, crate::cache::FileDigest::decode) {
                stored.insert(f, (std::sync::Arc::new(d), extra));
            }
        }
        let compute: Vec<usize> = want.iter().copied().filter(|f| !stored.contains_key(f)).collect();
        let mut digests = crate::cache::file_digests_of(prog, &compute);
        let extras = relax_types::lint::par_each(&compute, |&f| crate::cache::check_extra(&prog.files[f], &places[prog.file_crate[f] as usize]));
        if std::env::var_os("RELAX_CHECK_TIMES").is_some() && !keyed.is_empty() {
            eprintln!("relax check: file digests by file: {} from the store, {} computed", stored.len(), compute.iter().filter(|f| keyed.contains_key(f)).count());
        }
        let mut computed: HashMap<usize, (std::sync::Arc<crate::cache::FileDigest>, u128)> = HashMap::new();
        for (f, extra) in compute.into_iter().zip(extras) {
            let Some(d) = digests[f].take() else { continue };
            if let Some(&key) = keyed.get(&f).filter(|_| ds.write) {
                ds.summaries.new.push(crate::pack::NewEntry { key, kind: KIND_FILE_DIGEST, payload: d.encode(extra) });
            }
            computed.insert(f, (d, extra));
        }
        self.by_file.resize(prog.files.len(), None);
        for f in want {
            let Some((d, extra)) = stored.remove(&f).or_else(|| computed.remove(&f)) else { continue };
            let iface = if extra == 0 { d.iface } else {
                let mut h = Sip128::new();
                h.str("check-file");
                h.u128(d.iface);
                h.u128(extra);
                h.finish128()
            };
            self.by_file[f] = Some(d);
            if let Some(path) = prog.file_paths.get(f) {
                self.cur[prog.file_crate[f] as usize].push(CurFile { path: path.clone(), file: Some(f), iface, extra });
            }
        }
        for c in missing {
            let v = &mut self.cur[c];
            v.extend(self.skipped[c].iter().map(|(p, hash)| CurFile { path: p.clone(), file: None, iface: *hash, extra: 0 }));
            v.sort_unstable_by(|a, b| (&a.path, a.iface).cmp(&(&b.path, b.iface)));
            v.dedup_by(|a, b| a.path == b.path && a.iface == b.iface);
            self.ready[c] = true;
        }
    }

    fn iface(&self, c: usize, head: u128, anchors: &crate::dirs::Anchors) -> u128 {
        debug_assert!(self.ready[c]);
        crate_hash(anchors, "check-iface", head, self.cur[c].iter().map(|f| (f.path.as_str(), f.iface)))
    }
}

/// New summaries are appended even on a failed check. Existing ones only need to be
/// copied when a passing check compacts the store.
#[derive(Default)]
struct Summaries {
    new: Vec<crate::pack::NewEntry>,
    keep: Vec<crate::pack::NewEntry>,
}

impl Summaries {
    fn read<T>(&mut self, store: Option<&crate::store::Store>, key: Option<u128>, kind: u32, keep: bool,
        decode: impl FnOnce(&[u8]) -> Option<T>) -> Option<T> {
        let key = key?;
        let (stored_kind, payload) = store?.get_checked(key)?;
        if stored_kind != kind { return None; }
        let value = decode(payload)?;
        if keep { self.keep.push(crate::pack::NewEntry { key, kind, payload: payload.to_vec() }); }
        Some(value)
    }
}

/// A crate's head: its identity and its dependencies by alias.
fn head_hash(prog: &Program, c: u32, idents: &[u128]) -> u128 {
    let ci = &prog.crates[c as usize];
    let mut h = Sip128::new();
    h.str("check-head");
    h.u128(idents[c as usize]);
    let mut deps: Vec<(&str, u128)> = ci.deps.iter().filter(|(_, d)| *d != c).map(|&(a, d)| (prog.syms.str(a), idents[d as usize])).collect();
    deps.sort_unstable();
    deps.dedup();
    h.u32(deps.len() as u32);
    for (a, d) in deps { h.str(a); h.u128(d); }
    h.finish128()
}

/// A crate's hash over its head and `files` (path, hash).
fn crate_hash<'a>(anchors: &crate::dirs::Anchors, what: &str, head: u128, files: impl ExactSizeIterator<Item = (&'a str, u128)>) -> u128 {
    let mut h = Sip128::new();
    h.str(what);
    h.u128(head);
    h.u32(files.len() as u32);
    for (p, x) in files { anchors.hash_anchored(&mut h, p); h.u128(x); }
    h.finish128()
}

/// The store key of a checked crate's interface table.
/// The checked set's key: the root and the checked crates, by identity.
fn set_key(root: u128, mut checked: Vec<u128>) -> u128 {
    let mut h = Sip128::new();
    h.str("relax-check-set");
    h.u128(root);
    checked.sort_unstable();
    checked.dedup();
    h.u32(checked.len() as u32);
    for x in checked { h.u128(x); }
    h.finish128()
}

/// `set_key` before the load, of the crates as the load will make them (`recipe_ident` of each): the
/// root and the checked ones.
pub(crate) fn pre_set<'a>(root: &crate::preload::PreCrate, checked: impl Iterator<Item = &'a crate::preload::PreCrate>) -> u128 {
    let ident = |c: &crate::preload::PreCrate| crate::crate_image::fingerprint_head(&c.name, &c.root, c.edition, c.proc_macro, &c.cfg.set).finish128();
    set_key(ident(root), checked.map(ident).collect())
}

fn store_path(dir: &Path, set: u128) -> PathBuf {
    dir.join(format!("check-{:016x}.rcs", set as u64))
}

/// Marking a store used stamps its mtime. A read-only or verifying check leaves it alone.
fn open_check_store(path: &Path, write: bool) -> Option<crate::store::Store> {
    if write { crate::store::Store::open(path) } else { crate::store::Store::open_unmarked(path) }
}

fn warm_key(env: u128, set: u128) -> u128 {
    let mut h = Sip128::new();
    h.str("relax-check-env-warm");
    h.u128(env);
    h.u128(set);
    h.finish128()
}

/// Whether a check of this environment (`env_key`) and checked set (`set`: `pre_set`) stored
/// every verdict and its run record in the store in `dir` (`KIND_ENV_WARM`, `Reuse::record`).
/// run.rs asks before the load: the unchanged checked crates of such a check are most likely
/// hits, which no lint reads, so the load keeps them (a hit that turns out a miss loads again).
pub(crate) fn store_warm_for_env(dir: &Path, set: u128, env_key: u128) -> bool {
    crate::store::Store::open_unmarked(&store_path(dir, set))
        .is_some_and(|store| matches!(store.get_checked(warm_key(env_key, set)), Some((KIND_ENV_WARM, _))))
}

fn table_key(ident: u128, iface: u128) -> u128 {
    let mut h = Sip128::new();
    h.str("relax-check-table");
    h.u128(ident);
    h.u128(iface);
    h.finish128()
}

/// The key of the stored late-input names of the verdicts under crate key `key`.
fn late_key(key: u128) -> u128 {
    let mut h = Sip128::new();
    h.str("relax-check-late");
    h.u128(key);
    h.finish128()
}

/// A verdict's key: its crate key and the late inputs' values.
fn verdict_key(key: u128, late: &[(String, u8, String, u128)]) -> u128 {
    let mut h = Sip128::new();
    h.str("relax-check-verdict");
    h.u128(key);
    h.u32(late.len() as u32);
    for (c, kind, name, hash) in late {
        h.str(c); h.u8(*kind);
        if crate::sip::late_base(*kind) == crate::sip::LATE_FILE { h.str(&crate::dirs::anchored(name)); } else { h.str(name); }
        h.u128(*hash);
    }
    h.finish128()
}

/// The text of crate `c` and of every crate of its closure (a proc-macro crate's code).
fn deep_text(prog: &Program, c: u32, texts: &[u128]) -> u128 {
    let mut v: Vec<u128> = crate::check::dependency_closure(prog, c).iter().map(|&d| texts[d as usize]).collect();
    v.sort_unstable();
    let mut h = Sip128::new();
    h.str("deep-text");
    h.u128(texts[c as usize]);
    h.u32(v.len() as u32);
    for x in v { h.u128(x); }
    h.finish128()
}

type LateRead = (String, u8, String, u128);

/// The body store has a string field for the producer. A tag outside Rust crate
/// names keeps graph nodes and the remaining name-only producers disjoint.
fn node_key(node: u128) -> String { format!("@{node:032x}") }

fn known_read(kind: u8) -> bool {
    matches!(crate::sip::late_base(kind), crate::sip::LATE_FILE | crate::sip::LATE_ENV | crate::sip::LATE_CONFIG_ENV)
}

/// A late input recording that a hosted proc macro ran as host code: its value is a mark, not
/// an input, so it certifies nothing. Every other unknown kind disqualifies the whole check.
fn untracked_call(kind: u8, name: &str) -> bool {
    kind == 0 && name == crate::pmhost::UNTRACKED_CALL
}

/// Indexed once per check. `keys` follows Program order for closure walks. A
/// legacy ledger can only be lifted into a restored node with one possible owner.
struct LateSources {
    keys: Vec<String>,
    nodes: HashMap<String, Arc<CrateEnv>>,
    unique: HashMap<String, Option<usize>>,
    restored: HashSet<usize>,
}

impl LateSources {
    fn new<'a>(crates: impl Iterator<Item = (&'a str, Option<&'a Arc<CrateEnv>>, bool)>) -> Self {
        let mut sources = Self { keys: Vec::new(), nodes: HashMap::new(), unique: HashMap::new(), restored: HashSet::new() };
        for (i, (name, env, restored)) in crates.enumerate() {
            sources.unique.entry(name.to_string()).and_modify(|slot| *slot = None).or_insert(Some(i));
            if restored { sources.restored.insert(i); }
            let key = match env {
                Some(env) => {
                    let key = node_key(env.node());
                    sources.nodes.insert(key.clone(), env.clone());
                    key
                }
                None => name.to_string(),
            };
            sources.keys.push(key);
        }
        sources
    }

    fn value(&self, key: &str, kind: u8, name: &str) -> Option<Option<Vec<u8>>> {
        if !known_read(kind) { return None; }
        let env = self.nodes.get(key);
        let krate = match env {
            Some(e) => e.name(),
            None => {
                let i = (*self.unique.get(key)?)?;
                if self.keys[i] != key || key.starts_with('@') { return None; }
                key
            }
        };
        Some(crate::crates::late_value_in(env.map(Arc::as_ref), krate, kind, name))
    }

    fn now(&self, key: &str, kind: u8, name: &str) -> Option<u128> {
        Some(crate::sip::late_hash(self.value(key, kind, name)?.as_deref()))
    }

    /// The session mirrors every node record into the old name table. Two nodes
    /// can disagree there. Keep both node records and never treat that last
    /// writer as the source of either value.
    fn snapshot(&self, names: &[LateRead]) -> Option<Vec<LateRead>> {
        let reads = self.attributed(names)?;
        reads.iter().all(|r| known_read(r.1)).then_some(reads)
    }

    /// `snapshot` keeping hosted proc macros' untracked marks: a caller decides per crate
    /// whether its own late list holds one.
    fn snapshot_keeping_untracked(&self, names: &[LateRead]) -> Option<Vec<LateRead>> {
        let reads = self.attributed(names)?;
        reads.iter().all(|r| known_read(r.1) || untracked_call(r.1, &r.2)).then_some(reads)
    }

    fn attributed(&self, names: &[LateRead]) -> Option<Vec<LateRead>> {
        let mut reads = Vec::new();
        let mut mirrors = HashSet::new();
        if self.nodes.is_empty() {
            // Callers outside the graph still use the name ledger alone.
            return names.iter().filter(|(c, ..)| self.unique.contains_key(c))
                .map(|r| self.unique[&r.0].map(|_| r.clone())).collect();
        }
        let records = if self.nodes.len() == 1 {
            let node = self.nodes.values().next()?.node();
            crate::sip::late_inputs_of_node(node).into_iter().map(|(k, n, h)| (node, k, n, h)).collect()
        } else {
            // One pass over the shared ledger for the entire graph.
            crate::sip::node_late_inputs()
        };
        for (node, kind, name, hash) in records {
            let key = node_key(node);
            let Some(env) = self.nodes.get(&key) else {
                if crate::sip::is_auxiliary_node(node) { continue; }
                return None;
            };
            mirrors.insert((env.name(), kind, name.clone(), hash));
            reads.push((key, kind, name, hash));
        }
        for (krate, kind, name, hash) in names {
            if mirrors.contains(&(krate.as_str(), *kind, name.clone(), *hash)) { continue; }
            let i = (*self.unique.get(krate)?)?;
            let key = &self.keys[i];
            if self.nodes.contains_key(key) {
                if !self.restored.contains(&i) { return None; }
                // A restored crate's front image may replay an UNTRACKED_CALL mark into the
                // legacy name ledger; keep it attributed to that crate rather than rejecting it.
                if !untracked_call(*kind, name) && self.now(key, *kind, name)? != *hash { return None; }
            }
            reads.push((key.clone(), *kind, name.clone(), *hash));
        }
        Some(reads)
    }

    /// Replayed reads must reach later verdicts as well. Validate the entire
    /// set before publishing any read back to the node and compatibility ledgers.
    fn replay(&self, reads: &[LateRead]) -> Option<()> {
        let mut values = Vec::new();
        for (key, kind, name, hash) in reads {
            let value = self.value(key, *kind, name)?;
            if crate::sip::late_hash(value.as_deref()) != *hash { return None; }
            values.push(value);
        }
        for ((key, kind, name, _), value) in reads.iter().zip(values) {
            let env = self.nodes.get(key).map(Arc::as_ref);
            crate::crates::note_late_input_in(env, env.map_or(key.as_str(), CrateEnv::name), *kind, name, value.as_deref());
        }
        Some(())
    }
}

/// check_bodies.rs validates legacy producers here after unstow_late has
/// checked and replayed every graph node against its own environment.
pub(crate) fn late_now(c: &str, kind: u8, name: &str) -> u128 {
    let content = crate::crates::late_value_in(None, c, kind, name);
    crate::sip::late_hash(content.as_deref())
}

/// How a check's payloads name places apart from where its checkout lies (module doc): a path
/// under an anchor in its anchored spelling, and so each place a diagnostic names (an anchor's
/// folder where a path starts, then a file of the check up to `:<line>`). A payload that names
/// the checkout otherwise -- a value made of its folder, a spelling of it no place uses, a marker
/// -- is stored as it is, bound to its worktree (the anchors' key): a check elsewhere finds it
/// under the same key and checks its crate again.
struct Stow<'a> {
    anchors: &'a crate::dirs::Anchors,
    /// the checkout's spellings (cache.rs); None: no reliable list, every payload is bound
    checkout: Option<&'a crate::cache::CheckoutText>,
    /// the check's files: the places a diagnostic names
    places: HashSet<&'a str>,
}

impl<'a> Stow<'a> {
    fn new(anchors: &'a crate::dirs::Anchors, checkout: Option<&'a crate::cache::CheckoutText>, places: impl IntoIterator<Item = &'a str>) -> Stow<'a> {
        Stow { anchors, checkout, places: places.into_iter().collect() }
    }

    /// Whether `s` names the checkout (any spelling of its folders), an anchor's folder or a marker.
    fn names_checkout(&self, s: &str) -> bool {
        s.contains('\0') || self.checkout.is_none_or(|c| c.found_in(s.as_bytes())) || self.anchors.dirs().any(|(_, dir)| s.contains(dir))
    }

    /// A path as stored: anchored (normalized, else by its folder's printed spelling: a Windows
    /// path), else as it is when it names no checkout. None: bound.
    fn path(&self, p: &str) -> Option<String> {
        let exact = |a: String| (self.anchors.unanchored(&a).as_deref() == Some(p)).then_some(a);
        match self.anchors.anchored(p) {
            Some(a) => exact(a).or_else(|| self.anchors.anchored_printed(p).and_then(exact)),
            None => (!self.names_checkout(p)).then(|| p.to_string()),
        }
    }

    /// A late input's name as stored: a file's as a path, a variable's as it is.
    fn late_name(&self, kind: u8, name: &str) -> Option<String> {
        if crate::sip::late_base(kind) == crate::sip::LATE_FILE { self.path(name) } else { (!name.contains('\0')).then(|| name.to_string()) }
    }

    /// Late inputs as stored. None: bound.
    fn late(&self, late: &[(String, u8, String, u128)]) -> Option<Vec<(String, u8, String, u128)>> {
        late.iter().map(|(c, kind, name, h)| Some((c.clone(), *kind, self.late_name(*kind, name)?, *h))).collect()
    }

    /// A diagnostic as stored: the places it names anchored. None: it names the checkout otherwise.
    fn text(&self, t: &str) -> Option<String> {
        let b = t.as_bytes();
        let path_byte = |c: u8| c.is_ascii_alphanumeric() || c >= 0x80 || b"/\\._-~+@%".contains(&c);
        // (each anchor's folder as normalized, followed by `/`, and as this checkout's paths print
        // it (a Windows `C:\ws`), followed by either separator)
        let mut at: Vec<(usize, usize, bool)> = Vec::new();
        let spellings = self.anchors.dirs().map(|(_, dir)| (dir, false)).chain(self.anchors.printed().map(|(_, dir)| (dir, true)));
        for (dir, printed) in spellings.filter(|(dir, _)| !dir.is_empty()) {
            for (i, _) in t.match_indices(dir) {
                let sep = b.get(i + dir.len()).is_some_and(|&c| c == b'/' || (printed && c == b'\\'));
                if !sep || (i > 0 && path_byte(b[i - 1])) { continue; }
                let line = t[i..].find('\n').map_or(t.len(), |n| i + n);
                let end = t[i..line].match_indices(':').map(|(j, _)| i + j)
                    .find(|&j| b.get(j + 1).is_some_and(u8::is_ascii_digit) && self.places.contains(&t[i..j]));
                if let Some(end) = end { at.push((i, end, printed)); }
            }
        }
        at.sort_unstable();
        let (mut out, mut residue, mut last) = (String::with_capacity(t.len()), String::new(), 0);
        for (i, end, printed) in at {
            if i < last { continue; }
            out.push_str(&t[last..i]);
            out.push_str(&if printed { self.anchors.anchored_printed(&t[i..end]) } else { self.anchors.anchored(&t[i..end]) }?);
            residue.push_str(&t[last..i]);
            residue.push('\n');
            last = end;
        }
        out.push_str(&t[last..]);
        residue.push_str(&t[last..]);
        if self.names_checkout(&residue) { return None; }
        (self.anchors.unanchored_text(&out).as_deref() == Some(t)).then_some(out)
    }

    /// A verdict as stored. None: bound.
    fn verdict(&self, v: &Verdict) -> Option<Verdict> {
        let entries = v.entries.iter().map(|e| Some(Stored {
            phase: e.phase, step: e.step, flags: e.flags, seq: e.seq, text: self.text(&e.text)?,
            group: match &e.group { GroupAt::Path(p, l, c) => GroupAt::Path(self.path(p)?, *l, *c), g => g.clone() },
        })).collect::<Option<_>>()?;
        Some(Verdict { late: self.late(&v.late)?, refs: v.refs.clone(), deps: v.deps.clone(), names: v.names.clone(), entries })
    }
}

/// A stored payload's names as this checkout reads them (`Stow`): a worktree-free payload's
/// (bound to tree 0) under this checkout's anchors, a bound one's as they are.
struct Unstow<'a> {
    anchors: &'a crate::dirs::Anchors,
    free: bool,
}

impl<'a> Unstow<'a> {
    /// None: a payload bound to another worktree.
    fn of(anchors: &'a crate::dirs::Anchors, tree: u128) -> Option<Unstow<'a>> {
        (tree == 0 || tree == anchors.key()).then_some(Unstow { anchors, free: tree == 0 })
    }

    /// None (here and below): a marker of an anchor this checkout does not have.
    fn text(&self, s: String) -> Option<String> {
        if !self.free { return Some(s); }
        let read = match self.anchors.unanchored_text(&s)? { std::borrow::Cow::Owned(o) => Some(o), std::borrow::Cow::Borrowed(_) => None };
        Some(read.unwrap_or(s))
    }

    fn path(&self, s: String) -> Option<String> {
        if !self.free { return Some(s); }
        let read = match self.anchors.unanchored(&s)? { std::borrow::Cow::Owned(o) => Some(o), std::borrow::Cow::Borrowed(_) => None };
        Some(read.unwrap_or(s))
    }

    fn late_name(&self, kind: u8, name: String) -> Option<String> {
        if crate::sip::late_base(kind) == crate::sip::LATE_FILE { self.path(name) } else { Some(name) }
    }
}

impl Reuse {
    /// The reuse of a one-shot check of `checked` rooted at `root`, in the cache's folder, in the
    /// store's mode (RELAX_CACHE). None if off, or no verdict can be read or stored.
    pub(crate) fn open(prog: &Program, root: u32, checked: &[u32]) -> Option<Reuse> {
        let mode = crate::cache::mode_from_env(&prog.session.options)?;
        let mut r = Self::open_in(prog, root, checked, &crate::dirs::relax_dir().join("cache"), mode)?;
        if r.verdict_write { r.after_std = Some(CheckWrite::default()); }
        Some(r)
    }

    /// `open` with the store in `dir`. On: the check stores what it finds. ReadOnly: it stores
    /// nothing. Verify: every crate is checked, nothing stored, and the stored body verdicts are
    /// compared with the bodies' checks.
    pub(crate) fn open_in(prog: &Program, root: u32, checked: &[u32], dir: &Path, mode: crate::cache::Mode) -> Option<Reuse> {
        let (storing, verify) = (mode == crate::cache::Mode::On, mode == crate::cache::Mode::Verify);
        let t0 = std::time::Instant::now();
        let n = prog.crates.len();
        let mut checked = checked.to_vec();
        checked.sort_unstable();
        checked.dedup();
        let crates = CrateFiles::index(prog);
        let idents: Vec<u128> = crates.iter().map(|c| c.ident).collect();
        let mut is_checked = vec![false; n];
        for &c in &checked { is_checked[c as usize] = true; }
        let closures: Vec<Vec<u32>> = checked.iter().map(|&c| crate::check::dependency_closure(prog, c)).collect();
        // the crates some checked crate depends on whose interface stands for them: the checked
        // ones, and the other crates one can edit (interface_stands_for)
        let mut iface_of = vec![false; n];
        for &d in closures.iter().flatten() {
            if !prog.crates[d as usize].proc_macro && (is_checked[d as usize] || interface_stands_for(prog, d)) { iface_of[d as usize] = true; }
        }
        let sources = LateSources::new(prog.crates.iter().enumerate().map(|(i, c)| {
            // ColdFront marks fresh parses restored when their writes are queued.
            // Only a load from an image has no newly encoded front.
            let restored = prog.front_restored.get(i) == Some(&true)
                && prog.front_ahead.get(i).is_some_and(Vec::is_empty);
            (prog.syms.str(c.name), c.env(), restored)
        }));
        let observed = sources.attributed(&crate::sip::late_inputs())
            .filter(|_| idents.iter().collect::<HashSet<_>>().len() == n);
        let tracked = observed.as_ref().is_some_and(|reads| reads.iter().all(|r| known_read(r.1)));
        // A hosted proc macro's mark is not an input: the check can still read and store
        // the verdicts of crates whose own late lists hold no mark, and std's.
        let untracked_calls_only = observed.as_ref().is_some_and(|reads| reads.iter().all(|r| known_read(r.1) || untracked_call(r.1, &r.2)));
        // A mark of a crate outside the program cannot be scoped to any crate: no verdict is.
        let unmapped_untracked = observed.as_ref().is_some_and(|reads| reads.iter().any(|r| !known_read(r.1)
            && !sources.keys.iter().any(|k| k == &r.0)));
        let readable = tracked || (untracked_calls_only && !unmapped_untracked);
        if !tracked && std::env::var_os("RELAX_CHECK_TIMES").is_some() {
            eprintln!("check-reuse: untracked reads, attributed {}, per-crate verdicts eligible {readable}", observed.is_some());
        }
        // Any other unknown input rules out both replay and publication. The check
        // still runs in full, without hashing bodies and interfaces for the store.
        if !readable && !verify { return None; }
        // The crates a mark was recorded for, and what it can reach: a crate whose
        // closure holds one can see the macro's expansion; one whose parse invokes a
        // proc macro reaching one cannot be certified by its parse key.
        let untracked: Vec<bool> = {
            let mut u = vec![false; n];
            for r in observed.iter().flatten().filter(|r| !known_read(r.1)) {
                if let Some(i) = sources.keys.iter().position(|k| k == &r.0) { u[i] = true; }
            }
            u
        };
        let propagate = |seed: &[bool]| -> Vec<bool> {
            let mut reached = seed.to_vec();
            loop {
                let mut changed = false;
                for c in 0..n {
                    if reached[c] { continue; }
                    if prog.crates[c].deps.iter().any(|&(_, d)| reached.get(d as usize).copied().unwrap_or(false)) {
                        reached[c] = true;
                        changed = true;
                    }
                }
                if !changed { break; }
            }
            reached
        };
        let closure_untracked = propagate(&untracked);
        let verdict_untracked: Vec<bool> = checked.iter().enumerate().map(|(j, &c)| {
            untracked[c as usize] || closures[j].iter().any(|&d| {
                if prog.crates[d as usize].proc_macro {
                    closure_untracked[d as usize]
                } else {
                    !iface_of[d as usize] && untracked[d as usize]
                }
            })
        }).collect();
        let pm_untracked: Vec<bool> = (0..n).map(|c| prog.crates[c].proc_macro && closure_untracked[c]).collect();
        let parse_reaches_untracked_pm = propagate(&pm_untracked);
        let parse_untracked: Vec<bool> = (0..n).map(|c| untracked[c] || parse_reaches_untracked_pm[c]).collect();
        let heads: Vec<u128> = (0..n as u32).map(|c| head_hash(prog, c, &idents)).collect();
        let skipped = skipped_files(prog, None);
        let text_files = crate_files(prog, &skipped);
        let mut anchors = crate::dirs::Anchors::current(&crate::std_dir());
        let texts: Vec<u128> = (0..n).map(|c| crate_hash(&anchors, "check-text", heads[c], text_files[c].iter().map(|(p, h)| (p.as_str(), *h)))).collect();
        let env = env_key(prog);
        let set = set_key(recipe_ident(prog, root), checked.iter().map(|&c| recipe_ident(prog, c)).collect());
        let write = storing && tracked;
        let verdict_write = storing && readable;
        let path = store_path(dir, set);
        let store = if verify { None } else { open_check_store(&path, verdict_write) };
        // The active set includes a local fact record per crate, a cached interface per
        // table and a std-clean record. Copy hit payloads only for an upcoming compaction.
        let tables = iface_of.iter().filter(|&&of| of).count();
        // (and a digest per file of the crates whose digests are stored by file)
        let digest_files: usize = crates.iter().enumerate().filter(|(c, f)| (iface_of[*c] || is_checked[*c]) && f.files.len() >= FILE_DIGEST_FILES).map(|(_, f)| f.files.len()).sum();
        let budget = 8 * checked.len() + 2 * tables + 64 + n + tables + 1 + digest_files;
        let drop_all = verdict_write && store.as_ref().is_some_and(|s| s.index.len() > budget);
        let mut summaries = Summaries::default();
        let mut digests = Digests::new(prog, crates, &skipped);
        let parse_keys: Vec<_> = digests.crates.iter().enumerate().map(|(c, files)|
            if verify || parse_untracked.get(c).copied().unwrap_or(true) { None } else { crate_parse_key(prog, files) }).collect();
        let mut fact_hits = 0;
        let mut attr_masks = vec![u8::MAX; n];
        let facts: Vec<_> = parse_keys.iter().enumerate().map(|(c, &key)| {
            if let Some(facts) = summaries.read(store.as_ref(), key, KIND_CRATE_FACTS, drop_all, CrateFacts::decode) {
                fact_hits += 1;
                attr_masks[c] = facts.attrs;
                return facts;
            }
            let facts = CrateFacts::read(prog, c, &digests.crates[c].files, true);
            if let Some(key) = key.filter(|_| verdict_write) {
                summaries.new.push(crate::pack::NewEntry { key, kind: KIND_CRATE_FACTS, payload: facts.encode() });
            }
            facts
        }).collect();
        let places = crate::cache::places_crates(prog, &facts);
        if !verify && readable {
            digests.keyed(prog, (0..n).filter(|&c| (iface_of[c] || is_checked[c]) && !parse_untracked[c]), &places);
        }
        let mut ifaces = vec![0; n];
        let mut missing = Vec::new();
        let mut iface_keys = vec![None; n];
        for c in 0..n {
            if !iface_of[c] { continue; }
            let key = parse_keys[c].map(|parse| iface_cache_key(parse, heads[c], &places[c], &digests.skipped[c]));
            iface_keys[c] = key;
            match summaries.read(store.as_ref(), key, KIND_IFACE, drop_all, |p| Some(u128::from_le_bytes(p.try_into().ok()?))) {
                Some(iface) => ifaces[c] = iface,
                None => missing.push(c as u32),
            }
        }
        if std::env::var_os("RELAX_CHECK_TIMES").is_some() {
            eprintln!("relax check: reuse summaries: {fact_hits}/{n} crate facts, {}/{tables} interfaces", tables - missing.len());
        }
        digests.ensure_crate_digests(prog, &missing, &places, DigestStore { store: store.as_ref(), summaries: &mut summaries, keep: drop_all, write });
        for &c in &missing {
            let c = c as usize;
            ifaces[c] = digests.iface(c, heads[c], &anchors);
            if let Some(key) = iface_keys[c].filter(|_| verdict_write) {
                summaries.new.push(crate::pack::NewEntry { key, kind: KIND_IFACE, payload: ifaces[c].to_le_bytes().to_vec() });
            }
        }
        let mut deep: HashMap<u32, u128> = HashMap::new();
        let keys: Vec<u128> = checked.iter().zip(&closures).map(|(&c, closure)| {
            let ci = &prog.crates[c as usize];
            let mut h = Sip128::new();
            h.str("relax-check-crate");
            h.u128(env);
            h.u128(set);
            h.u128(texts[c as usize]);
            h.u8(ci.is_bin as u8);
            h.u8(ci.harness as u8);
            let mut v: Vec<u128> = closure.iter().map(|&d| {
                if prog.crates[d as usize].proc_macro { *deep.entry(d).or_insert_with(|| deep_text(prog, d, &texts)) }
                else if iface_of[d as usize] { idents[d as usize] }
                else { texts[d as usize] }
            }).collect();
            v.sort_unstable();
            h.u32(v.len() as u32);
            for x in v { h.u128(x); }
            h.finish128()
        }).collect();
        let deps: Vec<Vec<(u128, u128)>> = closures.iter().map(|closure| {
            let mut v: Vec<(u128, u128)> = closure.iter().filter(|&&d| iface_of[d as usize]).map(|&d| (idents[d as usize], ifaces[d as usize])).collect();
            v.sort_unstable();
            v
        }).collect();
        let run_key = {
            let mut h = Sip128::new();
            h.str("relax-check-run");
            h.u128(set);
            let mut v = keys.clone();
            v.sort_unstable();
            for x in v { h.u128(x); }
            h.finish128()
        };
        let trace = std::env::var_os("RELAX_CHECK_REUSE_TRACE").is_some();
        // (its folders as its own files print them: a stored path is read back in this spelling)
        anchors.learn_printed(prog.file_paths.iter().map(String::as_str));
        let checkout = if verdict_write { crate::cache::CheckoutText::of(&anchors) } else { None };
        let mut r = Reuse {
            attr_masks, defs_at_open: prog.defs.len(),
            path, store: None, after_std: None, tracked, write, verdict_write, closure_untracked, verdict_untracked,
            hit: vec![false; checked.len()], raw: vec![None; checked.len()],
            vkeys: vec![0; checked.len()], late_names: vec![None; checked.len()], keys, checked, closures, iface_of, places,
            stored: Vec::new(), run_key, run_hit: false, idents, texts, parse_keys, heads, ifaces, summaries, table_stored: vec![false; n],
            digests, tables: (0..n).map(|_| None).collect(), deps, restore: Vec::new(), drop_all, sig_clean: false, t_keys: Default::default(),
            skipped: (skipped.iter().filter(|s| is_checked[s.0 as usize]).count(), skipped.iter().filter(|s| !is_checked[s.0 as usize]).count()),
            sources, files: Vec::new(), late: Vec::new(), complete: false, recorded: Vec::new(),
            verify, env, set, bodies_new: Vec::new(), bodies_keep: Vec::new(), bodies_tables: Vec::new(), anchors, checkout,
        };
        r.restore = vec![false; r.checked.len()];
        // RELAX_CHECK_REUSE_TRACE: each crate's key parts (two checks' traces diff to what changed)
        if trace {
            let which: Vec<u32> = (0..n as u32).filter(|&c| r.iface_of[c as usize]).collect();
            r.digests.ensure_crate_digests(prog, &which, &r.places, DigestStore { store: r.store.as_ref(), summaries: &mut r.summaries, keep: r.drop_all, write: r.write });
            for c in 0..n {
                let j = r.checked.binary_search(&(c as u32)).ok();
                eprintln!("check-reuse-trace: {} checked={} text={:032x} iface={:032x} key={}", prog.syms.str(prog.crates[c].name), j.is_some(), r.texts[c], r.ifaces[c], j.map_or(String::new(), |j| format!("{:032x}", r.keys[j])));
                for (p, h) in &text_files[c] { eprintln!("check-reuse-trace:   {} {:032x}", p, h); }
                for f in &r.digests.cur[c] { eprintln!("check-reuse-trace:   {} {:032x} iface", f.path, f.iface); }
            }
            for s in &skipped { eprintln!("check-reuse-trace: skipped {} {}", prog.syms.str(prog.crates[s.0 as usize].name), s.1); }
            // (=<path part>[,<path part>..]: the interface text of the files whose path holds one)
            if let Some(parts) = std::env::var("RELAX_CHECK_REUSE_TRACE").ok().filter(|v| v.len() > 1) {
                for (f, p) in prog.file_paths.iter().enumerate().filter(|(_, p)| parts.split(',').any(|q| !q.is_empty() && p.contains(q))) {
                    let pf = &prog.files[f];
                    let lazy = pf.ast.items.iter().filter(|it| matches!(&it.kind, crate::ast::ItemKind::Fn(sig, body, _) if body.is_none() && pf.ast.fn_sig(*sig).lazy_body.is_some())).count();
                    eprintln!("check-reuse-trace: iface text of {} ({} items, {} lazy bodies, src {} of {}):\n{}", p, pf.ast.items.len(), lazy, pf.src_len, pf.src.len(), String::from_utf8_lossy(&crate::cache::file_iface_text(prog, f)));
                }
            }
        }
        if let Some(store) = store.as_ref() {
            for c in 0..n {
                if r.iface_of[c] { r.table_stored[c] = store.has_entry(table_key(r.idents[c], r.ifaces[c]), KIND_TABLE); }
            }
            let by_ident: HashMap<u128, u32> = r.idents.iter().enumerate().map(|(c, &i)| (i, c as u32)).collect();
            let mut late_memo: HashMap<(String, u8, String), u128> = HashMap::new();
            // verdicts checked against interfaces that changed since: (j, verdict, the changed
            // (crate, interface it saw))
            let mut changed: Vec<(usize, Verdict, Vec<(u32, u128)>)> = Vec::new();
            for j in 0..r.checked.len() {
                let crate_name = prog.syms.str(prog.crates[r.checked[j] as usize].name);
                // This crate (or a proc-macro / text-keyed dependency) ran an untracked macro:
                // no stored verdict certifies it. An interface-keyed dependency's fresh interface
                // already reflects its latest expansion.
                if r.verdict_untracked.get(j).copied().unwrap_or(true) {
                    if trace { eprintln!("check-reuse-trace: {}: its closure reaches an untracked proc macro", crate_name); }
                    continue;
                }
                let Some((KIND_LATE, names)) = store.get_checked(late_key(r.keys[j])) else {
                    if trace { eprintln!("check-reuse-trace: {}: no verdict under its key", crate_name); }
                    continue;
                };
                let Some(late) = decode_late(names, &r.anchors) else {
                    if trace { eprintln!("check-reuse-trace: {}: its verdict is another worktree's", crate_name); }
                    continue;
                };
                // A mark is no input: a verdict resting on it cannot be reused.
                if late.iter().any(|(_, k, name)| untracked_call(*k, name)) {
                    if trace { eprintln!("check-reuse-trace: {}: its verdict rests on an untracked proc macro", crate_name); }
                    continue;
                }
                let Some(late) = late.into_iter().map(|(c, k, name)| {
                    let h = match late_memo.entry((c.clone(), k, name.clone())) {
                        std::collections::hash_map::Entry::Occupied(e) => *e.get(),
                        std::collections::hash_map::Entry::Vacant(e) => *e.insert(r.sources.now(&c, k, &name)?),
                    };
                    Some((c, k, name, h))
                }).collect::<Option<Vec<_>>>() else { continue };
                if trace { for (c, k, name, h) in &late { eprintln!("check-reuse-trace: {crate_name}: late {c} {k} {name} {h:032x}"); } }
                let vkey = verdict_key(r.keys[j], &late);
                let Some((KIND_CRATE, p)) = store.get_checked(vkey) else {
                    if trace { eprintln!("check-reuse-trace: {}: no verdict for its late inputs' values", crate_name); }
                    continue;
                };
                let Some(v) = decode(p, &r.anchors) else {
                    if trace { eprintln!("check-reuse-trace: {}: its verdict is another worktree's", crate_name); }
                    continue;
                };
                let late_ok = v.late == late;
                let refs_ok = v.refs.iter().all(|(i, t)| by_ident.get(i).is_some_and(|&c| r.texts[c as usize] == *t));
                // (the key holds the closure's interface-keyed crates by identity: these are they)
                if !late_ok || !refs_ok || v.deps.len() != r.deps[j].len() {
                    if trace {
                        let late = v.late.iter().find(|(c, k, name, h)| late_memo.get(&(c.clone(), *k, name.clone())).is_some_and(|now| now != h));
                        eprintln!("check-reuse-trace: {}: its verdict does not stand: late input changed {:?}, diagnostics' crates unchanged {refs_ok}, closure {} -> {}",
                            crate_name, late.map(|(c, k, name, _)| (c, k, name)), v.deps.len(), r.deps[j].len());
                    }
                    continue;
                }
                let mut since: Vec<(u32, u128)> = Vec::new();
                for ((i, was), (i2, now)) in v.deps.iter().zip(&r.deps[j]) {
                    if i != i2 { since.push((u32::MAX, 0)); break; }
                    if was != now { since.push((by_ident[i], *was)); }
                }
                if !tracked && !since.is_empty() { continue; }
                r.vkeys[j] = vkey;
                r.raw[j] = Some(p.to_vec());
                r.late_names[j] = Some(names.to_vec());
                if since.is_empty() {
                    r.hit[j] = true;
                    r.late.extend(v.late);
                    r.stored.extend(v.entries);
                } else {
                    changed.push((j, v, since));
                }
            }
            if !changed.is_empty() {
                let pairs: Vec<(u32, u128)> = changed.iter().flat_map(|x| x.2.iter().copied()).filter(|p| p.0 != u32::MAX).collect();
                let dirty = Dirty::of(prog, &mut r, store, &pairs, &[], trace);
                let stow = Stow::new(&r.anchors, r.checkout.as_ref(), prog.file_paths.iter().map(String::as_str));
                for (j, v, since) in changed {
                    let c = r.checked[j];
                    let ok = since.iter().all(|&(d, was)| d != u32::MAX && !dirty.unknown.contains(&(d, was)))
                        && !dirty.reaches(&r.closures[j], &v.names);
                    if trace { eprintln!("check-reuse-trace: {} checked against changed interfaces: {}", prog.syms.str(prog.crates[c as usize].name), if ok { "stands" } else { "checked again" }); }
                    if ok {
                        let v = Verdict { deps: r.deps[j].clone(), ..v };
                        r.raw[j] = Some(encode(&v, &stow));
                        r.hit[j] = true;
                        r.restore[j] = true;
                        r.late.extend(v.late);
                        r.stored.extend(v.entries);
                    } else {
                        r.vkeys[j] = 0;
                        r.raw[j] = None;
                        r.late_names[j] = None;
                    }
                }
            }
            r.late.sort_unstable();
            r.late.dedup();
            // A hit can be the only reader of an input from a lazy body.
            // Republish its provenance before any subsequent cache writer.
            if r.sources.replay(&r.late).is_none() {
                r.hit.fill(false);
                r.restore.fill(false);
                r.stored.clear();
                r.late.clear();
                r.write = false;
                r.files = text_files.into_iter().flatten().collect();
                r.t_keys = t0.elapsed();
                return Some(r);
            }
            r.run_hit = matches!(store.get_checked(r.run_key), Some((KIND_RUN, _)));
        }
        // Verify reads stored bodies to compare them, while all crate and item summaries miss.
        // Keep the open store for `std_clean_hit` even when `!tracked` (body reuse checks `tracked`).
        r.store = if verify { open_check_store(&r.path, false) } else { store };
        r.files = text_files.into_iter().flatten().collect();
        r.t_keys = t0.elapsed();
        Some(r)
    }

    /// The hits whose verdicts were checked against interfaces that changed since.
    pub(crate) fn restored(&self) -> usize { self.restore.iter().filter(|a| **a).count() }

    /// The nodes now of each crate of `which` (CheckNode; a file the load skipped is one always
    /// node of its text), by crate.
    fn nodes_now(&mut self, prog: &Program, which: &[u32], user: &crate::cache::UserNames) -> Vec<(u32, Vec<CheckNode>)> {
        self.digests.ensure_crate_digests(prog, which, &self.places, DigestStore { store: self.store.as_ref(), summaries: &mut self.summaries, keep: self.drop_all, write: self.write });
        let want: Vec<usize> = which.iter().flat_map(|&c| self.digests.cur[c as usize].iter().filter_map(|f| f.file)).collect();
        let mut by_file = crate::cache::check_nodes_of(prog, &want, &self.digests.by_file, &user.macros);
        which.iter().map(|&c| {
            let mut v = Vec::new();
            for f in &self.digests.cur[c as usize] {
                let (tag, hash) = match f.file {
                    Some(k) => {
                        v.extend(by_file.get_mut(k).and_then(Option::take).unwrap_or_default());
                        if f.extra == 0 { continue; }
                        // The item pieces omit the statics' initializers and the file's places.
                        // A change to this always node checks every crate that can see the file again.
                        ("check-file-extra", f.extra)
                    }
                    None => ("check-skipped-file", f.iface),
                };
                v.push(always_node(tag, &f.path, hash));
            }
            (c, v)
        }).collect()
    }

    /// A deferred load can add items after the immutable parse facts were read.
    pub(crate) fn attr_masks(&self, prog: &Program) -> Option<&[u8]> {
        (!self.verify && self.defs_at_open == prog.defs.len() && self.digests.open_files == prog.files.len())
            .then_some(&self.attr_masks)
    }

    /// Whether checked crate `c`'s verdict is reused.
    pub(crate) fn is_hit(&self, c: u32) -> bool {
        self.checked.binary_search(&c).is_ok_and(|j| self.hit[j])
    }

    /// Whether a reused verdict covers this crate's full source text.
    pub(crate) fn text_covered(&self, k: u32) -> bool {
        if self.is_hit(k) { return true; }
        !self.iface_of.get(k as usize).copied().unwrap_or(true)
            && self.closures.iter().enumerate().any(|(j, cl)| self.hit[j] && cl.contains(&k))
    }

    pub(crate) fn hits(&self) -> usize { self.hit.iter().filter(|h| **h).count() }

    pub(crate) fn crates(&self) -> usize { self.checked.len() }

    /// The checked crates, sorted.
    pub(crate) fn checked(&self) -> &[u32] { &self.checked }

    /// Every crate hit and a passing check of the same keys stored its run record (run.rs: the
    /// check ends after the load).
    pub(crate) fn full(&self) -> bool { self.run_hit && self.hit.iter().all(|h| *h) }

    /// The hits' diagnostics: the late lints only when `late_ok`, the well-formedness checks'
    /// only when they ran (`wf_ran`), as the check that stored them would have reported them.
    pub(crate) fn replayed(&self, late_ok: bool, wf_ran: bool) -> Vec<Entry> {
        self.stored.iter().filter(|s| (late_ok || s.flags & LATE == 0) && (wf_ran || s.flags & WF == 0)).map(|s| Entry {
            stage: Stage::new(s.phase, s.step), seq: s.seq, out: Out::Warning(s.text.clone()), group_at: Some(s.group.clone()),
        }).collect()
    }

    /// A check whose every crate is unchanged (`full`), or one that stored the verdicts of all
    /// the others (`complete`): the stored diagnostics in the order the check that stored them
    /// printed them (`print_reused_texts` prints them).
    pub(crate) fn reused_texts(&self, prog: &Program) -> Vec<String> {
        let all = self.stored.iter().chain(&self.recorded).map(|s| Entry {
            stage: Stage::new(s.phase, s.step), seq: s.seq, out: Out::Warning(s.text.clone()), group_at: Some(s.group.clone()),
        }).collect();
        crate::check_order::sort(prog, all).into_iter()
            .filter_map(|e| match e.out { Out::Warning(s) => Some(s), _ => None }).collect()
    }

    /// A passing check's diagnostics `entries` (its own: no replayed one; `flags` LATE / WF,
    /// parallel) stored as the verdicts of the crates that did not hit, and its run record
    /// when `sig_clean`. Nothing when a diagnostic belongs to no checked crate, or anything was
    /// accepted only in relaxed Rust (its report is the whole check's).
    pub(crate) fn record(&mut self, prog: &Program, entries: &[Entry], flags: &[u8]) {
        if !self.verdict_write { return; }
        let verbose = prog.session.options.verbose;
        if relax_types::borrowck::relaxed_pending() || crate::relaxed::pending() {
            if verbose { eprintln!("relax check: verdicts not stored: sites accepted only in relaxed Rust"); }
            return;
        }
        let mut by_path: HashMap<&str, Option<u32>> = HashMap::new();
        for (f, p) in prog.file_paths.iter().enumerate() {
            if let Some(&c) = prog.file_crate.get(f) {
                by_path.entry(p.as_str()).and_modify(|k| { if *k != Some(c) { *k = None; } }).or_insert(Some(c));
            }
        }
        let mut per: Vec<Vec<usize>> = vec![Vec::new(); self.checked.len()];
        for (i, e) in entries.iter().enumerate() {
            let text = match &e.out { Out::Warning(s) => s.as_str(), _ => return };
            // whose check reported it: the definition it was reported in, else its place's crate
            let producer = if e.stage.group != NO_DEF && (e.stage.group.0 as usize) < prog.defs.len() { Some(prog.def(e.stage.group).krate) }
                else { crate::check_order::path_of(text).and_then(|p| by_path.get(p).copied().flatten()) };
            let Some(j) = producer.and_then(|k| self.checked.binary_search(&k).ok()) else {
                if verbose { eprintln!("relax check: verdicts not stored: a diagnostic of no checked crate: {}", text.lines().next().unwrap_or("")); }
                return;
            };
            // (a hit's own diagnostics are in its stored verdict already)
            if !self.hit[j] { per[j].push(i); }
        }
        let stages: Vec<Stage> = entries.iter().map(|e| e.stage).collect();
        let groups = crate::check_order::groups_at(prog, &stages);
        let Some(late) = self.reads(&crate::sip::late_inputs(), true) else { return };
        // the names the text of each crate that did not hit writes (its fragments' and expansions'
        // among them)
        let fresh: Vec<usize> = (0..self.checked.len()).filter(|&j| !self.hit[j]).collect();
        let mut slot: Vec<Option<usize>> = vec![None; prog.crates.len()];
        for (k, &j) in fresh.iter().enumerate() { slot[self.checked[j] as usize] = Some(k); }
        let mut files: Vec<Vec<usize>> = vec![Vec::new(); fresh.len()];
        for (f, &c) in prog.file_crate.iter().enumerate() {
            if let Some(k) = slot.get(c as usize).copied().flatten() { files[k].push(f); }
        }
        let mut text_names = crate::cache::text_names(prog, &files).into_iter();
        let stow = Stow::new(&self.anchors, self.checkout.as_ref(), prog.file_paths.iter().map(String::as_str));
        let mut new: Vec<crate::pack::NewEntry> = Vec::new();
        // every crate that did not hit has a verdict to store: a skipped one leaves the
        // check incomplete (no run record, no warm mark for the next check)
        let mut stored_all = true;
        for j in 0..self.checked.len() {
            if self.hit[j] { continue; }
            let written = text_names.next().unwrap_or_default();
            let c = self.checked[j];
            let mine = self.late_of(prog, j, &late);
            // Its verdict would rest on a mark no input certifies: keep none of it.
            if self.verdict_untracked.get(j).copied().unwrap_or(true)
                || mine.iter().any(|(_, kind, name, _)| untracked_call(*kind, name)) {
                stored_all = false;
                if prog.session.options.verbose { eprintln!("relax check: verdict not stored for {}: an untracked proc macro", prog.syms.str(prog.crates[c as usize].name)); }
                continue;
            }
            // the other crates its diagnostics point into (their text: positions and the mod chains)
            let mut refs: Vec<(u128, u128)> = Vec::new();
            for &i in &per[j] {
                let Out::Warning(text) = &entries[i].out else { continue };
                let group = match &groups[i] { GroupAt::Path(p, ..) => Some(p.as_str()), _ => None };
                for p in crate::check_order::paths_named(text).into_iter().chain(group) {
                    if let Some(&owner) = by_path.get(p) {
                        let Some(k) = owner else { return };
                        if k != c { refs.push((self.idents[k as usize], self.texts[k as usize])); }
                    }
                }
            }
            refs.sort_unstable();
            refs.dedup();
            let entries: Vec<Stored> = per[j].iter().filter_map(|&i| {
                let e = &entries[i];
                let Out::Warning(text) = &e.out else { return None };
                Some(Stored { phase: e.stage.phase, step: e.stage.step, flags: flags[i], seq: e.seq, group: groups[i].clone(), text: text.clone() })
            }).collect();
            let late = mine.into_iter().cloned().collect();
            let mut v = Verdict { late, refs, deps: self.deps[j].clone(), names: written, entries };
            v.late.sort_unstable();
            new.push(crate::pack::NewEntry { key: late_key(self.keys[j]), kind: KIND_LATE, payload: encode_late(&v.late, &stow) });
            new.push(crate::pack::NewEntry { key: verdict_key(self.keys[j], &v.late), kind: KIND_CRATE, payload: encode(&v, &stow) });
            self.recorded.extend(v.entries);
        }
        // a hit checked against interfaces that changed since: stored with today's
        for j in 0..self.checked.len() {
            if !self.restore[j] { continue; }
            if let Some(p) = self.raw[j].take() { new.push(crate::pack::NewEntry { key: self.vkeys[j], kind: KIND_CRATE, payload: p }); }
        }
        if self.sig_clean && stored_all {
            new.push(crate::pack::NewEntry { key: self.run_key, kind: KIND_RUN, payload: VERSION.to_le_bytes().to_vec() });
            // (with the verdicts above: the store holds one of every checked crate now)
            new.push(crate::pack::NewEntry { key: warm_key(self.env, self.set), kind: KIND_ENV_WARM, payload: VERSION.to_le_bytes().to_vec() });
        }
        new.extend(self.bodies_new.drain(..).map(|(key, payload)| crate::pack::NewEntry { key, kind: KIND_BODIES, payload }));
        new.append(&mut self.summaries.new);
        if new.is_empty() { return; }
        let drop_all = self.drop_all;
        if drop_all {
            new.append(&mut self.summaries.keep);
            new.extend(self.bodies_keep.drain(..).map(|(key, payload)| crate::pack::NewEntry { key, kind: KIND_BODIES, payload }));
            for j in 0..self.checked.len() {
                if let Some(p) = self.raw[j].take() { new.push(crate::pack::NewEntry { key: self.vkeys[j], kind: KIND_CRATE, payload: p }); }
                if let Some(p) = self.late_names[j].take() { new.push(crate::pack::NewEntry { key: late_key(self.keys[j]), kind: KIND_LATE, payload: p }); }
            }
        }
        // the interfaces the verdicts were checked against, by node (a later check compares them)
        let want: Vec<u32> = (0..self.ifaces.len() as u32).filter(|&c| self.ifaces[c as usize] != 0 && (drop_all || !self.table_stored[c as usize])).collect();
        let missing: Vec<u32> = want.iter().copied().filter(|&c| self.tables[c as usize].is_none()).collect();
        if !missing.is_empty() {
            let user = crate::cache::user_names(prog);
            for (c, v) in self.nodes_now(prog, &missing, &user) { self.tables[c as usize] = Some(Table::of(self.heads[c as usize], &v)); }
        }
        for c in want {
            if let Some(t) = &self.tables[c as usize] {
                new.push(crate::pack::NewEntry { key: table_key(self.idents[c as usize], self.ifaces[c as usize]), kind: KIND_TABLE, payload: encode_table(t) });
            }
        }
        // (the body blobs' tables, but one written above)
        let tables: HashSet<u128> = new.iter().filter(|e| e.kind == KIND_TABLE).map(|e| e.key).collect();
        new.extend(self.bodies_tables.drain(..).filter(|e| !tables.contains(&e.key)));
        self.append(CheckWrite { entries: new, compact: drop_all, complete: self.sig_clean && stored_all }, verbose);
    }

    /// `record` stored every verdict and the run record (`complete`).
    pub(crate) fn complete(&self) -> bool { self.complete }

    /// Include dependencies read only by a hit's lazy bodies. No single snapshot
    /// certifies a check that saw two values for the same node, kind and input.
    fn reads(&self, names: &[LateRead], keep_untracked: bool) -> Option<Vec<LateRead>> {
        let mut reads = if keep_untracked { self.sources.snapshot_keeping_untracked(names)? } else { self.sources.snapshot(names)? };
        if self.late.is_empty() { return Some(reads); }
        reads.extend_from_slice(&self.late);
        reads.sort_unstable();
        reads.dedup();
        if reads.windows(2).any(|p| p[0].0 == p[1].0 && p[0].1 == p[1].1 && p[0].2 == p[1].2) { return None; }
        Some(reads)
    }

    /// The late inputs (as `late` holds them) checked crate `j`'s check rests on: its own, its
    /// proc-macro dependencies' and theirs (their code runs in the expansions), those of a
    /// dependency keyed by its text but those read in a hole body (sip.rs LATE_HOLE: no other
    /// crate's check sees one; the crate's text is in the key), and those of a dependency keyed by
    /// its interface only where that interface reads them by value (a hole body is no caller's, an
    /// item expansion is interface text already). So a value read only in a dependency's fn bodies (the
    /// `env!("CARGO_MANIFEST_DIR")` of a resource path) checks no crate above it again.
    fn late_of<'a>(&self, prog: &Program, j: usize, late: &'a [(String, u8, String, u128)]) -> Vec<&'a (String, u8, String, u128)> {
        let name_of = |d: u32| self.sources.keys[d as usize].as_str();
        let mut full: HashSet<&str> = std::iter::once(name_of(self.checked[j])).collect();
        let (mut unchecked, mut other) = (HashSet::new(), HashSet::new());
        for &d in &self.closures[j] {
            if prog.crates[d as usize].proc_macro {
                full.insert(name_of(d));
                full.extend(crate::check::dependency_closure(prog, d).into_iter().map(name_of));
            } else if self.iface_of[d as usize] {
                other.insert(name_of(d));
            } else {
                unchecked.insert(name_of(d));
            }
        }
        late.iter().filter(|(k, kind, ..)| {
            let k = k.as_str();
            full.contains(k) || (unchecked.contains(k) && kind & crate::sip::LATE_HOLE == 0) || (other.contains(k) && crate::sip::late_reaches_callers(*kind))
        }).collect()
    }

    /// Verify mode: the stored body verdicts are compared with the bodies' checks, none is used.
    pub(crate) fn verifying(&self) -> bool { self.verify }

    /// Every crate's identity, by crate.
    pub(crate) fn idents(&self) -> &[u128] { &self.idents }

    /// This check stores what it finds.
    pub(crate) fn writes(&self) -> bool { self.write }

    /// The late inputs checked crate `c`'s check rests on (`late_of`), with the values this check
    /// read, sorted; `late`: every late input it read (`sip::late_inputs`).
    pub(crate) fn late_inputs_of(&self, prog: &Program, c: u32, late: &[(String, u8, String, u128)]) -> Vec<(String, u8, String, u128)> {
        let Ok(j) = self.checked.binary_search(&c) else { return Vec::new() };
        // put_bodies discards the entire batch if provenance is incomplete, and stores
        // nothing while an untracked mark exists (writes() is false).
        let Some(reads) = self.reads(late, false) else { return Vec::new() };
        let mut v: Vec<_> = self.late_of(prog, j, &reads).into_iter().cloned().collect();
        v.sort_unstable();
        v
    }

    /// Late inputs as a body verdict blob stores them (`Stow`): (0, worktree-free), else (this
    /// worktree's key, as they are).
    pub(crate) fn stow_late(&self, late: Vec<(String, u8, String, u128)>) -> (u128, Vec<(String, u8, String, u128)>) {
        match Stow::new(&self.anchors, self.checkout.as_ref(), []).late(&late) {
            Some(free) => (0, free),
            None => (self.anchors.key(), late),
        }
    }

    /// Validate and replay the node reads of a blob. Return the remaining
    /// legacy reads to check_bodies.rs, or None for a stale or unbound blob.
    pub(crate) fn unstow_late(&self, tree: u128, late: Vec<(String, u8, String, u128)>) -> Option<Vec<(String, u8, String, u128)>> {
        let u = Unstow::of(&self.anchors, tree)?;
        let (nodes, legacy): (Vec<_>, Vec<_>) = late.into_iter()
            .map(|(c, kind, name, h)| Some((c, kind, u.late_name(kind, name)?, h)))
            .collect::<Option<Vec<_>>>()?.into_iter().partition(|(c, ..)| c.starts_with('@'));
        for (c, kind, _, _) in &legacy {
            let i = (*self.sources.unique.get(c)?)?;
            if !known_read(*kind) || self.sources.keys[i] != *c { return None; }
        }
        self.sources.replay(&nodes)?;
        Some(legacy)
    }

    /// The base of checked crate `c`'s body verdicts (check_bodies.rs): its key, what each of its
    /// bodies' checks rests on besides the body's own text and the interfaces -- the crate key's
    /// parts without the crate's text (the environment, the checked set, the crate's head, binary
    /// or not, test harness, its closure by identity, the text of the crates not keyed by
    /// interface) -- and the interfaces now: the crate's own and its interface-keyed dependencies'
    /// (a blob stored under other interfaces replays what they do not reach: `body_dirty`). The
    /// crate's file digests are kept (`digest`).
    pub(crate) fn body_base(&mut self, prog: &Program, c: u32) -> Option<BodyBase> {
        // A body verdict under a crate that can see an untracked expansion is not certified.
        if self.closure_untracked.get(c as usize).copied().unwrap_or(true) { return None; }
        let j = self.checked.binary_search(&c).ok()?;
        let k = c as usize;
        let added: Vec<_> = (self.digests.open_files..prog.files.len()).filter(|&f| prog.file_crate.get(f) == Some(&c)).collect();
        if !self.iface_of[k] && !self.digests.ready[k] {
            // A crate outside the interface set takes its body base after its skipped modules load.
            self.digests.crates[k].files.extend_from_slice(&added);
            self.digests.skipped[k] = skipped_files(prog, Some(c)).into_iter().map(|(_, p, h)| (p, h)).collect();
        }
        self.digests.ensure_crate_digests(prog, &[c], &self.places, DigestStore { store: self.store.as_ref(), summaries: &mut self.summaries, keep: self.drop_all, write: self.write });
        let iface = if self.iface_of[k] {
            // The body key would describe the open-time interface, but the body checker
            // now sees additional parsed declarations (possibly children of a skipped
            // module). Check them live rather than replaying a blob for the earlier set.
            if !added.is_empty() { return None; }
            self.ifaces[k]
        } else { self.digests.iface(k, self.heads[k], &self.anchors) };
        let mut parts: Vec<(u128, u128)> = self.closures[j].iter().filter(|&&d| d != c).map(|&d| {
            if prog.crates[d as usize].proc_macro { (1, deep_text(prog, d, &self.texts)) }
            else if self.iface_of[d as usize] { (0, self.idents[d as usize]) }
            else { (2, self.texts[d as usize]) }
        }).collect();
        parts.sort_unstable();
        let mut deps: Vec<(u128, u128)> = self.closures[j].iter().filter(|&&d| d != c && !prog.crates[d as usize].proc_macro && self.iface_of[d as usize])
            .map(|&d| (self.idents[d as usize], self.ifaces[d as usize])).collect();
        deps.sort_unstable();
        let ci = &prog.crates[c as usize];
        let mut h = Sip128::new();
        h.str("relax-check-bodies-v2");
        h.u32(VERSION);
        h.u32(crate::check_bodies::BLOB_VERSION);
        h.u128(self.env);
        h.u128(self.set);
        h.u128(self.heads[c as usize]);
        h.u8(ci.is_bin as u8);
        h.u8(ci.harness as u8);
        h.u32(parts.len() as u32);
        for (a, b) in parts { h.u128(a); h.u128(b); }
        Some(BodyBase { key: h.finish128(), iface, deps })
    }

    /// Red/green for the body verdicts of checked crate `c` stored under other interfaces:
    /// `iface` its own then, `deps` its interface-keyed dependencies' then (BodyBase). The names
    /// dirty since (`Dirty`): a stored body whose names (check_bodies.rs `dep_names`) hold none of
    /// them stands. None: what changed is not known (no stored table of an interface, another
    /// closure) or no name shows it (a coarse change in the crate or its closure).
    pub(crate) fn body_dirty(&mut self, prog: &Program, c: u32, iface: u128, deps: &[(u128, u128)]) -> Option<crate::fxhash::HashSet<u64>> {
        if !self.tracked && !self.verify { return None; }
        let j = self.checked.binary_search(&c).ok()?;
        let base = self.body_base(prog, c)?;
        if base.deps.len() != deps.len() { return None; }
        let mut pairs: Vec<(u32, u128)> = Vec::new();
        if base.iface != iface { pairs.push((c, iface)); }
        for (&(i, was), &(i2, now)) in deps.iter().zip(&base.deps) {
            if i != i2 { return None; }
            if was != now { pairs.push((self.idents.iter().position(|&x| x == i)? as u32, was)); }
        }
        let store = self.store.take()?;
        let trace = std::env::var_os("RELAX_CHECK_REUSE_TRACE").is_some();
        let dirty = Dirty::of(prog, self, &store, &pairs, &[c], trace);
        self.store = Some(store);
        let coarse = dirty.coarse.get(c as usize).copied().unwrap_or(true) || dirty.reaches(&self.closures[j], &[]);
        (dirty.unknown.is_empty() && !coarse).then_some(dirty.names)
    }

    /// How a constant of crate `c` can read a position (items.rs places_crates).
    pub(crate) fn crate_places(&self, c: u32) -> Option<&CratePlaces> {
        self.places.get(c as usize)
    }

    /// File `f`'s digest, of a crate whose interface or body base this reuse computed.
    pub(crate) fn digest(&self, f: usize) -> Option<&std::sync::Arc<crate::cache::FileDigest>> {
        self.digests.by_file.get(f)?.as_ref()
    }

    /// The stored body verdict blobs under `keys` (check_bodies.rs), by key.
    pub(crate) fn body_blobs(&self, keys: &[u128]) -> Vec<Option<Vec<u8>>> {
        if !self.tracked && !self.verify { return vec![None; keys.len()]; }
        let Some(store) = &self.store else { return vec![None; keys.len()] };
        keys.iter().map(|&k| match store.get_checked(k) { Some((KIND_BODIES, p)) => Some(p.to_vec()), _ => None }).collect()
    }

    /// Body verdict blobs to store: `new` with this check's other entries (`record`, else
    /// `flush_bodies`), `keep` (read and still current) again when the store starts over; with
    /// the table of each interface they were checked against (`ifaces`: (crate, interface) of
    /// every blob) the store does not hold.
    pub(crate) fn put_bodies(&mut self, prog: &Program, new: Vec<(u128, Vec<u8>)>, keep: Vec<(u128, Vec<u8>)>, ifaces: &[(u32, u128)]) {
        if !self.write || self.reads(&crate::sip::late_inputs(), false).is_none() { return; }
        self.bodies_new = new;
        self.bodies_keep = keep;
        let want: Vec<(u32, u128)> = ifaces.iter().copied().filter(|&(c, iface)| self.drop_all
            || !self.store.as_ref().is_some_and(|s| s.has_entry(table_key(self.idents[c as usize], iface), KIND_TABLE))).collect();
        let missing: Vec<u32> = want.iter().map(|x| x.0).filter(|&c| self.tables[c as usize].is_none()).collect();
        if !missing.is_empty() {
            let user = crate::cache::user_names(prog);
            for (c, v) in self.nodes_now(prog, &missing, &user) { self.tables[c as usize] = Some(Table::of(self.heads[c as usize], &v)); }
        }
        self.bodies_tables = want.into_iter().filter_map(|(c, iface)| Some(crate::pack::NewEntry {
            key: table_key(self.idents[c as usize], iface), kind: KIND_TABLE, payload: encode_table(self.tables[c as usize].as_ref()?) })).collect();
    }

    /// A check with errors still stores its clean bodies and immutable parse summaries.
    pub(crate) fn flush_bodies(&mut self, verbose: bool) {
        if self.verify { return; }
        let mut new: Vec<crate::pack::NewEntry> = Vec::new();
        // Body verdicts need complete late provenance and certified writes.
        if self.write {
            if self.reads(&crate::sip::late_inputs(), false).is_none() { return; }
            new.extend(self.bodies_new.drain(..).map(|(key, payload)| crate::pack::NewEntry { key, kind: KIND_BODIES, payload }));
            new.append(&mut self.bodies_tables);
        }
        // Summaries are keyed by their own certified inputs (parse keys, std's closure):
        // an untracked mark elsewhere keeps them.
        if self.verdict_write { new.append(&mut self.summaries.new); }
        if new.is_empty() { return; }
        self.append(CheckWrite { entries: new, ..Default::default() }, verbose);
    }

    fn append(&mut self, mut batch: CheckWrite, verbose: bool) {
        if let Some(waiting) = &mut self.after_std {
            waiting.entries.append(&mut batch.entries);
            waiting.compact |= batch.compact;
            waiting.complete |= batch.complete;
            return;
        }
        self.store = None;
        let dir = self.path.parent().unwrap_or(Path::new("."));
        let r = dir.parent().map_or(Ok(()), crate::pack::ensure_private_dir).and_then(|_| crate::pack::ensure_private_dir(dir))
            .and_then(|_| crate::store::append(&self.path, batch.entries, batch.compact).map_err(|e| e.to_string()));
        self.complete |= r.is_ok() && batch.complete;
        if verbose { eprintln!("relax check: verdicts stored ({:?})", r.err()); }
    }

    /// The app may have loaded a deferred module since open. Its newly discovered
    /// children were absent from `texts`; never certify std from that partial view.
    fn std_inputs_covered(&self, prog: &Program, std: &[u32]) -> bool {
        std.iter().all(|&k| self.digests.skipped[k as usize].is_empty())
            && !prog.skipped_files.keys().any(|m| std.contains(&prog.mods[*m as usize].krate))
            && !prog.file_crate[self.digests.open_files..].iter().any(|k| std.contains(k))
    }

    pub(crate) fn std_clean_key(&self, prog: &Program, root: u32, std: &[u32], collected: Option<&crate::cache::CollectedCache>) -> Option<u128> {
        // std's clean verdict rests on its whole closure: an untracked mark there certifies nothing.
        if std.iter().any(|&k| self.closure_untracked.get(k as usize).copied().unwrap_or(true)) { return None; }
        if self.verify || crate::check::audit_dir().is_some() || !self.std_inputs_covered(prog, std) { return None; }
        let mut h = Sip128::new();
        h.str("relax-check-std-clean");
        h.u32(VERSION);
        h.u32(crate::cache::CRATE_CHECK_VERSION);
        h.u128(self.env);
        h.str(&crate::codegen_id::target_tag());
        h.u32(prog.ptr_bytes);
        h.u8(prog.std_simd as u8);
        h.u8(prog.std_overflow_checks as u8);
        let mut crates = std.to_vec();
        crates.sort_unstable_by_key(|&k| self.idents[k as usize]);
        h.u32(crates.len() as u32);
        for k in crates {
            let i = k as usize;
            h.u128(self.idents[i]);
            h.u128(prog.crates[i].context.fingerprint());
            h.u128(self.texts[i]);
            let files = &self.digests.crates[i];
            if let Some(parse) = self.parse_keys[i] {
                h.u8(1);
                h.u128(parse);
            } else {
                h.u8(0);
                let fragments: Vec<_> = files.files.iter().filter(|&f| prog.front_macro_fragments.contains(f)).collect();
                h.u32(fragments.len() as u32);
                for &f in fragments {
                    h.str(&crate::dirs::anchored(&prog.file_paths[f]));
                    h.u128(crate::sip::hash_bytes(&prog.files[f].src));
                }
            }
            let mut deps: Vec<_> = crate::check::dependency_closure(prog, k).into_iter().filter(|d| !std.contains(d)).map(|d| {
                if prog.crates[d as usize].proc_macro { deep_text(prog, d, &self.texts) } else { self.texts[d as usize] }
            }).collect();
            deps.sort_unstable();
            h.u32(deps.len() as u32);
            for dep in deps { h.u128(dep); }
        }
        crate::cache::hash_global_allocator(&mut h, prog, crate::cache::cached_global_allocator(prog, root, collected), self.idents.len());
        Some(h.finish128())
    }

    pub(crate) fn std_clean_hit(&mut self, key: Option<u128>) -> bool {
        let Some(key) = key else { return false };
        if self.verify { return false; }
        let Some((KIND_STD_CLEAN, payload)) = self.store.as_ref().and_then(|s| s.get_checked(key)) else { return false };
        let Some(late) = decode_std_clean(payload, &self.anchors) else { return false };
        if self.sources.replay(&late).is_none() { return false; }
        if let Some(batch) = self.after_std.as_mut().filter(|b| b.compact) {
            batch.entries.push(crate::pack::NewEntry { key, kind: KIND_STD_CLEAN, payload: payload.to_vec() });
        }
        true
    }

    /// Called only after std passed. A body may have discovered late inputs during its check.
    pub(crate) fn record_std_clean(&mut self, key: u128, prog: &Program, std: &[u32]) {
        if !self.verdict_write || self.verify || crate::check::audit_dir().is_some() || !self.std_inputs_covered(prog, std)
            || std.iter().any(|&k| self.closure_untracked.get(k as usize).copied().unwrap_or(true))
            || relax_types::borrowck::relaxed_pending() || crate::relaxed::pending() { return; }
        let mut names = HashSet::new();
        let mut keys = HashSet::new();
        for &k in std {
            for d in std::iter::once(k).chain(crate::check::dependency_closure(prog, k)) {
                names.insert(prog.syms.str(prog.crates[d as usize].name));
                keys.insert(self.sources.keys[d as usize].as_str());
            }
        }
        if crate::sip::late_moved().iter().any(|(c, ..)| names.contains(c.as_str())) { return; }
        let Some(mut late) = self.sources.snapshot_keeping_untracked(&crate::sip::late_inputs()) else { return };
        late.retain(|(c, ..)| keys.contains(c.as_str()));
        if late.iter().any(|(_, kind, name, _)| untracked_call(*kind, name)) { return; }
        let (tree, late) = self.stow_late(late);
        let mut w = W(Vec::new());
        w.u128(tree);
        w.u32(late.len() as u32);
        for (c, kind, name, hash) in late { w.str(&c); w.0.push(kind); w.str(&name); w.u128(hash); }
        self.summaries.new.push(crate::pack::NewEntry { key, kind: KIND_STD_CLEAN, payload: w.0 });
    }

    pub(crate) fn flush_after_std(&mut self, verbose: bool) {
        self.flush_bodies(verbose);
        if let Some(batch) = self.after_std.take().filter(|b| !b.entries.is_empty()) {
            self.append(batch, verbose);
        }
    }
}

/// What changed in the interfaces that verdicts checked against older ones of saw (module doc):
/// the names under which a changed node is found, and transitively those of every node naming a
/// dirty name.
struct Dirty {
    /// (crate, interface) whose table the store does not hold: what changed is not known
    unknown: HashSet<(u32, u128)>,
    /// by crate: a change no name shows (its head, an always node): every crate that can see it
    /// is checked again
    coarse: Vec<bool>,
    names: crate::fxhash::HashSet<u64>,
    /// by crate: it owns a dirty node
    owns: Vec<bool>,
    /// the traits whose impls for unnamed types are dirty, by name
    traits: crate::fxhash::HashSet<u64>,
}

/// The nodes that differ between two tables' sorted nodes: a piece the other lacks, or holds a
/// different number of times or with other flags. (The same piece is the same node whatever names
/// it is found under now: an inherent impl's header gains its new items' names, nodes of their own.)
fn changed_nodes<'a>(old: &'a [TNode], new: &'a [TNode], mut f: impl FnMut(&'a TNode)) {
    let (mut i, mut j) = (0, 0);
    loop {
        let p = match (old.get(i), new.get(j)) {
            (Some(a), Some(b)) => a.piece.min(b.piece),
            (Some(a), None) => a.piece,
            (None, Some(b)) => b.piece,
            (None, None) => break,
        };
        let i2 = i + old[i..].iter().take_while(|x| x.piece == p).count();
        let j2 = j + new[j..].iter().take_while(|x| x.piece == p).count();
        let (a, b) = (&old[i..i2], &new[j..j2]);
        if a.len() != b.len() || a.iter().zip(b).any(|(x, y)| x.flags != y.flags) {
            for x in a.iter().chain(b) { f(x); }
        }
        (i, j) = (i2, j2);
    }
}

impl Dirty {
    /// Nothing dirty in a program of `n` crates.
    fn none(n: usize) -> Dirty {
        Dirty { unknown: HashSet::new(), coarse: vec![false; n], names: Default::default(), owns: vec![false; n], traits: Default::default() }
    }

    /// Whether a verdict of a crate whose dependency closure is `closure` and whose text writes
    /// `names` rests on anything dirty.
    fn reaches(&self, closure: &[u32], names: &[u64]) -> bool {
        closure.iter().any(|&c| self.coarse.get(c as usize).copied().unwrap_or(true)) || names.iter().any(|m| self.names.contains(m))
    }

    /// Node `keys`, `wide` and `named_head` dirty: the names it is found under, and for an impl
    /// that applies to types its self type does not name (a blanket impl, one for a primitive, a
    /// reference or an alias) its trait's name, its items' names, its trait's arguments' names
    /// and (`Dirty::traits`: the trait definitions of those trait names are dirty) the trait's items'.
    fn mark(&mut self, keys: &[u64], wide: &[u64], named_head: bool, aliases: &HashSet<u64>) -> bool {
        let mut grew = false;
        for &m in keys { grew |= self.names.insert(m); }
        if !wide.is_empty() && (!named_head || keys.iter().any(|k| aliases.contains(k))) {
            for &m in wide { grew |= self.names.insert(m); }
            grew |= self.traits.insert(wide[0]);
        }
        grew
    }

    /// A named import of a trait brings the trait's items into scope for method calls and paths
    /// through a type, which write the item's name and not the import's (`use core::fmt::Write;`
    /// and `s.write_str(..)`): the item names of each trait an import outside the sysroot binds
    /// under a dirty name not looked at yet (`seen`) are dirty. (A body that went through an
    /// import names it: check_bodies.rs `dep_names`; one removed binds nothing now.) Whether
    /// that added a name.
    fn trait_imports(&mut self, prog: &Program, seen: &mut crate::fxhash::HashSet<u64>) -> bool {
        let fresh: crate::fxhash::HashSet<u64> = self.names.iter().copied().filter(|m| !seen.contains(m)).collect();
        if fresh.is_empty() { return false; }
        seen.extend(fresh.iter().copied());
        // (these lookups are no uses of the imports: the unused-import lint counts the bodies')
        let _quiet = crate::program::QuietLookups::begin();
        let mut traits: Vec<DefId> = Vec::new();
        for imp in prog.imports.iter() {
            let Some(bind) = imp.bind.filter(|_| !imp.glob && !imp.ext) else { continue };
            let Some(m) = prog.mods.get(imp.module as usize) else { continue };
            if sysroot_crate(prog, m.krate as usize) || !fresh.contains(&crate::cache::name_of(prog.syms.str(bind).as_bytes())) { continue; }
            if let Some(t) = prog.lookup_in_module(imp.module, bind, true, &mut Vec::new()) {
                if prog.def(t).kind == DefKind::Trait { traits.push(t); }
            }
        }
        if traits.is_empty() { return false; }
        traits.sort_unstable();
        traits.dedup();
        let mut grew = false;
        for def in prog.defs.iter() {
            if matches!(def.kind, DefKind::AssocFn | DefKind::AssocConst | DefKind::AssocTy) && traits.binary_search(&def.parent).is_ok() {
                grew |= self.names.insert(crate::cache::name_of(prog.syms.str(def.name).as_bytes()));
            }
        }
        grew
    }

    /// What changed in the interfaces `pairs` ((crate, the interface a verdict saw)) since. The
    /// tables made now are kept (`Reuse::tables`: the check stores the missing ones). The names go
    /// through the nodes of the crates with an interface and those of `walk` (a body verdict's own
    /// crate: a binary's constant carries a dependency's change to its bodies).
    fn of(prog: &Program, r: &mut Reuse, store: &crate::store::Store, pairs: &[(u32, u128)], walk: &[u32], trace: bool) -> Dirty {
        let t0 = std::time::Instant::now();
        let n = prog.crates.len();
        let mut d = Dirty::none(n);
        let user = crate::cache::user_names(prog);
        let mut pairs = pairs.to_vec();
        pairs.sort_unstable();
        pairs.dedup();
        let mut first: Vec<u32> = pairs.iter().map(|p| p.0).collect();
        first.dedup();
        let mut now: Vec<Option<Vec<CheckNode>>> = (0..n).map(|_| None).collect();
        for (c, v) in r.nodes_now(prog, &first, &user) {
            r.tables[c as usize] = Some(Table::of(r.heads[c as usize], &v));
            now[c as usize] = Some(v);
        }
        let mut changed_n = 0usize;
        for &(c, was) in &pairs {
            let old = match store.get_checked(table_key(r.idents[c as usize], was)) { Some((KIND_TABLE, p)) => decode_table(p), _ => None };
            let (Some(old), Some(new)) = (old, r.tables[c as usize].as_ref()) else { d.unknown.insert((c, was)); continue };
            changed_n += d.seed(c, &old, new, &user.aliases);
        }
        let seeds = d.names.len();
        let mut passes = 0;
        if d.owns.iter().any(|o| *o) {
            let rest: Vec<u32> = (0..n as u32).filter(|&c| (r.ifaces[c as usize] != 0 || walk.contains(&c)) && now[c as usize].is_none()).collect();
            for (c, v) in r.nodes_now(prog, &rest, &user) {
                if !r.table_stored[c as usize] { r.tables[c as usize] = Some(Table::of(r.heads[c as usize], &v)); }
                now[c as usize] = Some(v);
            }
            passes = d.spread(prog, &now, &user.aliases);
        }
        if trace || prog.session.options.verbose {
            let nodes: usize = now.iter().flatten().map(Vec::len).sum();
            d.report(prog, (pairs.len(), changed_n, seeds, passes, nodes), t0);
        }
        d
    }

    /// Marks what differs between crate `c`'s tables `old` and `new`: how many nodes.
    fn seed(&mut self, c: u32, old: &Table, new: &Table, aliases: &HashSet<u64>) -> usize {
        let c = c as usize;
        if old.head != new.head { self.coarse[c] = true; self.owns[c] = true; return 0; }
        let mut seen: Vec<&TNode> = Vec::new();
        changed_nodes(&old.nodes, &new.nodes, |x| seen.push(x));
        for x in &seen {
            self.owns[c] = true;
            if x.flags & NODE_ALWAYS != 0 { self.coarse[c] = true; }
            self.mark(&x.keys, &x.wide, x.flags & NODE_NAMED_HEAD != 0, aliases);
        }
        seen.len()
    }

    /// Every node of every crate with an interface (`now`, by crate) that names a dirty name is
    /// dirty, and so are the names it is found under: whichever crate's (a check of a crate that
    /// sees both finds an impl of one for a type the other names), to a fixpoint. The passes.
    fn spread<N: AsRef<[CheckNode]>>(&mut self, prog: &Program, now: &[Option<N>], aliases: &HashSet<u64>) -> usize {
        let mut done: Vec<Vec<bool>> = now.iter().map(|v| vec![false; v.as_ref().map_or(0, |v| v.as_ref().len())]).collect();
        let mut closures: HashMap<usize, Vec<u32>> = HashMap::new();
        let mut imported: crate::fxhash::HashSet<u64> = Default::default();
        let mut passes = 0;
        loop {
            passes += 1;
            let mut grew = false;
            for c in 0..now.len() {
                let Some(v) = &now[c] else { continue };
                // (a node invoking a macro it has no expansion of: dirty when a crate it can
                // see owns a dirty node)
                let mut sees: Option<bool> = None;
                for (k, x) in v.as_ref().iter().enumerate() {
                    if done[c][k] { continue; }
                    let hit = x.names.iter().any(|m| self.names.contains(m))
                        || (x.trait_def && x.keys.iter().any(|m| self.traits.contains(m)))
                        || (x.coarse && *sees.get_or_insert_with(|| self.owns[c] || closures.entry(c).or_insert_with(|| crate::check::dependency_closure(prog, c as u32)).iter().any(|&e| self.owns[e as usize])));
                    if !hit { continue; }
                    done[c][k] = true;
                    if !self.owns[c] { self.owns[c] = true; grew = true; }
                    if x.always && x.coarse { self.coarse[c] = true; }
                    grew |= self.mark(&x.keys, &x.wide, x.named_head, aliases);
                }
            }
            if !grew && !self.trait_imports(prog, &mut imported) { return passes; }
        }
    }

    /// The trace line of a comparison: (interfaces, changed nodes, seed names, passes, nodes).
    fn report(&self, prog: &Program, (pairs, changed, seeds, passes, nodes): (usize, usize, usize, usize, usize), since: std::time::Instant) {
        let coarse: Vec<&str> = (0..self.coarse.len()).filter(|&c| self.coarse[c]).map(|c| prog.syms.str(prog.crates[c].name)).collect();
        eprintln!("relax check: changed interfaces: {} ({} unknown), {} changed nodes, {} seed names, {} dirty names after {} passes over {} nodes, coarse {:?}, {:.1} ms",
            pairs, self.unknown.len(), changed, seeds, self.names.len(), passes, nodes, coarse, since.elapsed().as_secs_f64() * 1e3);
    }
}

/// A resident session's interfaces by node (serve.rs): what an interface edit compares before and
/// after its crates are collected again, by the rules a stored verdict is compared by (`Dirty`).
#[derive(Default)]
pub(crate) struct ResidentIfaces {
    /// How a constant of each crate can read its place (None: an edit since).
    places: Option<Vec<CratePlaces>>,
    /// Each crate's nodes, and the names its text writes, until an edit of it (`forget`).
    nodes: HashMap<u32, Arc<[CheckNode]>>,
    names: HashMap<u32, Arc<[u64]>>,
    /// The macros `nodes` were made under: a quiet macro's name decides which are coarse.
    macros: HashSet<u64>,
    /// The item macro fragments a recollection expanded again: no current file's.
    dead: HashSet<usize>,
}

/// The interfaces of the crates an edit collects again, as the verdicts kept so far saw them.
pub(crate) struct IfacesBefore {
    places: Vec<CratePlaces>,
    tables: Vec<(u32, Table)>,
    macros: HashSet<u64>,
}

/// Whether `d` is an inherent impl.
pub(crate) fn inherent_impl(prog: &Program, d: DefId) -> bool {
    if d == crate::program::NO_DEF { return false; }
    let def = prog.def(d);
    if def.kind != DefKind::Impl { return false; }
    let ast = &prog.files[def.file as usize].ast;
    ast.as_impl(&ast.item(def.item).kind).is_some_and(|i| i.trait_.is_none())
}

/// What an edit of an item's interface would check again (`ResidentIfaces::widest`).
pub(crate) struct Radius {
    pub(crate) def: DefId,
    /// how many items of the crate have its name (`def`: the first)
    pub(crate) items: usize,
    /// the bodies that name it
    pub(crate) dependents: usize,
    /// the bodies checked again: those, the ones that name what rests on it, and of the crates
    /// that write such a name the ones no edit below leaves standing
    pub(crate) rechecked: usize,
}

/// The widest items, of how many bodies, and how many of those stand after no interface edit that
/// a name of their crate's text shows (their macros or initializers read what no name of theirs does).
pub(crate) struct Widest { pub(crate) rows: Vec<Radius>, pub(crate) bodies: usize, pub(crate) always: usize }

/// What an interface edit left dirty, for the verdicts of a resident session.
pub(crate) struct ResidentDirty { dirty: Dirty }

impl ResidentDirty {
    /// Whether no name can show what of the edit crate `c`'s check saw: nothing of it stands.
    pub(crate) fn coarse(&self, prog: &Program, c: u32) -> bool {
        self.dirty.coarse[c as usize] || self.dirty.reaches(&crate::check::dependency_closure(prog, c), &[])
    }

    /// Whether one of `names` is dirty.
    pub(crate) fn writes(&self, names: &[u64]) -> bool { self.dirty.reaches(&[], names) }
}

impl ResidentIfaces {
    /// Crate `c`'s text changed.
    pub(crate) fn forget(&mut self, c: u32) {
        self.nodes.remove(&c);
        self.names.remove(&c);
        self.places = None;
    }

    fn files(&self, prog: &Program, c: u32) -> Vec<usize> {
        (0..prog.files.len()).filter(|&f| prog.file_crate.get(f) == Some(&c) && prog.is_current_version(f as u32) && !self.dead.contains(&f)).collect()
    }

    /// Makes the nodes of the crates of `which` that are not kept.
    fn ensure(&mut self, prog: &Program, which: &[u32], places: &[CratePlaces], macros: &HashSet<u64>) {
        if self.macros != *macros { self.nodes.clear(); self.macros = macros.clone(); }
        let missing: Vec<(u32, Vec<usize>)> = which.iter().filter(|c| !self.nodes.contains_key(c)).map(|&c| (c, self.files(prog, c))).collect();
        let want: Vec<usize> = missing.iter().flat_map(|x| x.1.iter().copied()).collect();
        if missing.is_empty() { return; }
        let digests = crate::cache::file_digests_of(prog, &want);
        let mut by_file = crate::cache::check_nodes_of(prog, &want, &digests, macros);
        let extras: HashMap<usize, u128> = want.iter().copied().zip(relax_types::lint::par_each(&want, |&f| crate::cache::check_extra(&prog.files[f], &places[prog.file_crate[f] as usize]))).collect();
        for (c, files) in missing {
            let mut v = Vec::new();
            for f in files {
                v.extend(by_file[f].take().unwrap_or_default());
                if extras[&f] != 0 { v.push(always_node("check-file-extra", &prog.file_paths[f], extras[&f])); }
            }
            self.nodes.insert(c, v.into());
        }
    }

    /// The interfaces of `crates` before an edit of them is committed.
    pub(crate) fn before(&mut self, prog: &Program, crates: &[u32]) -> IfacesBefore {
        let places = self.places.take().unwrap_or_else(|| crate::cache::live_places(prog));
        let macros = crate::cache::user_names(prog).macros;
        self.ensure(prog, crates, &places, &macros);
        // (a crate's head is its place in the load's graph: a resident session's stays)
        let tables = crates.iter().map(|&c| (c, Table::of(0, &self.nodes[&c]))).collect();
        IfacesBefore { places, tables, macros }
    }

    /// `crates` were collected again: their kept nodes and names go, with the fragments their
    /// item macros had expanded into (`files`: how many files the program had before).
    pub(crate) fn recollected(&mut self, prog: &Program, crates: &[u32], files: usize) {
        for &c in crates { self.forget(c); }
        self.dead.extend(prog.front_macro_fragments.iter().copied().filter(|&f| f < files && crates.contains(&prog.file_crate[f])));
    }

    /// What the edit since `before` left dirty, once its crates are collected again (`recollected`);
    /// `own`: the checked crates, `affected`: those that can see the edit. Err: why names do not tell
    /// (a macro defined or gone, another reading of places, a crate whose interface does not
    /// stand for it, a file not loaded).
    pub(crate) fn dirty(&mut self, prog: &Program, before: &IfacesBefore, own: &[u32], affected: &[u32]) -> Result<ResidentDirty, String> {
        let t0 = std::time::Instant::now();
        if !prog.skipped_files.is_empty() { return Err("files not loaded".into()); }
        let n = prog.crates.len();
        let walked = Self::walked(prog, own);
        if let Some(c) = Self::hidden(prog, &walked, affected) {
            return Err(format!("the interface of {} does not stand for it", prog.syms.str(prog.crates[c as usize].name)));
        }
        let user = crate::cache::user_names(prog);
        if user.macros != before.macros { return Err("the macros changed".into()); }
        let places = crate::cache::live_places(prog);
        if let Some(c) = (0..n).find(|&c| places.get(c) != before.places.get(c)) {
            // (the kept nodes read the places as they were)
            self.nodes.clear();
            return Err(format!("the places {} reads changed", prog.syms.str(prog.crates[c].name)));
        }
        let which: Vec<u32> = (0..n as u32).filter(|&c| walked[c as usize]).collect();
        self.ensure(prog, &which, &places, &user.macros);
        self.places = Some(places);
        let mut dirty = Dirty::none(n);
        let mut changed = 0;
        for (c, old) in &before.tables { changed += dirty.seed(*c, old, &Table::of(0, &self.nodes[c]), &user.aliases); }
        let seeds = dirty.names.len();
        let now: Vec<Option<&[CheckNode]>> = (0..n as u32).map(|c| if walked[c as usize] { self.nodes.get(&c).map(|v| &v[..]) } else { None }).collect();
        let passes = if dirty.owns.iter().any(|o| *o) { dirty.spread(prog, &now, &user.aliases) } else { 0 };
        if std::env::var_os("RELAX_CHECK_REUSE_TRACE").is_some() || crate::reload::reload_trace() {
            dirty.report(prog, (before.tables.len(), changed, seeds, passes, now.iter().flatten().map(|v| v.len()).sum()), t0);
        }
        Ok(ResidentDirty { dirty })
    }

    /// By crate: its nodes carry an edit to the checked crates `own`.
    fn walked(prog: &Program, own: &[u32]) -> Vec<bool> {
        let mut walked = vec![false; prog.crates.len()];
        for &c in own { walked[c as usize] = true; for d in crate::check::dependency_closure(prog, c) { walked[d as usize] = true; } }
        for c in 0..walked.len() { walked[c] = walked[c] && !prog.crates[c].proc_macro && (own.contains(&(c as u32)) || interface_stands_for(prog, c as u32)); }
        walked
    }

    /// The first of `affected` whose interface does not stand for it.
    fn hidden(prog: &Program, walked: &[bool], affected: &[u32]) -> Option<u32> {
        affected.iter().copied().find(|&c| !walked[c as usize] || sysroot_crate(prog, c as usize) || BODY_READING_FEATURES.iter().any(|f| prog.crates[c as usize].features(prog).has(f)))
    }

    /// The `top` items an edit of whose interface checks the most bodies of `own` again: each a
    /// changed node of its names, taken through the nodes as an edit's is (`Dirty::seed`,
    /// `Dirty::spread`). `bodies`: the bodies that can stand, by crate, with their names
    /// (check_bodies.rs `body_names`); `always`: by crate, how many others there are, checked after
    /// any edit below them. Items of one name in one crate are one row, as they are to the names.
    /// `whole`: the crates whose kept check can stand as a whole when their text writes none of the
    /// names, and the crates it points into. The reach is worked out for the items the most bodies name.
    pub(crate) fn widest(&mut self, prog: &Program, own: &[u32], bodies: &[(u32, Vec<u64>)], always: &HashMap<u32, usize>, whole: &HashMap<u32, HashSet<u32>>, top: usize) -> Result<Widest, String> {
        if !prog.skipped_files.is_empty() { return Err("files not loaded".into()); }
        let n = prog.crates.len();
        let name = |d: &crate::program::Def| crate::cache::name_of(prog.syms.str(d.name).as_bytes());
        let walked = Self::walked(prog, own);
        let user = crate::cache::user_names(prog);
        let places = self.places.take().unwrap_or_else(|| crate::cache::live_places(prog));
        let which: Vec<u32> = (0..n as u32).filter(|&c| walked[c as usize]).collect();
        self.ensure(prog, &which, &places, &user.macros);
        self.places = Some(places);
        let texts: HashMap<u32, Arc<[u64]>> = own.iter().copied().zip(self.text_names(prog, own)).collect();
        let now: Vec<Option<&[CheckNode]>> = (0..n as u32).map(|c| if walked[c as usize] { self.nodes.get(&c).map(|v| &v[..]) } else { None }).collect();
        let closures: Vec<Vec<u32>> = (0..n as u32).map(|c| crate::check::dependency_closure(prog, c)).collect();
        let sees = |k: u32, c: u32| k == c || closures[k as usize].binary_search(&c).is_ok();
        // an enum is found under its variants' names too, a trait under its items' (deps.rs `file_nodes`)
        let mut members: HashMap<DefId, Vec<u64>> = HashMap::new();
        for (i, def) in prog.defs.iter().enumerate() {
            if !walked[def.krate as usize] || def.parent == crate::program::NO_DEF || !prog.is_live_def(DefId(i as u32)) { continue; }
            if matches!(def.kind, DefKind::Variant | DefKind::AssocFn | DefKind::AssocConst | DefKind::AssocTy)
                && matches!(prog.def(def.parent).kind, DefKind::Enum | DefKind::Trait)
            {
                members.entry(def.parent).or_default().push(name(def));
            }
        }
        // (an item in a body is its owner's text; one of a trait or its impl is that node's)
        let mut items: HashMap<(u32, Vec<u64>), (DefId, usize)> = HashMap::new();
        for (i, def) in prog.defs.iter().enumerate() {
            let d = DefId(i as u32);
            if !walked[def.krate as usize] || !prog.is_live_def(d) { continue; }
            let editable = match def.kind {
                DefKind::Fn | DefKind::Struct | DefKind::Enum | DefKind::Union | DefKind::Trait | DefKind::TypeAlias | DefKind::Const | DefKind::Static => true,
                DefKind::AssocFn | DefKind::AssocConst => inherent_impl(prog, def.parent),
                _ => false,
            };
            if !editable || crate::check_bodies::block_scope(prog, def.scope) || prog.syms.str(def.name).is_empty() { continue; }
            let mut keys = members.remove(&d).unwrap_or_default();
            keys.push(name(def));
            keys.sort_unstable();
            keys.dedup();
            items.entry((def.krate, keys)).or_insert((d, 0)).1 += 1;
        }
        let mut naming: HashMap<u64, Vec<u32>> = HashMap::new();
        for (i, (_, names)) in bodies.iter().enumerate() { for &m in names { naming.entry(m).or_default().push(i as u32); } }
        let mut rows: Vec<(Radius, u32, Vec<u64>)> = items.into_iter().map(|((c, keys), (def, items))| {
            let mut by: Vec<u32> = keys.iter().filter_map(|m| naming.get(m)).flatten().copied().filter(|&b| sees(bodies[b as usize].0, c)).collect();
            by.sort_unstable();
            by.dedup();
            (Radius { def, items, dependents: by.len(), rechecked: 0 }, c, keys)
        }).collect();
        rows.sort_by_key(|(r, ..)| (std::cmp::Reverse(r.dependents), r.def));
        rows.truncate(top.saturating_mul(4).max(64));
        let reach = relax_types::lint::par_each(&rows, |(_, c, keys)| {
            let affected: Vec<u32> = (0..n as u32).filter(|&k| sees(k, *c)).collect();
            let others = |of: &dyn Fn(u32) -> bool| affected.iter().filter(|&&k| of(k)).filter_map(|k| always.get(k)).sum::<usize>();
            if Self::hidden(prog, &walked, &affected).is_some() { return others(&|_| true) + bodies.iter().filter(|b| sees(b.0, *c)).count(); }
            let node = CheckNode { piece: 0, keys: keys.clone(), names: Vec::new(), wide: Vec::new(), named_head: false, trait_def: false, always: false, coarse: false };
            let mut dirty = Dirty::none(n);
            dirty.seed(*c, &Table::of(0, &[node]), &Table::of(0, &[]), &user.aliases);
            dirty.spread(prog, &now, &user.aliases);
            let coarse: Vec<bool> = (0..n).map(|k| dirty.coarse[k] || dirty.reaches(&closures[k], &[])).collect();
            // (the crates of the edited one's name are collected with it: serve.rs `recollects`)
            let again = |k: u32| prog.crates[k as usize].name == prog.crates[*c as usize].name;
            let stands: Vec<bool> = (0..n as u32).map(|k| !again(k) && !coarse[k as usize]
                && whole.get(&k).is_some_and(|into| !into.iter().any(|&i| again(i))) && !dirty.reaches(&[], &texts[&k])).collect();
            others(&|k| !stands[k as usize]) + bodies.iter().filter(|(k, names)| sees(*k, *c) && !stands[*k as usize]
                && (coarse[*k as usize] || dirty.reaches(&[], names))).count()
        });
        let mut rows: Vec<Radius> = rows.into_iter().zip(reach).map(|((r, ..), rechecked)| Radius { rechecked, ..r }).collect();
        rows.sort_by_key(|r| (std::cmp::Reverse(r.rechecked), std::cmp::Reverse(r.dependents), r.def));
        rows.truncate(top);
        let always = always.values().sum::<usize>();
        Ok(Widest { rows, bodies: bodies.len() + always, always })
    }

    /// The names the text of each crate of `which` writes, its macro expansions' among them.
    pub(crate) fn text_names(&mut self, prog: &Program, which: &[u32]) -> Vec<Arc<[u64]>> {
        let missing: Vec<u32> = which.iter().copied().filter(|c| !self.names.contains_key(c)).collect();
        let files: Vec<Vec<usize>> = missing.iter().map(|&c| self.files(prog, c)).collect();
        for (c, v) in missing.into_iter().zip(crate::cache::text_names(prog, &files)) { self.names.insert(c, v.into()); }
        which.iter().map(|c| self.names[c].clone()).collect()
    }
}

/// A check whose every crate is unchanged: its stored diagnostics `texts` (Reuse::reused_texts),
/// printed as the check that stored them printed them, and the summary of its `crates` checked
/// crates. Exit code 0 (the check that stored them passed).
pub(crate) fn print_reused_texts(texts: &[String], crates: usize) -> i32 {
    let entries: Vec<Entry> = texts.iter().map(|t| Entry { stage: Stage::new(Phase::Resolve, 0), seq: 0, out: Out::Warning(t.clone()), group_at: None }).collect();
    crate::check_order::print(&entries, true, true, crate::diag::enabled());
    eprintln!("relax check: {} crates unchanged since a passing check: their verdicts reused", crates);
    eprintln!("relax check: 0 body owners of the checked crates, 0 compiled in all, 0 errors");
    0
}

/// What a check's output rests on in its unit graph (unitgraph.rs Graph) beyond the load's
/// recipe: every crate as the graph has it (binary, test harness, package, its build script's
/// output), the root, the bins, the linked libraries.
pub(crate) fn graph_key(g: &crate::unitgraph::Graph) -> u128 {
    let mut h = Sip128::new();
    h.str("relax-check-graph");
    let strs = |h: &mut Sip128, v: &[String]| { h.u32(v.len() as u32); for s in v { h.str(s); } };
    let deps = |h: &mut Sip128, v: &[(usize, String)]| { h.u32(v.len() as u32); for (d, a) in v { h.u32(*d as u32); h.str(a); } };
    let env = |h: &mut Sip128, v: &[(String, String)]| { h.u32(v.len() as u32); for (k, x) in v { h.str(k); h.str(x); } };
    env(&mut h, &crate::crates::config_env());
    h.u32(g.crates.len() as u32);
    for (ci, c) in g.crates.iter().enumerate() {
        h.str(&c.name); h.str(&crate::dirs::anchored(&c.src_path)); h.u32(c.edition as u32); strs(&mut h, &c.features); deps(&mut h, &c.deps);
        h.u8(c.proc_macro as u8); h.u8(c.bin as u8); h.u8(c.harness as u8); h.u8(c.build_script as u8); h.str(&c.version); h.u8(c.registry as u8);
        match &c.host {
            None => h.u8(0),
            Some(u) => {
                h.u8(1); strs(&mut h, &u.features); deps(&mut h, &u.deps);
                match &u.build_outputs { None => h.u8(0), Some((cfgs, vars)) => { h.u8(1); strs(&mut h, cfgs); env(&mut h, vars); } }
            }
        }
        let (dir, name, ver) = &g.pkg[ci];
        h.str(&crate::dirs::anchored(dir)); h.str(name); h.str(ver);
        strs(&mut h, &g.cfgs[ci]);
        env(&mut h, &g.env[ci]);
    }
    h.u32(g.root as u32);
    h.u32(g.bins.len() as u32);
    for b in &g.bins { h.u32(*b as u32); }
    h.u32(g.link_libs.len() as u32);
    for (l, framework, outside_cwd) in &g.link_libs { h.str(l); h.u8(*framework as u8); h.u8(*outside_cwd as u8); }
    h.u8(g.native.is_some() as u8);
    h.finish128()
}

/// A one-shot check's early record (run.rs): a check whose every crate hit and that printed its
/// stored diagnostics (`print_reused_texts`) stores what it printed, under a key known before the load:
/// the Relax build and options and the `RELAX_*` variables (`env_key`), the command line,
/// the unit graph (`graph_key`), the load's recipe and the inputs and module probes of its front
/// graph certificate. The certificate is current only while every input has its recorded text
/// (cache.rs begin_load: a recorded stat stands for the text, else the file is hashed). A later
/// check with that key, whose certificate is current and whose late inputs (include_str!, env!)
/// are unchanged, prints the record right after the build scripts: no load, no verdict keys.
pub(crate) struct Early {
    path: PathBuf,
    key: u128,
    write: bool,
    /// the certificate's inputs: a record is stored only when the check's files are these
    inputs: HashMap<String, u128>,
    n_probes: usize,
    sysroot: Vec<String>,
    /// this checkout's anchors (a record's places are read under them)
    anchors: crate::dirs::Anchors,
}

/// A decoded early record.
struct EarlyRecord {
    crates: u32,
    late: Vec<(String, u8, String, u128)>,
    /// the stores the recording check used (store.rs live): kept in use by each replay
    stores: Vec<String>,
    texts: Vec<String>,
}

const EARLY_STAMP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(3600);

fn early_stamp_path(early_store: &Path) -> PathBuf { early_store.with_extension("stamp") }

impl Early {
    /// The early record of a check (`args`: its command line) of the crates `pre` with the unit
    /// graph `graph` (`graph_key`). None: the cache is off or verifying, or the load's graph
    /// certificate is not current.
    pub(crate) fn open(prog: &Program, images: &crate::cache::FrontImages, pre: &[crate::preload::PreCrate], graph: u128, args: &[String]) -> Option<Early> {
        let mode = crate::cache::mode_from_env(&prog.session.options)?;
        if mode == crate::cache::Mode::Verify { return None; }
        let cert = images.certificate(pre)?;
        let anchors = crate::dirs::Anchors::current(&crate::std_dir());
        let mut h = Sip128::new();
        h.str("relax-check-early");
        h.u32(VERSION);
        h.u128(env_key(prog));
        h.u32(args.len() as u32);
        for a in args { h.str(a); }
        h.u128(graph);
        h.u128(cert.identity);
        h.u32(cert.inputs.len() as u32);
        for (p, x) in &cert.inputs { anchors.hash_anchored(&mut h, p); h.u128(*x); }
        h.u32(cert.probes.len() as u32);
        for (p, e) in &cert.probes { anchors.hash_anchored(&mut h, p); h.u8(*e as u8); }
        let path = crate::dirs::relax_dir().join("cache").join(format!("check-early-{:016x}.rcs", cert.identity as u64));
        Some(Early {
            path, key: h.finish128(), write: mode == crate::cache::Mode::On, inputs: cert.inputs.iter().cloned().collect(), n_probes: cert.probes.len(),
            sysroot: pre.iter().take_while(|c| matches!(c.name.as_str(), "core" | "alloc" | "std")).map(|c| c.name.clone()).collect(),
            anchors,
        })
    }

    /// The stored output printed when the record is current (its late inputs unchanged): the
    /// check's exit code. None: no current record.
    pub(crate) fn replay(&self, envs: &[Arc<CrateEnv>]) -> Option<i32> {
        let times = std::env::var_os("RELAX_CHECK_TIMES").is_some();
        let found = open_check_store(&self.path, self.write).and_then(|store| match store.get_checked(self.key) {
            Some((KIND_EARLY, p)) => decode_early(p, &self.anchors),
            _ => None,
        });
        let current = found.filter(|r| {
            let sources = LateSources::new(self.sysroot.iter().map(|c| (c.as_str(), None, false))
                .chain(envs.iter().map(|env| (env.name(), Some(env), false))));
            sources.replay(&r.late).is_some()
        });
        if times {
            eprintln!("relax check: early record ({} inputs, {} probes): {}", self.inputs.len(), self.n_probes, if current.is_some() { "current" } else { "none" });
        }
        let r = current?;
        if self.write { crate::store::stamp_used_throttled(&r.stores, &early_stamp_path(&self.path), EARLY_STAMP_INTERVAL); }
        Some(print_reused_texts(&r.texts, r.crates as usize))
    }

    /// Stores what a check whose every crate hit printed (`texts`, `reuse`'s): only when the
    /// check's files are the certificate's inputs as they were validated (a file the load read
    /// again could have changed since).
    pub(crate) fn record(&self, reuse: &Reuse, texts: &[String], verbose: bool) {
        if !self.write { return; }
        if let Some((p, _)) = reuse.files.iter().find(|(p, x)| self.inputs.get(p) != Some(x)) {
            if verbose { eprintln!("relax check: early record not stored: {} is not the certificate's", p); }
            return;
        }
        let Some(mut late) = reuse.reads(&crate::sip::late_inputs(), false) else { return };
        late.sort_unstable();
        late.dedup();
        let mut stores: Vec<String> = crate::store::live().into_iter().map(|p| p.display().to_string()).collect();
        stores.sort_unstable();
        let stow = Stow::new(&reuse.anchors, reuse.checkout.as_ref(), reuse.files.iter().map(|(p, _)| p.as_str()));
        let free: Option<(Vec<_>, Vec<String>, Vec<String>)> = (|| Some((
            stow.late(&late)?,
            stores.iter().map(|s| stow.path(s)).collect::<Option<_>>()?,
            texts.iter().map(|t| stow.text(t)).collect::<Option<_>>()?,
        )))();
        let (tree, late, stores, texts) = match &free {
            Some((l, s, t)) => (0, l, s, &t[..]),
            None => (reuse.anchors.key(), &late, &stores, texts),
        };
        let mut w = W(Vec::new());
        w.u32(VERSION);
        w.u128(tree);
        w.u32(reuse.crates() as u32);
        w.u32(late.len() as u32);
        for (k, kind, name, h) in late { w.str(k); w.0.push(*kind); w.str(name); w.u128(*h); }
        w.u32(stores.len() as u32);
        for s in stores { w.str(s); }
        w.u32(texts.len() as u32);
        for t in texts { w.str(t); }
        let entry = crate::pack::NewEntry { key: self.key, kind: KIND_EARLY, payload: w.0 };
        // (one record per recipe: the last check's)
        let r = self.path.parent().map_or(Ok(()), crate::pack::ensure_private_dir)
            .and_then(|_| crate::store::append(&self.path, vec![entry], true).map_err(|e| e.to_string()));
        if r.is_ok() { crate::store::touch_stamp_marker(&early_stamp_path(&self.path)); }
        if verbose { eprintln!("relax check: early record stored ({:?})", r.err()); }
    }
}

/// An early record as this checkout reads it (`Unstow`). None: unreadable, or another worktree's.
fn decode_early(p: &[u8], anchors: &crate::dirs::Anchors) -> Option<EarlyRecord> {
    let mut r = R(p);
    if r.u32()? != VERSION { return None; }
    let u = Unstow::of(anchors, r.u128()?)?;
    let crates = r.u32()?;
    let mut late = Vec::new();
    for _ in 0..r.u32()? {
        let (c, kind) = (r.str()?, r.u8()?);
        late.push((c, kind, u.late_name(kind, r.str()?)?, r.u128()?));
    }
    let mut stores = Vec::new();
    for _ in 0..r.u32()? { stores.push(u.path(r.str()?)?); }
    let mut texts = Vec::new();
    for _ in 0..r.u32()? { texts.push(u.text(r.str()?)?); }
    r.0.is_empty().then_some(EarlyRecord { crates, late, stores, texts })
}

struct W(Vec<u8>);
impl W {
    fn u32(&mut self, x: u32) { self.0.extend_from_slice(&x.to_le_bytes()); }
    fn u64(&mut self, x: u64) { self.0.extend_from_slice(&x.to_le_bytes()); }
    fn u128(&mut self, x: u128) { self.0.extend_from_slice(&x.to_le_bytes()); }
    fn str(&mut self, s: &str) { self.u32(s.len() as u32); self.0.extend_from_slice(s.as_bytes()); }
    fn u64s(&mut self, v: &[u64]) { self.u32(v.len() as u32); for x in v { self.u64(*x); } }
}

struct R<'a>(&'a [u8]);
impl<'a> R<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.0.len() < n { return None; }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Some(a)
    }
    fn boolean(&mut self) -> Option<bool> { match self.u8()? { 0 => Some(false), 1 => Some(true), _ => None } }
    fn u8(&mut self) -> Option<u8> { Some(self.take(1)?[0]) }
    fn u32(&mut self) -> Option<u32> { Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?)) }
    fn u64(&mut self) -> Option<u64> { Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?)) }
    fn u128(&mut self) -> Option<u128> { Some(u128::from_le_bytes(self.take(16)?.try_into().ok()?)) }
    fn u64s(&mut self) -> Option<Vec<u64>> {
        let n = self.u32()? as usize;
        if self.0.len() < n.saturating_mul(8) { return None; }
        (0..n).map(|_| self.u64()).collect()
    }
    fn str(&mut self) -> Option<String> { let n = self.u32()? as usize; String::from_utf8(self.take(n)?.to_vec()).ok() }
}

fn decode_std_clean(p: &[u8], anchors: &crate::dirs::Anchors) -> Option<Vec<(String, u8, String, u128)>> {
    let mut r = R(p);
    let u = Unstow::of(anchors, r.u128()?)?;
    let mut late = Vec::new();
    for _ in 0..r.u32()? {
        let c = r.str()?;
        let kind = r.u8()?;
        late.push((c, kind, u.late_name(kind, r.str()?)?, r.u128()?));
    }
    r.0.is_empty().then_some(late)
}

/// The sorted names of a verdict's late inputs, without their values, as stored (`Stow`).
fn encode_late(late: &[(String, u8, String, u128)], stow: &Stow) -> Vec<u8> {
    let free = stow.late(late);
    let (tree, late) = match &free { Some(l) => (0, l.as_slice()), None => (stow.anchors.key(), late) };
    let mut w = W(Vec::new());
    w.u128(tree);
    w.u32(late.len() as u32);
    for (c, kind, name, _) in late { w.str(c); w.0.push(*kind); w.str(name); }
    w.0
}

/// Stored late input names as this checkout reads them. None: unreadable, or another worktree's.
fn decode_late(p: &[u8], anchors: &crate::dirs::Anchors) -> Option<Vec<(String, u8, String)>> {
    let mut r = R(p);
    let u = Unstow::of(anchors, r.u128()?)?;
    let mut late = Vec::new();
    for _ in 0..r.u32()? {
        let (c, kind) = (r.str()?, r.u8()?);
        late.push((c, kind, u.late_name(kind, r.str()?)?));
    }
    r.0.is_empty().then_some(late)
}

/// `v` as stored (`Stow`): worktree-free, else as it is, bound to this worktree.
fn encode(v: &Verdict, stow: &Stow) -> Vec<u8> {
    match stow.verdict(v) {
        Some(free) => encode_as(&free, 0),
        None => encode_as(v, stow.anchors.key()),
    }
}

fn encode_as(v: &Verdict, tree: u128) -> Vec<u8> {
    let mut w = W(Vec::new());
    w.u32(VERSION);
    w.u128(tree);
    w.u32(v.late.len() as u32);
    for (k, kind, name, h) in &v.late { w.str(k); w.0.push(*kind); w.str(name); w.u128(*h); }
    w.u32(v.refs.len() as u32);
    for (i, t) in &v.refs { w.u128(*i); w.u128(*t); }
    w.u32(v.deps.len() as u32);
    for (i, f) in &v.deps { w.u128(*i); w.u128(*f); }
    w.u64s(&v.names);
    w.u32(v.entries.len() as u32);
    for e in &v.entries {
        w.0.push(e.phase.code());
        w.0.push(e.step);
        w.0.push(e.flags);
        w.u32(e.seq);
        match &e.group {
            GroupAt::Zero => w.0.push(0),
            GroupAt::At => w.0.push(1),
            GroupAt::Path(p, l, col) => { w.0.push(2); w.str(p); w.u32(*l); w.u32(*col); }
        }
        w.str(&e.text);
    }
    w.0
}

fn encode_table(t: &Table) -> Vec<u8> {
    let mut w = W(Vec::new());
    w.u32(VERSION);
    w.u128(t.head);
    w.u32(t.nodes.len() as u32);
    for x in &t.nodes {
        w.u128(x.piece);
        w.0.push(x.flags);
        w.u64s(&x.keys);
        w.u64s(&x.wide);
    }
    w.0
}

fn decode_table(p: &[u8]) -> Option<Table> {
    let mut r = R(p);
    if r.u32()? != VERSION { return None; }
    let head = r.u128()?;
    let n = r.u32()? as usize;
    if r.0.len() < n.saturating_mul(25) { return None; }
    let mut nodes = Vec::with_capacity(n);
    for _ in 0..n { nodes.push(TNode { piece: r.u128()?, flags: r.u8()?, keys: r.u64s()?, wide: r.u64s()? }); }
    r.0.is_empty().then_some(Table { head, nodes })
}

/// A stored verdict as this checkout reads it (`Unstow`). None: unreadable, or another worktree's.
fn decode(p: &[u8], anchors: &crate::dirs::Anchors) -> Option<Verdict> {
    let mut r = R(p);
    if r.u32()? != VERSION { return None; }
    let u = Unstow::of(anchors, r.u128()?)?;
    let mut late = Vec::new();
    for _ in 0..r.u32()? {
        let (c, kind) = (r.str()?, r.u8()?);
        late.push((c, kind, u.late_name(kind, r.str()?)?, r.u128()?));
    }
    let mut refs = Vec::new();
    for _ in 0..r.u32()? { refs.push((r.u128()?, r.u128()?)); }
    let mut deps = Vec::new();
    for _ in 0..r.u32()? { deps.push((r.u128()?, r.u128()?)); }
    let names = r.u64s()?;
    let mut entries = Vec::new();
    for _ in 0..r.u32()? {
        let phase = Phase::of_code(r.u8()?)?;
        let (step, flags, seq) = (r.u8()?, r.u8()?, r.u32()?);
        let group = match r.u8()? {
            0 => GroupAt::Zero,
            1 => GroupAt::At,
            2 => GroupAt::Path(u.path(r.str()?)?, r.u32()?, r.u32()?),
            _ => return None,
        };
        entries.push(Stored { phase, step, flags, seq, group, text: u.text(r.str()?)? });
    }
    r.0.is_empty().then_some(Verdict { late, refs, deps, names, entries })
}

#[cfg(test)]
mod node_tests {
    use super::*;
    use crate::sip::{late_hash, late_inputs, late_inputs_of_node, LATE_ENV};

    #[test]
    fn late_input_replay_is_node_scoped_and_rejects_untracked_reads() {
        isolated_test!(late_input_replay_is_node_scoped_and_rejects_untracked_reads);
        const NAME: &str = "check_reuse_twins";
        const VAR: &str = "CHECK_REUSE_TWIN_VAR";
        std::env::remove_var(VAR);
        crate::crates::set_crate_env(NAME, vec![(VAR.into(), "legacy".into())]);
        let make = |value: Option<&str>| {
            let env: Vec<_> = value.into_iter().map(|v| (VAR.into(), v.into())).collect();
            Arc::new(CrateEnv::new(&crate::crates::CrateNode {
                name: NAME, root: "src/lib.rs", version: "1", edition: 2021, registry: false, host: false,
                proc_macro: false, bin: false, harness: false, cfg: &[], features: &[], env: &env, deps: &[],
            }, &[], &[]).unwrap())
        };
        let (a, b) = (make(None), make(Some("")));
        let sources = LateSources::new([&a, &b].into_iter().map(|e| (NAME, Some(e), false)));
        let read = |key: &str, value: Option<&[u8]>| (key.to_string(), LATE_ENV, VAR.to_string(), late_hash(value));
        let mut rows = vec![read(&sources.keys[0], None), read(&sources.keys[1], Some(b""))];
        assert_ne!(rows[0].0, rows[1].0);
        assert!(sources.snapshot(&[read(NAME, None)]).is_none());
        let single = |restored| LateSources::new(std::iter::once((NAME, Some(&b), restored)));
        assert!(single(false).snapshot(&[read(NAME, Some(b""))]).is_none());
        assert!(single(true).snapshot(&[read(NAME, None)]).is_none());
        assert_eq!(single(true).snapshot(&[read(NAME, Some(b""))]).unwrap(), [rows[1].clone()]);
        assert!(sources.replay(&[rows[0].clone(), read(&sources.keys[1], None)]).is_none());
        assert!(late_inputs_of_node(a.node()).is_empty());
        sources.replay(&rows).unwrap();
        assert_eq!(late_inputs_of_node(a.node()), [(LATE_ENV, VAR.into(), late_hash(None))]);
        assert_eq!(late_inputs_of_node(b.node()), [(LATE_ENV, VAR.into(), late_hash(Some(b"")))]);
        rows.sort_unstable();
        assert_eq!(sources.snapshot(&late_inputs()).unwrap(), rows);
        assert!(sources.now(NAME, LATE_ENV, VAR).is_none());
        assert!(sources.now(&node_key(make(Some("x")).node()), LATE_ENV, VAR).is_none());
        crate::sip::note_node_late_input(a.node(), NAME, 0, "untracked", None);
        assert!(sources.snapshot(&late_inputs()).is_none());
    }

    #[test]
    fn auxiliary_node_late_reads_stay_out_of_attribution() {
        isolated_test!(auxiliary_node_late_reads_stay_out_of_attribution);
        use crate::sip::{is_auxiliary_node, note_auxiliary_node, note_node_late_input, LATE_FILE};
        const NAME: &str = "check_reuse_aux_node";
        let make = |name: &str| Arc::new(CrateEnv::new(&crate::crates::CrateNode {
            name, root: "src/lib.rs", version: "1", edition: 2021, registry: false, host: false,
            proc_macro: false, bin: false, harness: false, cfg: &[], features: &[], env: &[], deps: &[],
        }, &[], &[]).unwrap());
        let main = make(NAME);
        let other = make("check_reuse_aux_other");
        let aux = 0x0a05_0001_u128 << 64;
        let unknown = 0x0a05_0002_u128 << 64;
        assert_ne!(main.node(), aux);
        assert_ne!(main.node(), unknown);
        note_auxiliary_node(aux);
        assert!(is_auxiliary_node(aux));
        assert!(!is_auxiliary_node(unknown));
        let file = "/shared/include.txt";
        note_node_late_input(main.node(), NAME, LATE_FILE, file, Some(b"main"));
        note_node_late_input(aux, NAME, LATE_FILE, file, Some(b"aux"));
        assert_eq!(late_inputs_of_node(aux), [(LATE_FILE, file.to_string(), late_hash(Some(b"aux")))]);
        let reads = late_inputs();
        assert_eq!(reads.iter().filter(|(c, k, n, _)| c == NAME && *k == LATE_FILE && n == file).count(), 1);
        assert!(reads.iter().all(|(c, k, n, h)| !(c == NAME && *k == LATE_FILE && n == file && *h == late_hash(Some(b"aux")))));
        let sources = LateSources::new([(NAME, Some(&main), false), ("check_reuse_aux_other", Some(&other), false)].into_iter());
        let attributed = sources.attributed(&reads).expect("an auxiliary node never aborts attribution");
        assert_eq!(attributed, [(node_key(main.node()), LATE_FILE, file.to_string(), late_hash(Some(b"main")))]);
        note_node_late_input(unknown, NAME, LATE_FILE, "/unknown/include.txt", Some(b"unknown"));
        assert!(sources.attributed(&late_inputs()).is_none());
    }
}
