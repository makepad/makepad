//! Real-time code: the reach, its builds and the notes that extend it.

use super::*;
use std::sync::{Arc, OnceLock};

/// One run thread drains overlapping waits. An advisory mark stays in
/// pool_hints until a caller actually asks for a deadline.
#[derive(Default)]
struct PoolPrefetch {
    worker: Option<std::thread::Thread>,
    roots: crate::fxhash::HashSet<u32>,
    due: u64,
}

#[derive(Default)]
struct Wake {
    ticket: OnceLock<u64>,
    ready: AtomicBool,
}

/// The real-time reach of the program's unit (owner only; a mutex for the static).
#[derive(Default)]
pub(super) struct RealTime {
    /// An explicit waiter, an armed or realtime thread, or the first present released startup work.
    urgent: bool,
    deferred_startup: bool,
    /// slots reached, in order
    pub(super) set: Vec<u32>,
    pub(super) seen: crate::fxhash::HashSet<u32>,
    // Pool-only reach includes unnamed slots invisible to the typed walk.
    pool_held: std::collections::HashSet<u32>,
    // The marker names a type. A function pointer or trait object also
    // identifies its target. A typed walk must cover each distinct one.
    // Repeated advisory marks share a ticket until somebody starts its wait.
    pool_open: std::collections::HashMap<(u64, u64), Option<u64>>,
    // An outstanding wait belongs to its own marker until timeout or the
    // typed walk which covered that marker, even if RT_DONE moved past it.
    pool_waits: std::collections::HashMap<u64, (u64, u64)>,
    // Slot numbers survive the marker's borrow. Only a deadline (wake or
    // ready) consumes these hints. They never certify strict admission.
    pool_hints: crate::fxhash::HashSet<u32>,
    pool_prefetch: Option<PoolPrefetch>,
    pool_guards: usize,
    pool_pins: usize,
    /// The guards whose arm found a reach that is not whole, or not resident: they pin nothing.
    pub(super) pool_unpinned: usize,
    /// These reached slots had code installed or restored since the top tier last ran.
    pub(super) dirty: Vec<u32>,
    /// Call-site symbols read from installed code.
    pub(super) notes: crate::fxhash::HashSet<u32>,
    /// Vtable words called through each principal key.
    pub(super) called: crate::fxhash::HashMap<String, Called>,
    /// Principal keys whose vtables also serve calls through the principal-less key.
    pub(super) shares: crate::fxhash::HashSet<String>,
    /// Vtable addresses by principal key through this registration cursor.
    pub(super) vt_keys: crate::fxhash::HashMap<String, Vec<u64>>,
    pub(super) vt_cursor: usize,
    /// Words already followed at each address. u32::MAX covers the whole vtable.
    pub(super) vt_taken: crate::fxhash::HashSet<(u64, u32)>,
    /// the slots of the set whose code the audit found whole, and that code's start
    /// (realtime_audit checks each code once)
    pub(super) audited: crate::fxhash::HashMap<u32, u64>,
    /// slots of the set whose compile failed: a call still compiles them (Realtime::lazy counts them)
    pub(super) failed: crate::fxhash::HashSet<u32>,
    /// Queued slots that installed code of a real-time slot (the value) names, whose signatures
    /// its publish could not read: each is a hole unless the walk stops there.
    unsure: crate::fxhash::HashMap<u32, u32>,
    /// Slots to walk and unread call-site symbols.
    pub(super) todo: Vec<u32>,
    pub(super) new_notes: Vec<u32>,
    /// The first reason for each queued or held slot and its origin (`origins`), and counts of
    /// slots that joined this reach by way and by origin.
    pub(super) queued: crate::fxhash::HashMap<u32, (RtWay, u32)>,
    pub(super) joined: [usize; 5],
    pub(super) by_origin: crate::fxhash::HashMap<u32, usize>,
    /// What first brought a slot's walk in: the reach's reason for roots, a note's call (the key
    /// and word, the signature) for what it took, inherited by everything the slot's code calls.
    /// The trace's per-completion "by origin" line names the calls a large reach came through.
    pub(super) origins: Vec<String>,
    pub(super) origin_ids: crate::fxhash::HashMap<String, u32>,
    /// The origin of each called signature (the note that called it first).
    pub(super) sig_origin: crate::fxhash::HashMap<u64, u32>,
    /// Statics whose initial fn pointers are indexed, and statics still to index.
    pub(super) statics: crate::fxhash::HashSet<u32>,
    pub(super) new_statics: Vec<u32>,
    /// Called fn-pointer signatures. Host signatures retain their origin for later candidates.
    pub(super) sigs: crate::fxhash::HashSet<u64>,
    pub(super) host_sigs: crate::fxhash::HashSet<u64>,
    /// Callable addresses by signature, including data thunks through this symbol cursor.
    pub(super) sig_slots: crate::fxhash::HashMap<u64, Vec<u32>>,
    pub(super) sig_indexed: crate::fxhash::HashSet<u32>,
    /// A crossing type supplies its ABI class. A readable call-site note supplies only arity.
    pub(super) sig_meta: crate::fxhash::HashMap<u64, (u16, Option<bool>)>,
    pub(super) open_buckets: crate::fxhash::HashSet<(u16, bool)>,
    pub(super) open_all_buckets: bool,
    /// Indexed slots still waiting for a compatible call, and those now ready to hash.
    pub(super) sig_buckets: crate::fxhash::HashMap<(u16, bool), Vec<u32>>,
    pub(super) hash_backlog: Vec<u32>,
    pub(super) sym_cursor: usize,
    /// Slots whose addresses installed code takes, still to index (Next::Taken, a budget at a
    /// time): those taken when the index started (realtime_sig_open), then each install's.
    pub(super) taken_backlog: Vec<u32>,
    /// Back ends of given-back slots whose fronts the owner made (realtime_split): the slot's
    /// reach build runs it (reach_build), or the owner's step when the whole reach runs there
    pub(super) backs: crate::fxhash::HashMap<u32, RtBack>,
    /// the running reach's step items so far (with `ns`: its mean item time, realtime_step_for)
    pub(super) items: u64,
    /// (trace) when the running reach began (wall ns): its line says mark to done
    pub(super) began: u64,
    /// When the last step gave the owner to the main thread (wall ns, 0: it did not), and the
    /// longest such give in the running reach: until the next step began (the due bound's reserve)
    pub(super) gave_at: u64,
    pub(super) give_gap_max: u64,
    /// (trace) why a build off the owner gave a slot back (RT_GIVE_NAMES), until its item
    pub(super) give_why: crate::fxhash::HashMap<u32, u8>,
    /// The thunk symbols that scan has met (Syms::thunk_count says when there are new ones).
    pub(super) thunks_scanned: usize,
    /// The gate (called AND (named OR crossing)): a called word joins from a vtable reached code
    /// names, or one whose key crosses into real-time code through a stored value; a called
    /// signature takes the slots taken under it only when it crosses. Crossing keys and
    /// signatures, each with the origin of the source that made it cross.
    pub(super) cross: crate::fxhash::HashMap<String, u32>,
    pub(super) cross_sigs: crate::fxhash::HashMap<u64, u32>,
    /// Vtables reached code names (directly or under data it names), and those still to apply.
    pub(super) named: crate::fxhash::HashSet<u64>,
    pub(super) new_named: Vec<(u64, String)>,
    /// Source types still to close over (TyId, origin), crossing vtables a method word of which
    /// joined whose concrete type is still to walk, the vtables queued so, the types walked, and
    /// the walk's time.
    pub(super) x_todo: Vec<(u32, u32)>,
    /// Roots an install's publish found, whose parameters are sources too: a step reads their
    /// signatures, which the publish may not wait for.
    x_roots: Vec<u32>,
    pub(super) x_vts: Vec<(u64, u32)>,
    pub(super) x_vt_seen: crate::fxhash::HashSet<u64>,
    pub(super) x_seen: crate::fxhash::HashSet<TyId>,
    pub(super) x_ns: u64,
    /// Slots reported by the lowering audit. Rebuilding the slot cannot repair a missing note.
    pub(super) unnoted_reported: crate::fxhash::HashSet<u32>,
    /// slots outside the set with a tier-up build between its walk check and its install
    /// (realtime_before_install: how many), and the ones of them the walk met meanwhile: it takes
    /// each when its build is installed or dropped (RtBuild), and reads that code's references
    pub(super) building: crate::fxhash::HashMap<u32, u32>,
    pub(super) held: Vec<u32>,
    /// Work off the owner (queue::reach, reach_build). The reach is not done while any is out.
    pub(super) out: crate::fxhash::HashMap<u32, RtWork>,
    pub(super) given: Vec<u32>,
    /// a step is posted to the owner
    pub(super) scheduled: bool,
    /// the newest ticket whose roots are in the reach, and the wakes of tickets not done yet
    pub(super) added: u64,
    wakes: std::collections::HashMap<u64, Arc<Wake>>,
    // The soft deadline of each outstanding wait, in wall ns.
    deadlines: std::collections::HashMap<u64, u64>,
    // Closed ranges of elapsed waits above RT_DONE. A late poll can
    // start an earlier ticket's wait after a later one already expired.
    expired: std::collections::BTreeMap<u64, u64>,
    /// Set and note counts at the start of this reach, and work spent on it.
    pub(super) n0: usize,
    pub(super) notes0: usize,
    pub(super) compiled: u64,
    pub(super) ns: u64,
    pub(super) why: &'static str,
}

#[derive(Default)]
pub(super) struct Called {
    pub(super) all: bool,
    /// The words called and each one's origin.
    pub(super) words: Vec<(u32, u32)>,
    /// Whether a host boundary first requested all words, and that call's origin.
    pub(super) host: bool,
    pub(super) all_origin: u32,
}

#[derive(Clone, Copy)]
pub(super) enum RtWay { Direct, Word, Host, Signature, Share }

pub(super) enum RtWork {
    /// Still in `queued`. Link or name it before the owner decides whether to take it.
    Pool,
    Build(RtWay, u32),
}

impl RealTime {
    fn schedule_prefetch(&mut self, due: u64) -> bool {
        if self.pool_hints.is_empty() { return false; }
        let start = self.pool_prefetch.is_none();
        let job = self.pool_prefetch.get_or_insert_with(Default::default);
        job.roots.extend(self.pool_hints.drain());
        job.due = job.due.max(due);
        if let Some(worker) = &job.worker { worker.unpark(); }
        start
    }

    /// Keeps the first reason a slot joined the queue, including while an install holds it.
    pub(super) fn queue(&mut self, id: u32, way: RtWay, origin: u32) -> bool {
        if self.seen.contains(&id) || self.queued.contains_key(&id) { return false; }
        self.queued.insert(id, (way, origin));
        self.todo.push(id);
        true
    }

    /// The id of an origin's name (see `origins`).
    pub(super) fn origin(&mut self, name: &str) -> u32 {
        if let Some(&i) = self.origin_ids.get(name) { return i; }
        let i = self.origins.len() as u32;
        self.origins.push(name.to_string());
        self.origin_ids.insert(name.to_string(), i);
        i
    }

    /// Queues one word of this vtable, or all its thunk words for u32::MAX.
    pub(super) fn vtable_word(&mut self, u: &Unit, addr: u64, word: u32, way: RtWay, origin: u32) -> usize {
        if self.vt_taken.contains(&(addr, u32::MAX)) || !self.vt_taken.insert((addr, word)) { return 0; }
        if word == u32::MAX {
            crate::syms::vtable_thunks(u, addr).into_iter().filter(|&id| self.queue(id, way, origin)).count()
        } else {
            crate::syms::vtable_word_thunk(u, addr, word).is_some_and(|id| self.queue(id, way, origin)) as usize
        }
    }

    /// Applies the calls known for a key to one vtable, including calls inherited by an upcast
    /// (`own`: the vtable's own key, which the gate reads). A host call's every word (native code
    /// can hold a value made anywhere) is not gated.
    pub(super) fn called_words(&mut self, u: &Unit, addr: u64, key: &str, shared: bool, own: &str) -> usize {
        let Some(c) = self.called.get(key) else { return 0 };
        let (words, all, host, all_origin) = (c.words.clone(), c.all, c.host, c.all_origin);
        let crossed = self.vt_crossed(own, shared);
        let open = crossed || self.named.contains(&addr);
        let way = if shared { RtWay::Share } else { RtWay::Word };
        let mut n = 0;
        let mut method = None;
        if open {
            for (w, o) in words {
                n += self.vtable_word(u, addr, w, way, o);
                if crossed && w >= RT_FIRST_METHOD_WORD { method.get_or_insert(o); }
            }
        }
        if all && (open || host) {
            n += self.vtable_word(u, addr, u32::MAX, if host && !shared { RtWay::Host } else { way }, all_origin);
            if crossed || host { method.get_or_insert(all_origin); }
        }
        if let Some(o) = method { self.vt_self_crosses(addr, own, o); }
        n
    }

    /// A method word of a vtable that joined through crossing (or a host call's every word):
    /// its body is reached code and receives `self`, whose fields other code filled, so the
    /// concrete type behind the vtable crosses. Not for a vtable that joined only as named: it
    /// belongs to a value reached code built, so its captures are values reached code held,
    /// each made by reached code (its vtable named) or read from a stored place whose type
    /// already crosses; if other code builds the same type for real-time code, that store is
    /// typed and the vtable's key crosses. Not for a drop word alone, nor behind dyn Any, whose
    /// methods only name the type.
    pub(super) fn vt_self_crosses(&mut self, addr: u64, own: &str, origin: u32) {
        if !own.starts_with(RT_ANY_KEY) && self.x_vt_seen.insert(addr) { self.x_vts.push((addr, origin)); }
    }

    /// Whether vtable keys `own` cross into real-time code through a stored value (`shared`: under
    /// the shared key "-" too). A crossing dyn Any stands for any type at all and opens nothing.
    pub(super) fn vt_crossed(&self, own: &str, shared: bool) -> bool {
        !own.starts_with(RT_ANY_KEY) && (self.cross.contains_key(own) || shared && self.cross.contains_key("-"))
    }

    /// The gate: whether a called word of vtable `addr` (own key `own`) joins. dyn Any's vtables
    /// open only where reached code names them: a crossing `dyn Any` stands for any type at all.
    pub(super) fn vt_open(&self, addr: u64, own: &str, shared: bool) -> bool {
        self.named.contains(&addr) || self.vt_crossed(own, shared)
    }

    pub(super) fn sig_way(&self, hash: u64) -> RtWay {
        if self.host_sigs.contains(&hash) { RtWay::Host } else { RtWay::Signature }
    }

    fn open_bucket(&mut self, bucket: (u16, bool)) {
        if self.open_buckets.insert(bucket) {
            if let Some(mut slots) = self.sig_buckets.remove(&bucket) {
                self.hash_backlog.append(&mut slots);
            }
        }
    }
}

/// A vtable's first method word (0 drop, 1 size, 2 align).
pub(super) const RT_FIRST_METHOD_WORD: u32 = 3;

/// dyn Any's key (rt_trait_key, auto traits left out): a crossing one opens no vtable and no type.
pub(super) const RT_ANY_KEY: &str = "dyn core::any::Any#";

/// A main-thread request to the owner was asked while a reach step ran and queued `ns`.
pub(crate) fn rt_main_waited(ns: u64) {
    RT_MAIN_WAIT[0].fetch_add(1, Ordering::Relaxed);
    RT_MAIN_WAIT[1].fetch_add(ns, Ordering::Relaxed);
    RT_MAIN_WAIT[2].fetch_max(ns, Ordering::Relaxed);
    RT_MAIN_WAIT[3].fetch_max(ns, Ordering::Relaxed);
    RT_MAIN_WAIT[4].fetch_add(1, Ordering::Relaxed);
    RT_MAIN_WAIT[5].fetch_add(ns, Ordering::Relaxed);
}

/// The main thread's waits behind the steps since the last completion, from 0 again: the max (ns)
/// and the trace's words.
pub(super) fn rt_main_wait_take() -> (u64, String) {
    let n = RT_MAIN_WAIT[0].swap(0, Ordering::Relaxed);
    let sum = RT_MAIN_WAIT[1].swap(0, Ordering::Relaxed);
    let max = RT_MAIN_WAIT[2].swap(0, Ordering::Relaxed);
    let ms = |v: u64| v as f64 / 1e6;
    (max, format!("main waited behind its steps and publishes {n}x, max {:.2} ms, sum {:.1} ms (run max {:.2} ms, run {}x {:.1} ms)", ms(max), ms(sum), ms(RT_MAIN_WAIT[3].load(Ordering::Relaxed)), RT_MAIN_WAIT[4].load(Ordering::Relaxed), ms(RT_MAIN_WAIT[5].load(Ordering::Relaxed))))
}

/// Counts a reach step on the owner while it lives (RT_STEPS_ON).
pub(super) struct RtStepOn;

impl RtStepOn {
    pub(super) fn enter() -> RtStepOn {
        RT_STEPS_ON.fetch_add(1, Ordering::Relaxed);
        RtStepOn
    }
}

impl Drop for RtStepOn {
    fn drop(&mut self) {
        RT_STEPS_ON.fetch_sub(1, Ordering::Relaxed);
    }
}

/// owner wall ns one reach step may take before the program's requests get the owner back
pub(super) const RT_STEP_NS: u64 = 2_000_000;

/// RT_KEEP for a scope (the reach's builds off the owner set it in their take and install, which
/// run on the owner).
/// A back end handed from the owner's step to a reach build (realtime_split). A BackWork reads only
/// what its front handed it and runs on any thread (as a lazy compile's runs on the requesting
/// one), so it may wait in the reach's state between them.
pub(super) struct RtBack(pub(super) BackWork);

// SAFETY: see above: the front's result is owned by the work, and no unit state is read until
// its finish, which is a publish on the owner
unsafe impl Send for RtBack {}

pub(super) struct RtKeepOn(pub(super) bool);

impl RtKeepOn {
    pub(super) fn on() -> Self {
        RtKeepOn(RT_KEEP.with(|k| k.replace(true)))
    }
}

impl Drop for RtKeepOn {
    fn drop(&mut self) {
        let _ = RT_KEEP.try_with(|k| k.set(self.0));
    }
}

pub(super) const RT_GIVE_NAMES: [&str; 6] = ["take bailed", "busy", "front failed", "patched", "panic", "no O3 code"];

pub(super) const RT_PH_NAMES: [&str; 8] = ["prepare", "enqueue", "flight", "rir", "record", "install", "spec enqueue", "walk"];

/// The longest publish: wall ns, CPU ns, kind, slot, round, bailed, its phases.
#[derive(Clone, Copy)]
pub(super) struct RtPubTop { pub(super) wall: u64, pub(super) cpu: u64, pub(super) kind: usize, pub(super) id: u32, pub(super) round: u32, pub(super) bailed: bool, pub(super) ph: [u64; 8] }

/// Times a phase of a reach build's publish (RT_PH_NAMES `i`) into RT_PH.
pub(super) struct RtPh(pub(super) usize, pub(super) u64);

impl Drop for RtPh {
    fn drop(&mut self) {
        let dt = wall_ns() - self.1;
        let _ = RT_PH.try_with(|p| if let Some(mut a) = p.get() {
            a[self.0] += dt;
            p.set(Some(a));
        });
    }
}

/// Phase `i` of a reach build's publish, timed while the guard lives (nothing outside one).
pub(super) fn rt_ph(i: usize) -> Option<RtPh> {
    RT_PH.try_with(|p| p.get().is_some()).unwrap_or(false).then(|| RtPh(i, wall_ns()))
}

pub(super) const RT_KIND_NAMES: [&str; 9] = ["given", "walk", "notes", "vtables", "static", "named", "cross", "symbols", "taken"];

/// Times one item of a reach step into RT_KIND_MAX (on drop: an item that `continue`s counts),
/// and the longest item of all with its slot and why the owner ran it (RT_ITEM_TOP).
pub(super) struct RtItem { pub(super) kind: usize, pub(super) t0: u64, pub(super) id: u32, pub(super) why: u8 }

impl RtItem {
    pub(super) fn new(kind: usize) -> RtItem {
        RtItem { kind, t0: wall_ns(), id: u32::MAX, why: u8::MAX }
    }
    pub(super) fn at(&mut self, id: u32, why: u8) {
        (self.id, self.why) = (id, why);
    }
}

impl Drop for RtItem {
    fn drop(&mut self) {
        let dt = wall_ns() - self.t0;
        RT_KIND_MAX[self.kind].fetch_max(dt, Ordering::Relaxed);
        let mut top = RT_ITEM_TOP.lock().unwrap_or_else(|e| e.into_inner());
        if dt > top.0 {
            *top = (dt, self.kind, self.id, self.why);
        }
    }
}

/// Times a reach build's publish body (RT_PUB `k`) on the owner: wall, CPU and phases, and the
/// main thread's requests asked meanwhile count as waits behind the reach (RT_STEPS_ON).
pub(super) struct RtPub { pub(super) k: usize, pub(super) w0: u64, pub(super) c0: u64, pub(super) id: u32, pub(super) round: u32 }

impl RtPub {
    pub(super) fn start(k: usize, id: u32, round: u32) -> RtPub {
        RT_STEPS_ON.fetch_add(1, Ordering::Relaxed);
        let _ = RT_PH.try_with(|p| p.set(Some([0; 8])));
        RtPub { k, w0: wall_ns(), c0: cpu_ns(), id, round }
    }
}

impl Drop for RtPub {
    fn drop(&mut self) {
        let (dt, cpu) = (wall_ns() - self.w0, cpu_ns().saturating_sub(self.c0));
        RT_STEPS_ON.fetch_sub(1, Ordering::Relaxed);
        let ph = RT_PH.try_with(|p| p.take()).ok().flatten().unwrap_or([0; 8]);
        for (i, &v) in ph.iter().enumerate() {
            RT_PH_SUM[i].fetch_add(v, Ordering::Relaxed);
        }
        let k = self.k;
        RT_PUB[k][0].fetch_add(1, Ordering::Relaxed);
        RT_PUB[k][1].fetch_add(dt, Ordering::Relaxed);
        RT_PUB[k][2].fetch_add(cpu, Ordering::Relaxed);
        // (a take that bails unwinds: publish_or_bail)
        let bailed = std::thread::panicking();
        if k == 1 {
            let t = &RT_TAKE[bailed as usize][(self.round > 1) as usize];
            t[0].fetch_add(1, Ordering::Relaxed);
            t[1].fetch_add(dt, Ordering::Relaxed);
        }
        if RT_PUB_MAX.fetch_max(dt, Ordering::Relaxed) < dt {
            *RT_PUB_TOP.lock().unwrap_or_else(|e| e.into_inner()) = RtPubTop { wall: dt, cpu, kind: k, id: self.id, round: self.round, bailed, ph };
        }
    }
}

/// std::relax::realtime_holes: the holes in the real-time set found so far (RT_HOLES).
pub(crate) extern "C" fn __relax_realtime_holes() -> u64 {
    RT_HOLES.load(Ordering::Relaxed)
}

pub(super) fn with_rt<R>(f: impl FnOnce(&mut RealTime) -> R) -> R {
    let mut g = REALTIME.lock().unwrap_or_else(|e| e.into_inner());
    crate::zone_alloc::kept_with(|| f(g.get_or_insert_with(Default::default)))
}

impl RealTime {
    fn register(&mut self, marker: (u64, u64), typed: bool, timed: bool) -> u64 {
        if !typed && !timed {
            if let Some(&Some(ticket)) = self.pool_open.get(&marker) { return ticket; }
        }
        let ticket = RT_TICKET.fetch_add(1, Ordering::AcqRel) + 1;
        if typed {
            self.added = ticket;
            self.pool_open.remove(&marker);
        } else {
            let advisory = self.pool_open.entry(marker).or_default();
            self.pool_waits.insert(ticket, marker);
            if !timed { *advisory = Some(ticket); }
        }
        ticket
    }

    fn expire(&mut self, ticket: u64) {
        self.pool_waits.remove(&ticket);
        if RT_DONE.load(Ordering::Acquire) >= ticket { return; }
        let mut start = ticket;
        if let Some((&lo, &hi)) = self.expired.range(..=ticket).next_back() {
            if hi >= ticket { return; }
            if hi + 1 == ticket { start = lo; }
        }
        let end = self.expired.remove(&ticket.saturating_add(1)).unwrap_or(ticket);
        self.expired.insert(start, end);
    }

    /// Keep only outstanding waits. A deferred pool may run forever
    /// without a typed reach to retire these tickets in realtime_done.
    fn deadline(&mut self, ticket: u64, now: u64) -> u64 {
        if let Some(&due) = self.deadlines.get(&ticket) {
            if now < due { return due; }
        }
        let mut pending = std::mem::take(&mut self.deadlines);
        pending.retain(|&t, at| {
            if *at > now { return true; }
            self.expire(t);
            false
        });
        self.deadlines = pending;
        if let Some(advisory) = self.pool_waits.get(&ticket).and_then(|key| self.pool_open.get_mut(key)) {
            if *advisory == Some(ticket) { *advisory = None; }
        }
        if self.expired.range(..=ticket).next_back().is_some_and(|(_, &hi)| hi >= ticket)
            || !self.pool_waits.contains_key(&ticket) && RT_DONE.load(Ordering::Acquire) >= ticket {
            return now;
        }
        let at = now.saturating_add(rt_wait_ns());
        self.deadlines.insert(ticket, at);
        at
    }

    fn timeout(&mut self, ticket: u64) -> Option<Arc<Wake>> {
        let wake = self.wakes.remove(&ticket)?;
        self.expire(ticket);
        self.deadlines.remove(&ticket);
        Some(wake)
    }
}

fn notify_realtime() {
    drop(RT_DONE_WAKE.0.lock().unwrap_or_else(|e| e.into_inner()));
    RT_DONE_WAKE.1.notify_all();
}

impl Wake {
    /// One run thread owns the callback through typed completion or its
    /// absolute deadline. It drops the wait lock before touching the reach.
    fn start(wake: usize, due: u64) -> Arc<Self> {
        let scope = crate::domain::callback();
        let pending = crate::zone_alloc::kept_with(Arc::<Self>::default);
        let timer = pending.clone();
        crate::run_threads::on_end(notify_realtime);
        crate::run_threads::spawn("run-rt-wake", move || {
            let mut guard = RT_DONE_WAKE.0.lock().unwrap_or_else(|e| e.into_inner());
            while !timer.ready.load(Ordering::Acquire) && !crate::run_threads::ending() {
                let wait = due.saturating_sub(wall_ns());
                if wait == 0 { break; }
                guard = RT_DONE_WAKE.1.wait_timeout(guard, std::time::Duration::from_nanos(wait))
                    .unwrap_or_else(|e| e.into_inner()).0;
            }
            drop(guard);
            if crate::run_threads::ending() { return; }
            if !timer.ready.load(Ordering::Acquire) {
                let ticket = *timer.ticket.get_or_init(|| 0);
                if ticket != 0 { let _ = with_rt(|rt| rt.timeout(ticket)); }
                if rt_trace() {
                    eprintln!("relax rt: ticket {} due after {} ms with the reach still running: the callback starts now", ticket, rt_wait_ns() / 1_000_000);
                }
            }
            call_wake(scope, wake);
        }).expect("relax: cannot start real-time wake thread");
        pending
    }
}

// The reach uses program slot numbers. Macro units have their own slots
// and can be retired while a queued program step is waiting on the owner.
pub(super) fn realtime_program() -> Option<*mut Unit> {
    let up = cur_unit();
    // SAFETY: the calling thread holds its active unit for this call.
    if up.is_null() || unsafe { (*up).aux } { None } else { Some(up) }
}

fn post_realtime_step(up: *mut Unit) {
    // A reach may compile or run an initializer. Only serve it outside nested owner waits.
    let upn = up as usize;
    owner::post_queued(owner::Class::Program, move || unsafe { realtime_step(upn as *mut Unit) });
}

pub(super) fn realtime_resume_urgent() {
    // First present releases queued work. Only an actual realtime thread
    // needs a frontend for a pool marker whose ticket nobody has used.
    resume_realtime(if rt_live() { Resume::Strict } else { Resume::Startup });
}

enum Resume { Startup, Deadline(u64), Strict }

fn pool_deadline(u: &Unit) -> bool {
    u.hydrate.state() == HydrateState::Deferred && !u.hydrate.is_urgent()
        && u.hydrate.pool_bridge().is_some_and(|b| b.complete_o3 && !b.staged())
}

pub(super) fn realtime_prefetch_batch() -> Option<(crate::fxhash::HashSet<u32>, u64)> {
    with_rt(|rt| {
        let job = rt.pool_prefetch.as_mut()?;
        job.worker.get_or_insert_with(std::thread::current);
        (!job.roots.is_empty()).then(|| (std::mem::take(&mut job.roots), std::mem::take(&mut job.due)))
    })
}

fn end_prefetch() {
    let rt = REALTIME.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(worker) = rt.as_ref().and_then(|rt| rt.pool_prefetch.as_ref()).and_then(|job| job.worker.as_ref()) {
        worker.unpark();
    }
}

fn resume_realtime(demand: Resume) {
    let Some(up) = realtime_program() else { return };
    // SAFETY: the calling thread holds its active unit through this call.
    let warm = matches!(demand, Resume::Deadline(_)) && !rt_live() && RT_ARMED.load(Ordering::Acquire) == 0
        && unsafe { pool_deadline(&*up) };
    let (post, open, start) = with_rt(|rt| {
        rt.urgent = true;
        let post = std::mem::take(&mut rt.deferred_startup) && !std::mem::replace(&mut rt.scheduled, true);
        let start = warm && matches!(demand, Resume::Deadline(due) if wall_ns() < due && rt.schedule_prefetch(due));
        (post, !rt.pool_open.is_empty(), start)
    });
    // The urgency hook can re-enter, so release the reach lock first.
    if open && !warm && !matches!(demand, Resume::Startup) { request_realtime_front(); }
    if start {
        crate::run_threads::on_end(end_prefetch);
        // SAFETY: the run keeps the program unit pinned through run-thread
        // teardown. No callback waits for this speculation or its owner calls.
        if !unsafe { pool_demand::prefetch_realtime(up) } {
            with_rt(|rt| {
                if let Some(job) = rt.pool_prefetch.take() { rt.pool_hints.extend(job.roots); }
            });
        }
    }
    if post { post_realtime_step(up); }
}

fn request_realtime_front() {
    let Some(up) = realtime_program() else { return };
    // SAFETY: the calling thread holds its active unit through this call.
    let gate = unsafe { &(&*up).hydrate };
    if !gate.is_ready() && !gate.is_urgent() && gate.pool_bridge().is_some() {
        pool_demand::urgent(gate, HydrateDemand::Host);
    }
}

/// std::relax::realtime: `root` is the address of `__realtime_root::<T>` (its slot names T), `data`
/// the value's address, `meta` a trait object's vtable (0: sized), `wake` the program's fn called
/// (on a thread of its own) once the reach is compiled. The roots are taken now (the value is only
/// read during this call), the reach is compiled in owner steps: the caller does not wait for it.
/// The ticket (0: nothing to wait for) is done when __relax_realtime_ready says so.
pub(super) extern "C" fn __relax_realtime(root: usize, data: usize, meta: usize, wake: usize) -> u64 {
    crate::jit::host_boundary("__relax_realtime", move || {
        let Some(up) = realtime_program() else { return 0 };
        // The wait includes time in the owner queue. If the timer wins
        // before registration, zero records that it took the wake itself.
        let timer = (wake != 0).then(|| {
            let start = wall_ns();
            (Wake::start(wake, start.saturating_add(rt_wait_ns())), start)
        });
        // SAFETY: the calling thread holds its active unit for this call.
        unsafe { name_realtime_root(up, root as u64) };
        let upn = up as usize;
        let (ticket, deadline) = owner::call(owner::Class::Program, move || {
            // A completed walk can release every earlier ticket. Assign
            // tickets in mark order, including when a caller jumps the queue.
            // SAFETY: this synchronous owner turn holds the caller's borrow.
            let (target, typed) = unsafe { realtime_mark(upn as *mut Unit, root as u64, data as u64, meta as u64, wake) };
            with_rt(|rt| {
                let ticket = rt.register((root as u64, target), typed, timer.is_some());
                let deadline = timer.map(|(pending, start)| {
                    if pending.ticket.set(ticket).is_err() {
                        rt.expire(ticket);
                        return start.saturating_add(rt_wait_ns());
                    }
                    rt.wakes.insert(ticket, pending);
                    rt.deadline(ticket, start)
                });
                (ticket, deadline)
            })
        });
        // A no-wake mark alone is advisory. Check for an active realtime
        // thread after publishing pool_open so a concurrent start sees it
        // or we see the thread. Strict admission still needs a typed walk.
        if let Some(due) = deadline {
            resume_realtime(Resume::Deadline(due));
        } else if rt_live() || RT_ARMED.load(Ordering::Acquire) != 0 {
            request_realtime_front();
        }
        ticket
    })
}

/// std::relax::realtime's ticket is ready: everything its mark reaches is compiled, or the caller
/// waited RT_WAIT_NS for it (audio starts promptly; what is not compiled yet then compiles on its
/// first call there, reported: a click beats no audio).
pub(super) extern "C" fn __relax_realtime_ready(ticket: u64) -> bool {
    crate::jit::host_boundary("__relax_realtime_ready", move || {
        let done = || RT_DONE.load(Ordering::Acquire) >= ticket && realtime_program().is_none_or(|up| {
            // SAFETY: this call holds the active program unit.
            unsafe { &*up }.hydrate.pool_bridge().is_none() || with_rt(|rt| !rt.pool_waits.contains_key(&ticket))
        });
        if done() { return true; }
        if ticket > RT_TICKET.load(Ordering::Acquire) { return false; }
        let deadline = with_rt(|rt| rt.deadline(ticket, wall_ns()));
        resume_realtime(Resume::Deadline(deadline));
        wall_ns() >= deadline || done()
    })
}

/// std::relax::Realtime::compiled: the strict ready. Everything the mark reaches is compiled and
/// nothing real-time code can reach waits for a compile: never true because a wait ran out.
pub(crate) extern "C" fn __relax_realtime_compiled(ticket: u64) -> bool {
    crate::jit::host_boundary("__relax_realtime_compiled", move || {
        resume_realtime(Resume::Strict);
        RT_DONE.load(Ordering::Acquire) >= ticket && realtime_pending() == 0
            && realtime_program().is_none_or(|up| unsafe { pool_demand::realtime_pool_ready(up, false) })
    })
}

/// std::relax::Realtime::lazy: how many fns real-time code can reach that would still compile on
/// their first call (0: none), at least 1 while the mark's own reach is not done.
pub(crate) extern "C" fn __relax_realtime_lazy(ticket: u64) -> u32 {
    crate::jit::host_boundary("__relax_realtime_lazy", move || {
        resume_realtime(Resume::Strict);
        let n = realtime_pending();
        let n = if RT_DONE.load(Ordering::Acquire) < ticket || n == 0
            && realtime_program().is_some_and(|up| unsafe { !pool_demand::realtime_pool_ready(up, false) })
        { n.max(1) } else { n };
        n.min(u32::MAX as u64) as u32
    })
}

/// std::relax::realtime_misses: lazy compiles real-time threads met so far (each one stalled the thread).
pub(crate) extern "C" fn __relax_realtime_misses() -> u64 {
    RT_LAZY.load(Ordering::Relaxed)
}

pub(super) fn arm_pool(slots: &std::collections::HashSet<u32>) -> bool {
    with_rt(|rt| {
        if slots.iter().any(|id| rt.building.contains_key(id) || rt.out.contains_key(id)
            || rt.failed.contains(id) || rt.held.contains(id)) { return false; }
        rt.pool_held.extend(slots);
        RT_PINNED.fetch_add(1, Ordering::AcqRel);
        RT_ARMED.fetch_add(1, Ordering::AcqRel);
        true
    })
}

pub(super) fn disarm_pool() {
    with_rt(|rt| if RT_PINNED.fetch_sub(1, Ordering::AcqRel) == 1 { rt.pool_held.clear(); });
    disarm();
}

fn disarm() {
    if RT_ARMED.fetch_sub(1, Ordering::AcqRel) == 1 { crate::reload::realtime_disarmed(); }
}

/// std::relax::Realtime::arm (on) and the drop of its guard (off): while any root is armed, a live
/// patch that would replace real-time code is held (refused, then applied at the last disarm).
pub(crate) extern "C" fn __relax_realtime_arm(on: bool) {
    crate::jit::host_boundary("__relax_realtime_arm", move || {
        let Some(up) = realtime_program() else { return };
        if unsafe { (&*up).hydrate.pool_bridge().is_some() } {
            // The std ABI returns no token for a refused arm. Guards can
            // drop out of order, so preserve every successful pin until
            // the last matching drop, including across a refused request.
            // A refused arm holds edits all the same (realtime_frozen), from before its walk.
            if on {
                with_rt(|rt| {
                    rt.pool_guards += 1;
                    rt.pool_unpinned += 1;
                });
                RT_ARMED.fetch_add(1, Ordering::AcqRel);
                resume_realtime(Resume::Strict);
                let pinned = realtime_pending() == 0 && RT_DONE.load(Ordering::Acquire) >= RT_TICKET.load(Ordering::Acquire)
                    && unsafe { pool_demand::realtime_pool_ready(up, true) };
                if pinned {
                    with_rt(|rt| {
                        rt.pool_unpinned -= 1;
                        rt.pool_pins += 1;
                    });
                    disarm();
                }
            } else {
                let (pins, unpinned) = with_rt(|rt| {
                    rt.pool_guards -= 1;
                    if rt.pool_guards == 0 { (std::mem::take(&mut rt.pool_pins), std::mem::take(&mut rt.pool_unpinned)) } else { (0, 0) }
                });
                for _ in 0..pins { disarm_pool(); }
                for _ in 0..unpinned { disarm(); }
            }
            return;
        }
        if on {
            RT_ARMED.fetch_add(1, Ordering::AcqRel);
            realtime_resume_urgent();
            // the invariant at the arm (a reach still running checks it when it is done)
            if RT_ANY.load(Ordering::Acquire) {
                let upn = up as usize;
                owner::call(owner::Class::Program, move || unsafe {
                    // (a reach whose builds are out runs too, with no step posted)
                    if !with_rt(|rt| rt.scheduled || !rt.out.is_empty()) && realtime_audit(upn as *mut Unit, "arm", true) {
                        realtime_reach_queued(upn as *mut Unit, Vec::new(), "hole");
                    }
                });
            }
        } else {
            disarm();
        }
    })
}

/// What real-time code can reach that a call would still compile: the reach's work left (slots to
/// walk, slots whose build is out, call-site notes and matching vtable words to follow, the
/// new callees of new code) and the set's slots whose compile failed. The reach is one walk for every mark (a slot two roots reach is
/// walked once), so this is the whole real-time set's answer: never 0 while something on any root's path is lazy.
///
/// The queues realtime_drain empties are read first: it adds their work to the reach before it
/// takes them off, so a read never falls between the two (a vtable made just now is counted in
/// one or the other).
pub(super) fn realtime_pending() -> u64 {
    let queued = RT_PENDING.lock().unwrap_or_else(|e| e.into_inner()).len() as u64;
    queued + with_rt(|rt| {
        // (the thunk scan runs once a signature is both called and crossing: RT_SIGS)
        let symbols = RT_SIGS.load(Ordering::Acquire) && unsafe { cur_unit().as_ref() }.is_some_and(|u| rt.thunks_scanned < u.syms.thunk_count());
        (rt.pool_open.len() + rt.todo.len() + rt.out.len() + rt.new_notes.len() + rt.new_statics.len() + rt.new_named.len() + rt.x_todo.len() + rt.x_roots.len() + rt.x_vts.len() + rt.held.len() + rt.failed.len()) as u64
            + rt.scheduled as u64 + rt.deferred_startup as u64 + symbols as u64 + !rt.taken_backlog.is_empty() as u64
            + !rt.hash_backlog.is_empty() as u64
    })
}

/// A live patch would replace code of `slots` (compiled ones and lazy ones it rebuilds): while a
/// real-time root is armed, the first of them in the real-time set holds the patch (the line says why).
pub(crate) fn realtime_frozen(u: &Unit, slots: &[u32]) -> Option<String> {
    if RT_ARMED.load(Ordering::Acquire) == 0 {
        return None;
    }
    let hit = with_rt(|rt| slots.iter().copied().find(|s| rt.seen.contains(s) || rt.pool_held.contains(s)));
    let (id, is) = match hit {
        Some(id) => (id, "is"),
        None => (*slots.first().filter(|_| realtime_unread(u))?, "may be"),
    };
    Some(format!("frozen: `{}` {is} real-time code and a real-time root is armed (std::relax::Realtime::arm): the edit applies when it is disarmed", short_name(&u.display_name(id))))
}

/// Whether an armed root of a pool's program may reach code that the walk does not know of: the
/// pool's own walk has not pinned it, the typed walk is not done, or a slot it reached has no code
/// yet or no reference record.
fn realtime_unread(u: &Unit) -> bool {
    let Some((open, set)) = with_rt(|rt| (rt.pool_unpinned != 0).then(|| (!rt.pool_open.is_empty(), rt.set.clone()))) else { return false };
    if open || !u.hydrate.is_ready() || u.hydrate.pool_bridge().is_some_and(|b| pool_demand::lookup(b).is_some())
        || realtime_pending() != 0 || RT_DONE.load(Ordering::Acquire) < RT_TICKET.load(Ordering::Acquire) { return true; }
    let code = u.code.read().unwrap_or_else(|e| e.into_inner());
    set.into_iter().map(|id| &u.fns[u.resolve_alias(id) as usize]).any(|f| !f.is_compiled() || code.refs_at(f.code).is_none())
}

/// A sparse front names the marker's root before its owner turn: CodeDB
/// selection never runs on the owner. A failure leaves the mark code-only.
unsafe fn name_realtime_root(up: *mut Unit, root: u64) {
    let Some(id) = (&*up).thunk_slot(root) else { return };
    if let Err(e) = Unit::name_bound_slot(up, id) {
        if rt_trace() { eprintln!("relax rt: root #{id} stays unnamed: {e}"); }
    }
}

/// Returns the callable identity and whether it joined the typed reach.
unsafe fn realtime_mark(up: *mut Unit, root: u64, data: u64, meta: u64, wake: usize) -> (u64, bool) {
    let u = &mut *up;
    let mut roots = Vec::new();
    let mut fn_ptr = false;
    let root_slot = u.thunk_slot(root);
    // A Host restore may attach only a sparse front. A re-submitted
    // marker still needs its actual type before it can retire a root.
    let code_only = u.hydrate.pool_bridge().is_some() && (!u.hydrate.is_ready() || root_slot.is_none_or(|id| {
        matches!(u.fns[id as usize].key(), FnKey::Glue(GLUE_UNNAMED, _))
    }));
    if code_only {
        fn_ptr = u.hydrate.pool_bridge().is_some_and(|b| root_slot.is_some_and(|id| b.fn_ptr_arg(id)));
        if wake != 0 { roots.extend(u.thunk_slot(wake as u64)); }
    } else if let Some(FnKey::Inst(_, args)) = root_slot.map(|r| u.fns[r as usize].key().clone()) {
        if let Some(&t) = args.first() {
            let t = u.tcx.tys.erase_regions(t);
            match u.tcx.tys.kind(t).clone() {
                TyKind::Closure(..) => roots.extend(u.closure_fn_id(t)),
                TyKind::FnPtr(..) => fn_ptr = true,
                TyKind::FnDef(d, a, _) => roots.push(u.fn_id(FnKey::Inst(d, u.tcx.tys.list(a).to_vec()))),
                _ => {}
            }
            if meta == 0 && u.needs_drop_glue(t) {
                roots.push(u.fn_id(FnKey::Glue(GLUE_DROP, t)));
            }
        }
    }
    // SAFETY: __realtime_root<T> and the borrowed &T come from the same
    // marker. Only the exact T = fn pointer type, proven by the authenticated
    // dictionary or the attached frontend, permits this one-word read.
    let target = if fn_ptr && meta == 0 && data != 0 {
        let entry = crate::syms::read_ptr(u, data);
        roots.extend(u.thunk_slot(entry));
        entry
    } else { meta };
    let prefetch = code_only && pool_deadline(u);
    // An explicitly marked object's methods and supertrait methods are entry points.
    if meta != 0 && (!code_only || prefetch) {
        crate::syms::data_thunks(u, meta, &mut roots);
    }
    if code_only {
        // The borrow ends here. Retain the callable or metadata identity,
        // never the address of the borrow or the value behind a trait object.
        if prefetch { with_rt(|rt| rt.pool_hints.extend(roots)); }
        return (target, false);
    }
    // the value marked: a trait object's is the concrete type behind its vtable, not every type
    // of its trait (the UI waker's `dyn Fn()` is one closure, not each `dyn Fn()` of the program)
    let value: Vec<TyId> = match root_slot.map(|r| u.fns[r as usize].key().clone()) {
        _ if meta != 0 => realtime_vtable_self_types(u, meta),
        Some(FnKey::Inst(_, args)) => args.first().map(|&t| u.tcx.tys.erase_regions(t)).into_iter().collect(),
        _ => Vec::new(),
    };
    realtime_cross_sources(u, &roots, &value);
    realtime_reach_queued(up, roots, "mark");
    (target, true)
}

/// Adds `roots` to the reach and schedules its next owner step.
pub(crate) unsafe fn realtime_reach_queued(up: *mut Unit, roots: Vec<u32>, why: &'static str) {
    if (*up).aux { return; }
    RT_ANY.store(true, Ordering::Release);
    let post = with_rt(|rt| {
        if !rt.scheduled && !rt.deferred_startup && rt.held.is_empty() && rt.out.is_empty() {
            rt.n0 = rt.set.len();
            rt.notes0 = rt.notes.len();
            rt.compiled = 0;
            rt.ns = 0;
            rt.items = 0;
            rt.gave_at = 0;
            rt.give_gap_max = 0;
            rt.why = why;
            rt.began = wall_ns();
        }
        let origin = rt.origin(why);
        for id in roots { rt.queue(id, RtWay::Direct, origin); }
        if !rt.scheduled && !rt.urgent && (why == "mark" || rt.deferred_startup)
            && LIVE_NEEDS_PRESENT.load(Ordering::Acquire) && !FIRST_PRESENT.load(Ordering::Acquire)
            && RT_ARMED.load(Ordering::Acquire) == 0 && !rt_live()
        {
            rt.deferred_startup = true;
            return false;
        }
        rt.deferred_startup = false;
        let post = !rt.scheduled;
        rt.scheduled = true;
        post
    });
    if post {
        post_realtime_step(up);
    }
}

/// One bounded owner step of the reach (see the section comment): compiles and walks slots until
/// the reach is done or RT_STEP_NS passed; the rest is posted behind the program's requests. Done:
/// the set's top tier, the tickets.
pub(super) unsafe fn realtime_step(up: *mut Unit) {
    realtime_step_for(up, RT_STEP_NS);
}

/// realtime_step with `budget` wall ns (u64::MAX: drain all owner work now,
/// realtime_before_install on the owner).
pub(super) unsafe fn realtime_step_for(up: *mut Unit, budget: u64) {
    let _on = RtStepOn::enter();
    let t0 = wall_ns();
    // (the step before gave the owner to main: what that give took, the reserve the next needs)
    with_rt(|rt| {
        if rt.gave_at != 0 {
            let g = t0.saturating_sub(rt.gave_at);
            rt.give_gap_max = rt.give_gap_max.max(g);
            RT_GIVE_GAP[0].fetch_add(1, Ordering::Relaxed);
            RT_GIVE_GAP[1].fetch_add(g, Ordering::Relaxed);
            rt.gave_at = 0;
        }
    });
    // The owner can take over builds, but cannot join a pool flight or select CodeDB
    // records. Those workers need an owner turn themselves.
    let sync = budget == u64::MAX;
    if sync {
        with_rt(|rt| {
            let out: Vec<u32> = rt.out.iter().filter_map(|(&id, w)| matches!(w, RtWork::Build(..)).then_some(id)).collect();
            rt.given.extend(out);
        });
    }
    let mut compiled = 0u64;
    // the step ends at its budget, or after an item when the main thread asks the owner and every
    // ticket not done still makes its due at the reach's pace with this give's time to spare:
    // main's request goes first (the next step is posted behind it). What the reach still needs is
    // its items left at its pace so far -- wall time since it began per item, the owner's other
    // work between its steps included, so the gives slow the projection that allows them -- its
    // builds out at the mean publish time per build, and one step; a give takes what the longest
    // one of this reach took (the run's mean before its first). A step that keeps the owner for a
    // due keeps it to its budget (no projection per item: a warm launch's reach asked 50k times).
    // (Yielding at every request held a warm launch's ticket to 380-407 ms, past its 300 ms due;
    // running to the budget held main 103-108 times, 255 ms in all; the mean item time without the
    // gives let one launch of 5.3k links give 297 times and slip to 373 ms; the pace alone, with
    // gives of up to 18 ms in a few ms of slack, 356-402 ms, 11-19/20.) The earlier set's keys still
    // to resolve and the slots they resolved to are links to come: counted as items left (not
    // counting them, a warm launch of 5.3k links gave 664 times while its 5.4k keys loaded, 0
    // items left, and its ticket came 385 ms after its mark, 11-19).
    let mut items = 0u32;
    let (began, items0) = with_rt(|rt| (rt.began, rt.items));
    let mut kept = false;
    let mut gave = false;
    let mut over = |items: u32| {
        let now = wall_ns();
        if now - t0 >= budget { return true; }
        if sync || items == 0 || kept { return false; }
        let main = owner::main_waiting();
        if !main && !owner::program_waiting() { return false; }
        let done = RT_DONE.load(Ordering::Acquire);
        let (due, left, out, longest) = with_rt(|rt| {
            let due = rt.deadlines.iter().filter_map(|(&t, &at)| (t > done).then_some(at)).min();
            (due, (rt.todo.len() + rt.given.len()) as u64, rt.out.len() as u64, rt.give_gap_max)
        });
        if !main { return due.is_none(); }
        let pace = now.saturating_sub(began) / (items0 + items as u64).max(1);
        let installs = RT_PUB[2][0].load(Ordering::Relaxed);
        let per_build = if installs == 0 { pace } else { (0..3).map(|k| RT_PUB[k][1].load(Ordering::Relaxed)).sum::<u64>() / installs };
        let reserve = match RT_GIVE_GAP[0].load(Ordering::Relaxed) {
            0 => longest.max(RT_STEP_NS),
            n => longest.max(RT_GIVE_GAP[1].load(Ordering::Relaxed) / n),
        };
        let need = left * pace + out * per_build + RT_STEP_NS + reserve;
        let give = due.is_none_or(|d| now + need < d);
        RT_MAIN_ASKED[give as usize].fetch_add(1, Ordering::Relaxed);
        kept = !give;
        gave = give;
        give
    };
    let mut batch = [0; RT_SIG_BATCH];
    let mut waiting = false;
    let done = loop {
        if over(items) {
            break false;
        }
        items += 1;
        enum Next {
            Given(u32),
            Walk(u32, bool),
            Notes(Vec<u32>),
            Vtables,
            Static(u32),
            Named(Vec<(u64, String)>),
            Cross,
            HashBacklog(usize),
            Taken(usize),
            Symbols(usize),
            Done,
        }
        let next = with_rt(|rt| {
            if let Some(id) = rt.given.pop() {
                if matches!(rt.out.get(&id), Some(RtWork::Pool)) {
                    rt.out.remove(&id);
                    rt.give_why.remove(&id);
                    return Next::Walk(id, true);
                }
                return Next::Given(id);
            }
            if let Some(id) = rt.todo.pop() {
                return Next::Walk(id, false);
            }
            if !rt.new_notes.is_empty() {
                return Next::Notes(std::mem::take(&mut rt.new_notes));
            }
            let syms = &(&*up).syms;
            if rt.vt_cursor < syms.vtable_count() { return Next::Vtables; }
            if !rt.hash_backlog.is_empty() { return Next::HashBacklog(pop_slot_batch(&mut rt.hash_backlog, &mut batch)); }
            if let Some(d) = rt.new_statics.pop() { return Next::Static(d); }
            if !rt.new_named.is_empty() { return Next::Named(std::mem::take(&mut rt.new_named)); }
            if !rt.x_todo.is_empty() || !rt.x_roots.is_empty() || !rt.x_vts.is_empty() { return Next::Cross; }
            if !rt.taken_backlog.is_empty() { return Next::Taken(pop_slot_batch(&mut rt.taken_backlog, &mut batch)); }
            if RT_SIGS.load(Ordering::Acquire) && rt.thunks_scanned < syms.thunk_count() { return Next::Symbols(rt.sym_cursor); }
            // Stop in the same turn that found the queues empty. A pool worker
            // giving back a slot must either be seen above or post the next step.
            waiting = !rt.held.is_empty() || !rt.out.is_empty();
            if waiting { rt.scheduled = false; }
            Next::Done
        });
        let mut item = RtItem::new(match &next {
            Next::Given(_) => 0,
            Next::Walk(..) => 1,
            Next::Notes(_) => 2,
            Next::Vtables => 3,
            Next::Static(_) => 4,
            Next::Named(_) => 5,
            Next::Cross => 6,
            Next::Symbols(_) | Next::Done => 7,
            Next::Taken(_) | Next::HashBacklog(_) => 8,
        });
        match next {
            Next::Walk(id, probed) => {
                // a diverging fn (a panic, an abort) ends the callback's normal path: it stays lazy
                if (id as usize) >= (&*up).fns.len() || realtime_cut(&*up, id) {
                    with_rt(|rt| { rt.unsure.remove(&id); rt.queued.remove(&id) });
                    continue;
                }
                if let Some(from) = with_rt(|rt| rt.unsure.remove(&id)) {
                    RT_HOLES.fetch_add(1, Ordering::Relaxed);
                    let u = &*up;
                    eprintln!("relax rt: hole: new code of real-time `{}` was installed before the walk of `{}`, which it references",
                        short_name(&u.fns[from as usize].name()), short_name(&u.fns[id as usize].name()));
                }
                // Every source of slots (including installed references and vtable words)
                // comes through here. A hit can be walked without ever decoding its key.
                let u = &*up;
                let f = &u.fns[id as usize];
                if !probed && !f.is_compiled() && u.hydrate.pool_bridge().is_some_and(|b| (id as usize) < b.slot_count())
                    && u.hydrate.is_ready() && queue::takes_jobs() {
                    with_rt(|rt| rt.out.insert(id, RtWork::Pool));
                    SPEC_UNIT.store(up, Ordering::Release);
                    reach_queue(up, id);
                    continue;
                }
                let Some((way, origin)) = realtime_take(id) else { continue };
                // A failed or cancelled selection must leave the lazy thunk intact.
                if !f.is_compiled() && matches!(f.key(), FnKey::Glue(GLUE_UNNAMED, _)) {
                    with_rt(|rt| rt.failed.insert(id));
                    continue;
                }
                // its build goes off the owner; its walk is that build's install
                item.at(id, 8);
                if !sync {
                    match realtime_send(up, id) {
                        Ok(()) => {
                            with_rt(|rt| rt.out.insert(id, RtWork::Build(way, origin)));
                            item.at(u32::MAX, u8::MAX);
                            continue;
                        }
                        Err(why) => item.at(id, why),
                    }
                }
                let was = (&*up).fns[id as usize].is_compiled();
                if realtime_walked(up, id, way, origin) && !was {
                    compiled += 1;
                    RT_OFF[3].fetch_add(1, Ordering::Relaxed);
                }
            }
            Next::Given(id) => {
                // (a build off the owner gave it back, or this reach runs whole here)
                let Some(RtWork::Build(way, origin)) = with_rt(|rt| rt.out.remove(&id)) else { continue };
                let why = with_rt(|rt| rt.give_why.remove(&id));
                item.at(id, why.map_or(8, |w| 9 + w));
                // (the whole reach here: a back end whose fronts the owner made runs here too)
                if let Some(RtBack(w)) = with_rt(|rt| rt.backs.remove(&id)) {
                    let _keep = RtKeepOn::on();
                    let mut guard = FlightGuard::new(up, w.slots.clone());
                    let d = w.run();
                    let _ = split_finish(up, d, &mut guard);
                }
                // its take bailed off the owner (a wait for another build, a front only the owner
                // makes): the owner makes its fronts, its back end goes off the owner again
                if !sync && matches!(why, Some(0 | 2)) && realtime_split(up, id, way, origin) {
                    continue;
                }
                let was = (&*up).fns[id as usize].is_compiled();
                if realtime_walked(up, id, way, origin) && !was {
                    compiled += 1;
                    RT_OFF[3].fetch_add(1, Ordering::Relaxed);
                }
            }
            Next::Notes(notes) => {
                let mut notes = notes.into_iter();
                while let Some(id) = notes.next() {
                    realtime_note(&*up, id);
                    if over(items) {
                        with_rt(|rt| rt.new_notes.extend(notes));
                        break;
                    }
                }
            }
            Next::Vtables => { realtime_index_vtables(&*up); }
            Next::Static(d) => {
                if with_rt(|rt| rt.statics.insert(d)) {
                    let u = &*up;
                    let d = DefId(d);
                    let slots = crate::syms::static_initial_thunks(u, d, u.rt_static_initials.get(&d).copied(), false);
                    realtime_index_candidates(u, &slots);
                    // (no static or thread-local is a crossing source: one names neither the
                    // direction nor the value. A handoff through one is marked where it is
                    // installed, std::relax::realtime, or met once as a counted miss, whose slot
                    // becomes a recorded root.)
                }
            }
            Next::Named(vts) => {
                let u = &*up;
                with_rt(|rt| {
                    for (addr, name) in vts {
                        if !rt.named.insert(addr) { continue; }
                        for key in crate::syms::vtable_name_keys(&name) {
                            rt.called_words(u, addr, key, false, key);
                            if rt.shares.contains(key) { rt.called_words(u, addr, "-", true, key); }
                        }
                    }
                });
            }
            Next::Cross => { realtime_cross_step(&*up); }
            Next::HashBacklog(n) => { realtime_hash_candidates(&*up, &batch[..n]); }
            Next::Taken(n) => { realtime_index_candidates(&*up, &batch[..n]); }
            Next::Symbols(cursor) => {
                let u = &*up;
                let (mut end, mut thunks) = (cursor, 0);
                for (i, kind) in u.syms.kinds_from(cursor) {
                    if let crate::syms::SymKind::Thunk(id) = kind {
                        batch[thunks] = *id;
                        thunks += 1;
                    }
                    end = i + 1;
                    if thunks == RT_SIG_BATCH || (end - cursor) % RT_SIG_BATCH == 0 && over(items) { break; }
                }
                realtime_index_candidates(u, &batch[..thunks]);
                with_rt(|rt| {
                    rt.sym_cursor = end;
                    rt.thunks_scanned += thunks;
                });
            }
            Next::Done => break true,
        }
    };
    let dt = wall_ns() - t0;
    if !sync {
        RT_STEP_MAX.fetch_max(dt, Ordering::Relaxed);
    }
    RT_AHEAD[0].fetch_add(compiled, Ordering::Relaxed);
    RT_AHEAD[1].fetch_add(dt, Ordering::Relaxed);
    let (n0, notes0, total_compiled, ns, why) = with_rt(|rt| {
        rt.compiled += compiled;
        rt.ns += dt;
        rt.items += items as u64;
        if gave {
            rt.gave_at = wall_ns();
        }
        (rt.n0, rt.notes0, rt.compiled, rt.ns, rt.why)
    });
    if waiting { return; }
    // (the invariant, before the tickets are done: a hole the audit finds is walked first)
    let tail0 = wall_ns();
    if !done || realtime_audit(up, "reach", false) {
        if done {
            rt_tail(&[wall_ns() - tail0, 0, 0, 0]);
        }
        // the program's requests that queued meanwhile go first
        post_realtime_step(up);
        return;
    }
    let tail1 = wall_ns();
    let (set_len, grew) = with_rt(|rt| (rt.set.len(), rt.set.len() > n0 || rt.notes.len() > notes0));
    if !grew && total_compiled == 0 {
        let tail2 = wall_ns();
        let t = rt_tail(&[tail1 - tail0, tail2 - tail1, 0, 0]);
        let quiet = RT_QUIET.fetch_add(1, Ordering::Relaxed) + 1;
        let (wait_max, waits) = rt_main_wait_take();
        if rt_trace() && (tail2 - tail0 >= 10_000_000 || quiet % 64 == 0 || wait_max >= 2_000_000) {
            eprintln!("relax rt: {}: nothing new ({} such completions), tail {}; {:.1} ms on the owner in all; {}", why, quiet, t, RT_AHEAD[1].load(Ordering::Relaxed) as f64 / 1e6, waits);
        }
        realtime_done();
        return;
    }
    // the top tier for what is new since the last completion: the set's new slots and the slots
    // whose code changed since (installed, rolled back, restored: `dirty`). An O2 build replaces
    // whatever code a slot has (baseline or O1 code made before it was known to be real-time; the
    // sampler never sees a device's thread, so nothing else would) and is the slot's disk cache
    // entry, so later runs link O2 code at the mark; the O3 tier follows its call counts as
    // anywhere. (The whole set at every completion cost the owner 9.2 s over 180 completions of
    // a cold run of a large app's test binary, 11-18.)
    let (mut slots, dirty) = with_rt(|rt| (rt.set[n0..].to_vec(), std::mem::take(&mut rt.dirty)));
    let new = slots.len();
    realtime_add_dirty(&mut slots, dirty);
    let tail2 = wall_ns();
    realtime_top_tier(up, &slots);
    let tail3 = wall_ns();
    let u = &*up;
    let tail = rt_tail(&[tail1 - tail0, tail2 - tail1, tail3 - tail2, wall_ns() - tail3]);
    if rt_trace() && new > 0 {
        // what the new part of the set is, by crate (an unexpectedly large reach shows here)
        let mut by: crate::fxhash::HashMap<u32, usize> = Default::default();
        for &id in &slots[..new] {
            if let Some(k) = slot_crate(&u.prog, &u.fns, id) {
                *by.entry(k).or_default() += 1;
            }
        }
        let mut v: Vec<(u32, usize)> = by.into_iter().collect();
        v.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        let top: Vec<String> = v.iter().take(12).map(|(k, n)| format!("{} {}", u.prog.syms.str(u.prog.crates[*k as usize].name), n)).collect();
        eprintln!("relax rt: {}: the new slots by crate: {}", why, top.join(", "));
    }
    let (_, waits) = rt_main_wait_take();
    if crate::run::VERBOSE.load(Ordering::Relaxed) || rt_trace() {
        let began = with_rt(|rt| rt.began);
        eprintln!("relax rt: {}: real-time code reaches {} slots ({} new), {} compiled now, {:.1} ms on the owner ({:.1} ms in all), mark to done {:.1} ms; tail {}; {}; {}", why, set_len, new, total_compiled, ns as f64 / 1e6, RT_AHEAD[1].load(Ordering::Relaxed) as f64 / 1e6, wall_ns().saturating_sub(began) as f64 / 1e6, tail, waits, rt_off_summary(u));
    }
    realtime_done();
}

/// Adds the audit, new slots, top tier and disk record times to RT_TAIL after a reach's walk.
/// The trace shows the times for this completion and for the run so far.
pub(super) fn rt_tail(parts: &[u64; 4]) -> String {
    let n = RT_TAIL[0].fetch_add(1, Ordering::Relaxed) + 1;
    let mut all = [0u64; 4];
    for (i, &p) in parts.iter().enumerate() {
        all[i] = RT_TAIL[1 + i].fetch_add(p, Ordering::Relaxed) + p;
    }
    let ms = |v: u64| v as f64 / 1e6;
    format!(
        "{:.1} ms (audit {:.1}, new slots {:.1}, top tier {:.1}, record {:.1}); {} tails so far {:.1} ms (audit {:.1}, new slots {:.1}, top tier {:.1}, record {:.1})",
        ms(parts.iter().sum()), ms(parts[0]), ms(parts[1]), ms(parts[2]), ms(parts[3]),
        n, ms(all.iter().sum()), ms(all[0]), ms(all[1]), ms(all[2]), ms(all[3])
    )
}

/// Adds the dirty slots in slot order. The new range is already unique and keeps its reach order.
pub(super) fn realtime_add_dirty(new: &mut Vec<u32>, dirty: Vec<u32>) {
    if dirty.is_empty() {
        return;
    }
    let mut older: crate::fxhash::HashSet<u32> = dirty.into_iter().collect();
    for id in new.iter() {
        older.remove(id);
    }
    let n = new.len();
    new.extend(older);
    new[n..].sort_unstable();
}

/// The real-time set's invariant, checked when a reach is done and at an arm: the code of every
/// slot of the set has a reference record, all it references is in the set (or diverges: the walk
/// stops there) -- compiled ahead, or counted among the failed --, every call-site note it carries
/// was read, and no body of the set has an indirect call lowering left without a note
/// (Unit::rt_unnoted). A hole is said (the slot, its code's tier and origin, the reference),
/// counted (std::relax::realtime_holes), and a slot or note is queued for the walk; true: some
/// were. Each code body of a slot is checked once (`audited`); `full` checks them all. Owner only.
pub(super) unsafe fn realtime_audit(up: *mut Unit, why: &str, full: bool) -> bool {
    let u = &*up;
    let (mut check, dirty) = with_rt(|rt| {
        let candidates = |ids: &[u32]| -> Vec<u32> {
            ids.iter().copied().filter(|&s| {
                let i = s as usize;
                i < u.fns.len() && u.fns[i].is_compiled() && rt.audited.get(&s) != Some(&u.fns[u.resolve_alias(s) as usize].code)
            }).collect()
        };
        if full {
            (candidates(&rt.set), Vec::new())
        } else {
            (candidates(&rt.set[rt.n0..]), candidates(&rt.dirty))
        }
    });
    realtime_add_dirty(&mut check, dirty);
    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    enum Hole { Slot(u32), Exemplar(u32), Note(u32), NoRecord, Unnoted }
    let mut refs = Vec::new();
    if !check.is_empty() {
        let code = u.code.read().unwrap_or_else(|e| e.into_inner());
        for &s in &check {
            let target = u.resolve_alias(s);
            if target != s { refs.push((s, Hole::Exemplar(target))); }
            if let Some(r) = code.refs_at(u.fns[target as usize].code) {
                refs.extend(realtime_ref_slots(u, r).into_iter().map(|c| (s, Hole::Slot(c))));
                refs.extend(r.notes().iter().map(|&n| (s, Hole::Note(n))));
            } else {
                refs.push((s, Hole::NoRecord));
            }
        }
    }
    let mut holes = with_rt(|rt| {
        for &s in &check { rt.audited.insert(s, u.fns[u.resolve_alias(s) as usize].code); }
        refs.retain(|&(_, h)| match h {
            Hole::Slot(c) => !rt.seen.contains(&c) && !rt.held.contains(&c),
            Hole::Exemplar(p) => !rt.seen.contains(&p),
            Hole::Note(n) => !rt.notes.contains(&n),
            _ => true,
        });
        for &s in u.rt_unnoted.lock().unwrap_or_else(|e| e.into_inner()).iter() {
            if rt.seen.contains(&s) && rt.unnoted_reported.insert(s) { refs.push((s, Hole::Unnoted)); }
        }
        refs
    });
    holes.retain(|&(_, h)| match h {
        Hole::Slot(c) => (c as usize) < u.fns.len() && !realtime_cut(u, c),
        _ => true,
    });
    holes.sort_unstable();
    holes.dedup();
    if rt_trace() && (!check.is_empty() || !holes.is_empty()) {
        eprintln!("relax rt: audit ({}): the code of {} slots checked, {} holes", why, check.len(), holes.len());
    }
    if holes.is_empty() { return false; }
    RT_HOLES.fetch_add(holes.len() as u64, Ordering::Relaxed);
    let code = u.code.read().unwrap_or_else(|e| e.into_inner());
    for &(s, h) in &holes {
        let k = code.kind_of(u.fns[u.resolve_alias(s) as usize].code);
        let message = match h {
            Hole::Slot(c) => format!("references unreached slot {}", short_name(&u.fns[c as usize].name())),
            Hole::Exemplar(p) => format!("runs unreached exemplar {}", short_name(&u.fns[p as usize].name())),
            Hole::Note(n) => format!("references unread {}", crate::syms::describe(u, relax_backend::rir::Sym::new(n))),
            Hole::NoRecord => "has no reference record".to_string(),
            Hole::Unnoted => "has an indirect call without a call-site note".to_string(),
        };
        eprintln!("relax rt: hole ({}): real-time {} ({} {} code) {}", why, short_name(&u.fns[s as usize].name()), k.tier_name(), k.origin_name(), message);
    }
    drop(code);
    with_rt(|rt| {
        let mut walk = false;
        for (_, h) in holes {
            match h {
                Hole::Slot(c) | Hole::Exemplar(c) => {
                    let origin = rt.origin("audit");
                    rt.queue(c, RtWay::Direct, origin);
                }
                Hole::Note(n) => rt.new_notes.push(n),
                Hole::NoRecord | Hole::Unnoted => continue,
            }
            walk = true;
        }
        walk
    })
}

/// The reach is done: the tickets whose roots were in are; their wakes run on a thread of their own
/// (program code, not on the owner).
pub(super) fn realtime_done() {
    with_rt(|rt| {
        let [direct, word, host, sig, share] = std::mem::take(&mut rt.joined);
        let by_origin = std::mem::take(&mut rt.by_origin);
        let top_all: Vec<(u32, usize)> = if rt_trace() { by_origin.iter().map(|(&o, &n)| (o, n)).collect() } else { Vec::new() };
        if rt_trace() {
            eprintln!("relax rt: {}: new slots: direct {direct}, vtable word {word}, host note {host}, signature {sig}, share {share}", rt.why);
            if by_origin.len() > 1 {
                let mut top: Vec<_> = by_origin.into_iter().collect();
                top.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
                let line: Vec<String> = top.iter().take(12).map(|&(o, n)| format!("{n} {}", rt.origins[o as usize])).collect();
                eprintln!("relax rt: {}: new slots by origin ({} origins): {}", rt.why, top.len(), line.join("; "));
            }
            // what passed the gate by crossing: a large count names a key real-time code calls
            // through and a source that made it cross
            let mut both: Vec<(usize, String)> = Vec::new();
            for (o, n) in &top_all {
                let name = &rt.origins[*o as usize];
                let crossing = match RtNote::parse(name) {
                    Some(RtNote::Virtual(key, _)) => rt.cross.get(key).copied(),
                    Some(RtNote::Sig { hash, host: false, .. }) => rt.cross_sigs.get(&hash).copied(),
                    _ => None,
                };
                if let Some(src) = crossing { both.push((*n, format!("{name} (crosses through {})", rt.origins[src as usize]))); }
            }
            both.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
            if !both.is_empty() {
                let line: Vec<String> = both.iter().take(12).map(|(n, s)| format!("{n} {s}")).collect();
                eprintln!("relax rt: {}: called and crossing ({}): {}", rt.why, both.len(), line.join("; "));
            }
            eprintln!("relax rt: {}: gate: {} crossing keys, {} crossing signatures, {} named vtables; crossing closure {} types in {:.1} ms so far", rt.why, rt.cross.len(), rt.cross_sigs.len(), rt.named.len(), rt.x_seen.len(), rt.x_ns as f64 / 1e6);
        }
        rt.scheduled = false;
        // (a step posted before a whole reach ran on the owner finds nothing new: no top tier again)
        rt.n0 = rt.set.len();
        rt.notes0 = rt.notes.len();
        rt.compiled = 0;
        RT_DONE.fetch_max(rt.added, Ordering::AcqRel);
        let done = rt.added;
        rt.expired.retain(|_, hi| *hi > done);
        rt.pool_waits.retain(|_, marker| rt.pool_open.contains_key(marker));
        let ready = |ticket| ticket <= done && !rt.pool_waits.contains_key(&ticket);
        rt.wakes.retain(|&ticket, wake| {
            if !ready(ticket) { return true; }
            wake.ready.store(true, Ordering::Release);
            false
        });
        rt.deadlines.retain(|&t, &mut due| {
            if !ready(t) { return true; }
            if rt_trace() {
                eprintln!("relax rt: ticket {} ready {:.1} ms after its mark", t, (wall_ns() + rt_wait_ns()).saturating_sub(due) as f64 / 1e6);
            }
            false
        });
    });
    notify_realtime();
}

/// Calls the program's wake (std::relax::realtime) in its domain.
pub(super) fn call_wake(scope: Option<crate::domain::Callback>, wake: usize) {
    let wake: extern "C" fn() = unsafe { std::mem::transmute(wake) };
    match scope {
        Some(s) => {
            let _ = s.call(|| wake());
        }
        None => wake(),
    }
}

/// Who called slot `id` that a real-time thread compiled lazily (a named stall, every one under
/// RELAX_RT_TRACE): the first JIT frame of the thread's stack then, its code version and
/// whether it is in the real-time set.
pub(super) unsafe fn realtime_miss_caller(up: *mut Unit, id: u32, frames: &[u64]) {
    let u = &*up;
    let caller = frames.iter().map(|r| r.wrapping_sub(1)).find(|pc| u.find_fn(*pc).is_some());
    let (who, inset) = match caller {
        Some(pc) => {
            let slot = u.code.read().unwrap_or_else(|e| e.into_inner()).entry_at(pc).map(|e| e.2);
            let inset = slot.is_some_and(|s| with_rt(|rt| rt.seen.contains(&s)));
            (describe_code(u, pc).unwrap_or_else(|| format!("{:#x}", pc)), inset)
        }
        None => ("no JIT frame (called by host code)".to_string(), false),
    };
    // a method of a vtable: the trait-object types it can be called through (a call through data
    // the reach did not close over: realtime_refs)
    let mut through: Vec<String> = Vec::new();
    for (a, dy) in u.syms.vtables_of(|_, _| true) {
        let slots = crate::syms::vtable_thunks(u, a);
        if slots.contains(&id) && !through.contains(&dy) {
            through.push(dy);
        }
    }
    let through = if through.is_empty() { String::new() } else { format!(", in the vtables of `{}`", through.join("`, `")) };
    eprintln!("relax rt: miss `{}` called by {} (caller in the real-time set: {}){}", short_name(&u.fns[id as usize].name()), who, if inset { "yes" } else { "no" }, through);
}

/// What values of some types can call through: their trait-object types and fn-pointer types (TyId).
#[derive(Default)]
pub(super) struct ValueCalls {
    pub(super) dyns: Vec<u32>,
    pub(super) sigs: Vec<u32>,
}

/// Which native code receives the arguments of a host call.
#[derive(Clone, Copy)]
pub(crate) enum RtBoundary {
    Foreign,
    Provided(u32),
}

/// Emits the notes for callbacks native code can reach through its arguments.
pub(crate) fn rt_host_notes(u: &Unit, types: &[TyId], boundary: RtBoundary, mut note: impl FnMut(String)) {
    let calls = rt_value_calls(u, types, boundary);
    for t in calls.dyns {
        note(rt_all_note(u, TyId(t), true));
    }
    for t in calls.sigs {
        let TyKind::FnPtr(ps, ret, header, _) = u.tcx.tys.kind(TyId(t)) else { unreachable!() };
        note(rt_sig_note(u, u.tcx.tys.list(*ps), *ret, header.abi.is_c_like(), true));
    }
}

/// The trait-object and fn-pointer types values of type `t` can hold, as the crossing closure
/// reads them: struct, enum, tuple, array and slice fields, generic arguments (Vec's element
/// type is behind its raw pointer and PhantomData), closures' captures, and what pointers point
/// at. `seen` is the run's: a type is walked once, whatever source reaches it.
pub(super) fn rt_cross_calls(u: &Unit, t: TyId, seen: &mut crate::fxhash::HashSet<TyId>) -> ValueCalls {
    let env = crate::tcx::TypingEnv::fully_monomorphized(&u.prog);
    let mut todo = vec![t];
    let mut out = ValueCalls::default();
    while let Some(t) = todo.pop() {
        let t = u.tcx.tys.erase_regions(t);
        if !seen.insert(t) {
            continue;
        }
        match u.tcx.tys.kind(t) {
            TyKind::Dyn(..) => out.dyns.push(t.0),
            TyKind::FnPtr(..) => out.sigs.push(t.0),
            TyKind::Adt(d, args, _) => {
                let adt = &u.tcx.adts[d];
                let args = u.tcx.tys.list(*args);
                for (vi, v) in adt.variants.iter().enumerate() {
                    for fi in 0..v.fields.len() {
                        todo.push(u.tcx.field_ty(&u.prog, env, *d, vi as u32, fi as u32, args));
                    }
                }
                todo.extend_from_slice(args);
            }
            TyKind::Tuple(fields) => todo.extend_from_slice(u.tcx.tys.list(*fields)),
            TyKind::Array(elem, _) | TyKind::Slice(elem) => todo.push(*elem),
            TyKind::Closure(_, _, crate::types::ClosureArgs { tupled_upvars_ty, .. }) => todo.push(*tupled_upvars_ty),
            TyKind::Ref(_, p, _) | TyKind::Ptr(_, p) => todo.push(*p),
            _ => {}
        }
    }
    out
}

/// The concrete type behind a vtable, as sources of the crossing closure: its methods'
/// receivers, its shims' type arguments (a closure's), and its drop glue's type.
pub(super) fn realtime_vtable_self_types(u: &Unit, addr: u64) -> Vec<TyId> {
    let mut out = Vec::new();
    for id in crate::syms::vtable_thunks(u, addr) {
        if (id as usize) >= u.fns.len() { continue; }
        match u.fns[id as usize].key() {
            FnKey::Inst(d, args) => {
                if let Some(p) = u.tcx.fn_sig(&u.prog, *d).and_then(|s| s.params(&u.tcx.tys).first().copied()) {
                    out.push(u.tcx.tys.subst_erasing_regions(p, args));
                }
            }
            FnKey::Shim(sh) => out.extend(sh.args.iter().copied()),
            FnKey::Glue(GLUE_DROP, t) => out.push(*t),
            // a canonical drop plan: the types its drop reaches (its own type is not in its key)
            FnKey::Glue(g, _) if crate::jit::is_drop_plan_glue(*g) => out.extend(crate::lower::drop_plan::plan_types(u, crate::jit::drop_plan_id(*g))),
            _ => {}
        }
    }
    out
}

/// The parameter types of root slots `roots` (and of the fn-pointer or closure signatures among
/// `types`): what a native caller hands real-time code, a source of the crossing closure.
pub(super) fn realtime_root_params(u: &Unit, roots: &[u32], types: &[TyId]) -> Vec<TyId> {
    let mut out = Vec::new();
    for &id in roots {
        if (id as usize) >= u.fns.len() {
            continue;
        }
        match u.fns[id as usize].key() {
            FnKey::Inst(d, args) => {
                if let Some(sig) = u.tcx.fn_sig(&u.prog, *d) {
                    out.extend(sig.params(&u.tcx.tys).iter().map(|p| u.tcx.tys.subst_erasing_regions(*p, args)));
                }
            }
            FnKey::Glue(GLUE_DROP, t) => out.push(*t),
            // a canonical drop plan: the types its drop reaches (its own type is not in its key)
            FnKey::Glue(g, _) if crate::jit::is_drop_plan_glue(*g) => out.extend(crate::lower::drop_plan::plan_types(u, crate::jit::drop_plan_id(*g))),
            _ => {}
        }
    }
    for &t in types {
        let sig = match u.tcx.tys.kind(t) {
            TyKind::Closure(_, _, a) => a.closure_sig_as_fn_ptr_ty,
            TyKind::FnPtr(..) => t,
            _ => continue,
        };
        if let TyKind::FnPtr(ps, ..) = u.tcx.tys.kind(sig) {
            out.extend_from_slice(u.tcx.tys.list(*ps));
        }
    }
    out
}

/// Queues the sources of a mark: the root's value and the parameters native code passes it.
pub(super) fn realtime_cross_sources(u: &Unit, roots: &[u32], value: &[TyId]) {
    let mut tys = realtime_root_params(u, roots, value);
    tys.extend_from_slice(value);
    with_rt(|rt| {
        let o = rt.origin("the root's value and parameters");
        rt.x_todo.extend(tys.into_iter().map(|t| (t.0, o)));
    });
}

/// One step of the crossing closure: the queued sources (and the concrete types behind the
/// vtables a method word of which joined) are closed over; a new crossing key opens the called
/// words of its vtables, a new crossing signature that is called takes its slots.
pub(super) fn realtime_cross_step(u: &Unit) {
    let t0 = wall_ns();
    let roots = with_rt(|rt| std::mem::take(&mut rt.x_roots));
    if !roots.is_empty() { realtime_cross_sources(u, &roots, &[]); }
    let (mut todo, vts, mut seen) = with_rt(|rt| (std::mem::take(&mut rt.x_todo), std::mem::take(&mut rt.x_vts), std::mem::take(&mut rt.x_seen)));
    for (addr, o) in vts {
        todo.extend(realtime_vtable_self_types(u, addr).into_iter().map(|t| (t.0, o)));
    }
    let mut keys: Vec<(String, u32)> = Vec::new();
    let mut sigs = Vec::new();
    for (t, o) in todo {
        let calls = rt_cross_calls(u, TyId(t), &mut seen);
        keys.extend(calls.dyns.into_iter().map(|d| (rt_trait_key(u, TyId(d)), o)));
        for f in calls.sigs {
            if let Some(sig) = realtime_fn_ptr_sig(u, TyId(f)) {
                sigs.push((rt_sig_hash(u, sig.params, sig.ret, sig.c_like), sig.bucket(), o));
            }
        }
    }
    let open = with_rt(|rt| {
        rt.x_seen = seen;
        for (k, o) in keys {
            if rt.cross.contains_key(&k) { continue; }
            rt.cross.insert(k.clone(), o);
            let mut tables: Vec<(u64, String)> = rt.vt_keys.get(&k).map_or_else(Vec::new, |v| v.iter().map(|&a| (a, k.clone())).collect());
            if k == "-" {
                for s in &rt.shares {
                    if let Some(v) = rt.vt_keys.get(s) { tables.extend(v.iter().map(|&a| (a, s.clone()))); }
                }
            }
            for (a, own) in tables {
                if own == k { rt.called_words(u, a, &k, false, &k); }
                if rt.shares.contains(&own) { rt.called_words(u, a, "-", true, &own); }
            }
        }
        let mut open = Vec::new();
        for (h, (arity, c_like), o) in sigs {
            rt.sig_meta.insert(h, (arity, Some(c_like)));
            if rt.cross_sigs.contains_key(&h) { continue; }
            rt.cross_sigs.insert(h, o);
            if rt.sigs.contains(&h) { open.push(h); }
        }
        rt.x_ns += wall_ns() - t0;
        open
    });
    for h in open { realtime_sig_open(u, h); }
}

/// Types native code can call through in these arguments, following the boundary's field rules.
pub(super) fn rt_value_calls(u: &Unit, types: &[TyId], boundary: RtBoundary) -> ValueCalls {
    let foreign = matches!(boundary, RtBoundary::Foreign);
    let env = crate::tcx::TypingEnv::fully_monomorphized(&u.prog);
    let mut todo: Vec<TyId> = types.to_vec();
    let mut seen = crate::fxhash::HashSet::default();
    let mut out = ValueCalls::default();
    while let Some(t) = todo.pop() {
        let t = u.tcx.tys.erase_regions(t);
        if !seen.insert(t) {
            continue;
        }
        match u.tcx.tys.kind(t) {
            TyKind::Dyn(..) if !foreign => out.dyns.push(t.0),
            TyKind::FnPtr(_, _, header, _) if !foreign || header.abi.is_c_like() => out.sigs.push(t.0),
            TyKind::Adt(d, args, _) => {
                if matches!(boundary, RtBoundary::Provided(krate) if u.prog.def(*d).krate == krate) { continue; }
                let args = u.tcx.tys.list(*args);
                if foreign && u.tcx.lang_items.get(LangItem::Option) == Some(*d) {
                    todo.extend_from_slice(args);
                    continue;
                }
                let adt = &u.tcx.adts[d];
                if foreign && !adt.repr_transparent && (!adt.repr_c || adt.is_enum) { continue; }
                for (vi, v) in adt.variants.iter().enumerate() {
                    for fi in 0..v.fields.len() {
                        todo.push(u.tcx.field_ty(&u.prog, env, *d, vi as u32, fi as u32, args));
                    }
                }
            }
            TyKind::Tuple(fields) if !foreign => todo.extend_from_slice(u.tcx.tys.list(*fields)),
            TyKind::Array(elem, _) => todo.push(*elem),
            TyKind::Slice(elem) if !foreign => todo.push(*elem),
            TyKind::Closure(_, _, crate::types::ClosureArgs { tupled_upvars_ty, .. }) if !foreign => todo.push(*tupled_upvars_ty),
            TyKind::Ref(_, p, _) | TyKind::Ptr(_, p) => todo.push(*p),
            _ => {}
        }
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum RtNameKey {
    Trait(TyId),
    Sig(TyId, bool),
}

/// Whether a dyn type has a principal, as in supertrait_vtable_slot.
pub(super) fn rt_has_principal(u: &Unit, def: DefId) -> bool {
    if def == crate::program::NO_DEF {
        return false;
    }
    let d = u.prog.def(def);
    let ast = &u.prog.files[d.file as usize].ast;
    !ast.as_trait(&ast.item(d.item).kind).is_some_and(|t| t.auto)
}

/// Erases every region, including bound regions, for a real-time call-site key.
pub(super) fn rt_erased(u: &Unit, t: TyId) -> TyId {
    u.tcx.tys.map_regions(t, &|_, _| crate::types::RegionId::ERASED, 0)
}

/// The key of a principal trait reference. Its arguments exclude Self.
pub(crate) fn rt_trait_ref_key(u: &Unit, def: DefId, args: &[TyId]) -> String {
    use crate::types::{List, RegionArgsId, RegionId};
    if !rt_has_principal(u, def) {
        return "-".to_string();
    }
    let args: Vec<_> = args.iter().map(|&t| rt_erased(u, t)).collect();
    let dy = u.tcx.tys.intern(TyKind::Dyn(def, u.tcx.tys.mk_list(&args), List::EMPTY, RegionArgsId::EMPTY, RegionId::ERASED, 0, List::EMPTY));
    crate::syms::stable_ty(u, dy)
}

/// The principal key of a trait object, shared across its auto traits and associated bindings.
pub(crate) fn rt_trait_key(u: &Unit, dy: TyId) -> String {
    let dy = u.tcx.tys.erase_regions(dy);
    let TyKind::Dyn(def, args, ..) = u.tcx.tys.kind(dy) else { return "-".to_string() };
    let key = RtNameKey::Trait(dy);
    u.rt_note_names.get(&key).unwrap_or_else(|| {
        u.rt_note_names.insert_first(key, rt_trait_ref_key(u, *def, u.tcx.tys.list(*args)))
    })
}

/// A stable hash of the ABI class, parameter types and return type of a fn pointer.
pub(crate) fn rt_sig_hash(u: &Unit, params: &[TyId], ret: TyId, c_like: bool) -> u64 {
    let mut h = crate::sip::Sip128::new();
    h.u8(c_like as u8);
    for &t in params.iter().chain(std::iter::once(&ret)) {
        h.u128(crate::stable::type_hash(&u.prog, &u.tcx, rt_erased(u, t)));
    }
    h.finish128() as u64
}

/// What an indirect call or a trait-object conversion contributes to the real-time reach.
pub(crate) enum RtNote<'a> {
    /// Calls this word of a vtable registered under the key. Word zero is drop.
    Virtual(&'a str, u32),
    /// Hands an object to native code that can call any word.
    All { key: &'a str, host: bool },
    /// Calls a fn pointer. The hash matches its signature and the text describes it in traces.
    Sig { hash: u64, readable: &'a str, host: bool },
    /// Upcasts an object of this key to an object without a principal.
    Share(&'a str),
}

impl<'a> RtNote<'a> {
    /// Reads a note's stable name, keeping paths and other colons in its text.
    pub(crate) fn parse(s: &'a str) -> Option<Self> {
        let (kind, rest) = s.split_once(':')?;
        match kind {
            "v" => {
                let (word, key) = rest.split_once(':')?;
                if key.is_empty() || !word.bytes().all(|b| b.is_ascii_digit()) { return None; }
                Some(Self::Virtual(key, word.parse().ok()?))
            }
            "a" | "ha" if !rest.is_empty() => Some(Self::All { key: rest, host: kind == "ha" }),
            "s" | "hs" => {
                let (hash, readable) = rest.split_once(':')?;
                if hash.len() != 16 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) || readable.is_empty() { return None; }
                Some(Self::Sig { hash: u64::from_str_radix(hash, 16).ok()?, readable, host: kind == "hs" })
            }
            "x" if !rest.is_empty() => Some(Self::Share(rest)),
            _ => None,
        }
    }

    /// The stable string carried by the note symbol.
    pub(crate) fn name(&self) -> String {
        match self {
            Self::Virtual(key, word) => format!("v:{word}:{key}"),
            Self::All { key, host } => format!("{}:{key}", if *host { "ha" } else { "a" }),
            Self::Sig { hash, readable, host } => format!("{}:{hash:016x}:{readable}", if *host { "hs" } else { "s" }),
            Self::Share(key) => format!("x:{key}"),
        }
    }
}

/// Names a call through one vtable word.
pub(crate) fn rt_virtual_note(u: &Unit, dy: TyId, word: u32) -> String {
    RtNote::Virtual(&rt_trait_key(u, dy), word).name()
}

/// Names a trait object handed to native code.
pub(crate) fn rt_all_note(u: &Unit, dy: TyId, host: bool) -> String {
    RtNote::All { key: &rt_trait_key(u, dy), host }.name()
}

/// Names a fn-pointer call by signature and includes its type for traces.
pub(crate) fn rt_sig_note(u: &Unit, params: &[TyId], ret: TyId, c_like: bool, host: bool) -> String {
    use crate::types::{Abi, FnHeader};
    let header = FnHeader { abi: if c_like { Abi::C } else { Abi::Rust }, ..FnHeader::RUST };
    let fp = u.tcx.tys.intern(TyKind::FnPtr(u.tcx.tys.mk_list(params), ret, header, 0));
    let fp = u.tcx.tys.erase_regions(fp);
    let key = RtNameKey::Sig(fp, c_like);
    let mut name = u.rt_note_names.get(&key).unwrap_or_else(|| {
        let readable = crate::typeck::ty_to_string(true, &u.prog, &u.tcx, fp);
        let hash = rt_sig_hash(u, params, ret, c_like);
        let name = RtNote::Sig { hash, readable: &readable, host: false }.name();
        u.rt_note_names.insert_first(key, name)
    });
    if host { name.insert(0, 'h'); }
    name
}

/// Names a vtable shared with an object without a principal after an upcast.
pub(crate) fn rt_share_note(u: &Unit, dy: TyId) -> String {
    RtNote::Share(&rt_trait_key(u, dy)).name()
}

/// Read the outer parameter count from a note. Delimiters in nested types and the arrow
/// of a nested fn pointer are part of that type. Unrecognised text opens every bucket.
fn parse_fn_ptr_arity(readable: &str) -> Option<u16> {
    let text = readable.trim();
    let text = text.strip_prefix("extern \"C\" ").unwrap_or(text).strip_prefix("fn(")?;
    // (a C-variadic tail is no parameter of the fn-pointer type: its note opens every bucket)
    if text.contains("...") { return None; }
    let mut closes = Vec::new();
    let mut start = 0;
    let mut arity = 0u16;
    let mut in_return = false;
    let mut bytes = text.bytes().enumerate();
    while let Some((i, b)) = bytes.next() {
        match b {
            b',' | b')' if closes.is_empty() && !in_return => {
                if !text[start..i].trim().is_empty() {
                    arity = arity.checked_add(1)?;
                } else if b == b',' || arity != 0 {
                    return None;
                }
                start = i + 1;
                if b == b')' {
                    let tail = text[start..].trim();
                    if tail.is_empty() { return Some(arity); }
                    if tail.strip_prefix("->")?.trim().is_empty() { return None; }
                    in_return = true;
                }
            }
            b'(' => closes.push(b')'),
            b'<' => closes.push(b'>'),
            b'[' => closes.push(b']'),
            b'{' => closes.push(b'}'),
            b'>' if i > 0 && text.as_bytes()[i - 1] == b'-' => {}
            b')' | b'>' | b']' | b'}' => {
                if closes.pop() != Some(b) { return None; }
            }
            b',' if !closes.is_empty() => {}
            b'"' if text[..i].ends_with("extern ") && text[i..].starts_with("\"C\" fn(") => {
                bytes.next();
                bytes.next();
            }
            b'_' | b':' | b';' | b'&' | b'*' | b'!' | b'+' | b'-' | b'#' | b'.' | b'^' => {}
            b if b.is_ascii_alphanumeric() || b.is_ascii_whitespace() || !b.is_ascii() => {}
            // In particular, a const expression can contain quoted delimiters or comments.
            _ => return None,
        }
    }
    (in_return && closes.is_empty()).then_some(arity)
}

struct RtSignature<'a> {
    params: &'a [TyId],
    ret: TyId,
    c_like: bool,
}

impl RtSignature<'_> {
    fn bucket(&self) -> (u16, bool) {
        (self.params.len() as u16, self.c_like)
    }
}

fn realtime_fn_ptr_sig(u: &Unit, t: TyId) -> Option<RtSignature<'_>> {
    let TyKind::FnPtr(ps, ret, header, _) = u.tcx.tys.kind(t) else { return None };
    Some(RtSignature { params: u.tcx.tys.list(*ps), ret: *ret, c_like: header.abi.is_c_like() })
}

/// Item and reify signatures still need their instance arguments. A closure shim carries
/// its concrete fn-pointer type. In either case substitution preserves arity and ABI.
fn realtime_slot_sig(u: &Unit, c: u32) -> Option<(RtSignature<'_>, Option<&[TyId]>)> {
    if (c as usize) >= u.fns.len() {
        return None;
    }
    let (d, args) = match u.fns[c as usize].key() {
        FnKey::Inst(d, args) => (*d, args.as_slice()),
        FnKey::Shim(sh) => match sh.kind {
            ShimKind::Reify(d, _) => (d, sh.args.as_slice()),
            ShimKind::ClosureOnce { .. } => return sh.args.iter().find_map(|&t| match u.tcx.tys.kind(t) {
                TyKind::Closure(_, _, a) => Some((realtime_fn_ptr_sig(u, a.closure_sig_as_fn_ptr_ty)?, None)),
                _ => None,
            }),
            _ => return None,
        },
        _ => return None,
    };
    let sig = u.tcx.fn_sig(&u.prog, d)?;
    Some((RtSignature { params: sig.params(&u.tcx.tys), ret: sig.ret, c_like: sig.header.abi.is_c_like() }, Some(args)))
}

fn realtime_slot_bucket(u: &Unit, c: u32) -> Option<(u16, bool)> {
    Some(realtime_slot_sig(u, c)?.0.bucket())
}

/// The full signature key, computed once a compatible bucket opens.
pub(super) fn realtime_slot_key(u: &Unit, c: u32) -> Option<u64> {
    let (sig, args) = realtime_slot_sig(u, c)?;
    if let Some(args) = args {
        let params: Vec<_> = sig.params.iter().map(|&p| u.tcx.tys.subst_erasing_regions(p, args)).collect();
        Some(rt_sig_hash(u, &params, u.tcx.tys.subst_erasing_regions(sig.ret, args), sig.c_like))
    } else {
        Some(rt_sig_hash(u, sig.params, sig.ret, sig.c_like))
    }
}

const RT_SIG_BATCH: usize = 64;

fn pop_slot_batch(backlog: &mut Vec<u32>, batch: &mut [u32; RT_SIG_BATCH]) -> usize {
    let n = backlog.len().min(batch.len());
    for (out, id) in batch.iter_mut().zip(backlog.drain(backlog.len() - n..).rev()) {
        *out = id;
    }
    n
}

/// Publish a batch of full keys together. Substitution and type hashing run outside the RT lock.
fn realtime_hash_candidates(u: &Unit, slots: &[u32]) -> usize {
    if slots.is_empty() { return 0; }
    let mut keys = [None; RT_SIG_BATCH];
    for (&id, key) in slots.iter().zip(&mut keys[..slots.len()]) {
        *key = realtime_slot_key(u, id);
    }
    with_rt(|rt| {
        let mut added = 0;
        for (&id, &key) in slots.iter().zip(&keys) {
            let Some(hash) = key else { continue };
            rt.sig_slots.entry(hash).or_default().push(id);
            if rt.sigs.contains(&hash) && rt.cross_sigs.contains_key(&hash) {
                let origin = rt.sig_origin.get(&hash).copied().unwrap_or(0);
                added += rt.queue(id, rt.sig_way(hash), origin) as usize;
            }
        }
        added
    })
}

/// Indexes each candidate once and queues it if a matching fn-pointer call is known.
pub(super) fn realtime_index_candidates(u: &Unit, slots: &[u32]) -> usize {
    let mut added = 0;
    for batch in slots.chunks(RT_SIG_BATCH) {
        let mut ids = [0; RT_SIG_BATCH];
        let n = with_rt(|rt| {
            let mut n = 0;
            for &id in batch {
                if rt.sig_indexed.insert(id) {
                    ids[n] = id;
                    n += 1;
                }
            }
            n
        });
        if n == 0 { continue; }
        let mut buckets = [None; RT_SIG_BATCH];
        for (&id, bucket) in ids[..n].iter().zip(&mut buckets) {
            *bucket = realtime_slot_bucket(u, id);
        }
        let ready = with_rt(|rt| {
            let mut ready = 0;
            for (i, &bucket) in buckets[..n].iter().enumerate() {
                let Some(bucket) = bucket else { continue };
                let id = ids[i];
                if rt.open_all_buckets || rt.open_buckets.contains(&bucket) {
                    ids[ready] = id;
                    ready += 1;
                } else {
                    rt.sig_buckets.entry(bucket).or_default().push(id);
                }
            }
            ready
        });
        added += realtime_hash_candidates(u, &ids[..ready]);
    }
    added
}

/// A signature both called and crossing: its slots taken so far join. The first such signature
/// starts the index (installed code's taken addresses, then the thunk scan and each install's):
/// most programs never have one, and their cold start never builds it. The installed code's
/// taken slots are indexed by the steps, a budget at a time (Next::Taken): a warm start's are
/// tens of thousands, and indexing them in one go held the owner for a frame. Each joins as it is
/// indexed (realtime_index_candidates queues a slot of an open signature).
pub(super) fn realtime_sig_open(u: &Unit, hash: u64) -> usize {
    if !RT_SIGS.swap(true, Ordering::AcqRel) {
        let taken = u.code.read().unwrap_or_else(|e| e.into_inner()).taken_slots();
        with_rt(|rt| rt.taken_backlog = taken);
    }
    with_rt(|rt| {
        if !rt.open_all_buckets {
            match rt.sig_meta.get(&hash).copied() {
                Some((arity, Some(c_like))) => rt.open_bucket((arity, c_like)),
                Some((arity, None)) => {
                    rt.open_bucket((arity, false));
                    rt.open_bucket((arity, true));
                }
                None => {
                    rt.open_all_buckets = true;
                    for (_, mut slots) in rt.sig_buckets.drain() {
                        rt.hash_backlog.append(&mut slots);
                    }
                }
            }
        }
        let origin = rt.sig_origin.get(&hash).copied().unwrap_or(0);
        let way = rt.sig_way(hash);
        let slots = rt.sig_slots.get(&hash).cloned().unwrap_or_default();
        slots.into_iter().filter(|&id| rt.queue(id, way, origin)).count()
    })
}

/// Indexes vtables from lowering, cache links and image placement and queues their called words.
pub(super) fn realtime_index_vtables(u: &Unit) -> usize {
    let cursor = with_rt(|rt| rt.vt_cursor);
    let (tables, end) = u.syms.vtables_from(cursor);
    with_rt(|rt| {
        let mut added = 0;
        for (addr, name) in tables {
            for key in crate::syms::vtable_name_keys(&name) {
                if let Some(v) = rt.vt_keys.get_mut(key) {
                    v.push(addr);
                } else {
                    rt.vt_keys.insert(key.to_string(), vec![addr]);
                }
                added += rt.called_words(u, addr, key, false, key);
                if rt.shares.contains(key) { added += rt.called_words(u, addr, "-", true, key); }
            }
        }
        rt.vt_cursor = end;
        added
    })
}

/// Records a call through one key and applies it to the vtables already indexed under that key.
pub(super) fn realtime_called(u: &Unit, key: &str, word: u32, host: bool) -> (usize, usize) {
    let mut tables = with_rt(|rt| {
        if rt.called.get(key).is_some_and(|c| c.all || word != u32::MAX && c.words.iter().any(|&(w, _)| w == word)) {
            return Vec::new();
        }
        let origin = if word == u32::MAX {
            rt.origin(&format!("{}a:{key}", if host { "h" } else { "" }))
        } else {
            rt.origin(&format!("v:{word}:{key}"))
        };
        let c = rt.called.entry(key.to_string()).or_default();
        if word == u32::MAX {
            c.all = true;
            c.host = host;
            c.all_origin = origin;
        } else {
            c.words.push((word, origin));
        }
        let mut tables: Vec<(u64, String)> = rt.vt_keys.get(key).map_or_else(Vec::new, |v| v.iter().map(|&a| (a, key.to_string())).collect());
        if key == "-" {
            for k in &rt.shares {
                if let Some(v) = rt.vt_keys.get(k) { tables.extend(v.iter().map(|&a| (a, k.clone()))); }
            }
        }
        tables
    });
    if key == "-" {
        tables.sort_unstable();
        tables.dedup_by_key(|t| t.0);
    }
    let way = if host { RtWay::Host } else { RtWay::Word };
    let n = tables.iter().map(|(a, own)| with_rt(|rt| {
        // the gate (a host call's every word is not gated)
        if !(host && word == u32::MAX) && !rt.vt_open(*a, own, key == "-") { return 0; }
        let c = &rt.called[key];
        let origin = if word == u32::MAX { c.all_origin } else { c.words.iter().find(|&&(w, _)| w == word).map_or(0, |&(_, o)| o) };
        let n = rt.vtable_word(u, *a, word, way, origin);
        // as called_words: a method word (or all of them) of a crossing vtable, or a host call's
        // every word, crosses the concrete type, whichever of the call and the vtable came first
        let all = word == u32::MAX;
        if (all || word >= RT_FIRST_METHOD_WORD) && (host && all || rt.vt_crossed(own, key == "-")) {
            rt.vt_self_crosses(*a, own, origin);
        }
        n
    })).sum();
    (tables.len(), n)
}

/// Reads one symbol from installed code and applies its call-site rule.
pub(super) fn realtime_note(u: &Unit, id: u32) {
    if with_rt(|rt| rt.notes.contains(&id)) { return; }
    let Some(crate::syms::SymKind::Note(name)) = u.syms.kind(id) else { return };
    let Some(note) = RtNote::parse(&name) else { return };
    with_rt(|rt| {
        rt.notes.insert(id);
        RT_NOTES.store(true, Ordering::Release);
    });
    let (tables, added) = match note {
        RtNote::Virtual(key, word) => realtime_called(u, key, word, false),
        RtNote::All { key, host } => realtime_called(u, key, u32::MAX, host),
        RtNote::Share(key) => {
            let tables = with_rt(|rt| {
                if !rt.shares.insert(key.to_string()) { return Vec::new(); }
                rt.vt_keys.get(key).cloned().unwrap_or_default()
            });
            let n = tables.iter().map(|&a| with_rt(|rt| rt.called_words(u, a, "-", true, key))).sum();
            (tables.len(), n)
        }
        RtNote::Sig { hash, readable, host } => {
            // the gate: the slots taken under a called signature join only once it crosses (a
            // host call's signature does: native code can hold a fn pointer made anywhere)
            let open = with_rt(|rt| {
                if !rt.sigs.insert(hash) { return false; }
                if !rt.sig_meta.contains_key(&hash) {
                    if let Some(arity) = parse_fn_ptr_arity(readable) {
                        rt.sig_meta.insert(hash, (arity, None));
                    }
                }
                let origin = rt.origin(&name);
                rt.sig_origin.insert(hash, origin);
                if host {
                    rt.host_sigs.insert(hash);
                    rt.cross_sigs.entry(hash).or_insert(origin);
                }
                rt.cross_sigs.contains_key(&hash)
            });
            (0, if open { realtime_sig_open(u, hash) } else { 0 })
        }
    };
    if rt_trace() {
        eprintln!("relax rt: note {name}: {tables} vtables, {added} new slots");
    }
}

/// SPEC-V: a body's other slot -- its unverified-mode twin, or a twin's verified body. Code calls
/// one or the other as verdicts land (a verified rebuild, a warm image's O3 code calls the body
/// where the walked lowering called the twin): real-time code needs both.
pub(super) fn realtime_partner(u: &Unit, id: u32) -> Option<u32> {
    if (id as usize) >= u.fns.len() {
        return None;
    }
    match *u.fns[id as usize].key() {
        FnKey::Plain(b) => Some(b),
        FnKey::Inst(..) | FnKey::Closure(..) => u.plain_twin_of(id),
        _ => None,
    }
}

/// A diverging slot (a fn returning `!`: a panic, an abort, an exit) or a thread's entry (it runs
/// on the new thread, not the taking one): the walk stops there.
pub(super) fn realtime_cut(u: &Unit, id: u32) -> bool {
    try_realtime_cut(u, id).unwrap_or_else(|| {
        #[cfg(any(test, debug_assertions))]
        owner::forbid_in_strict_publish("a signature", id);
        matches!(*u.fns[id as usize].key(), FnKey::Inst(d, _) if u.tcx.fn_sig(&u.prog, d).is_some_and(|s| s.ret == u.tcx.tys.never))
    })
}

/// `realtime_cut` in a publish, which may not wait for a query (rule I-PUB): None when the
/// answer needs a signature nobody computed yet.
fn try_realtime_cut(u: &Unit, id: u32) -> Option<bool> {
    let FnKey::Inst(d, _) = *u.fns[id as usize].key() else { return Some(false) };
    if rt_thread_entry(u, d) { return Some(true); }
    Some(u.tcx.fn_sig_ready(&u.prog, d)?.is_some_and(|s| s.ret == u.tcx.tys.never))
}

/// std's thread entry (relax std's std::thread::thread_start, by name): what a spawn runs.
pub(super) fn rt_thread_entry(u: &Unit, d: DefId) -> bool {
    u.prog.name(d) == "thread_start" && u.prog.def_path(d).ends_with("thread::thread_start") && u.prog.crates.get(u.prog.def(d).krate as usize).is_some_and(|c| u.prog.syms.str(c.name) == "std")
}

/// Takes a queued slot, or holds it until its pending install completes.
pub(super) fn realtime_take(id: u32) -> Option<(RtWay, u32)> {
    with_rt(|rt| {
        if rt.building.contains_key(&id) {
            if !rt.held.contains(&id) { rt.held.push(id); }
            return None;
        }
        let (way, origin) = rt.queued.remove(&id)?;
        rt.seen.insert(id);
        rt.set.push(id);
        rt.joined[way as usize] += 1;
        *rt.by_origin.entry(origin).or_default() += 1;
        Some((way, origin))
    })
}

/// The walk of reached slot `id` (taken by `way` from `origin`): compiled first unless it has
/// code (realtime_refs: on the owner, as the walk's own build), its references then join the
/// reach. True: it has code. In a publish only for a slot with code (nothing compiles there).
pub(super) unsafe fn realtime_walked(up: *mut Unit, id: u32, way: RtWay, origin: u32) -> bool {
    let (slots, statics, notes, named) = realtime_refs(up, id);
    let partner = realtime_partner(&*up, id);
    let now = (&*up).fns[id as usize].is_compiled();
    with_rt(|rt| {
        if now { rt.failed.remove(&id); } else { rt.failed.insert(id); }
        for slot in slots { rt.queue(slot, RtWay::Direct, origin); }
        if let Some(id) = partner { rt.queue(id, way, origin); }
        rt.new_notes.extend(notes.into_iter().filter(|id| !rt.notes.contains(id)));
        rt.new_statics.extend(statics.into_iter().filter(|d| !rt.statics.contains(d)));
        rt.new_named.extend(named.into_iter().filter(|v| !rt.named.contains(&v.0)));
    });
    now
}

/// (owner step) Reached slot `id`'s build goes off the owner (queue::reach, reach_build) unless a
/// link installs its code now (the disk cache, a speculative build's code: the owner's
/// microseconds) or its build is the owner's own as the walk made it before: a slot on the plain
/// path, one in flight or building here, one whose build failed. True: queued.
pub(super) unsafe fn realtime_send(up: *mut Unit, id: u32) -> Result<(), u8> {
    let u = &*up;
    let f = &u.fns[id as usize];
    let why = if f.is_compiled() { 0 } else if f.is_inflight(Ordering::Acquire) { 1 } else if f.is_building() { 2 } else if f.meta().build_err.is_some() { 3 } else if !pipelined() { 4 }
        else if plain_path(u, id) { 5 } else if !queue::takes_jobs() { 6 } else { u8::MAX };
    if why != u8::MAX {
        return Err(why);
    }
    let linked = {
        let _keep = RtKeepOn::on();
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ready_code_locked(up, id).is_some())).unwrap_or(true)
    };
    if linked {
        return Err(7);
    }
    SPEC_UNIT.store(up, Ordering::Release);
    RT_OFF[0].fetch_add(1, Ordering::Relaxed);
    reach_queue(up, id);
    Ok(())
}

/// (trace) Why a step item ran on the owner: realtime_send's refusals (0-7), the whole reach
/// at once (8), a give-back's reason (9 + RT_GIVE_NAMES).
pub(super) const RT_WHY_NAMES: [&str; 15] = ["compiled", "in flight", "building", "build error", "no pipeline", "plain path", "no workers", "linked",
    "whole reach", "take bailed", "busy", "front failed", "patched", "panic", "no O3 code"];

/// (any thread) Resume the owner walk after a pool lookup or a build that needs the owner.
pub(super) unsafe fn realtime_give_back(up: *mut Unit, id: u32) {
    let post = with_rt(|rt| {
        let Some(work) = rt.out.get(&id) else { return false };
        if matches!(work, RtWork::Build(..)) { RT_OFF[2].fetch_add(1, Ordering::Relaxed); }
        rt.given.push(id);
        !std::mem::replace(&mut rt.scheduled, true)
    });
    if post {
        post_realtime_step(up);
    }
}

/// (publish) Reached slot `id`, out for a build off the owner, has code: the walk reads its
/// references. True: post a step (none is): the reach goes on, or completes.
pub(super) unsafe fn realtime_walk_out(up: *mut Unit, id: u32) -> bool {
    let Some(RtWork::Build(way, origin)) = with_rt(|rt| rt.out.remove(&id)) else { return false };
    realtime_walked(up, id, way, origin);
    with_rt(|rt| !std::mem::replace(&mut rt.scheduled, true))
}

/// The real-time reach's build of reached slot `id` (Job::Reach) on this thread, off the owner, as
/// a speculative build runs (spec_build): its type check and lowering here (prefront_slot), the
/// take of that RIR a publish, the back end here, and the install a publish that walks the new
/// code's references (realtime_walk_out), all as the walk's own build (RT_KEEP: never baseline
/// code, its RIR kept, the install the walk's). A slot that needs what only the owner does goes
/// back to the owner, whose steps compile it as the walk did before: a front the take bails for,
/// a build in flight elsewhere or failed, a live patch landing meanwhile, a stop.
/// Ok: its walk is done (or nothing waits for it); Err: give it back, why (RT_GIVE_NAMES).
pub(super) unsafe fn reach_build(up: *mut Unit, id: u32) -> Result<(), usize> {
    let _site = FrontSite::enter(8);
    let (pool, back) = with_rt(|rt| (matches!(rt.out.get(&id), Some(RtWork::Pool)), rt.backs.remove(&id)));
    if pool {
        // Both operations can call the owner. Hold neither the front nor the reach lock.
        if pool_demand::demand_post_attach(up, id).is_none() && owner::publish(|| (&*up).needs_pool_binding(id)) {
            if let Err(e) = Unit::demand_pool_slot(up, id) {
                if rt_trace() { eprintln!("relax rt: slot #{id} stays unnamed: {e}"); }
            }
        }
        realtime_give_back(up, id);
        return Ok(());
    }
    // a back end whose fronts the owner made (realtime_split): only it is left
    if let Some(RtBack(w)) = back {
        RT_SPLIT[2].fetch_add(1, Ordering::Relaxed);
        let Some(post) = reach_back(up, id, w) else { return Err(3) };
        if post {
            post_realtime_step(up);
        }
        return Ok(());
    }
    let free = |up: *mut Unit| {
        let f = &(&*up).fns[id as usize];
        !SPEC_STOP.load(Ordering::SeqCst) && !(f.is_inflight(Ordering::Acquire) || f.is_building() || f.meta().build_err.is_some())
    };
    enum Take { Walked(bool), Owner, Build, Begin(Begin), Rir(bool) }
    // (an always-O3 slot: its RIR in the take, its O3 build here, reach_o3)
    let mut o3 = false;
    // (publish) installed meanwhile (a link, a lazy compile): only the walk is left
    let first = owner::publish(|| {
        let _pub = RtPub::start(0, id, 0);
        if !with_rt(|rt| rt.out.contains_key(&id)) {
            return Take::Walked(false);
        }
        if (&*up).fns[id as usize].is_compiled() {
            return Take::Walked(realtime_walk_out(up, id));
        }
        // (a publish waits for no signature: the owner's own step reads it)
        let Some(always) = try_o3_always(&*up, id) else { return Take::Owner };
        o3 = always && (&*up).tier1.is_some();
        if free(up) { Take::Build } else { Take::Owner }
    });
    let post = match first {
        Take::Walked(post) => post,
        Take::Owner | Take::Begin(_) | Take::Rir(_) => return Err(1),
        Take::Build => {
            let front = (&*up).front.clone();
            prefront_slot(&front, id);
            let mut round = 0;
            let b = take_prefronted(&front, || {
                round += 1;
                let _pub = RtPub::start(1, id, round);
                let _keep = RtKeepOn::on();
                if !with_rt(|rt| rt.out.contains_key(&id)) {
                    return Take::Walked(false);
                }
                if (&*up).fns[id as usize].meta().spec.is_some() {
                    // built ahead meanwhile by a speculative worker: installed as a call would
                    let _ = ready_code_locked(up, id);
                }
                if (&*up).fns[id as usize].is_compiled() {
                    return Take::Walked(realtime_walk_out(up, id));
                }
                if !free(up) {
                    return Take::Owner;
                }
                COMPILE_LAST.store(wall_ns(), Ordering::Relaxed);
                if o3 {
                    return Take::Rir(build_rir_mode(up, id, RirMode::Normal).is_ok());
                }
                Take::Begin(split_begin(up, id, false))
            });
            drop(front);
            match b {
                Some(Take::Walked(post)) => post,
                Some(Take::Begin(Begin::Back(w))) => {
                    let Some(post) = reach_back(up, id, w) else { return Err(3) };
                    post
                }
                // a front the take bails for, a failed front, a slot in flight elsewhere meanwhile
                None => {
                    // (trace) why the take bailed: the drop's cause, the front's failure, whose front
                    if rt_trace() {
                        let (td, af, s) = TAKE_DROP.try_with(|d| d.get()).unwrap_or((TD_ROUNDS, AF_OK, u32::MAX));
                        let fns = &(&*up).fns;
                        let kind = match ((s as usize) < fns.len()).then(|| fns[s as usize].key()) {
                            None => "-", Some(FnKey::Inst(..)) => "inst", Some(FnKey::Closure(..)) => "closure", Some(FnKey::Plain(_)) => "twin",
                            Some(FnKey::Ctfe(_)) => "ctfe", Some(FnKey::Glue(..)) => "glue", Some(FnKey::Shim(..)) => "shim", Some(_) => "other",
                        };
                        let whose = if s == id { "own" } else if s == u32::MAX { "-" } else { "candidate" };
                        *RT_BAILS.lock().unwrap_or_else(|e| e.into_inner()).entry((td, af, whose, kind)).or_default() += 1;
                    }
                    return Err(0);
                }
                Some(Take::Rir(true)) => {
                    let r = reach_o3(up, id);
                    COMPILE_LAST.store(wall_ns(), Ordering::Relaxed);
                    match r {
                        Some(post) => {
                            RT_OFF[1].fetch_add(1, Ordering::Relaxed);
                            post
                        }
                        // no O3 code: code a program thread's call installed meanwhile is walked;
                        // else the owner builds it as the walk did before (compile_o3_always)
                        None => {
                            let r = owner::publish(|| {
                                let _pub = RtPub::start(2, id, 0);
                                if !with_rt(|rt| rt.out.contains_key(&id)) {
                                    return Some(false);
                                }
                                (&*up).fns[id as usize].is_compiled().then(|| realtime_walk_out(up, id))
                            });
                            let Some(post) = r else { return Err(5) };
                            post
                        }
                    }
                }
                Some(Take::Begin(_) | Take::Rir(false)) => return Err(2),
                Some(Take::Owner | Take::Build) => return Err(1),
            }
        }
    };
    if post {
        post_realtime_step(up);
    }
    Ok(())
}

/// Reach build `id`'s back end `w` on this thread, off the owner, and its install, a publish whose
/// walk reads the new code (realtime_walk_out). Some: installed (true: post a step); None: a live
/// patch landed meanwhile (the owner builds it from the new source).
pub(super) unsafe fn reach_back(up: *mut Unit, id: u32, w: BackWork) -> Option<bool> {
    let mut guard = FlightGuard::new(up, w.slots.clone());
    let d = w.run();
    let r = owner::publish(|| {
        let _pub = RtPub::start(2, id, 0);
        let _keep = RtKeepOn::on();
        match split_finish(up, d, &mut guard) {
            Split::Installed(_) if (&*up).fns[id as usize].is_compiled() => {
                let _ph = rt_ph(7);
                Some(realtime_walk_out(up, id))
            }
            _ => None,
        }
    });
    COMPILE_LAST.store(wall_ns(), Ordering::Relaxed);
    if r.is_some() {
        RT_OFF[1].fetch_add(1, Ordering::Relaxed);
    }
    r
}

/// (owner step) Given-back slot `id`, whose take bailed off the owner (a wait for another build, a
/// front only the owner makes): its fronts here (split_begin: type check, lowering, the inline
/// candidates' fronts, the waits the owner serves), its back end off the owner again (reach_build
/// runs it). True: out again; false: the walk builds it whole here as before (busy, an always-O3
/// slot, the plain path, nothing left to run off the owner).
pub(super) unsafe fn realtime_split(up: *mut Unit, id: u32, way: RtWay, origin: u32) -> bool {
    let u = &*up;
    let f = &u.fns[id as usize];
    if f.is_compiled() || f.is_inflight(Ordering::Acquire) || f.is_building() || f.meta().build_err.is_some() || !pipelined() || !queue::takes_jobs() || plain_path(u, id)
        || o3_always(u, id) && u.tier1.is_some() || SPEC_STOP.load(Ordering::SeqCst) {
        return false;
    }
    let t0 = cpu_ns();
    let b = {
        let _keep = RtKeepOn::on();
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| split_begin(up, id, false)))
    };
    RT_SPLIT[1].fetch_add(cpu_ns() - t0, Ordering::Relaxed);
    match b {
        Ok(Begin::Back(w)) => {
            // no thread runs it until a reach build or a wait of the owner takes it (the flight
            // named the owner, whose step made the fronts: a wait for it then read as the owner's
            // wait for itself)
            let u = &mut *up;
            for s in &w.slots {
                if let Some(f) = u.flights.get_mut(s) {
                    f.holder = 0;
                }
            }
            with_rt(|rt| {
                rt.out.insert(id, RtWork::Build(way, origin));
                rt.backs.insert(id, RtBack(w));
            });
            RT_SPLIT[0].fetch_add(1, Ordering::Relaxed);
            reach_queue(up, id);
            true
        }
        // installed, or failed (the walk compiles it as before)
        _ => false,
    }
}

/// (owner, a front's wait for slot `id` in flight) A back end the owner's step split off for the
/// reach (realtime_split) that no reach build has taken yet: the owner runs it here and installs it
/// (split_finish ends the flight), its walk left to that reach build (it finds the slot compiled).
/// Waiting instead waits for the owner itself: the reach build stays queued while the pool holds it
/// back (a reserve, parked jobs that wait for this owner). The owner of a large app's run waited 2,300 s so on
/// an inline candidate its own split had put in flight, main waiting on the owner (11-19). False:
/// no such back end (another thread's build holds the flight).
pub(super) unsafe fn realtime_back_for_wait(up: *mut Unit, id: u32) -> bool {
    if (*up).aux { return false; }
    let Some(root) = (&*up).flights.get(&id).map(|f| f.root) else { return false };
    let back = crate::zone_alloc::kept_with(|| REALTIME.lock().unwrap_or_else(|e| e.into_inner()).as_mut().and_then(|rt| rt.backs.remove(&root)));
    let Some(RtBack(w)) = back else { return false };
    RT_SPLIT[3].fetch_add(1, Ordering::Relaxed);
    let _keep = RtKeepOn::on();
    let mut guard = FlightGuard::new(up, w.slots.clone());
    let d = w.run();
    let _ = split_finish(up, d, &mut guard);
    COMPILE_LAST.store(wall_ns(), Ordering::Relaxed);
    true
}

/// realtime_back_for_wait's rule off the owner, for a job that waits for the flight of root slot
/// `root` by polling (an O2 build of one of its slots): a back end the owner's step split off for the
/// reach that no reach build has taken yet runs on this thread as that build would run it (reach_back:
/// the back end here, its install a publish that walks it), instead of the job holding its worker
/// until the pool lets the reach build in (every worker waiting so would be the owner's deadlock in
/// another place). A live patch landing meanwhile leaves the slot to that queued reach build, which
/// builds it from the new source. True: it ran here.
pub(super) unsafe fn realtime_back_off_owner(up: *mut Unit, root: u32) -> bool {
    if (*up).aux { return false; }
    let back = crate::zone_alloc::kept_with(|| REALTIME.lock().unwrap_or_else(|e| e.into_inner()).as_mut().and_then(|rt| rt.backs.remove(&root)));
    let Some(RtBack(w)) = back else { return false };
    RT_SPLIT[3].fetch_add(1, Ordering::Relaxed);
    if reach_back(up, root, w) == Some(true) {
        post_realtime_step(up);
    }
    true
}

/// The O3 build of reached `#[relax(O3, always)]` slot `id` on this thread, off the owner, its RIR
/// built (reach_build's take): compile_o3_always's build, whose install walks the new code in the
/// same publish (compile_tier1: O3_REACH). Some: installed and walked (true: post a step); None:
/// no O3 code (dropped, failed, code came meanwhile).
pub(super) unsafe fn reach_o3(up: *mut Unit, id: u32) -> Option<bool> {
    // (cleared however the build ends: a preemption unwinds through it)
    struct Scope;
    impl Drop for Scope {
        fn drop(&mut self) {
            let _ = O3_FIRST.try_with(|c| c.set(false));
            let _ = O3_FIRST_AT.try_with(|c| c.set(0));
            let _ = O3_REACH.try_with(|c| c.set(None));
        }
    }
    let _scope = Scope;
    let w0 = wall_ns();
    O3_FIRST.with(|c| c.set(true));
    O3_FIRST_AT.with(|c| c.set(0));
    O3_REACH.with(|c| c.set(Some(None)));
    let ok = compile_tier1(up, id);
    let at = O3_FIRST_AT.with(|c| c.get());
    let walked = O3_REACH.with(|c| c.get()).flatten();
    if rt_trace() || crate::run::VERBOSE.load(Ordering::Relaxed) {
        eprintln!("relax O3 always: {} built off the owner for the real-time reach in {:.1} ms{}", (&*up).fns[id as usize].name(), (wall_ns() - w0) as f64 / 1e6, if ok && at != 0 { "" } else { " (no O3 code)" });
    }
    if ok && at != 0 { walked } else { None }
}

/// Runs a queued reach build (Job::Reach) of unit `unit`'s slot `id`: a worker's job, or a thread
/// waiting for the reach that takes it (realtime_before_install). What it cannot build goes back
/// to the owner. False: it gave way to a front writer (a load, a patch) or a busy owner and is
/// queued again: the caller waits a moment before it takes the next (as a background check does).
pub(super) fn run_reach(unit: usize, id: u32) -> bool {
    let up = SPEC_UNIT.load(Ordering::Acquire);
    // the unit the reach was for was retired (retire_unit): its reach went with it
    if up.is_null() || up as usize != unit {
        return true;
    }
    let r = {
        let _job = compile_job();
        let _census_context = unsafe { (&*up).exec_context(false) };
        let _cost = relax_codegen::fncost::Record::new(id, 0, "reach");
        let _startup = StartupCompile::new();
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe { reach_build(up, id) }))
    };
    let why = match r {
        Ok(Ok(())) => return true,
        Ok(Err(why)) => why,
        Err(p) if (crate::preempt::is_preempted(&*p) || p.is::<crate::preempt::OwnerBusy>()) && !crate::preempt::is_stopped() => {
            RT_REQUEUED.fetch_add(1, Ordering::Relaxed);
            unsafe { reach_queue(up, id) };
            return false;
        }
        Err(p) => {
            if rt_trace() {
                eprintln!("relax rt: a panic escaped the reach build of slot {}: {}; the owner builds it", id, payload_text(&*p));
            }
            4
        }
    };
    if with_rt(|rt| rt.out.contains_key(&id)) {
        RT_GIVE[why].fetch_add(1, Ordering::Relaxed);
        with_rt(|rt| rt.give_why.insert(id, why as u8));
    }
    unsafe { realtime_give_back(up, id) };
    true
}

/// Queues the reach build of slot `id` (queue::reach) and wakes the threads waiting for the reach
/// (they run reach builds while they wait).
pub(super) unsafe fn reach_queue(up: *mut Unit, id: u32) {
    #[cfg(test)]
    if let Some(held) = REACH_HELD.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        held.push((up as usize, id));
        return;
    }
    // (a ticket not done waits for this reach: a device's start, a tier-up's install)
    let waited = with_rt(|rt| RT_DONE.load(Ordering::Acquire) < rt.added);
    queue::reach(up as usize, id, waited);
    if RT_WAITERS.load(Ordering::SeqCst) != 0 {
        notify_realtime();
    }
}

/// The reach's builds so far (RT_OFF) and its longest owner step, for the trace.
pub(super) fn rt_off_summary(u: &Unit) -> String {
    let [sent, built, given, owner] = std::array::from_fn::<u64, 4, _>(|i| RT_OFF[i].load(Ordering::Relaxed));
    let ms = |v: u64| v as f64 / 1e6;
    let name = |id: u32| if (id as usize) < u.fns.len() { u.fns[id as usize].name().to_string() } else { "-".to_string() };
    let why: Vec<String> = RT_GIVE_NAMES.iter().enumerate().filter(|(i, _)| RT_GIVE[*i].load(Ordering::Relaxed) != 0).map(|(i, n)| format!("{} {}", n, RT_GIVE[i].load(Ordering::Relaxed))).collect();
    let pubs: Vec<String> = ["look", "take", "install"].iter().enumerate().map(|(i, n)| format!("{} {}x {:.1} ms (cpu {:.1})", n, RT_PUB[i][0].load(Ordering::Relaxed), ms(RT_PUB[i][1].load(Ordering::Relaxed)), ms(RT_PUB[i][2].load(Ordering::Relaxed)))).collect();
    let takes: Vec<String> = [(0, 0, "first done"), (1, 0, "first bailed"), (0, 1, "later done"), (1, 1, "later bailed")].iter().map(|&(b, r, n)| format!("{} {}x {:.1} ms", n, RT_TAKE[b][r][0].load(Ordering::Relaxed), ms(RT_TAKE[b][r][1].load(Ordering::Relaxed)))).collect();
    let phases = |ph: &[u64; 8]| RT_PH_NAMES.iter().zip(ph).filter(|(_, &v)| v != 0).map(|(n, &v)| format!("{} {:.2}", n, ms(v))).collect::<Vec<_>>().join(", ");
    let sum: [u64; 8] = std::array::from_fn(|i| RT_PH_SUM[i].load(Ordering::Relaxed));
    let top = *RT_PUB_TOP.lock().unwrap_or_else(|e| e.into_inner());
    let item = *RT_ITEM_TOP.lock().unwrap_or_else(|e| e.into_inner());
    let bails = {
        let mut v: Vec<(u64, String)> = RT_BAILS.lock().unwrap_or_else(|e| e.into_inner()).iter()
            .map(|(&(td, af, whose, kind), &n)| (n, format!("{}{} ({} {})", TD_NAMES[td as usize], if af == AF_OK { String::new() } else { format!("/{}", PREFRONT_FAIL_NAMES[af as usize]) }, whose, kind))).collect();
        v.sort_by(|a, b| b.0.cmp(&a.0));
        v.iter().take(6).map(|(n, w)| format!("{w} {n}")).collect::<Vec<_>>().join(", ")
    };
    let kinds: Vec<String> = RT_KIND_NAMES.iter().enumerate().filter(|(i, _)| RT_KIND_MAX[*i].load(Ordering::Relaxed) != 0).map(|(i, n)| format!("{} {:.1}", n, ms(RT_KIND_MAX[i].load(Ordering::Relaxed)))).collect();
    format!("builds off the owner {} of {} sent ({} given back: {}; {} queued again; {} split: fronts on the owner {:.1} ms cpu, {} back ends off it, {} run by a wait), {} compiled on the owner; publishes {} (longest {:.1} ms); \
        takes {}; take bails by why: {}; publish phases (ms) {}; longest publish {:.1} ms (cpu {:.1}): {} of `{}`, round {}{}, phases {}; \
        longest owner step {:.1} ms (main asked {}x: given {}, kept for a due {}), longest item by kind (ms): {}; longest item {:.1} ms: {} of `{}` ({})",
        built, sent, given, why.join(", "), RT_REQUEUED.load(Ordering::Relaxed), RT_SPLIT[0].load(Ordering::Relaxed), ms(RT_SPLIT[1].load(Ordering::Relaxed)), RT_SPLIT[2].load(Ordering::Relaxed), RT_SPLIT[3].load(Ordering::Relaxed), owner, pubs.join(", "), ms(RT_PUB_MAX.load(Ordering::Relaxed)),
        takes.join(", "), bails, phases(&sum), ms(top.wall), ms(top.cpu), ["look", "take", "install"][top.kind], name(top.id), top.round, if top.bailed { ", bailed" } else { "" }, phases(&top.ph),
        ms(RT_STEP_MAX.load(Ordering::Relaxed)), RT_MAIN_ASKED[0].load(Ordering::Relaxed) + RT_MAIN_ASKED[1].load(Ordering::Relaxed), RT_MAIN_ASKED[1].load(Ordering::Relaxed), RT_MAIN_ASKED[0].load(Ordering::Relaxed), kinds.join(", "), ms(item.0), RT_KIND_NAMES[item.1], name(item.2), RT_WHY_NAMES.get(item.3 as usize).copied().unwrap_or("-"))
}

/// Compiles everything `roots` reach, now (owner): a real-time thread met a lazy stub (`why`).
pub(crate) unsafe fn realtime_reach(up: *mut Unit, roots: Vec<u32>, why: &'static str) {
    realtime_reach_queued(up, roots, why);
}

/// The vtables a body names, directly or under data objects it names: (start, name). Their
/// called words pass the gate (reached code made the trait objects).
pub(super) fn realtime_named_vtables(u: &Unit, refs: CodeRefsRef<'_>) -> Vec<(u64, String)> {
    let mut idx = Vec::new();
    for &i in refs.data() { crate::syms::data_obj_vtables(u, i, &mut idx); }
    idx.into_iter().filter_map(|i| Some((u.syms.obj_info(i)?.0, u.syms.obj_name(i)?))).collect()
}

/// Direct code references and thunk words under non-vtable data objects.
pub(super) fn realtime_ref_slots(u: &Unit, refs: CodeRefsRef<'_>) -> Vec<u32> {
    let mut out = refs.slots().to_vec();
    for &i in refs.data() {
        if !u.syms.is_vtable_obj(i) { crate::syms::data_obj_thunks(u, i, &mut out); }
    }
    out
}

/// A reached slot whose code was installed or restored needs the next audit and top tier.
/// A patch can roll back to code from before the slot entered the reach.
pub(super) fn realtime_seen(id: u32, dirty: bool) -> bool {
    let mut g = REALTIME.lock().unwrap_or_else(|e| e.into_inner());
    let Some(rt) = g.as_mut() else { return false };
    let seen = rt.seen.contains(&id);
    if seen && dirty {
        crate::zone_alloc::kept_with(|| rt.dirty.push(id));
    }
    seen
}

/// The slots new code of slot `id` references (`refs`, realtime_ref_slots) that the reach has not
/// walked; none when `id` is not real-time code. A diverging slot stays out (the walk stops
/// there). One whose signature nobody read yet, and `known` (slot, realtime_cut) does not have, is
/// in the second list: this runs in publishes.
/// An O2/O3 build or a verdict's rebuild can call slots the code it replaces did not (SPEC-V twins and their verified bodies are separate slots).
pub(super) fn realtime_new_refs(u: &Unit, id: u32, refs: CodeRefsRef<'_>, held_covered: bool, dirty: bool, known: &[(u32, bool)]) -> (Vec<u32>, Vec<u32>) {
    let mut unread = Vec::new();
    if !realtime_seen(id, dirty) {
        return (Vec::new(), unread);
    }
    let mut refs = realtime_ref_slots(u, refs);
    refs.sort_unstable();
    refs.dedup();
    with_rt(|rt| refs.retain(|c| !rt.seen.contains(c) && !(held_covered && rt.held.contains(c)) && (*c as usize) < u.fns.len()));
    refs.retain(|&c| match try_realtime_cut(u, c).or_else(|| known.iter().find(|k| k.0 == c).map(|k| k.1)) {
        Some(cut) => !cut,
        None => { unread.push(c); false }
    });
    (refs, unread)
}

/// Initial values referenced by a replacement whose fn pointers still need indexing.
pub(super) fn realtime_new_statics(id: u32, refs: CodeRefsRef<'_>, queued_covered: bool) -> Vec<u32> {
    if refs.statics().is_empty() {
        return Vec::new();
    }
    with_rt(|rt| {
        if !rt.seen.contains(&id) {
            return Vec::new();
        }
        refs.statics().iter().copied().filter(|d| !rt.statics.contains(d) && !(queued_covered && rt.new_statics.contains(d))).collect()
    })
}

/// Vtables a replacement of real-time code names that the gate does not know as named yet.
pub(super) fn realtime_new_named(u: &Unit, id: u32, refs: CodeRefsRef<'_>) -> Vec<(u64, String)> {
    if refs.data().is_empty() || !with_rt(|rt| rt.seen.contains(&id)) { return Vec::new(); }
    let named = realtime_named_vtables(u, refs);
    with_rt(|rt| named.into_iter().filter(|v| !rt.named.contains(&v.0)).collect())
}

/// Call-site notes of a replacement that the reach must read before the install.
pub(super) fn realtime_new_notes(id: u32, refs: CodeRefsRef<'_>, queued_covered: bool) -> Vec<u32> {
    if refs.notes().is_empty() { return Vec::new(); }
    with_rt(|rt| {
        if !rt.seen.contains(&id) { return Vec::new(); }
        refs.notes().iter().copied().filter(|s| !rt.notes.contains(s) && !(queued_covered && rt.new_notes.contains(s))).collect()
    })
}

/// Discover entries on the same publication path for fresh code and warm
/// links. Include referenced slots before the callback's first invocation,
/// when a generic entry already has its concrete substitutions.
fn effect_entries(u: &Unit, slots: impl Iterator<Item = u32>) -> Vec<u32> {
    slots.filter(|&id| {
        if id as usize >= u.fns.len() { return false; }
        let FnKey::Inst(d, _) = u.fns[id as usize].key() else { return false };
        relax_types::effects::contract(&u.prog, *d).rt_entry
    }).collect()
}

/// New code for slot `id` is installed at `site` (Unit::install_code, install_prelinked: every
/// install), referencing `refs`. What real-time code references is walked after the current
/// request. A build that replaces real-time code has had that done before its install
/// (realtime_before_install). A replacement that introduces unread notes or references here is a
/// hole because a real-time thread can call its new targets before the walk. It is reported and
/// counted by std::relax::realtime_holes. A first successful install after a failed compile
/// schedules its references for the walk.
pub(super) unsafe fn realtime_installed(up: *mut Unit, id: u32, refs: CodeRefsRef<'_>, site: &'static std::panic::Location<'static>) {
    let u = &*up;
    if u.aux { return; }
    if up == cur_unit() && relax_front::item_hints::has_effects(&u.prog) {
        let mut roots = effect_entries(u, std::iter::once(id).chain(realtime_ref_slots(u, refs)).chain(refs.taken().iter().copied()));
        if !roots.is_empty() {
            with_rt(|rt| roots.retain(|i| !rt.seen.contains(i) && !rt.queued.contains_key(i)));
            if !roots.is_empty() {
                with_rt(|rt| rt.x_roots.extend_from_slice(&roots));
                realtime_reach_queued(up, roots, "effect entry");
            }
        }
    }
    if !RT_ANY.load(Ordering::Acquire) { return; }
    // Keep the candidate index current even for code compiled by the walk. Its steps read the
    // signatures: this runs in publishes, which may not wait for one (rule I-PUB).
    if RT_SIGS.load(Ordering::Acquire) && !refs.taken().is_empty() {
        let new = with_rt(|rt| {
            let before = rt.taken_backlog.len();
            rt.taken_backlog.extend(refs.taken().iter().copied().filter(|c| !rt.sig_indexed.contains(c)));
            rt.taken_backlog.len() != before
        });
        if new { realtime_reach_queued(up, Vec::new(), "fn pointer"); }
    }
    if RT_KEEP.with(|k| k.get()) { return; }
    // The reach already covers held slots and queued statics and notes.
    let (new, unread) = realtime_new_refs(u, id, refs, true, true, &[]);
    if !unread.is_empty() {
        if u.fns[id as usize].is_compiled() { with_rt(|rt| rt.unsure.extend(unread.iter().map(|&c| (c, id)))); }
        realtime_reach_queued(up, unread, "new code");
    }
    let statics = realtime_new_statics(id, refs, true);
    let notes = realtime_new_notes(id, refs, true);
    let named = realtime_new_named(u, id, refs);
    if new.is_empty() && statics.is_empty() && notes.is_empty() {
        if !named.is_empty() {
            with_rt(|rt| rt.new_named.extend(named));
            realtime_reach_queued(up, Vec::new(), "new code");
        }
        return;
    }
    with_rt(|rt| {
        rt.new_statics.extend_from_slice(&statics);
        rt.new_notes.extend_from_slice(&notes);
        rt.new_named.extend(named);
    });
    if u.fns[id as usize].is_compiled() {
        RT_HOLES.fetch_add(1, Ordering::Relaxed);
        let kind = code_as_now().map_or_else(|| "?".to_string(), |k| format!("{} {}", k.tier_name(), k.origin_name()));
        let names: Vec<String> = new.iter().take(4).map(|&c| format!("`{}`", short_name(&u.fns[c as usize].name()))).collect();
        let thread = if owner::is_owner() { owner::serving_detail() } else { format!("thread `{}`", std::thread::current().name().unwrap_or("?")) };
        eprintln!("relax rt: hole: new {} code of real-time `{}` installed at {}:{} ({}) before its walk: {} slots ({}), {} statics and {} notes it references were not walked ahead{}", kind, short_name(&u.fns[id as usize].name()), site.file(), site.line(), thread, new.len(), names.join(", "), statics.len(), notes.len(), if RT_ARMED.load(Ordering::Acquire) > 0 { "; a real-time thread can meet them" } else { "" });
    } else if rt_trace() {
        eprintln!("relax rt: real-time `{}` got its first code: {} slots it references walked", short_name(&u.fns[id as usize].name()), new.len());
    }
    realtime_reach_queued(up, new, "new code");
}

/// A tier-up build of slot `id` (O3), or a live
/// patch's new code of it (reload.rs, on the owner), is built and about to replace its code: when
/// `id` is real-time code, its new direct references, static initializers and call-site notes
/// enter the reach before the install. The install waits for their targets to compile. The old code runs until then, so a real-time thread
/// never meets a lazy stub in the new code. (Queued for the drain after the install instead, a
/// real-time thread could call a new callee first and compile it: a stall.) The walk is the
/// reach's own, in its bounded owner steps, and this build's thread waits for it; a build the
/// owner runs itself walks them here.
///
/// When `id` is not real-time code (yet), the walk holds it until the install (the RtBuild this
/// returns is dropped at the end of the install's publish): a walk that took it in between would
/// read the references of the code this build replaces. Every program's tier-up builds pass here
/// (the first mark can come while one is in flight): a lock and a map entry each.
pub(crate) unsafe fn realtime_before_install(up: *mut Unit, id: u32, relocs: &[relax_backend::rir::RelocAt]) -> RtBuild {
    if (*up).aux || RT_KEEP.with(|k| k.get()) {
        return RtBuild::NONE;
    }
    // Pool admission pins an exact resident version. Track even an
    // already-reached build through publication so it cannot pass a new arm.
    let pool = (&*up).hydrate.pool_bridge().is_some();
    let (in_set, mut build) = with_rt(|rt| {
        if pool && rt.pool_held.contains(&id) { return (false, RtBuild { slot: None, cut: true }); }
        let seen = rt.seen.contains(&id);
        let slot = (pool || !seen).then(|| {
            *rt.building.entry(id).or_default() += 1;
            (up as usize, id)
        });
        (seen, RtBuild { slot, cut: false })
    });
    if !in_set { return build; }
    let queue = |known: &[(u32, bool)]| {
        let u = &*up;
        // (a slot held for its own build in flight is not walked yet: this install waits for it)
        let refs = CodeRefs::of_relocs(u, relocs);
        let (new, unread) = realtime_new_refs(u, id, refs.as_ref(), false, false, known);
        if !unread.is_empty() { return Err(unread); }
        let statics = realtime_new_statics(id, refs.as_ref(), false);
        let notes = realtime_new_notes(id, refs.as_ref(), false);
        if new.is_empty() && statics.is_empty() && notes.is_empty() {
            return Ok(0);
        }
        if rt_trace() {
            eprintln!("relax rt: new code of {} needs {} slots, {} statics and {} notes walked before install", short_name(&u.fns[id as usize].name()), new.len(), statics.len(), notes.len());
        }
        with_rt(|rt| { rt.new_statics.extend(statics); rt.new_notes.extend(notes); });
        let t = RT_TICKET.fetch_add(1, Ordering::AcqRel) + 1;
        realtime_reach_queued(up, new, "new code");
        with_rt(|rt| rt.added = rt.added.max(t));
        Ok(t)
    };
    // (kept: a signature CodeDB does not have stays unread)
    let mut known = Vec::new();
    let ticket = loop {
        match owner::publish(|| queue(&known)) {
            Ok(ticket) => break ticket,
            Err(unread) => known.extend(owner::call(owner::Class::Background, || unread.into_iter().map(|c| (c, realtime_cut(&*up, c))).collect::<Vec<_>>())),
        }
    };
    if ticket == 0 {
        return build;
    }
    if owner::is_owner() {
        realtime_step_for(up, u64::MAX);
        if pool && RT_DONE.load(Ordering::Acquire) < ticket { build.cut = true; }
        return build;
    }
    // (a stop ends the wait: the process is ending, or the tiers stopped for a cache write)
    let waiting = || RT_DONE.load(Ordering::Acquire) < ticket && !TIER_STOP.load(Ordering::SeqCst) && !SPEC_STOP.load(Ordering::SeqCst);
    RT_WAITERS.fetch_add(1, Ordering::SeqCst);
    while waiting() {
        // the reach's builds run on the threads waiting for it too: every worker may wait here
        let gave_way = match queue::take_reach() {
            Some((unit, rid)) => {
                if run_reach(unit, rid) {
                    continue;
                }
                true
            }
            None => false,
        };
        let _budget = crate::pool::suspend();
        let _idle = JobIdle::enter();
        let g = RT_DONE_WAKE.0.lock().unwrap_or_else(|e| e.into_inner());
        // (a reach build queued after the take above notifies under this lock; one that gave way
        // to a front writer is taken again after a moment)
        if gave_way {
            drop(RT_DONE_WAKE.1.wait_timeout(g, std::time::Duration::from_millis(5)));
        } else if waiting() && !queue::reach_queued() {
            drop(RT_DONE_WAKE.1.wait_timeout(g, TIER1_POLL));
        }
    }
    RT_WAITERS.fetch_sub(1, Ordering::SeqCst);
    let cut = RT_DONE.load(Ordering::Acquire) < ticket;
    if cut && rt_trace() {
        eprintln!("relax rt: the tiers stopped before the new references of `{}` were walked: its build is dropped", short_name(&(&*up).fns[id as usize].name()));
    }
    build.cut = cut;
    build
}

/// A tier-up build of a slot outside the real-time set, from its walk check
/// (realtime_before_install) to the end of its install's publish, where it is dropped: the walk
/// holds the slot meanwhile (RealTime::building / held) and takes it now, reading the references
/// of the code that was installed (or kept, when the build was dropped).
///
/// `cut`: the walk of the new references did not finish (the tiers stopped or the owner
/// needs an off-owner pool lookup). The site drops its build, the old code stays.
#[must_use]
pub(crate) struct RtBuild {
    pub(super) slot: Option<(usize, u32)>,
    pub(super) cut: bool,
}

impl RtBuild {
    pub(super) const NONE: RtBuild = RtBuild { slot: None, cut: false };
}

impl Drop for RtBuild {
    fn drop(&mut self) {
        let Some((upn, id)) = self.slot.take() else { return };
        let post = with_rt(|rt| {
            match rt.building.get_mut(&id) {
                Some(n) if *n > 1 => {
                    *n -= 1;
                    return false;
                }
                _ => {
                    rt.building.remove(&id);
                }
            }
            let Some(i) = rt.held.iter().position(|&h| h == id) else { return false };
            rt.held.swap_remove(i);
            rt.todo.push(id);
            // (the reach waits for its held slots with no step posted: realtime_step_for)
            !std::mem::replace(&mut rt.scheduled, true)
        });
        if post {
            post_realtime_step(upn as *mut Unit);
        }
    }
}

/// Real-time slots `ids` below O3 are queued for it. RELAX_RT_TRACE: the tiers they run at now.
pub(super) unsafe fn realtime_top_tier(up: *mut Unit, ids: &[u32]) {
    if !queue::takes_jobs() { return; }
    let u = &*up;
    let (mut o3, mut below) = (0, 0);
    for &id in ids {
        if (id as usize) >= u.fns.len() || !u.fns[id as usize].is_compiled() || matches!(*u.fns[id as usize].key(), FnKey::Glue(..) | FnKey::Sandbox(_) | FnKey::Ctfe(_)) {
            continue;
        }
        if u.fns[id as usize].is_o3(Ordering::Relaxed) {
            o3 += 1;
            continue;
        }
        below += 1;
        if u.tier1.is_some() { queue_now(u, id, Q_MARKED); }
    }
    if rt_trace() {
        eprintln!("relax rt: tiers of {} real-time slots: {} below O3 (queued for it), {} O3", ids.len(), below, o3);
    }
}

/// Compiles a slot if needed and reads direct references, statics and call-site notes from
/// the installed body. Its baseline, optimized, cached and image bodies can differ.
pub(super) unsafe fn realtime_refs(up: *mut Unit, id: u32) -> (Vec<u32>, Vec<u32>, Vec<u32>, Vec<(u64, String)>) {
    let was = RT_KEEP.with(|k| k.replace(true));
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if !(&*up).fns[id as usize].is_compiled() {
            let _ = compile_slot_locked(up, id, false);
        }
        // (every install records its code's references, and a slab's body gets its record here: code
        // without one is a hole the audit names when the reach is done)
        if let Err(e) = pool_demand::read_slab_refs(up, id) {
            if rt_trace() { eprintln!("relax rt: slab body of slot #{id} stays unread: {e}"); }
        }
        let u = &*up;
        let f = &u.fns[id as usize];
        if !f.is_compiled() {
            return Default::default();
        }
        if let Some(p) = f.alias_of() {
            return (vec![p], Vec::new(), Vec::new(), Vec::new());
        }
        let code = u.code.read().unwrap_or_else(|e| e.into_inner());
        code.refs_at(f.code).map(|refs| (realtime_ref_slots(u, refs), refs.statics().to_vec(), refs.notes().to_vec(), realtime_named_vtables(u, refs))).unwrap_or_default()
    }));
    RT_KEEP.with(|k| k.set(was));
    r.unwrap_or_default()
}

/// Queues a registered vtable when a call already names one of its principal or shared keys.
pub(crate) fn realtime_vtable(addr: u64, name: &str) {
    if !RT_NOTES.load(Ordering::Acquire) { return; }
    let known = with_rt(|rt| crate::syms::vtable_name_keys(name).any(|key| {
        rt.called.contains_key(key) || rt.shares.contains(key) && rt.called.contains_key("-")
    }));
    if known {
        crate::zone_alloc::kept_with(|| RT_PENDING.lock().unwrap_or_else(|e| e.into_inner()).push(addr));
    }
}

/// The startup manifest's order (cache.rs record_manifest) and its before-present length: the
/// slots called before the present (startup_set_called), and the real-time set before the first
/// present too, so the next run's startup image links it before main (a device opened right after
/// the first frame finds its code installed).
pub fn manifest_order(u: &Unit, order: Vec<u32>, present: usize) -> (Vec<u32>, usize) {
    let present = present.min(order.len());
    let (order, present) = startup_set_called(u, order, present);
    let set = REALTIME.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|r| r.set.clone()).unwrap_or_default();
    if set.is_empty() {
        return (order, present);
    }
    let present = present.min(order.len());
    let head: crate::fxhash::HashSet<u32> = order[..present].iter().copied().collect();
    let add: Vec<u32> = set.into_iter().filter(|id| !head.contains(id)).collect();
    let addset: crate::fxhash::HashSet<u32> = add.iter().copied().collect();
    let mut out = Vec::with_capacity(order.len() + add.len());
    out.extend_from_slice(&order[..present]);
    out.extend(add.iter().copied());
    let n = out.len();
    out.extend(order[present..].iter().copied().filter(|id| !addset.contains(id)));
    (out, n)
}

#[cfg(test)]
mod startup_tests {
    use super::*;

    #[test]
    fn realtime_auxiliary_slots_never_join_the_program_reach() {
        isolated_test!(realtime_auxiliary_slots_never_join_the_program_reach);
        crate::borrowck::lazy::disable_gandalf();
        let names = ["entry", "helper"];
        let (mut app, ids) = crate::jit::tests::unit_of("rt_app", "#![no_std] pub fn entry() {} pub fn helper() {}", &names, false);
        let (mut aux, other) = crate::jit::tests::unit_of("rt_aux", "#![no_std] pub fn entry() -> fn() { helper } pub fn helper() {}", &names, false);
        assert_eq!(ids, other);
        let (entry, helper) = (ids[0], ids[1]);
        // As in pmhost, only the program owns the process-wide tier-up state.
        aux.aux = true;
        aux.keep_compile_state = true;
        aux.tier1 = None;
        // (no O3 build changes the reach meanwhile)
        app.tier1 = None;
        // SAFETY: both units stay boxed through the owner requests and retirement.
        let ticket = owner::call(owner::Class::Program, || unsafe {
            adopt_runtime_unit(&mut *app);
            adopt_runtime_unit(&mut *aux);
            let ticket = realtime_mark_slots(&mut *app, vec![entry]);
            realtime_step_for(&mut *app, u64::MAX);
            ticket
        });
        let reach = || {
            let slots = with_rt(|rt| (rt.set.clone(), rt.dirty.len(), rt.queued.len(), rt.building.len()));
            (slots, RT_DONE.load(Ordering::Acquire), realtime_pending(), owner::queued_in(owner::Class::Program))
        };
        let (before, held, after) = owner::call(owner::Class::Program, || unsafe {
            let before = reach();
            let build = realtime_before_install(&mut *aux, helper, &[]);
            let held = with_rt(|rt| rt.building.contains_key(&helper));
            drop(build);
            let _ = compile_slot_locked(&mut *aux, entry, false);
            realtime_reach_queued(&mut *aux, vec![helper], "new code");
            // Even a failing test must not leave the owner a pointer into a freed unit.
            if owner::program_waiting() { owner::void_posts(); }
            (before, held, reach())
        });
        unsafe { retire_unit(&mut *aux); }
        let body = &aux.fns[entry as usize];
        assert!(body.is_compiled(), "{:?}", body.meta().build_err);
        let slots = aux.code.read().unwrap().refs_at(body.code).unwrap().slots().to_vec();
        assert!(slots.contains(&helper), "expected helper {helper} among {slots:?}");
        drop(aux);
        assert_eq!(before, ((vec![entry], 0, 0, 0), ticket, 0, 0));
        assert!(!held);
        assert_eq!(after, before);
        assert_eq!(owner::call(owner::Class::Program, reach), before);
        assert!(!app.fns[helper as usize].is_compiled());
    }

    /// New code of a real-time slot can name functions whose signatures nobody read yet. The
    /// publishes before and in its install leave those to the owner's own turns (rule I-PUB).
    #[test]
    fn new_realtime_code_reads_no_signature_in_a_publish() {
        isolated_test!(new_realtime_code_reads_no_signature_in_a_publish);
        crate::borrowck::lazy::disable_gandalf();
        let mut session = crate::Session::default();
        session.options.tyck_ahead = false;
        let names = ["entry", "quick", "stuck", "late", "late_stuck"];
        let (mut u, ids) = crate::jit::tests::unit_of_session("rt_unread", "#![no_std] pub fn entry() {} pub fn quick() {}
            pub fn stuck() -> ! { loop {} } pub fn late() {} pub fn late_stuck() -> ! { loop {} }", &names, session);
        u.tier1 = None;
        let up = &mut *u as *mut Unit;
        let calls = |to: &[u32]| to.iter().map(|&c| relax_backend::rir::RelocAt { at: 0, kind: relax_backend::rir::RelocKind::Note,
            target: relax_backend::rir::Reloc::Call(c) }).collect::<Vec<_>>();
        let ready = |id: u32| {
            // SAFETY: only this test's owner turns use the unit, which outlives them.
            let u = unsafe { &*up };
            let FnKey::Inst(d, _) = *u.fns[id as usize].key() else { panic!("no instance") };
            u.tcx.fn_sig_ready(&u.prog, d).is_some()
        };
        let in_reach = |id: u32| with_rt(|rt| rt.set.contains(&id));
        // SAFETY: as above.
        owner::call(owner::Class::Program, || unsafe {
            adopt_runtime_unit(up);
            realtime_mark_slots(up, vec![ids[0]]);
            realtime_step_for(up, u64::MAX);
            assert!(in_reach(ids[0]) && ids[1..].iter().all(|&id| !ready(id)));
            let build = realtime_before_install(up, ids[0], &calls(&ids[1..3]));
            assert!(!build.cut && in_reach(ids[1]) && !in_reach(ids[2]));
            drop(build);
            // Code installed without that walk: the step tells the hole from the cut.
            let (holes, refs) = (__relax_realtime_holes(), CodeRefs::of_relocs(&*up, &calls(&ids[3..])));
            owner::publish(|| realtime_installed(up, ids[0], refs.as_ref(), std::panic::Location::caller()));
            assert!(ids[3..].iter().all(|&id| !ready(id)), "a publish must not compute a signature");
            realtime_step_for(up, u64::MAX);
            assert!(in_reach(ids[3]) && !in_reach(ids[4]));
            assert_eq!(__relax_realtime_holes(), holes + 1);
            if owner::program_waiting() { owner::void_posts(); }
            clear_runtime_unit_for_test(up);
        });
    }

    /// An effect root and a function whose address new code takes, both found in the publish of an
    /// install: the walk reads their signatures, and they still join.
    #[test]
    fn installed_roots_and_taken_slots_leave_their_signatures_to_the_walk() {
        isolated_test!(installed_roots_and_taken_slots_leave_their_signatures_to_the_walk);
        crate::borrowck::lazy::disable_gandalf();
        let mut session = crate::Session::default();
        session.options.tyck_ahead = false;
        let names = ["host", "audio", "hook", "other"];
        let (mut u, ids) = crate::jit::tests::unit_of_session("rt_unread_roots", "#![no_std] pub fn host() {}
            #[makepad::rt_audio] pub fn audio(_: fn(u8, u8)) {} pub fn hook(_: u8, _: u8) {} pub fn other(_: u8) {}", &names, session);
        u.tier1 = None;
        let up = &mut *u as *mut Unit;
        let [host, audio, hook, other] = ids[..] else { panic!("four functions") };
        // SAFETY: only this test's owner turns use the unit, which outlives them.
        owner::call(owner::Class::Program, || unsafe {
            let ready = |id: u32| {
                let FnKey::Inst(d, _) = *(&*up).fns[id as usize].key() else { panic!("no instance") };
                (&*up).tcx.fn_sig_ready(&(*up).prog, d).is_some()
            };
            let in_reach = |id: u32| with_rt(|rt| rt.set.contains(&id));
            let install = |target: fn(u32) -> relax_backend::rir::Reloc, to: &[u32]| {
                let relocs: Vec<_> = to.iter().map(|&c| relax_backend::rir::RelocAt { at: 0, kind: relax_backend::rir::RelocKind::Note, target: target(c) }).collect();
                let refs = CodeRefs::of_relocs(&*up, &relocs);
                owner::publish(|| realtime_installed(up, host, refs.as_ref(), std::panic::Location::caller()));
                assert!(to.iter().all(|&id| !ready(id)), "a publish must not compute a signature");
                realtime_step_for(up, u64::MAX);
            };
            adopt_runtime_unit(up);
            let a = (*up).tcx.tys.u8_;
            let call = rt_sig_note(&*up, &[a, a], (*up).tcx.tys.unit, false, false);
            realtime_note(&*up, (*up).syms.note(call).id);
            install(relax_backend::rir::Reloc::Call, &[audio]);
            assert!(in_reach(audio) && RT_SIGS.load(Ordering::Acquire), "the root's parameter makes its signature cross");
            install(relax_backend::rir::Reloc::Thunk, &[hook, other]);
            assert!(in_reach(hook) && !in_reach(other) && !in_reach(host));
            if owner::program_waiting() { owner::void_posts(); }
            clear_runtime_unit_for_test(up);
        });
    }

    #[test]
    fn effects_seed_audio_and_interrupt_slots() {
        isolated_test!(effects_seed_audio_and_interrupt_slots);
        let (u, ids) = crate::jit::tests::unit_of("effect_roots", "#![no_std] #[makepad::rt_audio] pub fn a() {} #[makepad::irq_context] pub fn b() {} #[makepad::ui_thread] pub fn c() {}", &["a", "b", "c"], false);
        assert!(relax_front::item_hints::has_effects(&u.prog));
        assert_eq!(effect_entries(&u, ids.iter().copied()), ids[..2]);
    }

    #[test]
    fn realtime_arity_bucketing_matches_unbucketed_reach_on_open_and_late_sigs() {
        isolated_test!(realtime_arity_bucketing_matches_unbucketed_reach_on_open_and_late_sigs);
        for (text, arity) in [
            ("fn( ) -> ()", Some(0)),
            ("extern \"C\" fn(Map<A, (B, C)>, fn([T; {N}]) -> (D, E)) -> F", Some(2)),
            ("fn(fn() -> fn(X, Y) -> Z, [u8; 2], ())", Some(3)),
            ("fn(extern \"C\" fn(A, B) -> C) -> ()", Some(1)),
            ("fn([A, B)) -> ()", None), ("fn(A,, B)", None), ("fn(A", None),
            ("fn(A) ->", None), ("fn(A) -> (", None), ("fn(@) -> ()", None),
            ("fn([u8; b')'])", None), ("unknown", None), ("extern \"C\" fn(A, ...) -> B", None),
        ] {
            assert_eq!(parse_fn_ptr_arity(text), arity, "{text}");
        }

        fn check_reach(u: &mut Unit, ids: &[u32], open: &[u64]) {
            let mut expected: Vec<_> = ids.iter().copied().filter(|&id| open.contains(&realtime_slot_key(u, id).unwrap())).collect();
            unsafe { realtime_step_for(u, u64::MAX); }
            let mut actual = with_rt(|rt| rt.set.clone());
            actual.sort_unstable();
            expected.sort_unstable();
            assert_eq!(actual, expected, "reach differed from hashing all candidates");
        }

        crate::borrowck::lazy::disable_gandalf();
        let names = ["r0", "c0", "r1", "c1", "r2", "c2", "r3", "c3", "r4", "c4", "r5", "c5", "other", "late"];
        let source = r#"#![no_std]
            pub fn r0() {}                             pub extern "C" fn c0() {}
            pub fn r1(_: u8) {}                        pub extern "C" fn c1(_: u8) {}
            pub fn r2(_: u8, _: u8) {}                 pub extern "C" fn c2(_: u8, _: u8) {}
            pub fn r3(_: u8, _: u8, _: u8) {}          pub extern "C" fn c3(_: u8, _: u8, _: u8) {}
            pub fn r4(_: u8, _: u8, _: u8, _: u8) {}   pub extern "C" fn c4(_: u8, _: u8, _: u8, _: u8) {}
            pub fn r5(_: u8, _: u8, _: u8, _: u8, _: u8) {} pub extern "C" fn c5(_: u8, _: u8, _: u8, _: u8, _: u8) {}
            pub extern "C" fn other(_: u8, _: bool) {} pub extern "C" fn late(_: u8, _: u8) {}
        "#;
        let (mut u, ids) = crate::jit::tests::unit_of("rt_buckets", source, &names, false);
        owner::call(owner::Class::Program, || {
            use crate::types::{Abi, FnHeader};
            unsafe { adopt_runtime_unit(&mut *u); }
            let a = u.tcx.tys.u8_;
            let ret = u.tcx.tys.unit;
            let c2 = rt_sig_hash(&u, &[a, a], ret, true);
            let r1 = rt_sig_hash(&u, &[a], ret, false);
            let c0 = rt_sig_hash(&u, &[], ret, true);
            let (&late, initial) = ids.split_last().unwrap();
            realtime_index_candidates(&u, initial);
            let call = rt_sig_note(&u, &[a, a], ret, true, false);
            realtime_note(&u, u.syms.note(call).id);
            assert!(with_rt(|rt| rt.sig_slots.is_empty() && rt.hash_backlog.is_empty()),
                "a call alone must wait for a crossing");

            let header = FnHeader { abi: Abi::C, ..FnHeader::RUST };
            let fp = u.tcx.tys.intern(TyKind::FnPtr(u.tcx.tys.mk_list(&[a, a]), ret, header, 0));
            realtime_cross_sources(&u, &[], &[fp]);
            realtime_cross_step(&u);
            with_rt(|rt| {
                assert_eq!(rt.sig_meta[&c2], (2, Some(true)));
                assert!(rt.hash_backlog.len() == 2 && [ids[5], ids[12]].iter().all(|id| rt.hash_backlog.contains(id)),
                    "only two-parameter C slots should be promoted");
                assert_eq!(rt.sig_buckets.len(), 11);
                assert!(rt.sig_slots.is_empty(), "promotion must defer hashing to the owner step");
                rt.taken_backlog.extend_from_slice(&ids); // includes duplicates and a newly taken slot
            });
            check_reach(&mut u, &ids, &[c2]);
            with_rt(|rt| {
                assert!(rt.set.contains(&late));
                assert_eq!(rt.sig_slots.values().map(Vec::len).sum::<usize>(), 3, "hash each matching-bucket slot once");
            });

            let host = rt_sig_note(&u, &[a], ret, false, true);
            realtime_note(&u, u.syms.note(host).id);
            with_rt(|rt| {
                assert_eq!(rt.sig_meta[&r1], (1, None));
                assert!(rt.hash_backlog.len() == 2 && [ids[2], ids[3]].iter().all(|id| rt.hash_backlog.contains(id)),
                    "host note should promote both ABI classes");
            });
            check_reach(&mut u, &ids, &[c2, r1]);

            let unknown = RtNote::Sig { hash: c0, readable: "unknown", host: true }.name();
            realtime_note(&u, u.syms.note(unknown).id);
            assert!(with_rt(|rt| rt.open_all_buckets && rt.sig_buckets.is_empty()), "unknown spelling must promote every bucket");
            check_reach(&mut u, &ids, &[c2, r1, c0]);
        });
    }

    #[cfg(unix)]
    fn wait_for_reach(ticket: u64) {
        let guard = RT_DONE_WAKE.0.lock().unwrap();
        let (_guard, _) = RT_DONE_WAKE.1.wait_timeout_while(guard, std::time::Duration::from_secs(5),
            |_| RT_DONE.load(Ordering::Acquire) < ticket).unwrap();
        assert!(RT_DONE.load(Ordering::Acquire) >= ticket, "reach still pending: {}", realtime_pending());
    }

    #[cfg(unix)]
    #[test]
    fn realtime_sparse_callback_links_unnamed_callees() {
        isolated_test!(realtime_sparse_callback_links_unnamed_callees);
        sparse_callback(None);
    }

    #[cfg(unix)]
    #[test]
    fn realtime_sparse_callback_compiles_after_pool_miss() {
        isolated_test!(realtime_sparse_callback_compiles_after_pool_miss);
        sparse_callback(Some("callback"));
    }

    #[cfg(unix)]
    #[test]
    fn realtime_sparse_callee_miss_below_linked_callback() {
        isolated_test!(realtime_sparse_callee_miss_below_linked_callback);
        sparse_callback(Some("leaf"));
    }

    #[cfg(unix)]
    fn sparse_callback(first_miss: Option<&str>) {
        let src = r#"#![no_std]
            fn marker<T>(_: &T) {}
            #[inline(never)] fn leaf(n: u64) -> u64 { n ^ 42 }
            pub extern "C" fn callback(n: u64) -> u64 { leaf(n) }
            pub extern "C" fn main() -> usize {
                (marker::<extern "C" fn(u64) -> u64> as usize) ^ (callback as usize)
            }
        "#;
        crate::cache::pool_runtime::with_precompiled_desktop(src, |mut out, boot| {
            let session = out.unit.session.clone();
            let gate = out.unit.hydrate.clone();
            let bridge = gate.pool_bridge().unwrap();
            let slot = |name: &str| (0..bridge.slot_count() as u32)
                .find(|&id| bridge.slot_binding(id).unwrap().name.contains(name)).unwrap();
            let (marker, callback, leaf) = (slot("marker"), slot("callback"), slot("leaf"));
            let root = out.unit.entry(marker) as usize;
            // SAFETY: this is callback's permanent thunk with its exact ABI.
            let entry: extern "C" fn(u64) -> u64 = unsafe { std::mem::transmute(out.unit.entry(callback) as usize) };
            let up = &mut *out.unit as *mut Unit;
            // SAFETY: the isolated test pins the running unit through attach and the reach.
            unsafe { set_runtime_unit(up); }
            gate.request(HydrateDemand::Host);
            let _live = unsafe { boot.hydrate(&session, up, &gate) }.unwrap();
            unsafe { name_realtime_root(up, root as u64); }
            *CHECK_FAILURES.lock().unwrap() = Some(Vec::new());
            assert!(out.unit.published_slot_key(marker).is_some());
            for id in [callback, leaf] {
                let f = &out.unit.fns[id as usize];
                assert!(!f.is_compiled() && matches!(f.key(), FnKey::Glue(GLUE_UNNAMED, _)));
                assert!(out.unit.published_slot_key(id).is_none());
            }
            let mark = || __relax_realtime(root, &entry as *const _ as usize, 0, 0);
            let miss = first_miss.map(slot);
            let ticket = if let Some(id) = miss {
                if id == leaf {
                    // The linked caller cannot name its callee by lowering it.
                    assert!(unsafe { pool_demand::demand_post_attach(up, callback) }.is_some());
                    assert!(out.unit.needs_pool_binding(leaf));
                }
                // Refuse remaining launch bodies while retaining their CodeDB identities.
                // A synchronous walk must not steal an outstanding pool job either.
                hold_reach_builds(true);
                let ticket = owner::call(owner::Class::Program, || unsafe {
                    (*up).begin_patch();
                    let ticket = mark();
                    realtime_step_for(up, u64::MAX);
                    realtime_step_for(up, u64::MAX);
                    ticket
                });
                assert!(realtime_out(id) && !realtime_reached(id));
                hold_reach_builds(false);
                ticket
            } else { mark() };
            wait_for_reach(ticket);
            stop_queue_workers(std::time::Duration::from_secs(1));
            let failures = CHECK_FAILURES.lock().unwrap().take().unwrap();
            assert!(failures.is_empty(), "{failures:?}");
            for id in [callback, leaf] {
                let f = &out.unit.fns[id as usize];
                assert!(realtime_reached(id) && f.is_compiled(), "slot {id}: {:?}", f.meta().build_err);
                assert_ne!(out.unit.code.read().unwrap().kind_of(f.code).tier, tier::STUB);
                let linked = miss.is_none() || miss == Some(leaf) && id == callback;
                assert_eq!(out.unit.published_slot_key(id).is_none(), linked);
                assert_eq!(bridge.installed(id).is_some(), linked);
            }
            assert_eq!(realtime_pending(), 0);
            assert_eq!(__relax_realtime_holes(), 0);
            assert_eq!(entry(100), 100 ^ 42);
            unsafe { clear_runtime_unit_for_test(up); }
        });
    }

    #[cfg(unix)]
    #[test]
    fn precompiled_realtime_keeps_same_signature_callbacks_distinct() {
        isolated_test!(precompiled_realtime_keeps_same_signature_callbacks_distinct);
        use std::time::Duration;
        static WOKEN: OnceLock<std::sync::mpsc::Sender<()>> = OnceLock::new();
        extern "C" fn wake() { let _ = WOKEN.get().unwrap().send(()); }
        let (send, receive) = std::sync::mpsc::channel();
        WOKEN.set(send).unwrap();
        let src = r#"#![no_std]
            fn marker<T>(_: &T) {}
            pub extern "C" fn callback_a() -> u64 { 1 }
            pub extern "C" fn callback_b() -> u64 { 2 }
            pub extern "C" fn main() -> usize {
                (marker::<extern "C" fn() -> u64> as usize) ^ (callback_a as usize) ^ (callback_b as usize)
            }
        "#;
        crate::cache::pool_runtime::with_precompiled_desktop(src, |mut out, boot| {
            let gate = out.unit.hydrate.clone();
            let b = gate.pool_bridge().unwrap();
            let entry = |name: &str| out.unit.entry((0..b.slot_count() as u32)
                .find(|&id| b.slot_binding(id).unwrap().name.contains(name)).unwrap()) as usize;
            let root = entry("marker");
            let (a, b) = (entry("callback_a"), entry("callback_b"));
            let mark = |target: usize| {
                // SAFETY: both entries have exactly the marker's function type.
                let callback: extern "C" fn() -> u64 = unsafe { std::mem::transmute(target) };
                __relax_realtime(root, &callback as *const _ as usize, 0, 0)
            };
            let session = out.unit.session.clone();
            let up = &mut *out.unit as *mut Unit;
            // SAFETY: this test pins the running Unit throughout synchronous
            // hydration and drains the reach before releasing its owner.
            unsafe { set_runtime_unit(up); }
            let first = mark(a);
            let second = mark(b);
            assert!(!__relax_realtime_compiled(first));
            assert_eq!(with_rt(|rt| rt.pool_open.len()), 2);
            let _live = unsafe { boot.hydrate(&session, up, &gate) }.unwrap();
            // Put B's wait beyond this test. Only a walk covering B can
            // release its wake, even if an unrelated mark advances RT_DONE.
            let start = wall_ns() + 30_000_000_000;
            let timer = Wake::start(wake as *const () as usize, start + rt_wait_ns());
            timer.ticket.set(second).unwrap();
            let due = with_rt(|rt| {
                rt.wakes.insert(second, timer.clone());
                rt.deadline(second, start)
            });
            // A marker runs on a program thread: it names its root before its owner turn.
            let later = mark(a);
            wait_for_reach(later);
            let (done, pending, strict, last) = owner::call(owner::Class::Program, || unsafe {
                let done = RT_DONE.load(Ordering::Acquire) >= later && __relax_realtime_ready(later) && __relax_realtime_ready(first);
                let pending = !__relax_realtime_ready(second) && with_rt(|rt| {
                    rt.pool_open.len() == 1 && rt.pool_open.contains_key(&(root as u64, b as u64))
                        && rt.deadline(second, wall_ns()) == due && !timer.ready.load(Ordering::Acquire)
                });
                let strict = __relax_realtime_compiled(second);
                let last = mark(b);
                realtime_step_for(up, u64::MAX);
                (done, pending, strict, last)
            });
            wait_for_reach(last);
            let closed = __relax_realtime_ready(second) && with_rt(|rt| rt.pool_open.is_empty() && rt.pool_waits.is_empty());
            let woke = receive.recv_timeout(Duration::from_secs(2));
            let stayed = crate::run_threads::end_all(Duration::from_secs(2));
            unsafe { clear_runtime_unit_for_test(up); }
            assert!(stayed.is_empty() && woke.is_ok() && receive.try_recv().is_err());
            assert!(done && pending && !strict && closed, "done={done}, pending={pending}, strict={strict}, closed={closed}");
        });
    }

    #[test]
    fn realtime_ticket_order_follows_marks_even_after_wake_timeout() {
        isolated_test!(realtime_ticket_order_follows_marks_even_after_wake_timeout);
        use std::time::Duration;
        static WOKEN: std::sync::OnceLock<std::sync::mpsc::Sender<()>> = std::sync::OnceLock::new();
        extern "C" fn wake() { let _ = WOKEN.get().unwrap().send(()); }
        let (send, receive) = std::sync::mpsc::channel();
        WOKEN.set(send).unwrap();
        crate::borrowck::lazy::disable_gandalf();
        let (mut u, _) = crate::jit::tests::unit_of("rt_order", "#![no_std] pub fn body() {}", &["body"], false);
        let up = &mut *u as *mut Unit;
        // SAFETY: the unit stays pinned until both marks and their owner steps finish.
        unsafe { adopt_runtime_unit(up); }
        let (queued, woke, first) = owner::call(owner::Class::Program, || {
            let queued = std::thread::spawn(|| __relax_realtime(0, 0, 0, wake as *const () as usize));
            // Hold the owner through the other caller's deadline. A mark
            // processed here must still get the first ticket.
            let woke = receive.recv_timeout(Duration::from_secs(2));
            let first = __relax_realtime(0, 0, 0, 0);
            unsafe { realtime_step_for(up, u64::MAX); }
            (queued, woke, first)
        });
        let second = queued.join().unwrap();
        owner::call(owner::Class::Program, || unsafe {
            realtime_step_for(up, u64::MAX);
            owner::void_posts();
        });
        unsafe { clear_runtime_unit_for_test(up); }
        assert!(crate::run_threads::end_all(Duration::from_secs(2)).is_empty());
        assert!(woke.is_ok() && receive.try_recv().is_err());
        assert_eq!((first, second), (1, 2));
        assert_eq!(RT_DONE.load(Ordering::Acquire), second);
        assert!(__relax_realtime_ready(second));
        assert!(with_rt(|rt| rt.wakes.is_empty() && rt.expired.is_empty() && rt.deadlines.is_empty()));
    }

    #[test]
    fn realtime_later_timeout_preserves_unpolled_pool_mark() {
        isolated_test!(realtime_later_timeout_preserves_unpolled_pool_mark);
        with_rt(|rt| {
            let first = rt.register((1, 1), false, false);
            for _ in 0..128 { assert_eq!(rt.register((1, 1), false, false), first); }
            let second = rt.register((1, 2), false, true);
            rt.expire(second); // the timer fired before owner registration
            let now = wall_ns();
            assert_eq!(rt.deadline(second, now), now);
            let due = rt.deadline(first, now);
            assert_eq!(due, now + rt_wait_ns());
            rt.pool_hints.insert(1);
            assert!(rt.schedule_prefetch(due));
            assert_eq!(rt.deadline(first, due), due);
            assert_eq!(rt.expired.get(&first), Some(&second));
            assert!(rt.pool_waits.is_empty());
        });
    }

    #[test]
    fn realtime_deadlines_retire_once_across_typed_completion() {
        isolated_test!(realtime_deadlines_retire_once_across_typed_completion);
        use std::time::Duration;
        static WOKEN: std::sync::OnceLock<std::sync::mpsc::Sender<()>> = std::sync::OnceLock::new();
        extern "C" fn wake() { let _ = WOKEN.get().unwrap().send(()); }
        let (send, receive) = std::sync::mpsc::channel();
        WOKEN.set(send).unwrap();
        let timer = Wake::start(wake as *const () as usize, wall_ns() + 30_000_000_000);
        timer.ticket.set(130).unwrap();
        with_rt(|rt| {
            let mut now = 0;
            for ticket in 1..=128 {
                now = rt.deadline(ticket, now);
                assert_eq!(rt.deadline(ticket, now), now);
            }
            assert_eq!(rt.deadline(1, now), now);
            assert_eq!(rt.expired.len(), 1);
            assert!(rt.deadlines.is_empty());
            assert_eq!(RT_DONE.load(Ordering::Acquire), 0);
            rt.pool_hints.extend([1, 2]);
            assert!(rt.schedule_prefetch(10));
            rt.pool_hints.extend([2, 3]);
            assert!(!rt.schedule_prefetch(20));
            for t in [129, 130] { rt.deadline(t, now); }
            rt.wakes.insert(129, Arc::default());
            rt.wakes.insert(130, timer);
            assert!(rt.timeout(129).is_some());
            assert!(rt.timeout(129).is_none());
            // A later typed marker finishes across the still-pending wake.
            rt.added = 131;
        });
        let (roots, due) = realtime_prefetch_batch().unwrap();
        assert_eq!((roots.len(), due), (3, 20));
        assert!(realtime_prefetch_batch().is_none());
        realtime_done();
        let woke = receive.recv_timeout(Duration::from_secs(2));
        assert!(crate::run_threads::end_all(Duration::from_secs(2)).is_empty());
        assert!(woke.is_ok() && receive.try_recv().is_err());
        assert!(with_rt(|rt| rt.timeout(130).is_none() && rt.wakes.is_empty() && rt.deadlines.is_empty()));
    }

    #[cfg(unix)]
    #[test]
    fn precompiled_realtime_wakes_without_starting_the_frontend() {
        isolated_test!(precompiled_realtime_wakes_without_starting_the_frontend);
        use std::time::Duration;
        static WOKEN: std::sync::OnceLock<std::sync::mpsc::Sender<()>> = std::sync::OnceLock::new();
        extern "C" fn wake() { let _ = WOKEN.get().unwrap().send(()); }
        let (send, receive) = std::sync::mpsc::channel();
        WOKEN.set(send).unwrap();
        let src = r#"#![no_std]
            fn marker<T>(_: &T) {}
            fn deadline<T>(_: &T) {}
            #[inline(never)] fn leaf(mut n: u64) -> u64 {
                let mut out = 42u64;
                while n != 0 { out = out ^ n; n = n - 1; }
                out
            }
            pub extern "C" fn callback(n: u64) -> u64 { leaf(n) }
            pub extern "C" fn main() -> usize {
                (marker::<extern "C" fn(u64) -> u64> as usize) ^ (deadline::<u64> as usize) ^ (callback as usize)
            }
        "#;
        crate::cache::pool_runtime::with_precompiled_desktop(src, |mut out, _| {
            let gate = out.unit.hydrate.clone();
            let b = gate.pool_bridge().unwrap();
            assert!(b.complete_o3 && b.ready_arena().is_none());
            let slot = |name: &str| (0..b.slot_count() as u32)
                .find(|&id| b.slot_binding(id).unwrap().name.contains(name)).unwrap();
            let (marker, callback, leaf) = (slot("marker"), slot("callback"), slot("leaf"));
            assert!(b.fn_ptr_arg(marker) && !b.fn_ptr_arg(callback));
            assert!(b.installed(callback).is_none() && b.installed(leaf).is_none());
            let root = out.unit.entry(marker) as usize;
            let deadline = out.unit.entry(slot("deadline")) as usize;
            let entry = out.unit.entry(callback);
            // SAFETY: this is callback's permanent thunk with its exact ABI.
            let call: extern "C" fn(u64) -> u64 = unsafe { std::mem::transmute(entry as usize) };
            let up = &mut *out.unit as *mut Unit;
            // SAFETY: this isolated test holds the unit until both run threads end.
            unsafe { set_runtime_unit(up); }
            let before = TIER1_INSTALLS.load(Ordering::Relaxed);
            // The audio API first marks its borrowed entry, then supplies a
            // deadline on a different marker. Only the slot number survives.
            let _ = __relax_realtime(root, &call as *const _ as usize, 0, 0);
            let ticket = __relax_realtime(deadline, &entry as *const u64 as usize, 0, wake as *const () as usize);
            let _ = __relax_realtime_ready(ticket);
            let woke = receive.recv_timeout(Duration::from_secs(2));
            let ready = __relax_realtime_ready(ticket);
            let result = b.installed(callback).zip(b.installed(leaf)).map(|_| call(40_000));
            let demand = gate.first_demand();
            let strict = __relax_realtime_compiled(ticket);
            let stayed = crate::run_threads::end_all(Duration::from_secs(2));
            // SAFETY: no worker retains the runtime pointer.
            unsafe { clear_runtime_unit_for_test(up); }
            assert!(stayed.is_empty(), "{stayed:?}");
            assert!(woke.is_ok() && ready && !strict);
            assert_eq!(result, Some(42 ^ 40_000));
            assert_eq!(demand, None, "a deadline is advisory");
            assert_eq!(gate.first_demand(), Some(HydrateDemand::Host), "strict admission still needs the typed walk");
            for id in [out.main, callback, leaf] {
                assert_eq!(slot_word(&out.unit, id), b.installed(id).unwrap().code);
            }
            // Precompiled O3 images carry no loop counters, so running `leaf` leaves
            // its loop tier word untouched.
            // SAFETY: this precompiled loop's tier record is pinned by out.unit.
            let budget = unsafe { (*tier_rec(&out.unit.slots, leaf).add(8)).load(Ordering::Relaxed) };
            assert_eq!(budget, 0, "a precompiled loop must carry no loop counter ({budget})");
            let c = jit_obs().snapshot().counters;
            assert_eq!((c.frontend_starts, c.genuine_misses), (0, 0));
            assert_eq!(TIER1_INSTALLS.load(Ordering::Relaxed), before);
            assert_eq!(TIER_QUEUED.load(Ordering::Relaxed), 0);
        });
    }

    #[test]
    fn realtime_wake_none_defers_until_first_present_and_wakes_on_urgent() {
        isolated_test!(realtime_wake_none_defers_until_first_present_and_wakes_on_urgent);
        crate::borrowck::lazy::disable_gandalf();
        let (mut u, ids) = crate::jit::tests::unit_of("rt_defer", "#![no_std] pub fn body() {}", &["body"], false);
        let up = &mut *u as *mut Unit;
        unsafe { adopt_runtime_unit(up); }
        extern "C" fn wake() {}
        for trigger in ["poll", "compiled", "lazy", "arm", "wake", "present", "thread"] {
            live_needs_present(true);
            FIRST_PRESENT.store(false, Ordering::Release);
            with_rt(|rt| rt.urgent = false);
            let mark = __relax_realtime(0, 0, 0, 0);
            let mut ticket = owner::call(owner::Class::Program, || unsafe { realtime_mark_slots(up, ids.clone()) });
            assert!(with_rt(|rt| rt.deferred_startup && !rt.scheduled), "{trigger}: mark started walking");
            assert!(RT_DONE.load(Ordering::Acquire) < mark && realtime_pending() > 0);
            assert!(with_rt(|rt| !rt.deadlines.contains_key(&mark)));
            match trigger {
                "poll" => { __relax_realtime_ready(ticket); }
                "compiled" => { __relax_realtime_compiled(ticket); }
                "lazy" => { __relax_realtime_lazy(ticket); }
                "arm" => __relax_realtime_arm(true),
                "wake" => ticket = __relax_realtime(0, 0, 0, wake as *const () as usize),
                "present" => relax_first_present(),
                _ => __relax_realtime_thread(),
            }
            assert!(with_rt(|rt| rt.urgent && !rt.deferred_startup), "{trigger}: still deferred");
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while RT_DONE.load(Ordering::Acquire) < ticket {
                assert!(std::time::Instant::now() < deadline, "{trigger}: reach did not finish");
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            assert_eq!(realtime_pending(), 0, "{trigger}");
            assert_eq!(__relax_realtime_holes(), 0, "{trigger}");
            assert_eq!(__relax_realtime_misses(), 0, "{trigger}");
            if trigger == "arm" { __relax_realtime_arm(false); }
        }
    }
}
