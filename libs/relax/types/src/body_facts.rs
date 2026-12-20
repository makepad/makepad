//! What a body check leaves for the crate-wide passes, retained by owner before it is merged --
//! and what the item checks leave, kept by crate while a check stores its item verdicts.

use crate::borrowck::{event::BorrowError, field_views::{FvRecordRaw, RelaxedRecord}};
use crate::fxhash::{FxBuild, HashMap};
use crate::lint::{AttrKey, Level, Reported};
use crate::lint_dead::BodyInfo;
use crate::lexer::TokenOffsets;
use crate::program::{capture_import_uses, outside_capture, record_import_uses, DefId, DefKind, ImportUses, Program, Sym, NO_DEF};
use relax_session::sync::Mutex;
use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// The body phase's window: item checks before it and crate passes after it keep their sinks.
static ACTIVE: AtomicBool = AtomicBool::new(false);
/// Facts whose owner scopes have ended, ready for the crate-wide passes after the body phase.
static FACTS: Mutex<HashMap<DefId, BodyFacts>> = Mutex::new(HashMap::with_hasher(FxBuild::new()));
/// Sink writes inside the body phase without an owner: the check tests guard against escapes.
static ESCAPED: AtomicUsize = AtomicUsize::new(0);
/// The checked crates whose items a body should find resolved (fresh: not reused), by crate.
static FRESH: Mutex<Vec<bool>> = Mutex::new(Vec::new());
/// Item cells of a fresh crate first computed inside a body, by `ItemCell`: cells the owners phase
/// did not compute before the bodies ran.
static IN_BODY: [AtomicUsize; ITEM_CELLS] = [const { AtomicUsize::new(0) }; ITEM_CELLS];

/// The item phase's window (`items_begin` .. `items_end`): the import uses of item cells are
/// kept by the item's crate, as well as in the program's sets.
static ITEMS: AtomicBool = AtomicBool::new(false);
/// By crate, whether the check replays its item checks from a stored item verdict, and whether
/// any crate does: such a crate's item cells are first computed after its item checks would have.
static REPLAYED_ITEMS: Mutex<Vec<bool>> = Mutex::new(Vec::new());
static ANY_REPLAYED_ITEMS: AtomicBool = AtomicBool::new(false);
/// The item cells' import uses of the open item phase, with the item's crate.
static ITEM_USES: Mutex<Vec<(u32, ImportUses)>> = Mutex::new(Vec::new());

thread_local! {
    /// The active owner on this thread, so nested work for the same body shares its buffer.
    static OWNER: Cell<Option<DefId>> = const { Cell::new(None) };
    /// This owner's side effects, kept off the shared sinks until its scope ends.
    static BUFFER: RefCell<BodyFacts> = RefCell::new(BodyFacts::default());
    /// A reused crate's nested body check has no facts to publish.
    static DISCARD: Cell<bool> = const { Cell::new(false) };
}

/// Names a stored body's definitions, modules, crates and names by index into the store's table
/// (compiler/src/check_bodies.rs); None: the value has no stable name (the body is not stored).
pub trait FactCodec {
    /// Names a definition so its process-local DefId need not be stored.
    fn def(&mut self, d: DefId) -> Option<u32>;
    /// Names a module so another load can find the same scope.
    fn module(&mut self, m: u32) -> Option<u32>;
    /// Names a crate independently of this load's crate order.
    fn krate(&mut self, k: u32) -> Option<u32>;
    /// Names a symbol by text rather than its interner's index.
    fn sym(&mut self, s: Sym) -> Option<u32>;
}

/// The table's entries in the program of the check reading them; None: not in this program.
pub trait FactDecodec {
    /// Resolves a stored definition index for the current program's lint passes.
    fn def(&mut self, i: u32) -> Option<DefId>;
    /// Resolves a stored module index for the current program's import uses.
    fn module(&mut self, i: u32) -> Option<u32>;
    /// Resolves a stored crate index independently of load order.
    fn krate(&mut self, i: u32) -> Option<u32>;
    /// Resolves a stored name without adding symbols to the current program.
    fn sym(&mut self, i: u32) -> Option<Sym>;
}

/// Consumes a tag byte, rejecting a truncated fact before any indexing can panic.
pub(crate) fn read_u8(bytes: &mut &[u8]) -> Option<u8> {
    let (&x, rest) = bytes.split_first()?;
    *bytes = rest;
    Some(x)
}

/// Consumes a little-endian fact word, shared with the private dead-code reference codec.
pub(crate) fn read_u32(bytes: &mut &[u8]) -> Option<u32> {
    let x = u32::from_le_bytes(bytes.get(..4)?.try_into().ok()?);
    *bytes = &bytes[4..];
    Some(x)
}

/// Consumes a length-prefixed UTF-8 text.
pub(crate) fn read_str(bytes: &mut &[u8]) -> Option<String> {
    let n = read_u32(bytes)? as usize;
    let s = String::from_utf8(bytes.get(..n)?.to_vec()).ok()?;
    *bytes = &bytes[n..];
    Some(s)
}

/// Writes a length-prefixed UTF-8 text.
pub(crate) fn write_str(out: &mut Vec<u8>, s: &str) -> Option<()> {
    out.extend_from_slice(&u32::try_from(s.len()).ok()?.to_le_bytes());
    out.extend_from_slice(s.as_bytes());
    Some(())
}

/// A body's lint report as its stored verdict keeps it: its position relative to the start of
/// its owner's item (`owner_place`) and its line's text after the place (`path:line:col: `), so a
/// replay reports it where the item is now, lines above it added or removed.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct StoredReport {
    pub level: Level,
    /// The lint (a hard error of the check is never stored).
    pub lint: &'static str,
    /// The definition whose scope it was reported in (NO_DEF: none).
    pub def: DefId,
    /// Its token offset within the owner's item.
    pub rel: u32,
    /// The line after its place: `warning: msg [lint]`.
    pub tail: String,
}

/// An expectation (`#[expect(..)]` name) a body met, as its stored verdict keeps it: the
/// attribute's token relative to the item that carries it, or for a module file's inner
/// attributes (`root`) its token in that file. Both stand while the body's key does: the tokens
/// between are the item's own text, or the file's inner attributes (cache/items.rs: interface text).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct StoredFulfilled {
    /// The owner, an enclosing item, or (`root`) the module whose file holds the attribute.
    pub anchor: DefId,
    pub root: bool,
    /// The attribute's token less the anchor item's first token (`root`: the token itself).
    pub delta: i32,
    /// The name's index in the attribute.
    pub name: u32,
}

/// Owner `d`'s item in its file's own text (not in a lazily parsed body's part): (file, start,
/// end). A stored verdict places reports, notes and effect witnesses by token offset:
/// the item's layout can change without altering its semantic key.
fn owner_place(prog: &Program, d: DefId) -> Option<(u32, u32, u32)> {
    let def = prog.def(d);
    let pf = prog.files.get(def.file as usize)?;
    if !pf.ast.has_item(def.item) { return None; }
    let it = pf.ast.item(def.item);
    (it.lo <= it.hi && (it.hi as usize) <= pf.src.len()).then_some((def.file, it.lo, it.hi))
}

/// The index of the token of `file` that starts at byte `pos`.
fn tok_at(prog: &Program, file: u32, pos: u32) -> Option<u32> {
    let toks = &prog.files.get(file as usize)?.toks;
    let (mut lo, mut hi) = (0usize, toks.len());
    while lo < hi {
        let mid = (lo + hi) / 2;
        if toks.get(mid)?.lo < pos { lo = mid + 1 } else { hi = mid }
    }
    (toks.get(lo)?.lo == pos).then_some(lo as u32)
}

/// Whether item `d`'s attribute list holds the attribute whose tokens start at `tok`.
fn item_has_attr(prog: &Program, d: DefId, tok: u32) -> bool {
    let def = prog.def(d);
    let Some(pf) = prog.files.get(def.file as usize) else { return false };
    pf.ast.has_item(def.item) && pf.ast.list(pf.ast.item(def.item).attrs).iter().any(|a| a.toks.lo == tok)
}

/// `key`, an expectation body `owner` (in `place`) met, as a stored verdict keeps it: an
/// attribute of the owner's item or in its text, of an enclosing item, or a module file's inner
/// attribute (lint.rs `scopes`); None for another (an attribute around an item a body defines).
fn stored_fulfilled(prog: &Program, owner: DefId, place: (u32, u32, u32), key: AttrKey) -> Option<StoredFulfilled> {
    let (file, tok, name) = key;
    let item_rel = |anchor: DefId| -> Option<StoredFulfilled> {
        let def = prog.def(anchor);
        let pf = prog.files.get(def.file as usize)?;
        let base = tok_at(prog, def.file, pf.ast.item(def.item).lo)?;
        Some(StoredFulfilled { anchor, root: false, delta: i32::try_from(tok as i64 - base as i64).ok()?, name })
    };
    let at = prog.files.get(file as usize)?.tok(tok).lo;
    if file == place.0 && ((at >= place.1 && at <= place.2) || item_has_attr(prog, owner, tok)) { return item_rel(owner); }
    let mut d = prog.def(owner).parent;
    while d != NO_DEF {
        let dd = prog.def(d);
        match dd.kind {
            DefKind::Mod => {
                if prog.block_owner.contains_key(&dd.sub) { return None; }
                if dd.parent != NO_DEF && file == dd.file && item_has_attr(prog, d, tok) { return item_rel(d); }
                let m = &prog.mods[dd.sub as usize];
                if (dd.parent == NO_DEF || m.file != dd.file) && file == m.file
                    && prog.files.get(m.file as usize)?.ast.root_attrs.iter().any(|a| a.toks.lo == tok) {
                    return Some(StoredFulfilled { anchor: d, root: true, delta: i32::try_from(tok).ok()?, name });
                }
            }
            DefKind::AnonConst | DefKind::Closure | DefKind::OpaqueTy | DefKind::Prim(_) => {}
            _ => if file == dd.file && item_has_attr(prog, d, tok) { return item_rel(d); },
        }
        d = dd.parent;
    }
    None
}

/// A stored expectation's key in this program.
fn fulfilled_key(prog: &Program, f: StoredFulfilled) -> Option<AttrKey> {
    let def = prog.def(f.anchor);
    if f.root {
        if def.kind != DefKind::Mod { return None; }
        let m = prog.mods.get(def.sub as usize)?;
        return Some((m.file, u32::try_from(f.delta).ok()?, f.name));
    }
    let pf = prog.files.get(def.file as usize)?;
    if !pf.ast.has_item(def.item) { return None; }
    let base = tok_at(prog, def.file, pf.ast.item(def.item).lo)?;
    Some((def.file, u32::try_from(base as i64 + f.delta as i64).ok()?, f.name))
}

fn level_code(l: Level) -> u8 { match l { Level::Allow => 0, Level::Warn => 1, Level::Deny => 2, Level::Forbid => 3 } }

fn level_of(x: u8) -> Option<Level> { Some(match x { 0 => Level::Allow, 1 => Level::Warn, 2 => Level::Deny, 3 => Level::Forbid, _ => return None }) }

/// One owner's facts in recording order, including its closures and anonymous constants.
#[derive(Clone, Default)]
pub struct BodyFacts {
    pub contracts: Option<std::sync::Arc<crate::contracts::BodyContractSummary>>,
    pub effects: Option<std::sync::Arc<crate::effects::BodyEffectSummary>>,
    /// Lint reports with their original sequence numbers, for the check's diagnostic ordering.
    pub reported: Vec<Reported>,
    /// Expectations met by this body, for the later unfulfilled-expectations pass.
    pub fulfilled: Vec<AttrKey>,
    /// References and live-body notes, with the holder used by the dead-code pass.
    pub(crate) refs: Vec<(DefId, BodyInfo)>,
    /// Traits whose methods were used, attributed to the crate whose imports they fulfil.
    pub method_traits: Vec<(u32, DefId)>,
    /// Resolutions through imports, retained without making the front end depend on types.
    pub import_uses: ImportUses,
    /// Conflicts accepted only in relaxed Rust, for the end-of-check report.
    pub fv_only: Vec<BorrowError>,
    /// Field-view rewrites, for the optional strict-source export.
    pub fv_records: Vec<FvRecordRaw>,
    /// Other relaxed acceptances, for strict reports and fixes.
    pub relaxed_records: Vec<RelaxedRecord>,
    /// A stored verdict's reports and expectations met (`stored`), placed again by `placed`.
    pub stored_reports: Vec<StoredReport>,
    pub stored_fulfilled: Vec<StoredFulfilled>,
}

/// Combining scopes preserves each owner's recording order, including work from retries.
impl BodyFacts {
    /// Owner `owner`'s facts as a later check can publish them, omitting foreign dead refs: its
    /// reports, expectations met and dead-code notes placed relative to its item (`StoredReport`).
    /// None when one cannot be (a report outside the item's own text, a hard error, a note under
    /// attributes) or it holds what relaxed Rust alone accepted.
    pub fn stored_for(&self, prog: &Program, owner: DefId) -> Option<BodyFacts> {
        self.stored_in(prog, prog.def(owner).krate, Some(owner))
    }

    /// `stored_for` of facts that hold no position (none: None), of an owner of crate `krate`.
    pub fn stored(&self, prog: &Program, krate: u32) -> Option<BodyFacts> {
        self.stored_in(prog, krate, None)
    }

    fn stored_in(&self, prog: &Program, krate: u32, owner: Option<DefId>) -> Option<BodyFacts> {
        if !self.fv_only.is_empty() || !self.fv_records.is_empty() || !self.relaxed_records.is_empty() { return None; }
        if self.contracts.as_ref().is_some_and(|s| !s.verified()) { return None; }
        let placed = self.effects.is_some() || !self.reported.is_empty() || !self.fulfilled.is_empty() || self.refs.iter().any(|(_, i)| i.has_notes());
        let place = if placed { Some(owner_place(prog, owner?)?) } else { None };
        let offsets = std::cell::OnceCell::new();
        let encode = |file: u32, pos: u32| {
            let (f, lo, hi) = place?;
            if f != file { return None; }
            let pf = &prog.files[f as usize];
            offsets.get_or_init(|| TokenOffsets::new(pf.bytes(lo, hi), pf.edition))
                .as_ref()?.encode(pos.checked_sub(lo)?)
        };
        let mut effects = self.effects.clone();
        if let Some(summary) = &mut effects {
            let (file, lo, hi) = place?;
            let pf = &prog.files[file as usize];
            std::sync::Arc::make_mut(summary).map_positions(|rel| {
                let pos = lo.checked_add(rel)?;
                let pos = if pos > hi && !pf.token_input { pf.lint_pos(pos) } else { pos };
                encode(file, pos)
            })?;
        }
        let owner = owner.unwrap_or(NO_DEF);
        let mut reported: Vec<&Reported> = self.reported.iter().collect();
        reported.sort_by_key(|r| r.seq);
        let stored_reports = reported.into_iter().map(|r| {
            let (file, lo, hi) = place?;
            if r.lint.is_empty() || r.at.0 != file || r.at.1 < lo || r.at.1 > hi { return None; }
            let tail = crate::lint::line_tail(prog, &r.line, file, r.at.1)?;
            Some(StoredReport { level: r.level, lint: crate::lint::static_name(r.lint)?, def: r.def, rel: encode(file, r.at.1)?, tail: tail.to_string() })
        }).collect::<Option<Vec<_>>>()?;
        let stored_fulfilled = self.fulfilled.iter().map(|&k| stored_fulfilled(prog, owner, place?, k)).collect::<Option<Vec<_>>>()?;
        Some(BodyFacts {
            effects,
            contracts: self.contracts.clone(),
            refs: self.refs.iter().map(|(holder, info)| {
                Some((*holder, info.stored(prog, krate, |pos| encode(prog.def(*holder).file, pos))?))
            }).collect::<Option<_>>()?,
            method_traits: self.method_traits.clone(),
            import_uses: self.import_uses.clone(),
            stored_reports,
            stored_fulfilled,
            ..Default::default()
        })
    }

    /// Resident summaries can be published without replaying the other facts.
    pub fn placed_effects(&self, prog: &Program, owner: DefId) -> Option<std::sync::Arc<crate::effects::BodyEffectSummary>> {
        let facts = Self { effects: Some(self.effects.clone()?), ..Self::default() };
        facts.placed(prog, owner)?.effects
    }

    /// Decoded facts of owner `owner` as its check would leave them here: its stored reports,
    /// expectations and notes at the owner's item's place now, the reports numbered after every
    /// report made so far in their stored order. None: one has no place in this program.
    pub fn placed(mut self, prog: &Program, owner: DefId) -> Option<BodyFacts> {
        if self.effects.is_none() && self.stored_reports.is_empty() && self.stored_fulfilled.is_empty() && !self.refs.iter().any(|(_, i)| i.has_notes()) { return Some(self); }
        let (file, lo, hi) = owner_place(prog, owner)?;
        let pf = &prog.files[file as usize];
        let offsets = std::cell::OnceCell::new();
        let decode = |rel: u32| offsets.get_or_init(|| TokenOffsets::new(pf.bytes(lo, hi), pf.edition)).as_ref()?.decode(rel);
        if let Some(summary) = &mut self.effects { std::sync::Arc::make_mut(summary).map_positions(decode)?; }
        let at = |rel: u32| lo.checked_add(decode(rel)?);
        let mut reported = Vec::with_capacity(self.stored_reports.len());
        for r in &self.stored_reports {
            let pos = at(r.rel)?;
            reported.push((r, pos));
        }
        let fulfilled = self.stored_fulfilled.iter().map(|&f| fulfilled_key(prog, f)).collect::<Option<Vec<_>>>()?;
        for (_, info) in &mut self.refs { info.place(&at)?; }
        let _k = crate::zone_alloc::kept();
        for (r, pos) in reported {
            self.reported.push(Reported { level: r.level, lint: r.lint, def: r.def, seq: crate::lint::next_seq(), line: crate::lint::line_at(prog, file, pos, &r.tail), at: (file, pos) });
        }
        self.fulfilled.extend(fulfilled);
        self.stored_reports.clear();
        self.stored_fulfilled.clear();
        Some(self)
    }

    /// Keeps the import uses made in modules of the crates `keep` names and the extern names
    /// those crates used: a stored verdict keeps the checked crates' (check_bodies.rs), the only
    /// ones the unused-import lints read (lint_imports.rs). A use in another crate's module (std's)
    /// is made by whichever body first needs that crate's item resolved: no fact of one body.
    pub fn retain_uses(&mut self, prog: &Program, keep: impl Fn(u32) -> bool) {
        let in_kept = |m: u32| keep(prog.mods[m as usize].krate);
        self.import_uses.import.retain(|x| in_kept(x.0));
        self.import_uses.glob.retain(|x| in_kept(x.0));
        self.import_uses.ext.retain(|x| keep(x.0));
    }

    /// Writes facts returned by `stored`; a missing stable name makes the appended bytes unusable.
    pub fn encode(&self, c: &mut dyn FactCodec, out: &mut Vec<u8>) -> bool {
        (|| {
            out.extend_from_slice(&u32::try_from(self.refs.len()).ok()?.to_le_bytes());
            for (holder, info) in &self.refs {
                out.extend_from_slice(&c.def(*holder)?.to_le_bytes());
                info.encode(c, out)?;
            }
            out.extend_from_slice(&u32::try_from(self.method_traits.len()).ok()?.to_le_bytes());
            for &(krate, def) in &self.method_traits {
                out.extend_from_slice(&c.krate(krate)?.to_le_bytes());
                out.extend_from_slice(&c.def(def)?.to_le_bytes());
            }
            out.extend_from_slice(&u32::try_from(self.import_uses.import.len()).ok()?.to_le_bytes());
            for &(module, sym, ns) in &self.import_uses.import {
                out.extend_from_slice(&c.module(module)?.to_le_bytes());
                out.extend_from_slice(&c.sym(sym)?.to_le_bytes());
                out.push(ns as u8);
            }
            out.extend_from_slice(&u32::try_from(self.import_uses.glob.len()).ok()?.to_le_bytes());
            for &(module, def) in &self.import_uses.glob {
                out.extend_from_slice(&c.module(module)?.to_le_bytes());
                out.extend_from_slice(&c.def(def)?.to_le_bytes());
            }
            out.extend_from_slice(&u32::try_from(self.import_uses.ext.len()).ok()?.to_le_bytes());
            for &(krate, sym) in &self.import_uses.ext {
                out.extend_from_slice(&c.krate(krate)?.to_le_bytes());
                out.extend_from_slice(&c.sym(sym)?.to_le_bytes());
            }
            out.extend_from_slice(&u32::try_from(self.stored_reports.len()).ok()?.to_le_bytes());
            for r in &self.stored_reports {
                out.push(level_code(r.level));
                write_str(out, r.lint)?;
                let def = if r.def == NO_DEF { u32::MAX } else { c.def(r.def).filter(|&x| x != u32::MAX)? };
                out.extend_from_slice(&def.to_le_bytes());
                out.extend_from_slice(&r.rel.to_le_bytes());
                write_str(out, &r.tail)?;
            }
            out.extend_from_slice(&u32::try_from(self.stored_fulfilled.len()).ok()?.to_le_bytes());
            for f in &self.stored_fulfilled {
                out.extend_from_slice(&c.def(f.anchor)?.to_le_bytes());
                out.push(f.root as u8);
                out.extend_from_slice(&f.delta.to_le_bytes());
                out.extend_from_slice(&f.name.to_le_bytes());
            }
            if self.effects.is_some() || self.contracts.is_some() {
                out.push(u8::from(self.effects.is_some()) | (u8::from(self.contracts.is_some()) << 1));
                if let Some(summary) = &self.effects { summary.encode(c, out)?; }
                if let Some(summary) = &self.contracts { summary.encode(c, out)?; }
            }
            Some(())
        })().is_some()
    }

    /// Resolves a complete stored verdict, rejecting unknown entries, malformed tags and trailing data.
    pub fn decode(mut bytes: &[u8], d: &mut dyn FactDecodec) -> Option<BodyFacts> {
        let mut facts = BodyFacts::default();
        for _ in 0..read_u32(&mut bytes)? {
            let holder = d.def(read_u32(&mut bytes)?)?;
            facts.refs.push((holder, BodyInfo::decode(&mut bytes, d)?));
        }
        for _ in 0..read_u32(&mut bytes)? {
            facts.method_traits.push((d.krate(read_u32(&mut bytes)?)?, d.def(read_u32(&mut bytes)?)?));
        }
        for _ in 0..read_u32(&mut bytes)? {
            let module = d.module(read_u32(&mut bytes)?)?;
            let sym = d.sym(read_u32(&mut bytes)?)?;
            let ns = match read_u8(&mut bytes)? { 0 => false, 1 => true, _ => return None };
            facts.import_uses.import.push((module, sym, ns));
        }
        for _ in 0..read_u32(&mut bytes)? {
            facts.import_uses.glob.push((d.module(read_u32(&mut bytes)?)?, d.def(read_u32(&mut bytes)?)?));
        }
        for _ in 0..read_u32(&mut bytes)? {
            facts.import_uses.ext.push((d.krate(read_u32(&mut bytes)?)?, d.sym(read_u32(&mut bytes)?)?));
        }
        for _ in 0..read_u32(&mut bytes)? {
            let level = level_of(read_u8(&mut bytes)?)?;
            let lint = crate::lint::static_name(&read_str(&mut bytes)?)?;
            let def = match read_u32(&mut bytes)? { u32::MAX => NO_DEF, i => d.def(i)? };
            let rel = read_u32(&mut bytes)?;
            facts.stored_reports.push(StoredReport { level, lint, def, rel, tail: read_str(&mut bytes)? });
        }
        for _ in 0..read_u32(&mut bytes)? {
            let anchor = d.def(read_u32(&mut bytes)?)?;
            let root = match read_u8(&mut bytes)? { 0 => false, 1 => true, _ => return None };
            let delta = read_u32(&mut bytes)? as i32;
            facts.stored_fulfilled.push(StoredFulfilled { anchor, root, delta, name: read_u32(&mut bytes)? });
        }
        if !bytes.is_empty() {
            let sections = read_u8(&mut bytes)?;
            if !(1..=3).contains(&sections) { return None; }
            if sections & 1 != 0 { facts.effects = Some(std::sync::Arc::new(crate::effects::BodyEffectSummary::decode(&mut bytes, d)?)); }
            if sections & 2 != 0 { facts.contracts = Some(std::sync::Arc::new(crate::contracts::BodyContractSummary::decode(&mut bytes, d)?)); }
        }
        bytes.is_empty().then_some(facts)
    }

    /// The stored parts as sets in a fixed order: refs merged by holder, every list sorted and each
    /// fact once. What the crate passes read of them is set-like (the dead-code worklist's live
    /// set, the used traits and imports), and a check records them in the order its threads met
    /// them, so a stored verdict is written in this form and compared in it.
    pub fn canonical(&self) -> BodyFacts {
        let mut method_traits = self.method_traits.clone();
        method_traits.sort_unstable();
        method_traits.dedup();
        let mut import_uses = self.import_uses.clone();
        import_uses.sort_dedup();
        // (reports keep their order: a body's liveness lints are printed in it)
        let mut stored_fulfilled = self.stored_fulfilled.clone();
        stored_fulfilled.sort_unstable();
        stored_fulfilled.dedup();
        BodyFacts { contracts: self.contracts.clone(), effects: self.effects.clone(), refs: crate::lint_dead::canonical_refs(&self.refs), method_traits, import_uses, stored_reports: self.stored_reports.clone(), stored_fulfilled, ..Default::default() }
    }

    /// The first fact only one of two canonical verdicts holds (`self` the stored one, `fresh` the
    /// body's check), described; None when they hold the same.
    pub fn first_difference(&self, prog: &Program, fresh: &BodyFacts) -> Option<String> {
        if self.contracts != fresh.contracts { return Some("body contract summary".into()); }
        if self.effects != fresh.effects { return Some("body effect summary".into()); }
        let side = |stored: bool| if stored { "only in the stored verdict" } else { "only in the body's check" };
        let module = |m: u32| prog.mods.get(m as usize).map_or(format!("#{m}"), |md| format!("`{}`", prog.def_path(md.def)));
        let krate = |k: u32| prog.crates.get(k as usize).map_or(format!("#{k}"), |c| format!("`{}`", prog.syms.str(c.name)));
        if let Some(((holder, r), stored)) = first_only(&crate::lint_dead::ref_pairs(&self.refs), &crate::lint_dead::ref_pairs(&fresh.refs)) {
            return Some(format!("a reference from `{}` to {}: {}", prog.def_path(holder), crate::lint_dead::describe_ref(prog, r), side(stored)));
        }
        if let Some(((k, d), stored)) = first_only(&self.method_traits, &fresh.method_traits) {
            return Some(format!("the method trait `{}` for crate {}: {}", prog.def_path(d), krate(k), side(stored)));
        }
        if let Some(((m, s, ns), stored)) = first_only(&self.import_uses.import, &fresh.import_uses.import) {
            return Some(format!("a use of the import `{}` ({}) in module {}: {}", prog.syms.str(s), if ns { "types" } else { "values" }, module(m), side(stored)));
        }
        if let Some(((m, d), stored)) = first_only(&self.import_uses.glob, &fresh.import_uses.glob) {
            return Some(format!("a use of module {}'s glob import of `{}`: {}", module(m), prog.def_path(d), side(stored)));
        }
        if let Some(((k, s), stored)) = first_only(&self.import_uses.ext, &fresh.import_uses.ext) {
            return Some(format!("a use of the extern name `{}` by crate {}: {}", prog.syms.str(s), krate(k), side(stored)));
        }
        if let Some(why) = crate::lint_dead::first_note_difference(&self.refs, &fresh.refs) { return Some(why); }
        if self.stored_reports != fresh.stored_reports {
            let at = self.stored_reports.iter().zip(&fresh.stored_reports).take_while(|(a, b)| a == b).count();
            let says = |r: Option<&StoredReport>| r.map_or("nothing".to_string(), |r| format!("`{}` {} token bytes into the item", r.tail, r.rel));
            return Some(format!("report {at}: the stored verdict's {}, the body's check's {}", says(self.stored_reports.get(at)), says(fresh.stored_reports.get(at))));
        }
        if let Some((f, stored)) = first_only(&self.stored_fulfilled, &fresh.stored_fulfilled) {
            return Some(format!("the expectation {} of `{}` (token {:+}, name {}) met: {}", if f.root { "in the file" } else { "on the item" }, prog.def_path(f.anchor), f.delta, f.name, side(stored)));
        }
        None
    }

    /// Compares the stored parts in recording order without requiring equality on diagnostic state.
    pub fn same_stored(&self, other: &BodyFacts) -> bool {
        self.contracts == other.contracts && self.effects == other.effects && self.refs.len() == other.refs.len()
            && self.refs.iter().zip(&other.refs).all(|((a, x), (b, y))| a == b && x.same_stored(y))
            && self.method_traits == other.method_traits && self.import_uses == other.import_uses
            && self.stored_reports == other.stored_reports && self.stored_fulfilled == other.stored_fulfilled
    }

    /// Adds a completed scope without reordering the facts already held for this owner.
    fn append(&mut self, mut other: BodyFacts) {
        if other.contracts.is_some() { self.contracts = other.contracts.take(); }
        if other.effects.is_some() { self.effects = other.effects.take(); }
        self.reported.append(&mut other.reported);
        self.fulfilled.append(&mut other.fulfilled);
        self.refs.append(&mut other.refs);
        self.method_traits.append(&mut other.method_traits);
        self.import_uses.append(other.import_uses);
        self.fv_only.append(&mut other.fv_only);
        self.fv_records.append(&mut other.fv_records);
        self.relaxed_records.append(&mut other.relaxed_records);
        self.stored_reports.append(&mut other.stored_reports);
        self.stored_fulfilled.append(&mut other.stored_fulfilled);
    }
}

/// The smallest element only one of two sorted, deduplicated lists holds; true: in `a`.
fn first_only<T: Ord + Copy>(a: &[T], b: &[T]) -> Option<(T, bool)> {
    let (mut i, mut j) = (0, 0);
    loop {
        match (a.get(i), b.get(j)) {
            (Some(x), Some(y)) if x == y => { i += 1; j += 1; }
            (Some(x), Some(y)) => return Some(if x < y { (*x, true) } else { (*y, false) }),
            (Some(x), None) => return Some((*x, true)),
            (None, Some(y)) => return Some((*y, false)),
            (None, None) => return None,
        }
    }
}

/// Adds a stored verdict's facts for owner `d` as its check would have left them: check.rs
/// replays a body whose stored verdict stands instead of checking it.
pub fn replay(prog: &Program, d: DefId, facts: BodyFacts) {
    let _k = crate::zone_alloc::kept();
    FACTS.lock().unwrap_or_else(|e| e.into_inner()).entry(fact_owner(prog, d)).or_default().append(facts);
}

/// The lazily computed item cells whose text `item_text` keeps out of body facts.
#[derive(Clone, Copy)]
pub enum ItemCell { Signature, Declaration, ConstDecl, BoundVars, Lifetimes, AliasTy }
const ITEM_CELLS: usize = 6;
const ITEM_CELL_NAMES: [&str; ITEM_CELLS] = ["signatures", "declarations", "const declarations", "bound variables", "lifetime names", "alias types"];

/// Computes item `d`'s cell `f` (its miss path): item text belongs to the text that wrote it, not
/// to the body whose lookup first needed it. Interface text records its import uses outside any
/// body's capture, in the program's sets, as the owners phase does; an item written inside a body
/// (a local struct, fn, impl) is that body's text, so its uses go to that body's facts, whichever
/// body asks. A body's own declarations stay in its capture, and so do its closures', anonymous
/// constants' and opaque types' (its own text: not counted).
pub fn item_text<R>(prog: &Program, d: DefId, cell: ItemCell, f: impl FnOnce() -> R) -> R {
    if !record_import_uses() { return f(); }
    // a crate whose item checks are replayed: the item's text is no body's here either (its
    // stored verdict holds the uses its checks recorded, a full check's from before the bodies);
    // an item a body defines is checked in every check, as below
    if ANY_REPLAYED_ITEMS.load(Ordering::Acquire) && hole_owner(prog, d).is_none()
        && REPLAYED_ITEMS.lock().unwrap_or_else(|e| e.into_inner()).get(prog.def(d).krate as usize).copied().unwrap_or(false) {
        return outside_capture(f);
    }
    let key = fact_owner(prog, d);
    let current = OWNER.with(|o| o.get());
    if current == Some(key) {
        if d == key { count_in_body(prog, d, cell); }
        return f();
    }
    if hole_owner(prog, key).is_some() { return item_text_in_hole(prog, key, f); }
    if current.is_some() { count_in_body(prog, d, cell); }
    if !ITEMS.load(Ordering::Acquire) { return outside_capture(f); }
    item_phase(prog, d, f)
}

/// Evaluates constant `d` for the memoized query that holds its value (its miss path): the
/// paths the evaluation resolves are the constant's, not those of the body that happened to ask
/// first while others ran beside it, so they go to no body's facts -- to the program's sets
/// (and the item phase's uses), and the constant's own check records the paths of its text. As
/// in `item_text`, a constant a body defines is that body's text, and an anonymous constant the
/// asking body holds is its own. A stored verdict that lacks a use only such an evaluation made
/// leaves an unused-import candidate, which the check's second round settles.
pub fn item_value<R>(prog: &Program, d: DefId, f: impl FnOnce() -> R) -> R {
    if !record_import_uses() { return f(); }
    let key = fact_owner(prog, d);
    if key != d && OWNER.with(|o| o.get()) == Some(key) { return f(); }
    if hole_owner(prog, key).is_some() { return item_text_in_hole(prog, key, f); }
    if !ITEMS.load(Ordering::Acquire) { return outside_capture(f); }
    item_phase(prog, d, f)
}

/// `f`, the text of an item a body defines: its uses go to that body's facts, whichever asks.
fn item_text_in_hole<R>(prog: &Program, key: DefId, f: impl FnOnce() -> R) -> R {
    let Some(root) = hole_owner(prog, key) else { return f() };
    if OWNER.with(|o| o.get()) == Some(root) { return f(); }
    let (r, mut uses) = capture_import_uses(f);
    let _k = crate::zone_alloc::kept();
    uses.sort_dedup();
    FACTS.lock().unwrap_or_else(|e| e.into_inner()).entry(root).or_default().import_uses.append(uses);
    r
}

/// The item phase's miss path: the uses go to the program's sets, as outside it, and to item
/// `d`'s crate (a miss path of another item's check, or of a lint pass, keeps them from that
/// check's own).
fn item_phase<R>(prog: &Program, d: DefId, f: impl FnOnce() -> R) -> R {
    let (r, uses) = captured(prog, f);
    if !no_uses(&uses) {
        let _k = crate::zone_alloc::kept();
        ITEM_USES.lock().unwrap_or_else(|e| e.into_inner()).push((prog.def(d).krate, uses));
    }
    match r { Ok(r) => r, Err(p) => std::panic::resume_unwind(p) }
}

fn no_uses(u: &ImportUses) -> bool { u.import.is_empty() && u.glob.is_empty() && u.ext.is_empty() }

/// `f` under an import-use capture of its own, its uses added to the program's sets, on an unwind
/// too.
fn captured<R>(prog: &Program, f: impl FnOnce() -> R) -> (std::thread::Result<R>, ImportUses) {
    let (r, mut uses) = capture_import_uses(|| std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)));
    let _k = crate::zone_alloc::kept();
    uses.sort_dedup();
    prog.add_import_uses(&uses);
    (r, uses)
}

/// The crates, by crate, whose item checks this check replays (none: an empty list), from before
/// them to the check's end.
pub fn replayed_items(by_crate: Vec<bool>) {
    ANY_REPLAYED_ITEMS.store(by_crate.iter().any(|&r| r), Ordering::Release);
    *REPLAYED_ITEMS.lock().unwrap_or_else(|e| e.into_inner()) = by_crate;
}

/// Opens the item phase.
pub fn items_begin() {
    ITEM_USES.lock().unwrap_or_else(|e| e.into_inner()).clear();
    ITEMS.store(true, Ordering::Release);
}

/// Closes the item phase: the item cells' import uses it computed, with each item's crate.
pub fn items_end() -> Vec<(u32, ImportUses)> {
    ITEMS.store(false, Ordering::Release);
    std::mem::take(&mut *ITEM_USES.lock().unwrap_or_else(|e| e.into_inner()))
}

/// One definition's item check in the item phase: its result, the import uses its own lookups
/// went through (item cells' are the phase's: `item_text`), and whether it left nothing else --
/// no lint reported, no expectation met, no trait method used, no dead-code reference, nothing
/// accepted in relaxed Rust. What it left goes to the same sinks as without the scope.
pub fn item_check<R>(prog: &Program, d: DefId, f: impl FnOnce() -> R) -> (R, ImportUses, bool) {
    // (the definition owns its scope: its own item cells' uses are its check's)
    let restore = (OWNER.with(|o| o.replace(Some(d))), BUFFER.with(|b| std::mem::take(&mut *b.borrow_mut())));
    let (r, uses) = captured(prog, f);
    OWNER.with(|o| o.set(restore.0));
    let facts = BUFFER.with(|b| std::mem::replace(&mut *b.borrow_mut(), restore.1));
    let silent = facts.reported.is_empty() && facts.fulfilled.is_empty() && facts.refs.is_empty() && facts.method_traits.is_empty()
        && no_uses(&facts.import_uses) && facts.fv_only.is_empty() && facts.fv_records.is_empty() && facts.relaxed_records.is_empty();
    if !silent {
        let _k = crate::zone_alloc::kept();
        publish(prog, vec![(d, facts)]);
    }
    match r { Ok(r) => (r, uses, silent), Err(p) => std::panic::resume_unwind(p) }
}

/// Counts a fresh crate's item cell computed inside a body. (An alias type is a lowering per
/// typing environment of text the owners phase has read: check_def_signature lowers every type
/// alias of a fresh crate, wfcheck.rs check_type_alias. A body's lowering reads it again, its uses
/// outside the body's capture as the first one's.)
fn count_in_body(prog: &Program, d: DefId, cell: ItemCell) {
    // (the item phase's own scopes are no body's)
    if matches!(cell, ItemCell::AliasTy) || ITEMS.load(Ordering::Acquire) { return; }
    if FRESH.lock().unwrap_or_else(|e| e.into_inner()).get(prog.def(d).krate as usize).copied().unwrap_or(false) {
        IN_BODY[cell as usize].fetch_add(1, Ordering::Relaxed);
    }
}

/// The body owner whose body holds item `d`'s text (the outermost: a fn inside a fn is the outer
/// one's text); None for interface text.
fn hole_owner(prog: &Program, d: DefId) -> Option<DefId> {
    let mut root = None;
    let mut m = prog.def(d).scope;
    while let Some(&f) = prog.block_owner.get(&m) {
        root = Some(f);
        m = prog.def(f).scope;
    }
    root
}

/// Starts a check's body phases: the crates whose items count when a body computes them.
pub fn begin(fresh: &[bool]) {
    *FRESH.lock().unwrap_or_else(|e| e.into_inner()) = fresh.to_vec();
    for n in &IN_BODY { n.store(0, Ordering::Relaxed); }
}

/// The item cells of fresh crates first computed inside a body, in all, then "N kind" per kind.
pub fn items_in_bodies() -> (usize, String) {
    let counts: Vec<usize> = IN_BODY.iter().map(|n| n.load(Ordering::Relaxed)).collect();
    let by_kind: Vec<String> = counts.iter().zip(ITEM_CELL_NAMES).filter(|(n, _)| **n > 0).map(|(n, k)| format!("{n} {k}")).collect();
    (counts.iter().sum(), by_kind.join(", "))
}

/// Starts the body phase; the escape count belongs to this window alone.
pub fn open() { ESCAPED.store(0, Ordering::Relaxed); ACTIVE.store(true, Ordering::Release); }

/// Ends body capture before the crate-wide passes read the merged sinks.
pub fn close() { ACTIVE.store(false, Ordering::Release); }

/// The number of unowned sink writes in this body phase, for the check's test-only guard.
pub fn escaped() -> usize { ESCAPED.load(Ordering::Relaxed) }

/// Child bodies belong to their item; `root_owner` starts at the parent, so items keep themselves.
fn fact_owner(prog: &Program, d: DefId) -> DefId {
    if matches!(prog.def(d).kind, DefKind::Closure | DefKind::AnonConst | DefKind::OpaqueTy) { crate::borrowck::body::root_owner(prog, d) } else { d }
}

/// Restores a nested owner and publishes this scope's facts even when a body deliberately unwinds.
struct Restore {
    /// The owner whose completed buffer is appended to the store.
    key: Option<DefId>,
    /// The enclosing scope's owner, or none when this thread entered its first body.
    owner: Option<DefId>,
    /// The enclosing scope's facts, suspended while a different owner is checked.
    buffer: BodyFacts,
    discard: bool,
}

impl Restore {
    fn enter(key: Option<DefId>) -> Self {
        Self {
            key,
            owner: OWNER.with(|o| o.replace(key)),
            buffer: BUFFER.with(|b| b.take()),
            discard: DISCARD.with(|d| d.replace(key.is_none())),
        }
    }
}

/// Scope exit restores the thread before publishing, on both normal return and unwind.
impl Drop for Restore {
    /// Keeps partial facts from a failed attempt just as the former global writes did.
    fn drop(&mut self) {
        let got = BUFFER.with(|b| b.replace(std::mem::take(&mut self.buffer)));
        OWNER.with(|o| o.set(self.owner));
        DISCARD.with(|d| d.set(self.discard));
        if let Some(key) = self.key {
            let _k = crate::zone_alloc::kept();
            FACTS.lock().unwrap_or_else(|e| e.into_inner()).entry(key).or_default().append(got);
        }
    }
}

/// Runs a body under its fact owner while the window is open; same-owner queries share its scope.
pub fn with_owner<R>(prog: &Program, d: DefId, f: impl FnOnce() -> R) -> R {
    if !ACTIVE.load(Ordering::Acquire) { return f(); }
    let key = fact_owner(prog, d);
    if OWNER.with(|o| o.get() == Some(key)) { return f(); }
    let _restore = Restore::enter(Some(key));
    // Catch inside the front-end capture so it returns import uses even on unwind; then pass
    // the same panic on to def_work after those uses join this owner's other partial facts.
    let (r, mut uses) = capture_import_uses(|| std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)));
    {
        let _k = crate::zone_alloc::kept();
        // each use once: the body's memo hits repeat them, and every reader takes a set
        uses.sort_dedup();
        BUFFER.with(|b| b.borrow_mut().import_uses.append(uses));
    }
    match r { Ok(r) => r, Err(p) => std::panic::resume_unwind(p) }
}

/// A provider miss can check a different owner directly, including one in a reused crate.
pub fn with_typeck_owner<R>(prog: &Program, def: DefId, f: impl FnOnce() -> R) -> R {
    if !ACTIVE.load(Ordering::Acquire) { return f(); }
    let key = fact_owner(prog, def);
    if OWNER.with(|o| o.get()) == Some(key) && !DISCARD.with(Cell::get) { return f(); }
    let fresh = FRESH.lock().unwrap_or_else(|e| e.into_inner())
        .get(prog.def(key).krate as usize).copied().unwrap_or(false);
    if fresh { return with_owner(prog, key, f); }
    let _restore = Restore::enter(None);
    capture_import_uses(f).0
}

/// Whether this thread is inside a discarded nested typeck scope (a reused or unchecked crate).
pub(crate) fn discarding() -> bool { DISCARD.with(Cell::get) }

/// Records on the current owner, or counts a body-phase escape and leaves the caller its old sink.
pub fn record(f: impl FnOnce(&mut BodyFacts)) -> bool {
    if DISCARD.with(Cell::get) { return true; }
    if OWNER.with(|o| o.get().is_some()) {
        let _k = crate::zone_alloc::kept();
        BUFFER.with(|b| f(&mut b.borrow_mut()));
        true
    } else {
        if ACTIVE.load(Ordering::Acquire) { ESCAPED.fetch_add(1, Ordering::Relaxed); }
        false
    }
}

/// Empties the completed body phase in owner order so its facts can be inspected before publication.
pub fn take() -> Vec<(DefId, BodyFacts)> {
    let got = std::mem::take(&mut *FACTS.lock().unwrap_or_else(|e| e.into_inner()));
    let mut owners: Vec<_> = got.into_iter().collect();
    owners.sort_unstable_by_key(|(d, _)| *d);
    owners
}

/// Publishes completed facts before any crate-wide sink reader runs, preserving the supplied order.
pub fn publish(prog: &Program, facts: Vec<(DefId, BodyFacts)>) {
    for (_, f) in facts {
        crate::lint::merge_reported(f.reported);
        crate::lint::merge_fulfilled(f.fulfilled);
        for (holder, info) in f.refs { crate::lint_dead::merge_refs(holder, info); }
        crate::lint_imports::merge_method_traits(f.method_traits);
        prog.add_import_uses(&f.import_uses);
        crate::borrowck::merge_verdict_notes(f.fv_only, f.fv_records, f.relaxed_records);
    }
}

/// What this module holds of a run, as a fresh process has it; no run thread may still use it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&ACTIVE, AtomicBool::new(false));
    reset(&ITEMS, AtomicBool::new(false));
    reset(&REPLAYED_ITEMS, Mutex::new(Vec::new()));
    reset(&ANY_REPLAYED_ITEMS, AtomicBool::new(false));
    reset(&ITEM_USES, Mutex::new(Vec::new()));
    reset(&FACTS, Mutex::new(HashMap::default()));
    reset(&ESCAPED, AtomicUsize::new(0));
    reset(&FRESH, Mutex::new(Vec::new()));
    for n in &IN_BODY { n.store(0, Ordering::Relaxed); }
}
