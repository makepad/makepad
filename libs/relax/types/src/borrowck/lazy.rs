//! Gandalf, Relax's lazy borrow checker. Named by Kevin Boos: never early, nor late, but precisely when he means to.

use super::event::{admit, BorrowError, GandalfEvent, Origin, APP_CRATES_ONLY};
use crate::fxhash::{HashMap, HashSet};
use crate::program::{DefId, Program};
use crate::tcx::Tcx;
use crate::types::TyId;
use crate::CachePadded;
use std::collections::{BTreeSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, LazyLock};
use relax_session::sync::{Condvar, Mutex, MutexGuard};

pub static WITHHELD: AtomicU64 = AtomicU64::new(0);
pub fn reject_trap_allowed() -> bool { !APP_CRATES_ONLY }

static SUBS: Mutex<Vec<(u64, Sender<GandalfEvent>)>> = Mutex::new(Vec::new());
static NEXT_SUB: AtomicU64 = AtomicU64::new(1);
static SEQ: AtomicU64 = AtomicU64::new(1);
pub fn subscribe() -> (u64, Receiver<GandalfEvent>) {
    let _k = crate::zone_alloc::kept();
    let (tx, rx) = mpsc::channel();
    let id = NEXT_SUB.fetch_add(1, Ordering::Relaxed);
    SUBS.lock().unwrap_or_else(|e| e.into_inner()).push((id, tx));
    (id, rx)
}
pub fn unsubscribe(id: u64) { SUBS.lock().unwrap_or_else(|e| e.into_inner()).retain(|(i, _)| *i != id); }
fn publish(ev: &mut GandalfEvent) {
    // Subscribers can retain queued events after the compiler arena is destroyed.
    let _k = crate::zone_alloc::kept();
    let mut subs = SUBS.lock().unwrap_or_else(|e| e.into_inner());
    ev.seq = SEQ.fetch_add(1, Ordering::Relaxed);
    subs.retain(|(_, tx)| tx.send(ev.clone()).is_ok());
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FnVerdict { Clean, Errors(Vec<GandalfEvent>), Unchecked(String), Pending }
// rustc mir_borrowck is per LocalDefId, independent of codegen substitutions.
type ItemKey = (usize, DefId, u64);
// Group by owner so live edits invalidate only that definition. Striped by owner so parallel
// workers recording verdicts do not wait on one another; a stripe is locked after QUEUE (never
// before it), and at most one stripe at a time.
const VERDICT_SHARDS: usize = 16;
static VERDICTS: LazyLock<[CachePadded<Mutex<HashMap<DefId, Instances>>>; VERDICT_SHARDS]> = LazyLock::new(|| std::array::from_fn(|_| CachePadded::new(Mutex::new(HashMap::default()))));
/// The verdict stripe of `def`'s owner.
fn verdicts_of(def: DefId) -> MutexGuard<'static, HashMap<DefId, Instances>> {
    VERDICTS[(def.0 as usize) & (VERDICT_SHARDS - 1)].lock().unwrap_or_else(|e| e.into_inner())
}

/// An owner's verdicts by key. A check records one clean verdict for each body it checks and
/// keeps them to its end (a run in the same process checks none of those bodies again), so that
/// one is held in the owner's entry, without a table of its own.
enum Instances {
    None,
    /// one verdict, `Clean`, under this key
    Clean(ItemKey),
    Any(Box<HashMap<ItemKey, FnVerdict>>),
}

impl Instances {
    fn get(&self, key: &ItemKey) -> Option<&FnVerdict> {
        match self {
            Instances::None => None,
            Instances::Clean(k) => (k == key).then_some(&FnVerdict::Clean),
            Instances::Any(m) => m.get(key),
        }
    }
    /// The verdicts as a table, to change one of several.
    fn table(&mut self) -> &mut HashMap<ItemKey, FnVerdict> {
        if !matches!(self, Instances::Any(_)) {
            let mut m = HashMap::default();
            if let Instances::Clean(k) = *self { m.insert(k, FnVerdict::Clean); }
            *self = Instances::Any(Box::new(m));
        }
        let Instances::Any(m) = self else { unreachable!() };
        m
    }
    fn insert(&mut self, key: ItemKey, value: FnVerdict) {
        let alone = match self {
            Instances::None => true,
            Instances::Clean(k) => *k == key,
            Instances::Any(m) => m.keys().all(|k| *k == key),
        };
        if alone && value == FnVerdict::Clean { *self = Instances::Clean(key); } else { self.table().insert(key, value); }
    }
    fn remove(&mut self, key: &ItemKey) {
        match self {
            Instances::Clean(k) if k == key => *self = Instances::None,
            Instances::Any(m) => { m.remove(key); }
            _ => {}
        }
    }
    fn retain(&mut self, keep: impl Fn(&ItemKey) -> bool) {
        match self {
            Instances::Clean(k) if !keep(k) => *self = Instances::None,
            Instances::Any(m) => m.retain(|k, _| keep(k)),
            _ => {}
        }
    }
    /// Every verdict becomes `value`.
    fn set_all(&mut self, value: &FnVerdict) {
        match self {
            Instances::None => {}
            Instances::Clean(k) => { let k = *k; if *value != FnVerdict::Clean { self.table().insert(k, value.clone()); } }
            Instances::Any(m) => for old in m.values_mut() { *old = value.clone(); },
        }
    }
    fn keys(&self) -> Vec<ItemKey> {
        match self {
            Instances::None => Vec::new(),
            Instances::Clean(k) => vec![*k],
            Instances::Any(m) => m.keys().copied().collect(),
        }
    }
    fn len(&self) -> usize {
        match self { Instances::None => 0, Instances::Clean(_) => 1, Instances::Any(m) => m.len() }
    }
    fn is_empty(&self) -> bool { self.len() == 0 }
}
pub fn verdict(src: usize, def: DefId, _args: &[TyId], epoch: u64) -> FnVerdict {
    let queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    let epoch = queue.as_ref().map_or(epoch, |q| q.canon(src, epoch));
    if queue.as_ref().and_then(|q| q.epoch.get(&src)).is_some_and(|e| epoch < *e) {
        return FnVerdict::Unchecked("stale".into());
    }
    verdicts_of(def).get(&def).and_then(|instances| instances.get(&(src, def, epoch))).cloned()
        .unwrap_or_else(|| FnVerdict::Unchecked("not queued".into()))
}
/// Relaxed Rust D3: the run-time index checks of a clean verdict (the earlier and the later index
/// expression of each pair the checker accepted as disjoint without a proof), by verdict key. The JIT
/// lowers them into the verified code of the body (SPEC-V: until then the body is unverified).
static DISJOINT: LazyLock<Mutex<HashMap<ItemKey, Arc<Vec<(crate::mir::Span, crate::mir::Span)>>>>> = LazyLock::new(|| Mutex::new(HashMap::default()));
/// The run-time disjoint-index checks of `def`'s current verdict (None: none, or no verdict yet).
pub fn disjoint_checks(src: usize, def: DefId, epoch: u64) -> Option<Arc<Vec<(crate::mir::Span, crate::mir::Span)>>> {
    let epoch = QUEUE.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map_or(epoch, |q| q.canon(src, epoch));
    DISJOINT.lock().unwrap_or_else(|e| e.into_inner()).get(&(src, def, epoch)).cloned()
}
/// The run-time disjoint-index checks a verdict asks for.
fn runtime_disjoint(v: &super::Verdict) -> Vec<(crate::mir::Span, crate::mir::Span)> {
    v.relaxed_records.iter().filter_map(|r| match r {
        super::field_views::RelaxedRecord::Disjoint(d) if !d.proven => Some((d.first, d.second)),
        _ => None,
    }).collect()
}
/// Whether a completed check may be stored by body key (`StoredVerdict`): a body that needs run-time
/// disjoint-index checks is checked again in every run (the checks are not part of the stored verdict).
fn storable(result: &Result<Option<super::Verdict>, String>) -> Option<StoredVerdict> {
    match result {
        Ok(Some(v)) if v.errors.is_empty() && runtime_disjoint(v).is_empty() => Some(v.unchecked.first().or(v.unsupported.first()).map_or(StoredVerdict::Clean, |why| StoredVerdict::Unchecked(why.clone()))),
        Ok(Some(_)) => None,
        Ok(None) => Some(StoredVerdict::Unchecked("typeck".into())),
        _ => None,
    }
}

/// Counts the verdicts recorded: a consumer waiting on verdicts (SPEC-V: the JIT's unverified slots)
/// looks again only when it moved.
pub static RECORDED: AtomicU64 = AtomicU64::new(0);
/// The owners recorded since the last `take_recorded_owners`, once a consumer asked for them
/// (SPEC-V's sweep looks again only at the slots of these owners; None: nobody asked yet).
static RECORDED_OWNERS: Mutex<Option<Vec<DefId>>> = Mutex::new(None);
fn record(key: ItemKey, value: FnVerdict) {
    verdicts_of(key.1).entry(key.1).or_insert(Instances::None).insert(key, value);
    if let Some(owners) = RECORDED_OWNERS.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        crate::zone_alloc::kept_with(|| owners.push(key.1));
    }
    RECORDED.fetch_add(1, Ordering::Release);
}

/// The owners whose verdicts were recorded since the last call (None on the first call: from then on
/// they are logged). Taken before `RECORDED` is read, an owner recorded meanwhile is in the next take.
pub fn take_recorded_owners() -> Option<Vec<DefId>> {
    let mut owners = RECORDED_OWNERS.lock().unwrap_or_else(|e| e.into_inner());
    match owners.as_mut() {
        Some(v) => Some(std::mem::take(v)),
        None => {
            *owners = Some(Vec::new());
            None
        }
    }
}

pub fn report_checked(prog: &Program, src: usize, epoch: u64, def: DefId, args: &[TyId], errors: Vec<BorrowError>, origin: Origin) -> Vec<GandalfEvent> {
    let mut admitted = Vec::new();
    let mut all = Vec::new();
    VIOLATIONS.fetch_add(errors.len() as u64, Ordering::Relaxed);
    // a check names the crates it checks: it reports all of them. Only what runs on its own (a
    // run's background check, a live edit's gate) keeps to the application's crates.
    let asked = matches!(origin, Origin::Check | Origin::Serve | Origin::DeferredCheck);
    for error in errors {
        let allowed = asked || admit(prog, error.krate);
        let mut ev = GandalfEvent { seq: 0, origin, src, epoch, args: args.to_vec(), error };
        if allowed { publish(&mut ev); admitted.push(ev.clone()); }
        else { WITHHELD.fetch_add(1, Ordering::Relaxed); }
        all.push(ev);
    }
    record((src, def, epoch), if all.is_empty() { FnVerdict::Clean } else { FnVerdict::Errors(all) });
    admitted
}

/// RELAX_FRONT_TRACE=1: background checks that hold the front end's read lock over 200 ms
/// (a live patch's commit waits for them), with the phase they ended in.
fn front_trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RELAX_FRONT_TRACE").is_some())
}

/// What a live patch's epoch move ([`carry_epoch`]) does with an owner's verdicts and queued checks.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Carry {
    /// it reads what it read before (outside the edited crates and their dependents): kept
    Keep,
    /// its text is the edit's (changed, removed): dropped; the patch notes what it rebuilds again
    Drop,
    /// it can see the edit, and its text is unchanged: its verdicts go (an error's place may have
    /// moved), and a check of it that is queued, or ran when the patch came, stays queued: no one
    /// else queues it again (an unchanged fn does not compile again, and only the aot levels'
    /// discovery walks the program). `keyed`: the check stores its verdict under the key it was
    /// queued with (a body-only edit of another fn: the same text reads the same declarations);
    /// otherwise under none (an edit of a declaration it may read).
    Again { keyed: bool },
}

/// A live patch moved the program from collect epoch `from` to `to` without changing what
/// owners outside the edited crates and their dependents read: `to` becomes an alias of
/// `from`'s epoch for `src`, so the verdicts, seen marks and queued checks of the owners `owner`
/// keeps stay valid (they are not checked again); the other owners' entries and the discovery
/// pass are dropped (discovery runs again and queues those owners), except the queued checks of
/// owners it checks again ([`Carry::Again`]). Without the carry every live edit re-checked the
/// whole program in the background, and the patch's commit waited for whichever long check
/// (seconds) happened to hold the front end's read lock. Without the checks kept again, an edit
/// made before the background pass ended left the rest of its file's fns unchecked for the
/// session (an error in one went unreported) and checked at the next start (60 of a fixture's 95
/// fns, 11-19).
/// Call with the front end's write lock held (no check is running).
pub fn carry_epoch(src: usize, from: u64, to: u64, owner: &dyn Fn(DefId) -> Carry) {
    let mut guard = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(q) = guard.as_mut() else { return };
    let base = q.canon(src, from);
    // entries older than `from` (or none at all): the next advance drops them as before
    if q.epoch.get(&src) != Some(&base) { return; }
    q.alias.insert((src, to), base);
    // every queued, seen or checked key of an owner has a verdict entry (Pending at least), so
    // the dropped keys are found from the verdicts of the dropped owners: no pass over the
    // queue or the seen set (they hold the whole program). The map is the process's: another
    // checker's entries (the macro world's front) carry DefIds of its own program, which may
    // lie past this program's defs, so `owner` is asked only about owners with a key of `src`.
    let mut moved: Vec<(DefId, Carry)> = Vec::new();
    for shard in VERDICTS.iter() {
        moved.extend(shard.lock().unwrap_or_else(|e| e.into_inner()).iter().filter_map(|(&d, instances)| {
            if !instances.keys().into_iter().any(|k| k.0 == src) { return None; }
            let how = if d == crate::program::NO_DEF { Carry::Drop } else { owner(d) };
            (how != Carry::Keep).then_some((d, how))
        }));
    }
    let mut gone: Vec<ItemKey> = vec![(src, crate::program::NO_DEF, base)];
    for (d, how) in moved {
        let mut verdicts = verdicts_of(d);
        let Some(instances) = verdicts.get_mut(&d) else { continue };
        let keys: Vec<ItemKey> = instances.keys().into_iter().filter(|k| k.0 == src).collect();
        for k in keys {
            // (a Pending entry is a queued check, or the one a writer preempted: the worker queues
            // that one again after this, [`still_wanted`])
            if let (Carry::Again { keyed }, Some(FnVerdict::Pending)) = (how, instances.get(&k)) {
                if !keyed {
                    match q.rank_of.get(&k).and_then(|at| q.items.get_mut(at)) {
                        Some(item) => item.cache_key = None,
                        None => { UNKEYED.lock().unwrap_or_else(|e| e.into_inner()).insert(k); }
                    }
                }
                continue;
            }
            instances.remove(&k);
            gone.push(k);
        }
        if instances.is_empty() { verdicts.remove(&d); }
    }
    {
        let mut d = DISJOINT.lock().unwrap_or_else(|e| e.into_inner());
        for k in &gone { d.remove(k); }
    }
    let gone_defs: Vec<DefId> = gone.iter().map(|k| k.1).collect();
    for k in gone {
        q.seen.remove(&k);
        if let Some(at) = q.rank_of.remove(&k) {
            q.order.remove(&at);
            q.items.remove(&at);
            STALE.fetch_add(1, Ordering::Relaxed);
        }
    }
    q.pending_ranks.retain(|k, _| k.0 != src || owner(k.1) != Carry::Drop);
    q.pending_order.retain(|k| k.0 != src || owner(k.1) != Carry::Drop);
    // the dropped owners a waiting patch group wants: checked again at the carried epoch
    if q.requeue_wanted(src, base, Some(&gone_defs)) > 0 { wake(); }
}

/// The preempted checks [`carry_epoch`] kept over an edit of a declaration their owner may read
/// ([`Carry::Again`] unkeyed): out of the queue then (the worker queues them again), their items
/// lose their keys there ([`still_wanted`]).
static UNKEYED: LazyLock<Mutex<HashSet<ItemKey>>> = LazyLock::new(|| Mutex::new(HashSet::default()));

/// Whether a check a front-end writer preempted is still wanted after that writer: its owner's
/// verdict entry is still Pending (a live patch's carry dropped the owner, [`Carry::Drop`]: the
/// patch notes what it rebuilds again, with its new body's key). Its item stores under no key
/// when the carry said so.
fn still_wanted(item: &mut Item) -> bool {
    let pending = matches!(verdicts_of(item.key.1).get(&item.key.1).and_then(|i| i.get(&item.key)), Some(FnVerdict::Pending));
    if UNKEYED.lock().unwrap_or_else(|e| e.into_inner()).remove(&item.key) { item.cache_key = None; }
    pending
}

/// The program behind `src` was rebuilt unchanged (the settle rebuild: a restored program and
/// type context, identical to the running ones) and moved from collect epoch `from` to `to`:
/// every verdict, queued check and the discovery pass stay as they are. Front-end write lock
/// held (no check is running).
pub fn carry_whole(src: usize, from: u64, to: u64) {
    let mut guard = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(q) = guard.as_mut() else { return };
    let base = q.canon(src, from);
    if from == to || q.epoch.get(&src) != Some(&base) { return; }
    q.alias.insert((src, to), base);
}

/// A source of the program / type context for the worker (the unit's shared front end).
pub trait FrontSource: Send + Sync {
    /// Whether the runner admits background checking (its startup is over). Before that the
    /// worker checks a live edit's owners only.
    fn started(&self) -> bool { true }
    /// Runs `f` with the program and type context if the unit is alive (under the front
    /// end's read lock); None when it is gone or not checkable right now.
    fn with_front(&self, f: &mut dyn FnMut(&Program, &Tcx, &crate::tcx::EvalCx<'_>)) -> bool;
    /// ns since the last compile started or ended (the quiet gate)
    fn quiet_ns(&self) -> u64;
    /// The unit still exists (a retired unit's queued fns are dropped, not retried)
    fn alive(&self) -> bool {
        true
    }
    fn lower_priority(&self);
    /// Stable identity shared by handles to the same frontend.
    fn identity(&self) -> usize;
    /// Driver-owned persistent verdict for item `def`'s identity body: its persistent key
    /// (None: not storable) and the verdict an earlier run stored under it. Called under
    /// with_front; implementations must not acquire the compiler's unit lock.
    fn owner_verdict(&self, _prog: &Program, _def: DefId, _epoch: u64) -> (Option<u128>, Option<StoredVerdict>) {
        (None, None)
    }
}


/// A completed verdict the driver persists by body key (sources, dependencies, compiler build,
/// BORROWCK_VERSION), so an unchanged body is never checked again: Clean, or Unchecked -- the
/// check completed but could not certify the body (its identity body has type errors, or a
/// trait property stays unresolved). Both are deterministic for one build and source; errors
/// and checker failures are never stored (they are reported again). Failed is a crate's (the
/// background type check's, by crate check key): its bodies' type errors, a registry crate's
/// Relax gaps, so a warm run does not check that crate again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StoredVerdict { Clean, Unchecked(String), Failed(Vec<String>) }
impl StoredVerdict {
    fn reuse(self, key: ItemKey) {
        match self {
            StoredVerdict::Clean => { record(key, FnVerdict::Clean); CACHED_CLEAN.fetch_add(1, Ordering::Relaxed); }
            StoredVerdict::Unchecked(why) => { record(key, FnVerdict::Unchecked(why)); CACHED_UNCHECKED.fetch_add(1, Ordering::Relaxed); }
            // (a crate's verdict, under no body's key)
            StoredVerdict::Failed(_) => {}
        }
    }
}

struct Item { key: ItemKey, args: Option<Vec<TyId>>, cache_key: Option<u128>, src: Arc<dyn FrontSource>, discovery: usize }
#[derive(Default)]
struct Queue {
    order: BTreeSet<(u32, u64)>, items: HashMap<(u32, u64), Item>,
    rank_of: HashMap<ItemKey, (u32, u64)>, seen: HashMap<ItemKey, ()>,
    pending_ranks: HashMap<(usize, DefId), u32>,
    pending_order: VecDeque<(usize, DefId)>,
    epoch: HashMap<usize, u64>, seq: u64,
    /// (src, epoch) -> the earlier epoch it stands for (carry_epoch): keys hold that one
    alias: HashMap<(usize, u64), u64>,
    /// The checks live patch groups wait for (`want`), by (src, owner): queued again in the step
    /// that drops them (`advance`, `carry_epoch`) until every group that wants one is settled.
    wanted: HashMap<(usize, DefId), Wanted>,
    /// The checks the workers took from the queue and have not finished: a worker never takes a
    /// key another one checks (a check queued again meanwhile waits for it).
    in_flight: HashSet<ItemKey>,
}
struct Wanted { src: Arc<dyn FrontSource>, args: Vec<TyId>, groups: Vec<u32> }
/// A live edit's checks: the person waits for its verdict. Ahead of hot code's: those are
/// promoted keeping their place among the startup's checks, so a first edit after a cold start,
/// at rank 0 with them, waited 9 s behind 362 promoted after it (an app, 11-04).
pub const RANK_EDIT: u32 = 0;
/// A body no earlier run of the program checked clean, after a start or a restart in place (the
/// driver's seen-bodies index): the one the person just edited. Ahead of hot code's and the
/// startup's checks, run while compiles go on: after a Relax update every body misses the
/// verdict cache, and an edited per-frame body's error waited 228 s behind the startup's
/// thousands (W14431, 11-19).
pub const RANK_EDITED: u32 = 1;
/// Hot code waiting for its verdict (SPEC-V twins and callers).
pub const RANK_HOT: u32 = 2;
pub const RANK_DEFAULT: u32 = 1 << 31;
const RANK_DISCOVER: u32 = u32::MAX - 1;
const RANK_OWNER: u32 = u32::MAX;
pub struct NoteFn {
    pub def: DefId, pub args: Vec<TyId>, pub cache_key: Option<u128>, pub epoch: u64,
    pub rank: Option<u32>, pub cached: Option<StoredVerdict>,
}
impl Queue {
    /// The epoch `src`'s keys use for collect epoch `epoch`.
    fn canon(&self, src: usize, epoch: u64) -> u64 { self.alias.get(&(src, epoch)).copied().unwrap_or(epoch) }
    fn insert(&mut self, item: Item, rank: u32) {
        // a live edit's check: the background check running now gives way (worker)
        if rank == RANK_EDIT { crate::preempt::set_urgent(true); }
        let at = (rank, self.seq); self.seq += 1;
        self.rank_of.insert(item.key.clone(), at);
        self.order.insert(at); self.items.insert(at, item);
    }
    /// The first queued check no worker is running now; it is in flight from now on.
    fn pop(&mut self) -> Option<(u32, Item)> {
        let at = if self.in_flight.is_empty() { *self.order.first()? } else {
            *self.order.iter().find(|at| !self.in_flight.contains(&self.items[*at].key))?
        };
        self.order.remove(&at);
        let item = self.items.remove(&at).unwrap();
        self.rank_of.remove(&item.key);
        self.in_flight.insert(item.key);
        Some((at.0, item))
    }
    /// Queue the wanted checks of `src` at `epoch` again (of `defs` only, when given): the step
    /// that dropped them asks for them, as no running code may (a static's initializer runs once).
    fn requeue_wanted(&mut self, src: usize, epoch: u64, defs: Option<&[DefId]>) -> usize {
        let again: Vec<(DefId, Arc<dyn FrontSource>, Vec<TyId>)> = self.wanted.iter()
            .filter(|(k, _)| k.0 == src && defs.is_none_or(|d| d.contains(&k.1)) && !self.rank_of.contains_key(&(src, k.1, epoch)))
            .map(|(k, w)| (k.1, w.src.clone(), w.args.clone())).collect();
        let n = again.len();
        for (def, item_src, args) in again {
            let key = (src, def, epoch);
            if specv_trace() { eprintln!("gandalf: the check of {def:?} a live patch waits for is queued again at epoch {epoch}"); }
            self.seen.insert(key, ());
            record(key, FnVerdict::Pending);
            self.insert(Item { key, args: Some(args), cache_key: None, src: item_src, discovery: 0 }, RANK_EDIT);
        }
        n
    }
    fn advance(&mut self, src: usize, epoch: u64) -> bool {
        let previous = self.epoch.get(&src).copied();
        if previous.is_some_and(|e| e > epoch) { return false; }
        if previous == Some(epoch) { return true; }
        self.epoch.insert(src, epoch);
        let stale: Vec<_> = self.rank_of.iter().filter(|(k, _)| k.0 == src && k.2 < epoch).map(|(k, at)| (k.clone(), *at)).collect();
        STALE.fetch_add(stale.len() as u64, Ordering::Relaxed);
        for (key, at) in stale { self.rank_of.remove(&key); self.order.remove(&at); self.items.remove(&at); }
        self.seen.retain(|k, _| k.0 != src || k.2 >= epoch);
        self.alias.retain(|k, base| k.0 != src || *base >= epoch);
        self.pending_ranks.retain(|k, _| k.0 != src);
        self.pending_order.retain(|k| k.0 != src);
        for shard in VERDICTS.iter() {
            shard.lock().unwrap_or_else(|e| e.into_inner()).retain(|_, instances| {
                instances.retain(|k| k.0 != src || k.2 >= epoch);
                !instances.is_empty()
            });
        }
        self.requeue_wanted(src, epoch, None);
        true
    }
}

/// A live patch group (`group`) runs `def`'s code unverified and waits for its verdict: an epoch
/// move or an edit's carry that drops the check queues it again in the same step, until `unwant`.
pub fn want(src: &Arc<dyn FrontSource>, def: DefId, args: Vec<TyId>, group: u32) {
    let mut guard = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    let q = guard.get_or_insert_with(Queue::default);
    let w = q.wanted.entry((src.identity(), def)).or_insert_with(|| Wanted { src: src.clone(), args: Vec::new(), groups: Vec::new() });
    w.args = args;
    if !w.groups.contains(&group) { w.groups.push(group); }
}
/// Patch group `group` of `src` is settled (verified or reverted): its checks are not wanted again.
pub fn unwant(src: usize, group: u32) {
    let mut guard = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(q) = guard.as_mut() else { return };
    q.wanted.retain(|k, w| {
        if k.0 == src { w.groups.retain(|g| *g != group); }
        !w.groups.is_empty()
    });
}
pub fn set_ranks(src: usize, epoch: u64, ranks: &[(DefId, Vec<TyId>, u32)]) {
    let mut guard = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    let q = guard.get_or_insert_with(Queue::default);
    let epoch = q.canon(src, epoch);
    if !q.advance(src, epoch) { return; }
    let trace = specv_trace();
    for (def, _, rank) in ranks {
        let key = (src, *def, epoch);
        if trace {
            let state = if q.rank_of.contains_key(&key) { "queued" } else if q.seen.contains_key(&key) { "seen" } else { "not queued" };
            let v = verdicts_of(*def).get(def).map(|m| m.len()).unwrap_or(0);
            eprintln!("gandalf: rank {} for {:?} epoch {}: {} ({} verdict entries, {} items queued)", rank, def, epoch, state, v, q.order.len());
        }
        if let Some(at) = q.rank_of.remove(&key) {
            q.order.remove(&at);
            let item = q.items.remove(&at).unwrap();
            let next = ((*rank).min(at.0), at.1);
            if next.0 == RANK_EDIT { crate::preempt::set_urgent(true); }
            q.order.insert(next); q.items.insert(next, item); q.rank_of.insert(key, next);
        } else if !q.seen.contains_key(&key) {
            let key = (src, *def);
            if !q.pending_ranks.contains_key(&key) { q.pending_order.push_back(key.clone()); }
            q.pending_ranks.entry(key).and_modify(|r| *r = (*r).min(*rank)).or_insert(*rank);
            while q.pending_ranks.len() > 65_536 {
                if let Some(key) = q.pending_order.pop_front() { q.pending_ranks.remove(&key); }
            }
        }
    }
    // (every worker: hot code waits for these verdicts, and pacing workers look at the ranks again)
    WAKE.notify_all();
}
static VERDICT_KEYS: Mutex<Vec<(u128, StoredVerdict)>> = Mutex::new(Vec::new());
/// `VERDICT_KEYS.len()`, kept under its lock, so the run monitor sees queued verdicts lock-free.
static VERDICT_KEYS_PENDING: AtomicUsize = AtomicUsize::new(0);
/// Verdict keys pushed in this run (monotonic): the run monitor's activity.
static VERDICT_KEYS_GEN: AtomicU64 = AtomicU64::new(0);
/// fns whose clean verdict came from the disk cache this run
pub static CACHED_CLEAN: AtomicU64 = AtomicU64::new(0);
/// fns whose stored Unchecked verdict was reused this run (not checked again)
pub static CACHED_UNCHECKED: AtomicU64 = AtomicU64::new(0);

/// A verdict found outside the lazy checker (the coherence check) for the run to write to the cache.
pub fn push_verdict_key(key: u128, v: StoredVerdict) {
    extend_verdict_keys(std::iter::once((key, v)));
}

/// Queues verdict keys, keeping `VERDICT_KEYS_PENDING` and `VERDICT_KEYS_GEN` under the lock.
fn extend_verdict_keys(keys: impl IntoIterator<Item = (u128, StoredVerdict)>) {
    let mut g = VERDICT_KEYS.lock().unwrap_or_else(|e| e.into_inner());
    let before = g.len();
    g.extend(keys);
    let added = g.len() - before;
    if added == 0 { return; }
    VERDICT_KEYS_PENDING.store(g.len(), Ordering::Release);
    VERDICT_KEYS_GEN.fetch_add(added as u64, Ordering::Release);
}

/// Storable verdicts' cache keys found since the last call (the run writes them to the cache).
pub fn take_verdict_keys() -> Vec<(u128, StoredVerdict)> {
    let mut g = VERDICT_KEYS.lock().unwrap_or_else(|e| e.into_inner());
    let out = std::mem::take(&mut *g);
    VERDICT_KEYS_PENDING.store(0, Ordering::Release);
    out
}

/// Number of queued verdict keys awaiting a disk cache write.
pub fn pending_verdict_keys() -> usize {
    VERDICT_KEYS_PENDING.load(Ordering::Acquire)
}

/// Monotonic count of verdict keys pushed in this run (for monitor activity tracking).
pub fn verdict_keys_gen() -> u64 {
    VERDICT_KEYS_GEN.load(Ordering::Acquire)
}

static QUEUE: Mutex<Option<Queue>> = Mutex::new(None);

/// The front source that now stands for an identity whose earlier source died (`rehome`).
static REHOMED: Mutex<Vec<(usize, Arc<dyn FrontSource>)>> = Mutex::new(Vec::new());

/// The front end behind identity `src.identity()` was replaced by `src` (a settle rebuild: the
/// same program, the same definitions and verdict keys, a new program value). Every queued
/// check of that identity reads it from now on, and so does a check the worker holds already
/// (it finds its old source dead): the old front state is no longer kept alive by the queue,
/// and is never read after the replace. Call with the front end's write lock held. Returns the
/// queued checks moved.
pub fn rehome(src: &Arc<dyn FrontSource>) -> usize {
    let id = src.identity();
    {
        let mut r = REHOMED.lock().unwrap_or_else(|e| e.into_inner());
        r.retain(|x| x.0 != id);
        r.push((id, src.clone()));
    }
    let mut guard = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    let mut n = 0;
    if let Some(q) = guard.as_mut() {
        for item in q.items.values_mut() {
            if item.key.0 == id {
                item.src = src.clone();
                n += 1;
            }
        }
    }
    n
}

/// The live source standing for a dead one's identity, if it was rehomed.
fn rehomed(dead: &Arc<dyn FrontSource>) -> Option<Arc<dyn FrontSource>> {
    let id = dead.identity();
    REHOMED.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|x| x.0 == id && x.1.alive()).map(|x| x.1.clone())
}

static WAKE: Condvar = Condvar::new();
static STARTED: AtomicBool = AtomicBool::new(false);
static STOP: AtomicBool = AtomicBool::new(false);
/// The workers started (worker 0 by the first check asked for, the others as the queue grows).
static WORKERS_SPAWNED: AtomicUsize = AtomicUsize::new(0);
/// The workers waiting on WAKE for work (counted before their wait and after it, under QUEUE).
static WORKERS_PARKED: AtomicUsize = AtomicUsize::new(0);
/// The workers running a check they took from the queue (counted under QUEUE: at the take and at
/// the check's end, [`Active`]).
static WORKERS_ACTIVE: AtomicUsize = AtomicUsize::new(0);
/// How many workers may run (0: not decided yet, [`worker_target`]).
static WORKER_TARGET: AtomicUsize = AtomicUsize::new(0);
/// Workers beyond the first start once more checks than this are queued.
const SPAWN_DEPTH: usize = 16;

/// RELAX_GANDALF_WORKERS can reduce parallelism within the body check budget.
fn worker_target() -> usize {
    let n = WORKER_TARGET.load(Ordering::Relaxed);
    if n != 0 { return n; }
    let limit = crate::unit_cache::check_workers();
    let n = std::env::var("RELAX_GANDALF_WORKERS").ok().and_then(|v| v.parse::<usize>().ok())
        .map_or(limit, |n| n.clamp(1, limit));
    match WORKER_TARGET.compare_exchange(0, n, Ordering::Relaxed, Ordering::Relaxed) {
        Ok(_) => n,
        Err(limit) => limit,
    }
}
/// Wakes the workers for queued work: every one once there are several (a single wake may reach a
/// worker pacing for another reason, which goes back to its wait).
fn wake() {
    if WORKERS_SPAWNED.load(Ordering::Relaxed) > 1 { WAKE.notify_all(); } else { WAKE.notify_one(); }
}

fn stopping() -> bool { STOP.load(Ordering::SeqCst) || crate::preempt::is_stopped() }
/// The worker paces itself (`ms`) on WAKE, not in a sleep: a check queued at rank `rank` or
/// ahead ends the wait at once. A plain sleep missed the wake of a live edit's check, which then
/// waited out the rest of it at the front of the queue (an app early in a session: up to 500 ms
/// behind the compile-quiet pacing, verdicts 110-450 ms late, 11-04).
fn pace(ms: u64, rank: u32) {
    let guard = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    let _ = WAKE.wait_timeout_while(guard, std::time::Duration::from_millis(ms), |q| {
        !stopping() && !q.as_ref().and_then(|q| q.order.first()).is_some_and(|a| a.0 <= rank)
    });
}
pub static CHECKED: AtomicU64 = AtomicU64::new(0);
/// checks that failed inside the checker (a panic): those fns are NOT checked
pub static PANICS: AtomicU64 = AtomicU64::new(0);
/// queued before the program was collected again (DefIds / types renumbered): dropped
pub static STALE: AtomicU64 = AtomicU64::new(0);
/// the first few panicking fns (path: message), for the run summary
pub static PANIC_NOTES: Mutex<Vec<String>> = Mutex::new(Vec::new());
pub static CHECK_NS: AtomicU64 = AtomicU64::new(0);
/// checks a front-end writer (a live patch) preempted; each was queued again
pub static PREEMPTED: AtomicU64 = AtomicU64::new(0);
pub static VIOLATIONS: AtomicU64 = AtomicU64::new(0);
static IDLE_REPORTED: AtomicBool = AtomicBool::new(false);

/// The quiet gate of O3: ns without compile activity before background checks start (a short
/// window: the UI's waits and a front-end writer have gates of their own).
const QUIET_NS: u64 = 25_000_000;
/// Definitions discovery looks at per item (it yields the front read lock between items).
const DISCOVERY_BATCH: usize = 4096;
/// Owners discovery queues per front read at most (fewer once a front-end writer waits: then one).
const DISCOVERY_ENQUEUE_CHUNK: usize = 64;

/// Background mode: RELAX_GANDALF=0 turns it off (default on when the checker is on).
pub fn gandalf_enabled(options: &crate::options::Options) -> bool {
    !DISABLED.load(Ordering::Relaxed) && (super::enabled(options) && options.gandalf)
}

static DISABLED: AtomicBool = AtomicBool::new(false);

/// `makepad check` checks synchronously: no background worker.
pub fn disable_gandalf() {
    DISABLED.store(true, Ordering::Relaxed);
}


pub fn note_compiled(options: &crate::options::Options, src: &Arc<dyn FrontSource>, n: NoteFn) {
    enqueue(options, src, None, [n]);
}

/// One link turn, with the cache lookups complete before taking QUEUE.
pub fn note_compiled_batch(options: &crate::options::Options, src: &Arc<dyn FrontSource>, discover: bool, notes: Vec<NoteFn>) {
    let Some(first) = notes.first() else { return };
    enqueue(options, src, discover.then_some(first.epoch), notes);
}

fn enqueue(options: &crate::options::Options, src: &Arc<dyn FrontSource>, discovery: Option<u64>, notes: impl IntoIterator<Item = NoteFn>) {
    if !gandalf_enabled(options) { return; }
    // (every way out below wakes the worker: the epoch move may have queued wanted checks again,
    // and a worker waiting on an empty queue waits until it is woken; only a check queued here
    // starts it)
    let queued = {
        let mut guard = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
        let q = guard.get_or_insert_with(Queue::default);
        let id = src.identity();
        let mut queued = false;
        if let Some(epoch) = discovery {
            let epoch = q.canon(id, epoch);
            if q.advance(id, epoch) {
                queued = enqueue_locked(q, src, crate::program::NO_DEF, None, None, epoch, None, None);
            }
        }
        for n in notes {
            let epoch = q.canon(id, n.epoch);
            if q.advance(id, epoch) {
                queued |= enqueue_locked(q, src, n.def, Some(n.args), n.cache_key, epoch, n.rank, n.cached);
            }
        }
        queued
    };
    if queued { start_worker(src, options.verbose); } else { wake(); }
}
/// `enqueue` under QUEUE, at `src`'s current (canonical) `epoch`: whether a check was queued.
fn enqueue_locked(q: &mut Queue, src: &Arc<dyn FrontSource>, def: DefId, args: Option<Vec<TyId>>, cache_key: Option<u128>, epoch: u64, rank: Option<u32>, cached: Option<StoredVerdict>) -> bool {
    let key = (src.identity(), def, epoch);
    if q.seen.contains_key(&key) {
        // a verdict an earlier run stored for this body settles a check that is only queued
        // (discovery queues every owner at the start): the queued check goes, and the body is
        // verified now instead of being lowered as unverified code until the checker reaches it
        if let Some(v) = cached.clone() {
            if matches!(verdicts_of(def).get(&def).and_then(|i| i.get(&key)), Some(FnVerdict::Pending) | None) {
                if let Some(at) = q.rank_of.remove(&key) {
                    q.order.remove(&at);
                    q.items.remove(&at);
                }
                v.reuse(key);
                return false;
            }
        }
        // Discovery may have queued this owner first. A compiled instance
        // promotes that same check instead of adding an instance check.
        if args.is_some() {
            if let Some(at) = q.rank_of.remove(&key) {
                let requested = rank.or_else(|| q.pending_ranks.get(&(key.0, def)).copied()).unwrap_or(RANK_DEFAULT);
                q.order.remove(&at);
                let item = q.items.remove(&at).unwrap();
                let next = (at.0.min(requested), at.1);
                q.order.insert(next); q.items.insert(next, item); q.rank_of.insert(key, next);
            }
        }
        return false;
    }
    q.seen.insert(key, ());
    if let Some(v) = cached {
        v.reuse(key);
        return false;
    }
    let k = (key.0, def);
    let pending = q.pending_ranks.remove(&k);
    if pending.is_some() { q.pending_order.retain(|x| *x != k); }
    let rank = if def == crate::program::NO_DEF { RANK_DISCOVER } else if args.is_none() { RANK_OWNER } else { rank.or(pending).unwrap_or(RANK_DEFAULT) };
    record(key, FnVerdict::Pending);
    q.insert(Item { key, args, cache_key, src: src.clone(), discovery: 0 }, rank);
    true
}
/// The first worker runs (started by the first check asked for) and the workers look at the queue again.
fn start_worker(src: &Arc<dyn FrontSource>, verbose: bool) {
    if !STARTED.swap(true, Ordering::SeqCst) {
        WORKERS_SPAWNED.store(1, Ordering::SeqCst);
        spawn_worker(src, verbose, 0);
    }
    wake();
}
fn spawn_worker(src: &Arc<dyn FrontSource>, verbose: bool, id: usize) {
    let s = src.clone();
    let _k = crate::zone_alloc::kept();
    // (the first keeps the name the tools know the checker by)
    let name = if id == 0 { "gandalf".to_string() } else { format!("gandalf-{id}") };
    if let Err(e) = crate::run_threads::spawn(&name, move || { let _z = crate::zone_alloc::compiler_thread(); worker(s, verbose, id) }) {
        // Stop growth before releasing the count so a concurrent spawn cannot reuse a live ID.
        if id > 0 { WORKER_TARGET.fetch_min(id, Ordering::Relaxed); }
        WORKERS_SPAWNED.fetch_sub(1, Ordering::SeqCst);
        if id == 0 {
            // A settle may have registered between marking the first worker and spawning it.
            let _q = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
            STARTED.store(false, Ordering::SeqCst);
            settle_finished_check();
        }
        eprintln!("gandalf: could not start {name} ({e})");
    }
}
/// More workers once `depth` checks are queued beyond what one keeps up with, up to `worker_target`;
/// never while the UI waits (a cold start's first frame keeps the cores).
fn maybe_spawn_workers(src: &Arc<dyn FrontSource>, verbose: bool, depth: usize) {
    if depth <= SPAWN_DEPTH || crate::preempt::ui_waits() || stopping() { return; }
    loop {
        let n = WORKERS_SPAWNED.load(Ordering::SeqCst);
        if n == 0 || n > depth || n >= worker_target() { return; }
        if WORKERS_SPAWNED.compare_exchange(n, n + 1, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
            // A failed lower-numbered spawn can have returned this count while a
            // higher-numbered worker still owns the ID we read before reserving.
            if n >= WORKER_TARGET.load(Ordering::Relaxed) {
                WORKERS_SPAWNED.fetch_sub(1, Ordering::SeqCst);
                return;
            }
            spawn_worker(src, verbose, n);
        }
    }
}
/// A live patch group (`group`) waits for `def`'s verdict: the watcher's settle asks for it (once per
/// owner and epoch). It is wanted for the group from now on, and queued at the edit's rank unless a
/// check of it is queued there, runs, or has its verdict. The install of the group's code asks for
/// these checks; a request that went nowhere left the group waiting for good with the checker idle
/// (an app, 11-17: the install of an unverified-mode twin queued nothing for its base, which had no
/// code of its own). Returns what the checker had when no check was under way (None: one was, or
/// its verdict is in), for the group's `unverified_why` and the log.
pub fn ask(options: &crate::options::Options, src: &Arc<dyn FrontSource>, def: DefId, args: Vec<TyId>, epoch: u64, group: u32) -> Option<String> {
    if !gandalf_enabled(options) { return None; }
    let id = src.identity();
    // (every way out wakes the worker: the epoch move below may have queued wanted checks again)
    let found = 'locked: {
        let mut guard = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
        let q = guard.get_or_insert_with(Queue::default);
        let w = q.wanted.entry((id, def)).or_insert_with(|| Wanted { src: src.clone(), args: Vec::new(), groups: Vec::new() });
        w.args = args.clone();
        if !w.groups.contains(&group) { w.groups.push(group); }
        let epoch = q.canon(id, epoch);
        let was = q.epoch.get(&id).copied();
        if !q.advance(id, epoch) {
            break 'locked Some(format!("the checker is at epoch {}, past the program's {epoch}", was.unwrap_or(0)));
        }
        // (an epoch move nothing had told the checker of: the wanted checks are queued again)
        let behind = was.filter(|&e| e < epoch).map(|e| format!("the checker was at epoch {e}, behind the program's {epoch}"));
        let key = (id, def, epoch);
        if let Some(at) = q.rank_of.get(&key).copied() {
            if at.0 <= RANK_EDIT { break 'locked behind; }
            // behind the background's checks (they wait for the compiles to go quiet)
            q.order.remove(&at);
            let item = q.items.remove(&at).unwrap();
            let next = (RANK_EDIT, at.1);
            q.order.insert(next); q.items.insert(next, item); q.rank_of.insert(key, next);
            crate::preempt::set_urgent(true);
            Some(format!("queued at rank {}, behind the background's checks: moved to the edit's rank", at.0))
        } else {
            let had = verdicts_of(def).get(&def).and_then(|i| i.get(&key)).cloned();
            let running = q.in_flight.contains(&key) || RUNNING.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|r| r.2 == def);
            let why = match had {
                Some(FnVerdict::Pending) if running => break 'locked behind,
                Some(FnVerdict::Pending) => "pending with no check queued or running".to_string(),
                Some(FnVerdict::Unchecked(why)) if matches!(why.as_str(), "stale" | "not queued" | "changed") => why,
                Some(_) => break 'locked behind,
                None => "not queued".to_string(),
            };
            q.seen.insert(key, ());
            record(key, FnVerdict::Pending);
            q.insert(Item { key, args: Some(args), cache_key: None, src: src.clone(), discovery: 0 }, RANK_EDIT);
            Some(format!("{why}: queued at the edit's rank"))
        }
    };
    start_worker(src, options.verbose);
    found
}
/// (trace) Where `def`'s check stands: its rank and the checks queued ahead of it; None: not queued.
/// What each worker checks now: (worker, rank, definition (NO_DEF: discovery), since wall ns).
static RUNNING: Mutex<Vec<(usize, u32, DefId, u64)>> = Mutex::new(Vec::new());
/// The most urgent check the workers run now, the longest running of its rank (a verdict wait's
/// trace names what it waits behind).
pub fn running() -> Option<(u32, DefId, u64)> {
    RUNNING.lock().unwrap_or_else(|e| e.into_inner()).iter().min_by_key(|r| (r.1, r.3)).map(|r| (r.1, r.2, r.3))
}
pub fn queue_place(src: usize, def: DefId, epoch: u64) -> Option<(u32, usize)> {
    let guard = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    let q = guard.as_ref()?;
    let at = *q.rank_of.get(&(src, def, q.canon(src, epoch)))?;
    Some((at.0, q.order.range(..at).count()))
}
/// Checks queued (0 also before the worker started); the aot levels' completion line reads it.
pub fn queued() -> usize {
    QUEUE.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map_or(0, |q| q.order.len())
}

/// Whether every worker waits for work with none queued: no check runs, nor is one about to. (A
/// check taken from the queue counts as active from its take to its end.) Read under QUEUE, under
/// which the workers count their waits and takes.
pub fn worker_parked() -> bool {
    let guard = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    let spawned = WORKERS_SPAWNED.load(Ordering::SeqCst);
    spawned > 0 && WORKERS_PARKED.load(Ordering::SeqCst) == spawned && WORKERS_ACTIVE.load(Ordering::SeqCst) == 0
        && guard.as_ref().is_none_or(|q| q.order.is_empty() && q.in_flight.is_empty())
}

/// Bodies checked so far this run.
pub fn checked() -> u64 {
    CHECKED.load(Ordering::Relaxed)
}

pub fn note_program(options: &crate::options::Options, src: &Arc<dyn FrontSource>, epoch: u64) {
    enqueue(options, src, Some(epoch), []);
}

/// The run summary line (and the checker's internal failures, if any).
pub fn print_summary(options: &crate::options::Options) {
    let checked = CHECKED.load(Ordering::Relaxed);
    let cached = CACHED_CLEAN.load(Ordering::Relaxed);
    let cached_unchecked = CACHED_UNCHECKED.load(Ordering::Relaxed);
    let panics = PANICS.load(Ordering::Relaxed);
    let stale = STALE.load(Ordering::Relaxed);
    if checked + cached + panics + stale == 0 || (!options.verbose && panics == 0) {
        return;
    }
    let mut s = format!(
        "gandalf: {} fns checked ({} violations, cpu {:.1} ms), {} clean from the cache",
        checked,
        VIOLATIONS.load(Ordering::Relaxed),
        CHECK_NS.load(Ordering::Relaxed) as f64 / 1e6,
        cached
    );
    if cached_unchecked > 0 {
        s.push_str(&format!(", {} unchecked from the cache", cached_unchecked));
    }
    let preempted = PREEMPTED.load(Ordering::Relaxed);
    if preempted > 0 {
        s.push_str(&format!(", {} preempted by live patches or a waiting UI (queued again)", preempted));
    }
    if stale > 0 {
        s.push_str(&format!(", {} dropped (queued before the program was collected again, or by a retired unit)", stale));
    }
    if panics > 0 {
        s.push_str(&format!(", {} NOT CHECKED: the checker failed on them (Relax bug, please report)", panics));
    }
    eprintln!("{}", s);
    for n in PANIC_NOTES.lock().unwrap_or_else(|e| e.into_inner()).iter() {
        eprintln!("gandalf:   checker failure: {}", n);
    }
}

/// Stop the worker (the unit is going away, or the run is ending): a type check in flight
/// unwinds at its next preemption point, nothing is queued again, nobody waits for it.
pub fn stop() {
    STOP.store(true, Ordering::SeqCst);
    crate::preempt::stop_all();
    // (a settle asked for is answered: no check will end to answer it)
    settle_finished_check();
    WAKE.notify_all();
}

// Delivered under QUEUE so a wake cannot be lost between the idle check and wait.
static SETTLE: Mutex<Vec<std::sync::mpsc::Sender<u64>>> = Mutex::new(Vec::new());

pub(super) fn settle() -> std::sync::mpsc::Receiver<u64> {
    let (tx, rx) = std::sync::mpsc::channel();
    let _q = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    if STARTED.load(Ordering::SeqCst) && !STOP.load(Ordering::SeqCst) {
        SETTLE.lock().unwrap_or_else(|e| e.into_inner()).push(tx);
        WAKE.notify_all();
    } else {
        let _ = tx.send(0);
    }
    rx
}

fn settle_finished_check() {
    let requests = std::mem::take(&mut *SETTLE.lock().unwrap_or_else(|e| e.into_inner()));
    if requests.is_empty() { return; }
    // Body-owned query caches have already dropped at the completed-check boundary.
    for tx in requests { let _ = tx.send(0); }
}

pub(crate) fn panic_message(e: &Box<dyn std::any::Any + Send>) -> String {
    e.downcast_ref::<String>().cloned().or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_default()
}
/// Where a checker panic goes beyond the run's log and summary (the compiler: devhub's ledger):
/// body, message.
static PANIC_SINK: std::sync::OnceLock<fn(&str, &str)> = std::sync::OnceLock::new();
pub fn set_panic_sink(sink: fn(&str, &str)) {
    let _ = PANIC_SINK.set(sink);
}
/// A panic in a check of `body`: counted and noted for the run's summary, and sent to the sink (a
/// cancellation that reached the catch is no panic of the checker). Returns its message.
fn report_panic(body: String, payload: &Box<dyn std::any::Any + Send>) -> String {
    let _k = crate::zone_alloc::kept();
    let message = panic_message(payload);
    PANICS.fetch_add(1, Ordering::Relaxed);
    let mut notes = PANIC_NOTES.lock().unwrap_or_else(|e| e.into_inner());
    if notes.len() < 5 { notes.push(format!("{}: {}", body, message)); }
    drop(notes);
    if !crate::preempt::is_cancelled(&**payload) {
        if let Some(sink) = PANIC_SINK.get() { sink(&body, &message); }
    }
    message
}
fn finish_verdict(prog: &Program, src: usize, epoch: u64, def: DefId, args: &[TyId], result: Result<Option<super::Verdict>, String>, origin: Origin) -> Vec<GandalfEvent> {
    let key = (src, def, epoch);
    match result {
        Ok(Some(v)) => {
            let incomplete = v.errors.is_empty().then(|| v.unchecked.first().or(v.unsupported.first()).cloned()).flatten();
            let checks = runtime_disjoint(&v);
            {
                let mut d = DISJOINT.lock().unwrap_or_else(|e| e.into_inner());
                if checks.is_empty() { d.remove(&key); } else { crate::zone_alloc::kept_with(|| { d.insert(key, Arc::new(checks)); }); }
            }
            let events = report_checked(prog, src, epoch, def, args, v.errors, origin);
            if let Some(reason) = incomplete { record(key, FnVerdict::Unchecked(reason)); }
            events
        }
        Ok(None) => { record(key, FnVerdict::Unchecked("typeck".into())); Vec::new() }
        Err(message) => { record(key, FnVerdict::Unchecked(format!("checker failure: {}", message))); Vec::new() }
    }
}
/// The worker's stand-in for its source while it waits for work (`worker`): the identity only.
/// Dead, so the next look rehomes it; quiet, so it never holds the worker back.
struct Parked(usize);

impl FrontSource for Parked {
    fn with_front(&self, _f: &mut dyn FnMut(&Program, &Tcx, &crate::tcx::EvalCx<'_>)) -> bool {
        false
    }
    fn quiet_ns(&self) -> u64 {
        u64::MAX
    }
    fn alive(&self) -> bool {
        false
    }
    fn lower_priority(&self) {}
    fn identity(&self) -> usize {
        self.0
    }
}

/// A check a worker took from the queue: in flight and counted active until it ends ([`Active::finish`],
/// under QUEUE; or its drop, which takes QUEUE: an unfinished one is never dropped with QUEUE held).
struct Active { key: ItemKey, worker: usize, done: bool }
impl Active {
    fn finish(&mut self, q: Option<&mut Queue>) {
        if std::mem::replace(&mut self.done, true) { return; }
        if let Some(q) = q { q.in_flight.remove(&self.key); }
        RUNNING.lock().unwrap_or_else(|e| e.into_inner()).retain(|r| r.0 != self.worker);
        // the last check under way ended: a settle waiting for it is answered, the workers go on
        if WORKERS_ACTIVE.fetch_sub(1, Ordering::SeqCst) == 1 && !SETTLE.lock().unwrap_or_else(|e| e.into_inner()).is_empty() {
            settle_finished_check();
            WAKE.notify_all();
        }
    }
}
impl Drop for Active {
    fn drop(&mut self) {
        if !self.done {
            let mut guard = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
            self.finish(guard.as_mut());
        }
    }
}

/// Worker `id` of the pool (0 starts with the first check asked for, the others as the queue grows:
/// [`maybe_spawn_workers`]). Each takes the most urgent check no other runs.
fn worker(mut src: Arc<dyn FrontSource>, verbose: bool, id: usize) {
    let _mem = crate::memstat::tag(crate::memstat::Tag::Borrowck);
    src.lower_priority();
    let mut started = false;
    let edit_first = || QUEUE.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|q| q.order.first()).is_some_and(|a| a.0 == RANK_EDIT);
    loop {
        if stopping() { return; }
        // The startup's checks wait for the runner; a live edit's do not: the person waits for its
        // verdict (a large app's cold start releases the checker 1.5 s after its first present; an edit saved
        // in that time waited for the release, 11-04).
        if !started {
            started = src.started();
            if !started && !edit_first() {
                pace(20, RANK_EDIT);
                continue;
            }
        }
        // Leave the worker's CPU to the waiting frame's app check unless a live edit needs a verdict.
        if crate::preempt::ui_waits() && !edit_first() {
            pace(20, RANK_EDIT);
            continue;
        }
        // A front-end writer waits (a live patch's commit): no worker takes the read lock before it.
        if crate::preempt::writer_waiting() {
            let guard = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
            let _ = WAKE.wait_timeout_while(guard, std::time::Duration::from_millis(2), |_| !stopping() && crate::preempt::writer_waiting());
            continue;
        }
        // (the source the worker started with must not keep a replaced front state alive)
        if !src.alive() {
            if let Some(n) = rehomed(&src) { src = n; }
        }
        let quiet = src.quiet_ns();
        // a live edit's checks and hot code waiting for its verdict (set_ranks) run while compiles go on
        let urgent = || QUEUE.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|q| q.order.first()).is_some_and(|a| a.0 <= RANK_HOT);
        if quiet < QUIET_NS && !urgent() {
            pace(((QUIET_NS - quiet) / 1_000_000).clamp(5, 25), RANK_HOT);
            continue;
        }
        let (rank, item, depth) = {
            let mut trimmed = false;
            let mut guard = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if stopping() { settle_finished_check(); return; }
                // A settle waits for the checks under way: none is taken until they ended (the
                // last one to end answers it, `Active::finish`).
                if !SETTLE.lock().unwrap_or_else(|e| e.into_inner()).is_empty() {
                    if WORKERS_ACTIVE.load(Ordering::SeqCst) == 0 {
                        settle_finished_check();
                        WAKE.notify_all();
                    } else {
                        guard = WAKE.wait(guard).unwrap_or_else(|e| e.into_inner());
                        continue;
                    }
                }
                if let Some((rank, item)) = guard.as_mut().and_then(Queue::pop) {
                    WORKERS_ACTIVE.fetch_add(1, Ordering::SeqCst);
                    // urgent while a live edit's check is still queued
                    crate::preempt::set_urgent(guard.as_ref().and_then(|q| q.order.first()).is_some_and(|a| a.0 == RANK_EDIT));
                    break (rank, item, guard.as_ref().map_or(0, |q| q.order.len()));
                }
                if !trimmed {
                    // A long wait must leave no idle worker owning remote frees. Recheck
                    // the queue after trimming off-lock in case a request came in.
                    drop(guard);
                    crate::tcx::trim_thread_scratch();
                    crate::zone_alloc::compiler_hand_back_idle();
                    trimmed = true;
                    guard = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
                    continue;
                }
                if verbose && std::env::var_os("RELAX_GANDALF_STATS").is_some() && CHECKED.load(Ordering::Relaxed) > 0 && !IDLE_REPORTED.swap(true, Ordering::Relaxed) {
                    eprintln!("gandalf: idle at t={:.0} ms: {} fns checked, {} violations, cpu {:.1} ms ({:.1} us/fn), {} clean from the cache",
                        crate::clock::wall_ns() as f64 / 1e6, CHECKED.load(Ordering::Relaxed), VIOLATIONS.load(Ordering::Relaxed),
                        CHECK_NS.load(Ordering::Relaxed) as f64 / 1e6, CHECK_NS.load(Ordering::Relaxed) as f64 / 1e3 / CHECKED.load(Ordering::Relaxed).max(1) as f64, CACHED_CLEAN.load(Ordering::Relaxed));
                }
                // The worker waits without holding its source: a settle rebuild that replaces
                // the front state while the queue is empty must be able to drop the old one (it
                // kept the old front's memos alive, and with them the cold state's compiler
                // chunks). Woken, it takes the source back, or the rehomed one of its identity.
                let parked = Arc::downgrade(&src);
                let identity = src.identity();
                src = Arc::new(Parked(identity));
                WORKERS_PARKED.fetch_add(1, Ordering::SeqCst);
                guard = WAKE.wait(guard).unwrap_or_else(|e| e.into_inner());
                WORKERS_PARKED.fetch_sub(1, Ordering::SeqCst);
                if let Some(s) = parked.upgrade().filter(|s| s.alive()).or_else(|| rehomed(&src)) {
                    src = s;
                }
                IDLE_REPORTED.store(false, Ordering::Relaxed);
            }
        };
        let mut active = Active { key: item.key, worker: id, done: false };
        let mut item = item;
        if !item.src.alive() {
            if let Some(n) = rehomed(&item.src) { item.src = n; }
        }
        // a deep queue (a cold start's discovery, a program's compiled bodies) gets more workers
        if item.src.alive() { maybe_spawn_workers(&item.src, verbose, depth); }
        if !item.src.alive() {
            STALE.fetch_add(1, Ordering::Relaxed);
            record(item.key, FnVerdict::Unchecked("stale".into()));
            continue;
        }
        let _cost = relax_codegen::fncost::Record::new(u32::MAX, 0, "gandalf");
        let t0 = relax_session::clock::cpu_ns();
        let mut stale = false;
        let mut discovery_next = None;
        // the owners a discovery item found, queued after the front read (one QUEUE lock for all)
        let mut discovered: Vec<DefId> = Vec::new();
        let mut discovery_enabled = false;
        let mut reused_owner = false;
        let mut preempted = false;
        let (identity, def, epoch) = &item.key;
        let phase = std::cell::Cell::new("start");
        RUNNING.lock().unwrap_or_else(|e| e.into_inner()).push((id, rank, *def, crate::clock::wall_ns()));
        let ok = item.src.with_front(&mut |prog, tcx, cx| {
            // A panic in this item's steps around the body's own check below (its stored verdict, its
            // owner's identity arguments, a discovery batch) ends this item, reported like the
            // check's own; the worker goes on.
            let around = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            struct Slow<'a>(std::time::Instant, &'a std::cell::Cell<&'static str>, &'a Program, DefId, usize);
            impl Drop for Slow<'_> {
                fn drop(&mut self) {
                    let ms = self.0.elapsed().as_secs_f64() * 1e3;
                    if ms > 200.0 && front_trace() {
                        let name = if self.3 == crate::program::NO_DEF { format!("discovery@{}", self.4) } else { self.2.def_path(self.3) };
                        eprintln!("gandalf-slow: {:.0} ms in {} ({})", ms, name, self.1.get());
                    }
                }
            }
            let _slow = Slow(std::time::Instant::now(), &phase, prog, *def, item.discovery);
            let now = tcx.collect_epoch.load(Ordering::SeqCst);
            let moved = match QUEUE.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                None => now != *epoch,
                Some(q) => {
                    // the program moved on since this check was queued: the queue moves with it here
                    // (it drops the older epoch's checks and queues the wanted ones again), not only at
                    // the next check asked for
                    let at = q.canon(*identity, now);
                    if at > *epoch { q.advance(*identity, at); }
                    at != *epoch || q.epoch.get(identity).is_some_and(|e| *e > *epoch)
                }
            };
            if moved {
                stale = true; return;
            }
            if *def == crate::program::NO_DEF {
                // Discovery is resumable at definition boundaries. Never hold the front
                // read lock while walking the whole program: a live patch needs its writer.
                // Only the app's own crates are checked (event::admit, the one app-crate rule):
                // framework, dependency and std bodies are not queued. Definitions outside the
                // app are skipped in runs (a crate's definitions are contiguous) without
                // holding the read lock for more than one batch.
                // Up to DISCOVERY_ENQUEUE_CHUNK owners per read, at least one: a writer that waits
                // (checked every 16 definitions and before each further owner) ends the batch.
                discovery_enabled = gandalf_enabled(&prog.session.options);
                let mut d = item.discovery;
                let mut admitted: Option<(u32, bool)> = None;
                let end = (d + DISCOVERY_BATCH).min(prog.defs.len());
                while d < end {
                    if !discovered.is_empty() && (discovered.len() >= DISCOVERY_ENQUEUE_CHUNK
                        || ((d - item.discovery) % 16 == 0 && crate::preempt::writer_waiting())) { break; }
                    let krate = prog.def(DefId(d as u32)).krate;
                    let ok = match admitted { Some((k, ok)) if k == krate => ok, _ => { let ok = super::event::admit(prog, krate); admitted = Some((krate, ok)); ok } };
                    if ok {
                        if let Some(owner) = super::body::CheckedBody::item(prog, DefId(d as u32)) {
                            if !discovered.is_empty() && crate::preempt::writer_waiting() { break; }
                            discovered.push(owner.owner);
                        }
                    }
                    d += 1;
                }
                if d < prog.defs.len() { discovery_next = Some(d); }
                return;
            }
            // Every instance checks the same generic body and can persist its owner verdict. The
            // stored one is looked up first: it needs only the definition, not the owner's identity
            // arguments (a warm aot run's discovery reuses ~21k stored verdicts)
            let (owner_key, stored) = item.src.owner_verdict(prog, *def, *epoch);
            phase.set("stored");
            if let Some(v) = stored {
                reused_owner = true;
                v.reuse(item.key);
                return;
            }
            let identity_args;
            let args = match &item.args {
                Some(args) => args,
                None => {
                    let Some(owner) = super::body::CheckedBody::item(prog, *def) else { return; };
                    identity_args = owner.identity_args(prog, tcx);
                    &identity_args
                }
            };
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _p = crate::preempt::Preemptible::on();
                // every other check gives way to a live edit's (hot code's too: RANK_EDIT is ahead
                // of it): the edit's verdict waited at the front of the queue for the check
                // running, 133-480 ms in a session's first edits (a large app, 11-04)
                let _y = (rank > RANK_EDIT).then(crate::preempt::Yields::on);
                crate::preempt::point();
                let _origin = crate::clock::origin("gandalf");
                phase.set("typeck");
                // a live patch waiting for the front end's write lock stops this check
                // (preempt): it is queued again below
                let _p = crate::preempt::Preemptible::on();
                let body = tcx.typeck(prog, *def);
                if !body.errors.is_empty() { phase.set("typeck (errors)"); return None; }
                phase.set("borrowck");
                static COUNTS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
                if *COUNTS.get_or_init(|| std::env::var_os("RELAX_BODY_COUNTS").is_some()) { eprintln!("body-count borrowck"); }
                Some(super::check_body(cx, prog, tcx, &body))
            }));
            if result.as_ref().is_err_and(|p| crate::preempt::is_preempted(&**p)) {
                phase.set("preempted");
                preempted = true;
                return;
            }
            let result = result.map_err(|e| report_panic(prog.def_path(*def), &e));
            // Re-ranking to a new epoch may have happened during the check.
            let queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
            if queue.as_ref().and_then(|q| q.epoch.get(identity)).is_some_and(|e| *e > *epoch) {
                stale = true; return;
            }
            phase.set("record");
            if let Some(v) = storable(&result) {
                extend_verdict_keys(item.cache_key.into_iter().chain(owner_key).map(|k| (k, v.clone())));
            }
            phase.set("finish");
            finish_verdict(prog, *identity, *epoch, *def, args, result, Origin::Background);
            }));
            if let Err(p) = around {
                let body = if *def == crate::program::NO_DEF { "(discovery)".to_string() } else { prog.def_path(*def) };
                let message = report_panic(body, &p);
                record(item.key.clone(), FnVerdict::Unchecked(format!("checker failure: {}", message)));
            }
        });
        CHECK_NS.fetch_add(relax_session::clock::cpu_ns() - t0, Ordering::Relaxed);
        RUNNING.lock().unwrap_or_else(|e| e.into_inner()).retain(|r| r.0 != id);
        // An exit cancels the whole attempt, including constant deferrals/discovery.
        // Only a front writer's temporary preemption is queued again below.
        if crate::preempt::is_stopped() { return; }
        if stale {
            STALE.fetch_add(1, Ordering::Relaxed);
            // Epoch-purged entries stay purged; verdict() supplies the stale reason.
            let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
            if !queue.as_ref().and_then(|q| q.epoch.get(identity)).is_some_and(|e| *e > *epoch) {
                record(item.key.clone(), FnVerdict::Unchecked("stale".into()));
            }
            active.finish(queue.as_mut());
            continue;
        }
        if preempted {
            if stopping() { return; }
            PREEMPTED.fetch_add(1, Ordering::Relaxed);
            let mut guard = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
            if crate::preempt::is_stopped() { active.finish(guard.as_mut()); return; }
            if let Some(q) = guard.as_mut() {
                if !q.epoch.get(identity).is_some_and(|e| *e > *epoch) {
                    if still_wanted(&mut item) { q.insert(item, rank); } else { STALE.fetch_add(1, Ordering::Relaxed); }
                }
            }
            active.finish(guard.as_mut());
            drop(guard);
            // the writer runs; checking again at once would only meet it again (a live edit's
            // check, which preempted this one, runs at once)
            pace(50, RANK_EDIT);
            continue;
        }
        if !ok {
            let mut guard = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(q) = guard.as_mut() {
                if q.epoch.get(identity).is_some_and(|e| *e > *epoch) { STALE.fetch_add(1, Ordering::Relaxed); }
                else { q.insert(item, rank); }
            }
            active.finish(guard.as_mut());
            // the front was not to be had (the failed check went back at its rank, maybe the
            // front of the queue): again after a while, or when other work is queued
            let _ = WAKE.wait_timeout(guard, std::time::Duration::from_millis(200));
            continue;
        }
        if *def == crate::program::NO_DEF {
            // the owners found, and the rest of the pass, queued under one lock
            let mut queued = 0;
            let mut guard = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(q) = guard.as_mut() {
                if q.epoch.get(identity) == Some(epoch) {
                    if discovery_enabled {
                        for owner in discovered.drain(..) {
                            if enqueue_locked(q, &item.src, owner, None, None, *epoch, None, None) { queued += 1; }
                        }
                    }
                    if let Some(next) = discovery_next {
                        q.insert(Item { key: item.key, args: None, cache_key: None, src: item.src.clone(), discovery: next }, RANK_DISCOVER);
                    }
                }
            }
            let depth = guard.as_ref().map_or(0, |q| q.order.len());
            active.finish(guard.as_mut());
            drop(guard);
            if queued > 0 { maybe_spawn_workers(&item.src, verbose, depth); }
            wake();
        }
        if *def != crate::program::NO_DEF && !reused_owner { CHECKED.fetch_add(1, Ordering::Relaxed); }
        if rank <= RANK_HOT && *def != crate::program::NO_DEF && specv_trace() {
            eprintln!("gandalf @{:.3}: hot check of {:?} done{}", crate::clock::wall_ns() as f64 / 1e9, def, if reused_owner { " (its stored verdict)" } else { "" });
        }
    }
}

/// RELAX_SPECV_TRACE: the ranks asked for (set_ranks) and the hot checks run.
fn specv_trace() -> bool {
    static TRACE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *TRACE.get_or_init(|| std::env::var_os("RELAX_SPECV_TRACE").is_some())
}

/// A speculative install may give up its turn (e.g. a publication needed a front).
/// Only a completed check supersedes the queued check of the same owner.
struct RunCheck {
    key: ItemKey,
    queued: Option<(u32, Item)>,
    first: bool,
}
impl Drop for RunCheck {
    fn drop(&mut self) {
        if !std::thread::panicking() { return; }
        let mut guard = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
        let Some(q) = guard.as_mut() else { return };
        if q.epoch.get(&self.key.0) != Some(&self.key.2) || q.rank_of.contains_key(&self.key) { return; }
        if let Some((rank, mut item)) = self.queued.take() {
            if still_wanted(&mut item) {
                crate::zone_alloc::kept_with(|| q.insert(item, rank));
                wake();
            }
        } else if self.first {
            q.seen.remove(&self.key);
        }
    }
}

/// `makepad run` never executes a body its checker rejects (check-before-run): the verdict of
/// `def`'s owner before its first code is installed -- from this run's verdicts, the disk cache
/// (`cached`: the instance's stored verdict), the driver's stored owner verdict, or a synchronous
/// check here, on the installing thread. A body still queued for the background is checked now
/// and taken off the queue. Returns the (admitted) errors that refuse running it; an Unchecked
/// verdict (the checker could not certify the body, or failed on it) does not refuse it.
/// The caller holds the program (`prog`, `tcx` are the running unit's), so no front lock is taken.
pub fn check_before_run(prog: &Program, tcx: &Tcx, src: &Arc<dyn FrontSource>, def: DefId, epoch: u64, cache_key: Option<u128>, cached: Option<StoredVerdict>) -> Vec<GandalfEvent> {
    let identity = src.identity();
    // A verdict recorded under this very key stands whatever the queue holds (a later epoch drops it
    // with its owner's stripe locked), and an accepted body asks nothing more of the queue.
    if let Some(FnVerdict::Clean | FnVerdict::Unchecked(_)) = verdicts_of(def).get(&def).and_then(|i| i.get(&(identity, def, epoch))) { return Vec::new(); }
    let check = {
        let mut guard = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
        let q = guard.get_or_insert_with(Queue::default);
        let epoch = q.canon(identity, epoch);
        // a newer program is being checked: this install is for a superseded epoch
        if !q.advance(identity, epoch) { return Vec::new(); }
        let key = (identity, def, epoch);
        match verdicts_of(def).get(&def).and_then(|i| i.get(&key)) {
            Some(FnVerdict::Clean | FnVerdict::Unchecked(_)) => return Vec::new(),
            Some(FnVerdict::Errors(evs)) => return evs.iter().filter(|e| admit(prog, e.error.krate)).cloned().collect(),
            Some(FnVerdict::Pending) | None => {}
        }
        // queued for the background (Pending): checked here instead
        let queued = q.rank_of.remove(&key).map(|at| {
            q.order.remove(&at);
            (at.0, q.items.remove(&at).unwrap())
        });
        let first = q.seen.insert(key, ()).is_none();
        if let Some(v) = cached { v.reuse(key); return Vec::new(); }
        RunCheck { key, queued, first }
    };
    let key = check.key;
    let (owner_key, stored) = src.owner_verdict(prog, def, key.2);
    if let Some(v) = stored { v.reuse(key); return Vec::new(); }
    let Some(owner) = super::body::CheckedBody::item(prog, def) else { record(key, FnVerdict::Unchecked("no body".into())); return Vec::new(); };
    let args = owner.identity_args(prog, tcx);
    let t0 = relax_session::clock::cpu_ns();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let state = crate::tcx::EvalState::new();
        let cx = crate::tcx::EvalCx::new(prog, tcx, crate::tcx::TypingEnv::fully_monomorphized(prog), &state);
        let body = tcx.typeck(prog, def);
        if !body.errors.is_empty() { return None; }
        Some(super::check_body(&cx, prog, tcx, &body))
    })).map_err(|e| {
        if crate::preempt::is_cancelled(&*e) { std::panic::resume_unwind(e); }
        report_panic(prog.def_path(def), &e)
    });
    CHECK_NS.fetch_add(relax_session::clock::cpu_ns() - t0, Ordering::Relaxed);
    CHECKED.fetch_add(1, Ordering::Relaxed);
    if let Some(v) = storable(&result) {
        extend_verdict_keys(cache_key.into_iter().chain(owner_key).map(|k| (k, v.clone())));
    }
    finish_verdict(prog, identity, key.2, def, &args, result, Origin::Run)
}

pub struct Growth<'a> {
    pub changed_insts: &'a [(DefId, Vec<TyId>)], pub before: &'a [Vec<super::field_views::Summary>], pub visible_crates: &'a [bool],
}
pub struct CheckRequest<'a> {
    pub changed: &'a [DefId], pub instances: &'a [(DefId, Vec<TyId>)],
    /// Bodies the caller already type-checked against this program (a reload's check stage):
    /// used instead of checking the same instance again.
    pub checked: &'a [crate::typeck::Body],
    pub growth: Option<Growth<'a>>, pub origin: Origin, pub epoch: u64,
    /// A live edit's summary context: callee summaries computed once for the whole edit
    /// (the summaries before it, the changed bodies' checks, the summaries after it).
    pub fv: Option<&'a std::rc::Rc<super::field_views::SummaryCx>>,
}
pub struct GateResult { pub events: Vec<GandalfEvent>, pub withheld: usize }
impl GateResult { pub fn refuses(&self) -> bool { !self.events.is_empty() } }

pub fn check_now(prog: &Program, tcx: &Tcx, req: &CheckRequest<'_>) -> GateResult {
    let mut out = GateResult { events: Vec::new(), withheld: 0 };
    let mut done = Vec::new();
    let mut todo: Vec<_> = req.instances.iter().filter(|(d, _)| req.changed.contains(d)).cloned().collect();
    for d in req.changed {
        if let Some(owner) = super::body::CheckedBody::item(prog, *d) { todo.push((*d, owner.identity_args(prog, tcx))); }
    }
    // Invalidate every previously checked instance of an edited definition, including
    // background identities. Each completed synchronous check replaces these below.
    {
        for def in req.changed {
            if let Some(instances) = verdicts_of(*def).get_mut(def) { instances.set_all(&FnVerdict::Unchecked("changed".into())); }
        }
    }
    for (def, args) in todo {
        if done.contains(&def) { continue; }
        done.push(def);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let state = crate::tcx::EvalState::new();
            let cx = crate::tcx::EvalCx::new(prog, &tcx, crate::tcx::TypingEnv::fully_monomorphized(&prog), &state);
            let body = tcx.typeck(prog, def);
            if !body.errors.is_empty() { return None; }
            Some(super::check_body_in(&cx, prog, tcx, &body, req.fv))
        })).map_err(|e| report_panic(prog.def_path(def), &e));
        let errors = result.as_ref().ok().and_then(|v| v.as_ref()).map_or(0, |v| v.errors.len());
        let events = finish_verdict(prog, 0, req.epoch, def, &args, result, req.origin);
        out.withheld += errors - events.len();
        out.events.extend(events);
        let mut verdicts = verdicts_of(def);
        let instances = verdicts.get_mut(&def).expect("completed gate verdict");
        let value = instances.get(&(0, def, req.epoch)).expect("completed gate verdict").clone();
        instances.set_all(&value);
        if out.refuses() { break; }
    }
    if out.refuses() { return out; }
    let Some(growth) = &req.growth else { return out; };
    let after = super::summaries_with(prog, tcx, growth.changed_insts, req.fv);
    let mut grown = Vec::new();
    for (i, (d, _)) in growth.changed_insts.iter().enumerate() {
        if let (Some(b), Some(a)) = (growth.before.get(i), after.get(i)) {
            for (k, (sb, sa)) in b.iter().zip(a.iter()).enumerate() {
                if grew(sb, sa) { grown.push((*d, super::describe_summary(prog, tcx, *d, k, sb), super::describe_summary(prog, tcx, *d, k, sa))); }
            }
        }
    }
    if grown.is_empty() { return out; }
    for i in 0..prog.defs.len() {
        let d = DefId(i as u32);
        let def = prog.def(d);
        if !growth.visible_crates[def.krate as usize] { continue; }
        if !matches!(def.kind, crate::program::DefKind::Fn | crate::program::DefKind::AssocFn) || !super::field_views::relaxed(prog, d) { continue; }
        let it = prog.files[def.file as usize].ast.item(def.item);
        let text = String::from_utf8_lossy(&prog.files[def.file as usize].src[it.lo as usize..(it.hi as usize).min(prog.files[def.file as usize].src.len())]);
        if !grown.iter().any(|(g, _, _)| *g != d && text.contains(&format!("{}(", prog.name(*g)))) { continue; }
        let Some(args) = super::identity_args(tcx, prog, d) else { continue; };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let state = crate::tcx::EvalState::new();
            let cx = crate::tcx::EvalCx::new(prog, &tcx, crate::tcx::TypingEnv::fully_monomorphized(&prog), &state);
            let body = tcx.typeck(prog, d);
            if !body.errors.is_empty() { return None; }
            let mut v = super::check_body(&cx, prog, tcx, &body);
            v.errors.retain_mut(|e| {
                let mut matched = false;
                for (g, b, a) in &grown {
                    let name = prog.name(*g);
                    if e.mentions(name) {
                        e.notes.push(format!("your edit grew the field view of `{}`: it used {}; now {}", name, b, a));
                        matched = true;
                    }
                }
                matched
            });
            Some(v)
        })).map_err(|e| report_panic(prog.def_path(d), &e));
        let errors = result.as_ref().ok().and_then(|v| v.as_ref()).map_or(0, |v| v.errors.len());
        let events = finish_verdict(prog, 0, req.epoch, d, &args, result, req.origin);
        out.withheld += errors - events.len();
        out.events.extend(events);
    }
    out
}
fn grew(b: &super::field_views::Summary, a: &super::field_views::Summary) -> bool {
    use super::field_views::Summary;
    match (b, a) {
        (Summary::Whole, _) => false,
        (Summary::Parts(_), Summary::Whole) => true,
        (Summary::Parts(bv), Summary::Parts(av)) => av.iter().any(|(p, m)| !bv.iter().any(|(q, qm)| p.starts_with(q) && (qm || !m))),
    }
}

#[cfg(test)]
#[path = "lazy_tests.rs"]
mod lazy_tests;

#[cfg(test)]
mod verdict_key_tests {
    use super::*;

    #[test]
    fn verdict_stripes_share_no_cache_line() {
        let line = std::mem::align_of::<CachePadded<u8>>();
        let at: Vec<usize> = VERDICTS.iter().map(|s| std::ptr::from_ref(&**s) as usize).collect();
        assert!(at.iter().all(|a| a % line == 0) && at.windows(2).all(|w| w[1] - w[0] >= line), "{at:x?}");
    }

    /// The run monitor's lock-free view of the queued verdict keys: the pending count follows
    /// pushes and takes, the generation only grows (a take leaves it), and a run's end resets both.
    /// In a process of its own: the queue is the process's, and the reset is every static's.
    #[test]
    fn verdict_keys_pending_and_gen_track_push_take_and_reset() {
        const NAME: &str = "borrowck::lazy::verdict_key_tests::verdict_keys_pending_and_gen_track_push_take_and_reset";
        if std::env::var_os("GANDALF_TEST_CHILD").is_none() {
            let status = crate::test_child::status(std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--test-threads=1"]).env("GANDALF_TEST_CHILD", "1"));
            assert!(status.success());
            return;
        }
        let _ = take_verdict_keys();
        let g0 = verdict_keys_gen();
        assert_eq!(pending_verdict_keys(), 0, "nothing queued after a take");
        push_verdict_key(1, StoredVerdict::Clean);
        extend_verdict_keys([(2, StoredVerdict::Clean), (3, StoredVerdict::Clean)]);
        assert_eq!(pending_verdict_keys(), 3, "three keys queued, by one push and one extend");
        assert_eq!(verdict_keys_gen(), g0 + 3, "three keys counted");
        extend_verdict_keys(std::iter::empty());
        assert_eq!((pending_verdict_keys(), verdict_keys_gen()), (3, g0 + 3), "an empty extend changes nothing");
        assert_eq!(take_verdict_keys().len(), 3, "the take returns every queued key");
        assert_eq!(pending_verdict_keys(), 0, "a take empties the queue");
        assert_eq!(verdict_keys_gen(), g0 + 3, "a take leaves the generation");
        push_verdict_key(4, StoredVerdict::Clean);
        assert_eq!((pending_verdict_keys(), verdict_keys_gen()), (1, g0 + 4), "a push after a take");
        unsafe { reset_statics() };
        assert_eq!((pending_verdict_keys(), verdict_keys_gen()), (0, 0), "a run's end resets both");
        assert!(take_verdict_keys().is_empty(), "and the queue");
    }
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&WITHHELD, AtomicU64::new(0));
    reset(&SUBS, Mutex::new(Vec::new()));
    reset(&VERDICTS, LazyLock::new(|| std::array::from_fn(|_| CachePadded::new(Mutex::new(HashMap::default())))));
    reset(&UNKEYED, LazyLock::new(|| Mutex::new(HashSet::default())));
    reset(&DISJOINT, LazyLock::new(|| Mutex::new(HashMap::default())));
    reset(&RECORDED_OWNERS, Mutex::new(None));
    reset(&VERDICT_KEYS, Mutex::new(Vec::new()));
    reset(&VERDICT_KEYS_PENDING, AtomicUsize::new(0));
    reset(&VERDICT_KEYS_GEN, AtomicU64::new(0));
    reset(&CACHED_CLEAN, AtomicU64::new(0));
    reset(&CACHED_UNCHECKED, AtomicU64::new(0));
    reset(&QUEUE, Mutex::new(None));
    reset(&REHOMED, Mutex::new(Vec::new()));
    reset(&STARTED, AtomicBool::new(false));
    reset(&STOP, AtomicBool::new(false));
    reset(&WORKERS_SPAWNED, AtomicUsize::new(0));
    reset(&WORKERS_PARKED, AtomicUsize::new(0));
    reset(&WORKERS_ACTIVE, AtomicUsize::new(0));
    reset(&WORKER_TARGET, AtomicUsize::new(0));
    reset(&CHECKED, AtomicU64::new(0));
    reset(&PANICS, AtomicU64::new(0));
    reset(&STALE, AtomicU64::new(0));
    reset(&PANIC_NOTES, Mutex::new(Vec::new()));
    reset(&CHECK_NS, AtomicU64::new(0));
    reset(&PREEMPTED, AtomicU64::new(0));
    reset(&VIOLATIONS, AtomicU64::new(0));
    reset(&IDLE_REPORTED, AtomicBool::new(false));
    reset(&RUNNING, Mutex::new(Vec::new()));
    reset(&SETTLE, Mutex::new(Vec::new()));
}
