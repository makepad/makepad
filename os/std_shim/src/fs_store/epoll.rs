//! `epoll`: many descriptors watched by one sleeping thread.
//!
//! What a descriptor stands for (`net_sock` socket, socket pair end, `eventfd`, another epoll)
//! keeps a `WatchList` of the epolls that watch it. When it becomes ready it pushes the watch
//! onto the ready queue of each and wakes one sleeper, so a wait costs what is ready, not what is
//! watched, and an idle one sleeps in a single `futex_wait` on `Epoll::seq`.
//!
//! The queue holds hints. A wait takes a watch off it, asks the descriptor what it is ready for
//! now, and puts a level-triggered one that is back at the end: the next wait asks again. One
//! thread at a time does that (`Epoll::harvesting`), so nobody finds the queue empty because a
//! watch is off it for a moment, neither another wait nor an epoll that watches this one.
//!
//! Watches are added, changed and ended under that same lock. So a harvest that asks a nested
//! epoll holds on to the watch it goes by, and the locks two harvests wait for follow watches that
//! exist at the same time: those form no circle (`NESTING`). A change is done before or after a
//! harvest, never in the middle: an event is not reported for what is no longer asked, nor twice.
//!
//! Locks, outermost first: `NESTING`, `Epoll::harvesting` (from an epoll's to a nested one's), the
//! network's table and socket, a `WatchList`'s lock (from a nested epoll's to its watcher's),
//! `Epoll::inner`. Under `inner` nothing calls out and no `OpenFile` is dropped: closing a socket
//! comes back here. The descriptor table's lock is never held with any of them.
//!
//! Waking, waiting, and reading what woke allocate nothing; adding a watch may.

use super::*;
use alloc::sync::Weak;

const EPOLL_CTL_ADD: c_int = 1;
const EPOLL_CTL_DEL: c_int = 2;
const EPOLL_CTL_MOD: c_int = 3;
const EPOLL_CLOEXEC: c_int = 0o2000000;
const EPOLLERR: u32 = 8;
const EPOLLHUP: u32 = 0x10;
const EPOLLONESHOT: u32 = 1 << 30;
const EPOLLET: u32 = 1 << 31;
/// How many epolls may watch one another in a row, as on Linux.
const NEST_MAX: usize = 5;
pub(super) const EINTR: i32 = 4;
const ETIMEDOUT: i32 = 110;
const NONE: u32 = u32::MAX;
/// The most events one wait may ask for: Linux's bound.
const MAX_EVENTS: c_int = c_int::MAX / core::mem::size_of::<EpollEvent>() as c_int;

/// Linux's `struct epoll_event`: packed on x86-64 only.
#[cfg_attr(target_arch = "x86_64", repr(C, packed))]
#[cfg_attr(not(target_arch = "x86_64"), repr(C))]
#[derive(Clone, Copy)]
pub struct EpollEvent {
    pub events: u32,
    pub data: u64,
}

#[cfg(target_arch = "x86_64")]
const _: () = assert!(core::mem::size_of::<EpollEvent>() == 12 && core::mem::align_of::<EpollEvent>() == 1);
#[cfg(not(target_arch = "x86_64"))]
const _: () = assert!(core::mem::size_of::<EpollEvent>() == 16 && core::mem::align_of::<EpollEvent>() == 8);

/// The slot holds a watch.
const LIVE: u16 = 1;
/// It reports events: a one-shot watch stops at its first until `EPOLL_CTL_MOD`.
const ARMED: u16 = 2;
/// It is in the ready queue.
const QUEUED: u16 = 4;
/// Its descriptor is an epoll.
const NESTED: u16 = 8;

#[derive(Clone, Copy)]
struct WatchEntry {
    data: u64,
    /// The open file: a descriptor number may name another by now (`dup`, `close`).
    file_id: u64,
    fd: c_int,
    interest: u32,
    /// Counts the slot's watches: a `WatchRef` to an earlier one finds nothing.
    gen: u32,
    /// The next in the ready queue or the free list.
    next: u32,
    /// The one before it in the ready queue.
    prev: u32,
    state: u16,
    /// The last harvest that reported it. (One of 65536 harvests ago passes for this one's: that
    /// ends a harvest early, and the rest waits in the queue.)
    round: u16,
}

const _: () = assert!(core::mem::size_of::<WatchEntry>() <= 40 && !core::mem::needs_drop::<WatchEntry>());

/// A watched thing's way back to the watch.
struct WatchRef {
    epoll: Weak<Epoll>,
    slot: u32,
    gen: u32,
}

const _: () = assert!(core::mem::size_of::<WatchRef>() == 16 && core::mem::size_of::<Option<WatchRef>>() == 16);

/// The epolls that watch one thing; nearly always one.
#[derive(Default)]
pub(super) struct WatchList {
    first: Option<WatchRef>,
    extra: Vec<WatchRef>,
}

impl WatchList {
    pub(super) const fn new() -> Self {
        Self { first: None, extra: Vec::new() }
    }

    fn iter(&self) -> impl Iterator<Item = &WatchRef> {
        self.first.iter().chain(&self.extra)
    }

    fn len(&self) -> u32 {
        self.iter().count() as u32
    }

    fn add(&mut self, watch: WatchRef) {
        if self.first.is_none() { self.first = Some(watch); } else { self.extra.push(watch); }
    }

    fn remove(&mut self, epoll: *const Epoll, slot: u32, gen: u32) {
        let is_it = |w: &WatchRef| w.epoll.as_ptr() == epoll && (w.slot, w.gen) == (slot, gen);
        if self.first.as_ref().is_some_and(is_it) {
            self.first = self.extra.pop();
        } else if let Some(at) = self.extra.iter().position(is_it) {
            self.extra.swap_remove(at);
        }
    }

    /// The thing this list belongs to is newly ready for `events`.
    pub(super) fn notify(&self, events: i16) {
        for watch in self.iter() {
            if let Some(epoll) = watch.epoll.upgrade() { epoll.push(watch.slot, watch.gen, events); }
        }
    }
}

/// The watches on the network's sockets.
struct SocketWatchers {
    /// The network `by_id` is about.
    provider: u64,
    by_id: Vec<WatchList>,
    /// Those on sockets of networks that went, until their descriptors are closed.
    orphans: Vec<(SocketId, WatchList)>,
}

static SOCK_WATCHERS: Lock<SocketWatchers> = Lock::new(SocketWatchers { provider: 0, by_id: Vec::new(), orphans: Vec::new() });
/// How many `by_id` has: a stack with none pays one load for news.
static SOCK_WATCHERS_COUNT: AtomicU32 = AtomicU32::new(0);
/// Held to make one epoll watch another, so two threads cannot close a circle between them.
static NESTING: Lock<()> = Lock::new(());

/// The network's socket `id` is newly ready for `events`. The stack may hold its table and the
/// socket. (Relaxed: a watch is counted before `epoll_ctl` looks at the socket, under the lock
/// the stack changed it with.)
#[inline]
pub(crate) fn socket_ready(id: u32, events: i16) {
    if SOCK_WATCHERS_COUNT.load(Ordering::Relaxed) == 0 { return; }
    if let Some(list) = SOCK_WATCHERS.lock().by_id.get(id as usize) { list.notify(events); }
}

/// The network went, and every socket with it: `net_sock::provider` is the next one's by now, and
/// its sockets have the same ids.
pub(crate) fn sockets_down() {
    let mut all = SOCK_WATCHERS.lock();
    let provider = core::mem::replace(&mut all.provider, crate::net_sock::provider());
    SOCK_WATCHERS_COUNT.store(0, Ordering::SeqCst);
    for (id, list) in core::mem::take(&mut all.by_id).into_iter().enumerate() {
        if list.len() == 0 { continue; }
        list.notify((EPOLLERR | EPOLLHUP) as i16);
        all.orphans.push((SocketId { id: id as u32, provider }, list));
    }
}

/// Runs `f` on the list of who watches the network's `socket`. Only a list that ends up with a
/// watch takes room.
fn with_socket_watchers<R>(socket: SocketId, f: impl FnOnce(&mut WatchList) -> R) -> R {
    let mut all = SOCK_WATCHERS.lock();
    let id = socket.id as usize;
    if socket.provider != all.provider {
        let at = all.orphans.iter().position(|(other, _)| *other == socket);
        let mut list = at.map_or_else(WatchList::default, |at| all.orphans.swap_remove(at).1);
        let result = f(&mut list);
        if list.len() != 0 { all.orphans.push((socket, list)); }
        return result;
    }
    let mut list = all.by_id.get_mut(id).map(core::mem::take).unwrap_or_default();
    let before = list.len();
    let result = f(&mut list);
    let after = list.len();
    if after != 0 {
        if all.by_id.len() <= id { all.by_id.resize_with(id + 1, WatchList::default); }
        all.by_id[id] = list;
    }
    SOCK_WATCHERS_COUNT.fetch_add(after.wrapping_sub(before), Ordering::SeqCst);
    result
}

/// What a socket is ready for now, of `interest` and the two that are always reported.
fn socket_ready_for(id: SocketId, interest: u32) -> u32 {
    u32::from(crate::net_sock::poll_events(id, interest as i16) as u16) & (interest | EPOLLERR | EPOLLHUP)
}

impl OpenFile {
    /// Runs `f` on the list of who watches this file; `None` for a kind that cannot be watched.
    fn with_watchers<R>(&self, f: impl FnOnce(&mut WatchList) -> R) -> Option<R> {
        Some(match &self.node {
            Node::Socket(handle) => with_socket_watchers(handle.0, f),
            Node::LocalStream(end) => f(&mut end.watchers().lock()),
            Node::EventFd(event) => f(&mut event.watchers.lock()),
            Node::Epoll(epoll) => {
                let mut list = epoll.watchers.lock();
                let result = f(&mut list);
                epoll.watched.store(list.len(), Ordering::SeqCst);
                result
            }
            _ => return None,
        })
    }

    fn is_watchable(&self) -> bool {
        matches!(self.node, Node::Socket(_) | Node::LocalStream(_) | Node::EventFd(_) | Node::Epoll(_))
    }

    /// What the file is ready for now, of `interest` and the two that are always reported.
    fn ready_for(&self, interest: u32) -> u32 {
        let want = interest as i16;
        let ready = match &self.node {
            Node::Socket(handle) => return socket_ready_for(handle.0, interest),
            Node::LocalStream(end) => end.events(want),
            Node::EventFd(event) => event.events(),
            Node::Epoll(epoll) => epoll.events(),
            _ => 0,
        };
        u32::from(ready as u16) & (interest | EPOLLERR | EPOLLHUP)
    }

    /// The last descriptor went: nobody watches the file any more, and an epoll watches nothing.
    /// A watch being added sees `descriptors` at 0 once its reference is in the list, or this
    /// finds the reference there.
    pub(super) fn end_watches(&self) {
        if let Node::Epoll(epoll) = &self.node { epoll.close(); }
        let Some(list) = self.with_watchers(core::mem::take) else { return };
        for watch in list.iter() {
            if let Some(epoll) = watch.epoll.upgrade() { drop(epoll.forget(watch.slot, watch.gen)); }
        }
    }
}

/// What a watch watches. A socket goes by its id: a wait that held the open file would put off
/// a `close` in another thread, and the port would still be taken after it. News of an id that is
/// used again ends at the watch's generation.
enum Target {
    Socket(SocketId),
    File(Weak<OpenFile>),
}

impl Target {
    fn new(file: &Arc<OpenFile>) -> Self {
        match &file.node {
            Node::Socket(handle) => Target::Socket(handle.0),
            _ => Target::File(Arc::downgrade(file)),
        }
    }

    fn file(&self) -> Option<Arc<OpenFile>> {
        match self {
            Target::Socket(_) => None,
            Target::File(file) => file.upgrade(),
        }
    }
}

struct Inner {
    entries: Vec<WatchEntry>,
    /// What is watched, by slot.
    targets: Vec<Target>,
    /// `(fd, slot)` of the live watches, sorted by `fd`.
    index: Vec<(c_int, u32)>,
    free: u32,
    head: u32,
    tail: u32,
    round: u16,
    closed: bool,
}

impl Inner {
    /// Where in `index` the watch of `fd` on this open file is.
    fn find(&self, fd: c_int, file_id: u64) -> Option<usize> {
        let start = self.index.partition_point(|&(other, _)| other < fd);
        let same = self.index[start..].iter().take_while(|&&(other, _)| other == fd);
        same.into_iter().position(|&(_, slot)| self.entries[slot as usize].file_id == file_id).map(|at| start + at)
    }

    fn live(&mut self, slot: u32, gen: u32) -> Option<&mut WatchEntry> {
        self.entries.get_mut(slot as usize).filter(|e| e.state & LIVE != 0 && e.gen == gen)
    }

    fn insert(&mut self, target: &Arc<OpenFile>, fd: c_int, interest: u32, data: u64) -> (u32, u32) {
        let nested = if matches!(target.node, Node::Epoll(_)) { NESTED } else { 0 };
        let mut entry = WatchEntry {
            data, file_id: target.file_id, fd, interest, gen: 0, next: NONE, prev: NONE, state: LIVE | ARMED | nested, round: 0,
        };
        let slot = if self.free != NONE {
            let slot = self.free;
            let old = self.entries[slot as usize];
            self.free = old.next;
            entry.gen = old.gen;
            self.entries[slot as usize] = entry;
            self.targets[slot as usize] = Target::new(target);
            slot
        } else {
            self.entries.push(entry);
            self.targets.push(Target::new(target));
            self.entries.len() as u32 - 1
        };
        let at = self.index.partition_point(|&(other, _)| other <= fd);
        self.index.insert(at, (fd, slot));
        (slot, entry.gen)
    }

    /// Ends the watch at `index[at]`. Returns its target, slot and generation.
    fn remove(&mut self, at: usize) -> (Target, u32, u32) {
        let (_, slot) = self.index.remove(at);
        if self.entries[slot as usize].state & QUEUED != 0 { self.unlink(slot); }
        let entry = &mut self.entries[slot as usize];
        let gen = entry.gen;
        entry.gen = gen.wrapping_add(1);
        entry.state = 0;
        entry.next = self.free;
        self.free = slot;
        (core::mem::replace(&mut self.targets[slot as usize], Target::File(Weak::new())), slot, gen)
    }

    fn enqueue(&mut self, slot: u32) {
        let entry = &mut self.entries[slot as usize];
        if entry.state & QUEUED != 0 { return; }
        entry.state |= QUEUED;
        (entry.next, entry.prev) = (NONE, self.tail);
        match self.tail {
            NONE => self.head = slot,
            tail => self.entries[tail as usize].next = slot,
        }
        self.tail = slot;
    }

    /// Takes a queued watch out of the ready queue, wherever it is.
    fn unlink(&mut self, slot: u32) {
        let entry = &mut self.entries[slot as usize];
        entry.state &= !QUEUED;
        let (next, prev) = (entry.next, entry.prev);
        match prev { NONE => self.head = next, prev => self.entries[prev as usize].next = next }
        match next { NONE => self.tail = prev, next => self.entries[next as usize].prev = prev }
    }

    /// Takes the first queued watch that still reports events off the queue.
    fn dequeue(&mut self) -> Option<u32> {
        while self.head != NONE {
            let slot = self.head;
            self.unlink(slot);
            if self.entries[slot as usize].state & ARMED != 0 { return Some(slot); }
        }
        None
    }
}

/// A watch off the queue, to be asked about without `Epoll::inner`.
struct Due {
    slot: u32,
    interest: u32,
    data: u64,
    target: DueTarget,
}

enum DueTarget {
    Socket(SocketId),
    File(Option<Arc<OpenFile>>),
}

impl Due {
    fn ready(&self) -> u32 {
        match &self.target {
            DueTarget::Socket(id) => socket_ready_for(*id, self.interest),
            DueTarget::File(file) => file.as_ref().map_or(0, |file| file.ready_for(self.interest)),
        }
    }
}

/// Where a test steps in between two locks.
#[cfg_attr(test, derive(PartialEq))]
enum Step {
    /// The table has the new or changed watch; the descriptor was not asked yet, nor told of a
    /// new one.
    Changed,
    /// A watch is off the ready queue.
    Taken,
}

#[cfg(not(test))]
#[inline(always)]
fn reached(_: Step) {}

#[cfg(test)]
std::thread_local! {
    static AT_STEP: core::cell::RefCell<Option<(Step, Box<dyn FnOnce()>)>> = const { core::cell::RefCell::new(None) };
}

#[cfg(test)]
fn reached(step: Step) {
    let due = AT_STEP.with_borrow_mut(|at| at.take_if(|(wanted, _)| *wanted == step));
    if let Some((_, run)) = due { run(); }
}

pub(super) struct Epoll {
    /// Held while watches are taken off the ready queue, asked about and put back, and while one
    /// is added, changed or ended.
    harvesting: Lock<()>,
    inner: Lock<Inner>,
    /// Bumped after every push: the futex waits sleep on.
    seq: AtomicU32,
    /// Waits asleep on `seq`, or about to be.
    sleepers: AtomicU32,
    /// The length of `watchers`.
    watched: AtomicU32,
    watchers: Lock<WatchList>,
}

impl Epoll {
    fn new() -> Self {
        Self {
            harvesting: Lock::new(()),
            inner: Lock::new(Inner {
                entries: Vec::new(), targets: Vec::new(), index: Vec::new(),
                free: NONE, head: NONE, tail: NONE, round: 0, closed: false,
            }),
            seq: AtomicU32::new(0), sleepers: AtomicU32::new(0), watched: AtomicU32::new(0),
            watchers: Lock::new(WatchList::new()),
        }
    }

    /// Ends the sleep of one wait. One that is on its way to sleep sees `seq` move.
    fn wake_one(&self) {
        self.seq.fetch_add(1, Ordering::SeqCst);
        if self.sleepers.load(Ordering::SeqCst) != 0 {
            crate::pthread::futex_wake(self.seq.as_ptr(), 1);
        }
    }

    /// The watch's descriptor is newly ready for `events`.
    fn push(&self, slot: u32, gen: u32, events: i16) {
        {
            let mut inner = self.inner.lock();
            let Some(entry) = inner.live(slot, gen) else { return };
            if entry.state & ARMED == 0 || u32::from(events as u16) & (entry.interest | EPOLLERR | EPOLLHUP) == 0 { return; }
            inner.enqueue(slot);
        }
        self.wake_one();
        if self.watched.load(Ordering::Relaxed) != 0 { self.watchers.lock().notify(POLLIN); }
        local_pair::wake_local_polls();
    }

    /// Takes the next watch to ask about. `round` is a harvest that has reported some already: it
    /// ends at the first of those that comes round again.
    fn take_due(&self, round: Option<u16>) -> Option<Due> {
        let mut inner = self.inner.lock();
        let slot = inner.dequeue()?;
        let WatchEntry { data, interest, round: reported, .. } = inner.entries[slot as usize];
        if round == Some(reported) {
            inner.enqueue(slot);
            return None;
        }
        let target = match &inner.targets[slot as usize] {
            Target::Socket(id) => DueTarget::Socket(*id),
            Target::File(file) => DueTarget::File(file.upgrade()),
        };
        Some(Due { slot, interest, data, target })
    }

    /// The caller has the event.
    fn reported(&self, due: &Due, round: u16) {
        let mut inner = self.inner.lock();
        let entry = &mut inner.entries[due.slot as usize];
        entry.round = round;
        if entry.interest & EPOLLONESHOT != 0 {
            entry.state &= !ARMED;
        } else if entry.interest & EPOLLET == 0 {
            inner.enqueue(due.slot);
        }
    }

    /// Queues a watch that was found ready and not reported.
    fn put_back(&self, due: &Due) {
        self.inner.lock().enqueue(due.slot);
    }

    /// Hands what the queue still holds to another wait, asleep or on its way there.
    fn pass_on(&self) {
        let more = self.inner.lock().head != NONE;
        if more { self.wake_one(); }
    }

    /// Writes up to `max` events to `out`; returns how many. A watch is spent (`EPOLLONESHOT`,
    /// `EPOLLET`) once its event is written: one that meets memory which is not there stays due,
    /// and is `EFAULT` if it is the first.
    ///
    /// # Safety
    /// What is mapped of the `max` events at `out` must be the caller's to write.
    unsafe fn harvest(&self, out: *mut EpollEvent, max: usize) -> Result<usize, i32> {
        let turn = self.harvesting.lock();
        let round = {
            let mut inner = self.inner.lock();
            if inner.head == NONE { return Ok(0); }
            inner.round = inner.round.wrapping_add(1);
            inner.round
        };
        let mut count = 0;
        let mut fault = false;
        while count < max && !fault {
            let Some(due) = self.take_due((count != 0).then_some(round)) else { break };
            reached(Step::Taken);
            let ready = due.ready();
            if ready == 0 { continue; }
            let event = EpollEvent { events: ready, data: due.data };
            // SAFETY: `count` is below `max`, and a fault ends the copy.
            fault = !unsafe { crate::pthread::copy_guarded(out.add(count).cast(), (&raw const event).cast(), core::mem::size_of::<EpollEvent>()) };
            if fault {
                self.put_back(&due);
            } else {
                self.reported(&due, round);
                count += 1;
            }
        }
        drop(turn);
        self.pass_on();
        if fault && count == 0 { Err(EFAULT) } else { Ok(count) }
    }

    /// `POLLIN` when a wait would return at once. Consumes no event.
    pub(super) fn events(&self) -> i16 {
        let _turn = self.harvesting.lock();
        while let Some(due) = self.take_due(None) {
            if due.ready() != 0 {
                self.put_back(&due);
                return POLLIN;
            }
        }
        0
    }

    /// `signals` watches `seq` from before the thread's mask let in what may end the wait.
    ///
    /// # Safety
    /// What is mapped of the `max` events at `out` must be the caller's to write.
    unsafe fn wait(&self, signals: &crate::pthread::SignalWatch, out: *mut EpollEvent, max: usize, timeout_ms: c_int) -> Result<usize, i32> {
        let deadline = (timeout_ms > 0).then(|| (pal().monotonic_ns)().saturating_add(timeout_ms as u64 * 1_000_000));
        let mut ended = None;
        loop {
            let seen = self.seq.load(Ordering::SeqCst);
            // What came with the end of the sleep is still reported.
            // SAFETY: the caller's buffer.
            let count = unsafe { self.harvest(out, max) }?;
            if count != 0 || timeout_ms == 0 { return Ok(count); }
            if self.inner.lock().closed { return Err(EBADF); }
            if signals.interrupted() { return Err(EINTR); }
            if let Some(result) = ended { return result; }
            let left = match deadline {
                None => -1,
                Some(end) => match end.saturating_sub((pal().monotonic_ns)()) {
                    0 => return Ok(0),
                    left => left.min(i64::MAX as u64) as i64,
                },
            };
            self.sleepers.fetch_add(1, Ordering::SeqCst);
            let woke = crate::pthread::futex_wait(self.seq.as_ptr(), seen, left);
            self.sleepers.fetch_sub(1, Ordering::SeqCst);
            ended = match -woke {
                // `EINTR` alone may be a signal the mask holds back: `signals` knows.
                0 | EAGAIN | EINTR => None,
                ETIMEDOUT => Some(Ok(0)),
                errno => Some(Err(errno)),
            };
        }
    }

    /// Asks `target` what it is ready for, of the watch's interest as it is now, and queues the
    /// watch when that is anything. The watch is in the target's list: what comes later is pushed.
    fn look(&self, target: &OpenFile, slot: u32, gen: u32) {
        let Some(interest) = self.inner.lock().live(slot, gen).map(|e| e.interest) else { return };
        let ready = target.ready_for(interest);
        if ready != 0 {
            self.push(slot, gen, ready as i16);
            local_pair::changed_for_polls();
        }
    }

    fn add(self: &Arc<Self>, target: &Arc<OpenFile>, fd: c_int, interest: u32, data: u64) -> Result<(), i32> {
        let nesting = match &target.node {
            Node::Epoll(below) => {
                let held = NESTING.lock();
                let down = below.depth_below(self, NEST_MAX).ok_or(ELOOP)?;
                if down + self.depth_above(NEST_MAX) > NEST_MAX { return Err(ELOOP); }
                Some(held)
            }
            _ => None,
        };
        let _turn = self.harvesting.lock();
        let (slot, gen) = {
            let mut inner = self.inner.lock();
            if inner.closed { return Err(EBADF); }
            if inner.find(fd, target.file_id).is_some() { return Err(EEXIST); }
            inner.insert(target, fd, interest, data)
        };
        reached(Step::Changed);
        target.with_watchers(|list| list.add(WatchRef { epoll: Arc::downgrade(self), slot, gen }));
        // The descriptor may have been closed before the list had the watch.
        if target.descriptors.load(Ordering::SeqCst) == 0 {
            target.with_watchers(|list| list.remove(Arc::as_ptr(self), slot, gen));
            drop(self.end(slot, gen));
            return Err(EBADF);
        }
        drop(nesting);
        self.look(target, slot, gen);
        Ok(())
    }

    fn modify(&self, target: &OpenFile, fd: c_int, interest: u32, data: u64) -> Result<(), i32> {
        let _turn = self.harvesting.lock();
        let (slot, gen) = {
            let mut inner = self.inner.lock();
            let at = inner.find(fd, target.file_id).ok_or(ENOENT)?;
            let slot = inner.index[at].1;
            let entry = &mut inner.entries[slot as usize];
            (entry.interest, entry.data) = (interest, data);
            entry.state |= ARMED;
            (slot, entry.gen)
        };
        reached(Step::Changed);
        self.look(target, slot, gen);
        Ok(())
    }

    fn delete(&self, target: &OpenFile, fd: c_int) -> Result<(), i32> {
        let _turn = self.harvesting.lock();
        let (_file, slot, gen) = {
            let mut inner = self.inner.lock();
            let at = inner.find(fd, target.file_id).ok_or(ENOENT)?;
            inner.remove(at)
        };
        target.with_watchers(|list| list.remove(self, slot, gen));
        Ok(())
    }

    /// Ends a watch whose reference is out of its list already.
    fn forget(&self, slot: u32, gen: u32) -> Option<Target> {
        let _turn = self.harvesting.lock();
        self.end(slot, gen)
    }

    /// `forget` for who holds `harvesting`.
    fn end(&self, slot: u32, gen: u32) -> Option<Target> {
        let mut inner = self.inner.lock();
        let WatchEntry { fd, file_id, .. } = *inner.live(slot, gen)?;
        let at = inner.find(fd, file_id)?;
        Some(inner.remove(at).0)
    }

    /// The last descriptor went: ends every watch, and every wait with `EBADF`.
    fn close(&self) {
        let turn = self.harvesting.lock();
        self.inner.lock().closed = true;
        loop {
            let Some((target, slot, gen)) = ({
                let mut inner = self.inner.lock();
                inner.index.len().checked_sub(1).map(|last| inner.remove(last))
            }) else { break };
            match target {
                Target::Socket(id) => with_socket_watchers(id, |list| list.remove(self, slot, gen)),
                Target::File(file) => {
                    if let Some(file) = file.upgrade() { file.with_watchers(|list| list.remove(self, slot, gen)); }
                }
            }
        }
        drop(turn);
        self.seq.fetch_add(1, Ordering::SeqCst);
        crate::pthread::futex_wake(self.seq.as_ptr(), u32::MAX);
    }

    /// How many epolls are in a row from this one down, itself included and up to one more than
    /// `max`. `None` when `above` is among them: watching this one would close a circle.
    fn depth_below(&self, above: &Arc<Epoll>, max: usize) -> Option<usize> {
        if core::ptr::eq(self, Arc::as_ptr(above)) { return None; }
        if max == 0 { return Some(1); }
        let below: Vec<Arc<OpenFile>> = {
            let inner = self.inner.lock();
            let nested = |e: &WatchEntry| e.state & (LIVE | NESTED) == LIVE | NESTED;
            inner.entries.iter().zip(&inner.targets).filter(|(e, _)| nested(e)).filter_map(|(_, t)| t.file()).collect()
        };
        below.iter().try_fold(1, |deepest, file| match &file.node {
            Node::Epoll(epoll) => Some(deepest.max(1 + epoll.depth_below(above, max - 1)?)),
            _ => Some(deepest),
        })
    }

    /// How many epolls are in a row from this one up, itself included and up to one more than `max`.
    fn depth_above(&self, max: usize) -> usize {
        if max == 0 { return 1; }
        let above: Vec<Arc<Epoll>> = self.watchers.lock().iter().filter_map(|w| w.epoll.upgrade()).collect();
        1 + above.iter().map(|epoll| epoll.depth_above(max - 1)).max().unwrap_or(0)
    }
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn epoll_create1(flags: c_int) -> c_int {
    // EPOLL_CLOEXEC means nothing without other processes.
    if flags & !EPOLL_CLOEXEC != 0 { return fail(EINVAL); }
    let opened = open_file(Node::Epoll(Arc::new(Epoll::new())), O_RDWR, b"anon_inode:[eventpoll]");
    FS.lock().install(opened, 0)
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn epoll_create(size: c_int) -> c_int {
    if size <= 0 { fail(EINVAL) } else { epoll_create1(0) }
}

/// Watches sockets, socket pairs, `eventfd`s and other epolls; anything else is `EPERM`, as a
/// file is on Linux. (A serial port too: it has no way to say that it became ready.)
///
/// # Safety
/// What is mapped of the event at `event` must be readable; deleting a watch reads none.
#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn epoll_ctl(epfd: c_int, op: c_int, fd: c_int, event: *mut EpollEvent) -> c_int {
    let (Some(own), Some(target)) = (file(epfd), file(fd)) else { return fail(EBADF) };
    let Node::Epoll(epoll) = &own.node else { return fail(EINVAL) };
    if !matches!(op, EPOLL_CTL_ADD | EPOLL_CTL_MOD | EPOLL_CTL_DEL) || Arc::ptr_eq(&own, &target) { return fail(EINVAL); }
    if !target.is_watchable() { return fail(EPERM); }
    let done = if op == EPOLL_CTL_DEL {
        epoll.delete(&target, fd)
    } else {
        let mut wanted = EpollEvent { events: 0, data: 0 };
        // SAFETY: `wanted` is one event, and a fault ends the copy.
        let there = unsafe { crate::pthread::copy_guarded((&raw mut wanted).cast(), event.cast(), core::mem::size_of::<EpollEvent>()) };
        if !there { return fail(EFAULT); }
        let EpollEvent { events, data } = wanted;
        if op == EPOLL_CTL_ADD { epoll.add(&target, fd, events, data) } else { epoll.modify(&target, fd, events, data) }
    };
    done.map_or_else(fail, |()| 0)
}

/// Waits with the thread's signal mask set to `mask` meanwhile, when there is one.
///
/// # Safety
/// What is mapped of the `max` events at `events` must be the caller's to write.
unsafe fn wait_masked(epfd: c_int, events: *mut EpollEvent, max: c_int, timeout_ms: c_int, mask: Option<[u64; 16]>) -> Result<usize, i32> {
    const SIG_SETMASK: c_int = 2;
    if !(1..=MAX_EVENTS).contains(&max) { return Err(EINVAL); }
    if events.is_null() { return Err(EFAULT); }
    let own = file(epfd).ok_or(EBADF)?;
    let Node::Epoll(epoll) = &own.node else { return Err(EINVAL) };
    // Before the mask: a handler that runs as soon as it changes ends the wait too.
    let signals = crate::pthread::SignalWatch::new(&epoll.seq);
    // SAFETY: the masks live through the calls, and the buffer is the caller's.
    unsafe {
        let Some(mask) = mask else { return epoll.wait(&signals, events, max as usize, timeout_ms) };
        let mut before = [0u64; 16];
        let set = |mask: &[u64; 16], old| match crate::pthread::pthread_sigmask(SIG_SETMASK, mask, old) {
            0 => Ok(()),
            errno => Err(errno),
        };
        set(&mask, &mut before)?;
        let done = epoll.wait(&signals, events, max as usize, timeout_ms);
        set(&before, core::ptr::null_mut()).and(done)
    }
}

/// # Safety
/// What is mapped of the `max` events at `events` must be the caller's to write.
#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn epoll_wait(epfd: c_int, events: *mut EpollEvent, max: c_int, timeout_ms: c_int) -> c_int {
    // SAFETY: the caller's buffer.
    unsafe { wait_masked(epfd, events, max, timeout_ms, None) }.map_or_else(fail, |count| count as c_int)
}

/// `epoll_wait` with the thread's signal mask set to `mask` meanwhile, unless that is null. A
/// signal that only `mask` lets in ends the wait, whenever it comes.
///
/// # Safety
/// As `epoll_wait`, and what is mapped of the `sigset_t` at `mask` must be readable.
#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn epoll_pwait(epfd: c_int, events: *mut EpollEvent, max: c_int, timeout_ms: c_int, mask: *const [u64; 16]) -> c_int {
    let mut wanted = [0u64; 16];
    // SAFETY: there are 64 signals, in the first word; a fault ends the copy. The buffer is the caller's.
    unsafe {
        if !mask.is_null() && !crate::pthread::copy_guarded(wanted.as_mut_ptr().cast(), mask.cast(), 8) { return fail(EFAULT); }
        wait_masked(epfd, events, max, timeout_ms, (!mask.is_null()).then_some(wanted)).map_or_else(fail, |count| count as c_int)
    }
}

#[cfg(all(test, feature = "self-tests"))]
mod tests {
    use super::*;
    use super::local_pair::socketpair;
    use crate::fs_store::test_env::{await_parked, kick, last_errno, net_sock::{self, NETWORK}, pal_counts, parked, FUTEX_ERRNO, TEST_SERIAL};
    use crate::pthread::{inject_kicks_on_hold, pthread_sigmask, signal_hook, SIGMASK_ERRNO, SIGNAL, UNMAPPED};
    use makepad_os_net::{NetConfig, NetStack};
    use std::sync::{Barrier, MutexGuard, OnceLock};
    use std::time::Duration;

    const IN: u32 = 1;
    const OUT: u32 = 4;
    const RDHUP: u32 = 0x2000;
    const LOOPBACK: [u8; 4] = [127, 0, 0, 1];

    fn ctl(ep: c_int, op: c_int, fd: c_int, events: u32, data: u64) -> i32 {
        let mut event = EpollEvent { events, data };
        // SAFETY: the event lives through the call.
        if unsafe { epoll_ctl(ep, op, fd, &mut event) } == 0 { 0 } else { last_errno() }
    }

    fn watch(ep: c_int, fd: c_int, events: u32, data: u64) {
        assert_eq!(ctl(ep, EPOLL_CTL_ADD, fd, events, data), 0);
    }

    fn wait_into(ep: c_int, out: &mut [EpollEvent], timeout_ms: c_int) -> c_int {
        // SAFETY: the buffer is as long as said.
        unsafe { epoll_wait(ep, out.as_mut_ptr(), out.len() as c_int, timeout_ms) }
    }

    /// `(data, events)` of up to `max` events, by data.
    fn wait_max(ep: c_int, max: usize, timeout_ms: c_int) -> Vec<(u64, u32)> {
        let mut out = vec![EpollEvent { events: 0, data: 0 }; max];
        let count = wait_into(ep, &mut out, timeout_ms);
        assert!(count >= 0, "errno {}", last_errno());
        let mut got: Vec<_> = out[..count as usize].iter().map(|e| (e.data, e.events)).collect();
        got.sort_unstable();
        got
    }

    fn now(ep: c_int) -> Vec<(u64, u32)> { wait_max(ep, 64, 0) }

    fn count_of(fd: c_int) -> Option<u64> {
        let mut value = 0;
        // SAFETY: `value` is eight bytes.
        (unsafe { eventfd_read(fd, &mut value) } == 0).then_some(value)
    }

    fn event() -> c_int { eventfd(0, O_NONBLOCK) }

    fn pair() -> [c_int; 2] {
        let mut fds = [-1; 2];
        // SAFETY: two descriptors.
        assert_eq!(unsafe { socketpair(1, 1 | O_NONBLOCK, 0, fds.as_mut_ptr()) }, 0);
        fds
    }

    fn put(fd: c_int, bytes: &[u8]) {
        // SAFETY: the slice is as long as said.
        assert_eq!(unsafe { write(fd, bytes.as_ptr().cast(), bytes.len()) }, bytes.len() as isize);
    }

    fn close_all(fds: &[c_int]) {
        for &fd in fds { assert_eq!(close(fd), 0); }
    }

    /// The real stack under the descriptor table, wired as the resident image wires it.
    struct Net {
        stack: &'static NetStack,
        _serial: MutexGuard<'static, ()>,
    }

    impl Net {
        fn up() -> Net {
            static STACK: OnceLock<NetStack> = OnceLock::new();
            let serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
            let stack = STACK.get_or_init(|| {
                let stack = NetStack::new(NetConfig::static_ipv4([2, 0, 0, 0, 0, 1], [192, 0, 2, 2], [2, 0, 0, 0, 0, 2], [192, 0, 2, 1]), [7; 32]);
                assert!(stack.set_ready_hook(socket_ready));
                stack
            });
            *NETWORK.lock().unwrap() = Some(net_sock::Network {
                poll_events: |id, want| STACK.get().unwrap().poll_events(id, want),
                close: |id| { STACK.get().unwrap().close(id); },
                wait: |id, want, ms| STACK.get().unwrap().wait(id, want, ms),
                set_opt: |id, opt, val| STACK.get().unwrap().set_opt(id, opt, val),
            });
            Net { stack, _serial: serial }
        }

        fn udp(&self, port: u16) -> (u32, c_int) {
            let id = self.stack.open(2, 2, 0) as u32;
            assert_eq!(self.stack.bind(id, 0, port), 0);
            (id, install_socket(id, true))
        }

        fn send_udp(&self, from: u32, port: u16) {
            assert_eq!(self.stack.send(from, b"x", Some((u32::from_ne_bytes(LOOPBACK), port))), 1);
        }

        fn recv(&self, id: u32) -> isize { self.stack.recv(id, &mut [0; 64], 0, &mut (0, 0)) }
    }

    impl Drop for Net {
        fn drop(&mut self) { *NETWORK.lock().unwrap_or_else(|e| e.into_inner()) = None; }
    }

    #[test]
    fn a_thousand_wakes_allocate_nothing() {
        let net = Net::up();
        let (ep, fd) = (epoll_create1(0), event());
        let ((id, sock), (from, sender)) = (net.udp(4100), net.udp(4101));
        watch(ep, fd, IN, 5);
        watch(ep, sock, IN | EPOLLET, 6);
        let mut out = [EpollEvent { events: 0, data: 0 }; 4];
        let allocations = test_alloc::measured(|| for _ in 0..1000 {
            assert_eq!(eventfd_write(fd, 1), 0);
            assert_eq!(wait_into(ep, &mut out, -1), 1);
            let EpollEvent { events, data } = out[0];
            assert_eq!((events, data, count_of(fd)), (IN, 5, Some(1)));
            socket_ready(id, POLLIN); // news that is stale by the time it is looked at
            assert_eq!(wait_into(ep, &mut out, 0), 0);
        });
        assert_eq!(allocations, 0);
        net.send_udp(from, 4100);
        assert_eq!(now(ep), [(6, IN)]);
        close_all(&[ep, fd, sock, sender]);
    }

    #[test]
    fn an_idle_wait_sleeps_once_until_its_event() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let (ep, fd) = (epoll_create1(0), event());
        watch(ep, fd, IN, 1);
        let before = pal_counts();
        let waiter = std::thread::spawn(move || wait_max(ep, 8, -1));
        await_parked(1);
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(pal_counts()[0] - before[0], 1, "an idle wait looked again");
        assert!(!waiter.is_finished());
        assert_eq!(eventfd_write(fd, 3), 0);
        assert_eq!(waiter.join().unwrap(), [(1, IN)]);
        assert_eq!(pal_counts()[0] - before[0], 1);
        // A timeout is one sleep too, and none asks for none.
        assert_eq!(count_of(fd), Some(3));
        assert_eq!(wait_max(ep, 8, 20), []);
        assert_eq!(pal_counts()[0] - before[0], 2);
        assert_eq!(now(ep), []);
        assert_eq!(pal_counts()[0] - before[0], 2);
        close_all(&[ep, fd]);
    }

    #[test]
    fn eventfd_counts_like_linux() {
        let _serial = TEST_SERIAL.lock().unwrap();
        assert_eq!((eventfd(0, 2), last_errno()), (-1, EINVAL));
        let fd = eventfd(2, O_NONBLOCK | EPOLL_CLOEXEC);
        assert_eq!((count_of(fd), count_of(fd), last_errno()), (Some(2), None, EAGAIN));
        assert_eq!((eventfd_write(fd, u64::MAX), last_errno()), (-1, EINVAL));
        // SAFETY: four bytes are fewer than the call needs, which is what it checks.
        unsafe {
            assert_eq!((read(fd, [0u8; 4].as_mut_ptr().cast(), 4), last_errno()), (-1, EINVAL));
            assert_eq!((pread64(fd, [0u8; 8].as_mut_ptr().cast(), 8, 0), last_errno()), (-1, ESPIPE));
        }
        let ep = epoll_create(1);
        watch(ep, fd, IN | OUT, 9);
        assert_eq!(now(ep), [(9, OUT)]);
        assert_eq!(eventfd_write(fd, u64::MAX - 1), 0);
        assert_eq!(now(ep), [(9, IN)]);
        assert_eq!((eventfd_write(fd, 1), last_errno()), (-1, EAGAIN));
        assert_eq!(count_of(fd), Some(u64::MAX - 1));

        let sem = eventfd(2, 1 | O_NONBLOCK);
        assert_eq!([count_of(sem), count_of(sem), count_of(sem)], [Some(1), Some(1), None]);

        // A blocking read sleeps until a write, a blocking write until a read.
        let slow = eventfd(0, 0);
        let reader = std::thread::spawn(move || count_of(slow));
        await_parked(1);
        assert_eq!(eventfd_write(slow, 4), 0);
        assert_eq!(reader.join().unwrap(), Some(4));
        assert_eq!(eventfd_write(slow, u64::MAX - 1), 0);
        let writer = std::thread::spawn(move || eventfd_write(slow, 7));
        await_parked(1);
        assert_eq!(count_of(slow), Some(u64::MAX - 1));
        assert_eq!((writer.join().unwrap(), count_of(slow)), (0, Some(7)));
        close_all(&[fd, ep, sem, slow]);
    }

    #[test]
    fn level_edge_and_one_shot() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let ep = epoll_create1(EPOLL_CLOEXEC);
        let [level, edge, once] = [event(), event(), event()];
        watch(ep, level, IN, 1);
        watch(ep, edge, IN | EPOLLET, 2);
        watch(ep, once, IN | EPOLLONESHOT, 3);
        for fd in [level, edge, once] { assert_eq!(eventfd_write(fd, 1), 0); }
        assert_eq!(now(ep), [(1, IN), (2, IN), (3, IN)]);
        assert_eq!(now(ep), [(1, IN)]);
        // A write on top of an unread count is a new edge, and nothing to a spent one-shot.
        for fd in [edge, once] { assert_eq!(eventfd_write(fd, 1), 0); }
        assert_eq!(now(ep), [(1, IN), (2, IN)]);
        assert_eq!((eventfd_write(edge, 0), now(ep)), (0, vec![(1, IN)]), "adding nothing is no edge");
        assert_eq!(ctl(ep, EPOLL_CTL_MOD, once, IN | EPOLLONESHOT, 4), 0);
        assert_eq!(count_of(level), Some(1));
        assert_eq!(now(ep), [(4, IN)]);
        assert_eq!(now(ep), []);
        // Ready before the watch: an edge too.
        assert_eq!(ctl(ep, EPOLL_CTL_DEL, edge, 0, 0), 0);
        watch(ep, edge, IN | EPOLLET, 5);
        assert_eq!((now(ep), now(ep)), (vec![(5, IN)], vec![]));
        close_all(&[ep, level, edge, once]);
    }

    #[test]
    fn a_small_buffer_takes_turns_and_reports_nothing_twice() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let ep = epoll_create1(0);
        let fds: Vec<_> = (0..5).map(|_| event()).collect();
        for (i, &fd) in fds.iter().enumerate() {
            watch(ep, fd, IN, i as u64);
            assert_eq!(eventfd_write(fd, 1), 0);
        }
        let mut seen = [0; 5];
        for _ in 0..5 { for (i, _) in wait_max(ep, 2, 0) { seen[i as usize] += 1; } }
        assert_eq!(seen, [2; 5]);
        assert_eq!(now(ep).len(), 5);
        close_all(&fds);
        assert_eq!(now(ep), []);
        close_all(&[ep]);
    }

    #[test]
    fn errors_are_linuxs() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let (ep, fd) = (epoll_create1(0), event());
        assert_eq!((epoll_create1(1), epoll_create(0)), (-1, -1));
        assert_eq!(ctl(ep, EPOLL_CTL_ADD, 4000, IN, 0), EBADF);
        assert_eq!(ctl(4000, EPOLL_CTL_ADD, fd, IN, 0), EBADF);
        assert_eq!(ctl(fd, EPOLL_CTL_ADD, ep, IN, 0), EINVAL);
        assert_eq!(ctl(ep, EPOLL_CTL_ADD, ep, IN, 0), EINVAL);
        assert_eq!(ctl(ep, 9, fd, IN, 0), EINVAL);
        assert_eq!(ctl(ep, EPOLL_CTL_ADD, 1, IN, 0), EPERM, "the console");
        for (epfd, op) in [(fd, EPOLL_CTL_ADD), (ep, 9)] { assert_eq!(ctl(epfd, op, 1, IN, 0), EINVAL); }
        for op in [EPOLL_CTL_MOD, EPOLL_CTL_DEL] { assert_eq!(ctl(ep, op, fd, IN, 0), ENOENT); }
        watch(ep, fd, IN, 0);
        assert_eq!(ctl(ep, EPOLL_CTL_ADD, fd, IN, 0), EEXIST);
        // SAFETY: null pointers are what is checked.
        unsafe {
            assert_eq!((epoll_ctl(ep, EPOLL_CTL_MOD, fd, core::ptr::null_mut()), last_errno()), (-1, EFAULT));
            assert_eq!((epoll_wait(ep, core::ptr::null_mut(), 1, 0), last_errno()), (-1, EFAULT));
            assert_eq!((epoll_pwait(ep, core::ptr::null_mut(), 0, 0, &[0; 16]), last_errno()), (-1, EINVAL));
            assert_eq!((read(ep, [0u8; 8].as_mut_ptr().cast(), 8), last_errno()), (-1, EINVAL));
        }
        close_all(&[ep, fd]);
    }

    #[test]
    fn a_dup_keeps_the_watch_until_the_last_close() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let (ep, fd) = (epoll_create1(0), event());
        watch(ep, fd, IN, 1);
        let copy = dup(fd);
        close_all(&[fd]);
        assert_eq!(eventfd_write(copy, 1), 0);
        assert_eq!(now(ep), [(1, IN)], "the open file is still there");
        // The number names another file now: its own watch beside the first.
        let reused = event();
        assert_eq!(reused, fd);
        assert_eq!(ctl(ep, EPOLL_CTL_MOD, reused, IN, 0), ENOENT);
        watch(ep, reused, IN, 2);
        assert_eq!(eventfd_write(reused, 1), 0);
        assert_eq!(now(ep), [(1, IN), (2, IN)]);
        close_all(&[copy]);
        assert_eq!(now(ep), [(2, IN)]);
        // `dup2` over the last descriptor closes it.
        let other = event();
        assert_eq!(dup2(other, reused), reused);
        assert_eq!(now(ep), []);
        watch(ep, reused, IN, 3);
        assert_eq!(eventfd_write(other, 1), 0);
        assert_eq!(now(ep), [(3, IN)]);
        close_all(&[other, reused]);
        assert_eq!(now(ep), []);
        close_all(&[ep]);
    }

    #[test]
    fn a_pair_reports_data_the_end_of_the_stream_and_hangup() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let ep = epoll_create1(0);
        let [a, b] = pair();
        watch(ep, b, IN | OUT | RDHUP | EPOLLET, 1);
        assert_eq!(now(ep), [(1, OUT)]);
        put(a, b"one");
        assert_eq!(now(ep), [(1, IN | OUT)]);
        put(a, b"two");
        assert_eq!(now(ep), [(1, IN | OUT)], "bytes on top of unread ones are an edge");
        assert_eq!(now(ep), []);
        assert_eq!(local_pair::local_shutdown(a, 1), Some(0));
        assert_eq!(now(ep), [(1, IN | OUT | RDHUP)]);
        close_all(&[a]);
        assert_eq!(now(ep), [(1, IN | OUT | RDHUP | EPOLLHUP)]);
        // Hangup comes unasked.
        assert_eq!(ctl(ep, EPOLL_CTL_MOD, b, 0, 2), 0);
        assert_eq!(now(ep), [(2, EPOLLHUP)]);
        close_all(&[b, ep]);
    }

    #[test]
    fn tcp_and_udp_sockets_push_what_they_are_ready_for() {
        let net = Net::up();
        let ep = epoll_create1(0);
        let ((from, sender), (to, receiver)) = (net.udp(4200), net.udp(4201));
        watch(ep, receiver, IN, 1);
        let before = pal_counts()[0];
        let waiter = std::thread::spawn(move || wait_max(ep, 8, -1));
        await_parked(1);
        net.send_udp(from, 4201);
        assert_eq!(waiter.join().unwrap(), [(1, IN)]);
        assert_eq!(pal_counts()[0] - before, 1);
        assert_eq!((net.recv(to), now(ep)), (1, vec![]));

        let stack = net.stack;
        let server = stack.open(2, 1, 0) as u32;
        assert_eq!((stack.bind(server, 0, 4202), stack.listen(server, 4)), (0, 0));
        let listener = install_socket(server, true);
        watch(ep, listener, IN | EPOLLET, 2);
        let client = stack.open(2, 1, 0) as u32;
        assert_eq!(stack.connect(client, u32::from_ne_bytes(LOOPBACK), 4202), 0);
        let client_fd = install_socket(client, true);
        assert_eq!(now(ep), [(2, IN)]);
        let accepted = stack.accept(server, &mut (0, 0)) as u32;
        let accepted_fd = install_socket(accepted, true);
        watch(ep, accepted_fd, IN | OUT | RDHUP | EPOLLET, 3);
        assert_eq!(now(ep), [(3, OUT)]);
        assert_eq!(stack.send(client, b"hello", None), 5);
        assert_eq!(now(ep), [(3, IN | OUT)]);
        assert_eq!(stack.send(client, b"again", None), 5);
        assert_eq!(now(ep), [(3, IN | OUT)], "bytes on top of unread ones are an edge");
        assert_eq!(net.recv(accepted), 10);
        assert_eq!(stack.shutdown(client, 1), 0);
        assert_eq!(now(ep), [(3, IN | OUT | RDHUP)]);
        assert_eq!(now(ep), []);
        assert_eq!(SOCK_WATCHERS_COUNT.load(Ordering::SeqCst), 3);
        close_all(&[accepted_fd, client_fd, listener, sender, receiver, ep]);
        assert_eq!(SOCK_WATCHERS_COUNT.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn the_end_of_the_network_reaches_every_socket() {
        let net = Net::up();
        let ep = epoll_create1(0);
        let socks = [net.udp(4300).1, net.udp(4301).1];
        for (i, &fd) in socks.iter().enumerate() { watch(ep, fd, IN | EPOLLET, i as u64); }
        let waiter = std::thread::spawn(move || wait_max(ep, 1, -1));
        await_parked(1);
        net_sock::unregister();
        let mut got = waiter.join().unwrap();
        got.extend(now(ep));
        got.sort_unstable();
        assert_eq!(got, [(0, EPOLLERR | EPOLLHUP), (1, EPOLLERR | EPOLLHUP)]);
        close_all(&socks);
        assert_eq!(now(ep), []);
        close_all(&[ep]);
    }

    /// The next network hands out the same socket ids.
    #[test]
    fn a_watch_stays_with_the_network_of_its_socket() {
        let net = Net::up();
        let ep = epoll_create1(0);
        let ((id, old), (from, sender)) = (net.udp(4310), net.udp(4311));
        watch(ep, old, IN, 1);
        *NETWORK.lock().unwrap() = net_sock::unregister();
        let new = install_socket(id, true);
        watch(ep, new, IN, 2);
        net.send_udp(from, 4310);
        assert_eq!(now(ep), [(1, EPOLLERR | EPOLLHUP), (2, IN)]);
        // SAFETY: one byte.
        assert_eq!((unsafe { read(old, [0u8].as_mut_ptr().cast(), 1) }, last_errno()), (-1, EBADF));
        close_all(&[old]);
        assert_eq!((net.recv(id), now(ep)), (1, vec![]));
        net.send_udp(from, 4310);
        assert_eq!(now(ep), [(2, IN)], "the new socket is open and still watched");
        close_all(&[new, sender]);
        assert_eq!((now(ep), SOCK_WATCHERS_COUNT.load(Ordering::SeqCst)), (vec![], 0));
        assert!(SOCK_WATCHERS.lock().orphans.is_empty());
        close_all(&[ep]);
    }

    #[test]
    fn closing_an_unwatched_socket_takes_no_room() {
        let _net = Net::up();
        close_all(&[install_socket(1_000_000, true)]);
        assert!(SOCK_WATCHERS.lock().by_id.len() < 1_000_000);
    }

    fn at(step: Step, run: impl FnOnce() + 'static) {
        AT_STEP.set(Some((step, Box::new(run))));
    }

    /// Runs `now` or a wait on another thread until it sleeps on what this one holds.
    fn meanwhile(wait: impl FnOnce() -> Vec<(u64, u32)> + Send + 'static, met: std::sync::mpsc::Sender<std::thread::JoinHandle<Vec<(u64, u32)>>>) {
        let other = std::thread::spawn(wait);
        await_parked(1);
        met.send(other).unwrap();
    }

    #[test]
    fn a_harvest_halfway_hides_nothing_from_another_wait() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let (outer, ep, fds) = (epoll_create1(0), epoll_create1(0), [event(), event(), event()]);
        watch(outer, ep, IN, 9);
        for (i, fd) in fds.into_iter().enumerate() {
            watch(ep, fd, IN, i as u64);
            assert_eq!(eventfd_write(fd, 1), 0);
        }
        let all = [(0, IN), (1, IN), (2, IN)];
        let (met, other) = std::sync::mpsc::channel();
        // A wait that would sleep, while a level-triggered watch is off the queue.
        let tell = met.clone();
        at(Step::Taken, move || meanwhile(move || wait_max(ep, 8, 5000), tell));
        assert_eq!(now(ep), all);
        assert_eq!(other.recv().unwrap().join().unwrap(), all, "each is reported, and once");
        // The epoll above asks this one.
        for fd in &fds[1..] { assert_eq!(count_of(*fd), Some(1)); }
        assert_eq!(now(ep), [(0, IN)]);
        at(Step::Taken, move || meanwhile(move || now(outer), met));
        assert_eq!(now(ep), [(0, IN)]);
        assert_eq!(other.recv().unwrap().join().unwrap(), [(9, IN)]);
        close_all(&fds);
        close_all(&[outer, ep]);
    }

    #[test]
    fn concurrent_waits_report_each_descriptor_once() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let ep = epoll_create1(0);
        let fds = [event(), event(), event()];
        for (i, fd) in fds.into_iter().enumerate() {
            watch(ep, fd, IN, i as u64);
            assert_eq!(eventfd_write(fd, 1), 0);
        }
        std::thread::scope(|scope| for _ in 0..4 {
            scope.spawn(|| for _ in 0..200 { assert_eq!(wait_max(ep, 8, 0), [(0, IN), (1, IN), (2, IN)]); });
        });
        close_all(&fds);
        close_all(&[ep]);
    }

    #[test]
    fn a_change_during_an_add_is_what_counts() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let (ep, fd) = (epoll_create1(0), event());
        let (met, other) = std::sync::mpsc::channel();
        at(Step::Changed, move || {
            assert_eq!(eventfd_write(fd, 1), 0);
            meanwhile(move || { assert_eq!(ctl(ep, EPOLL_CTL_MOD, fd, IN, 7), 0); now(ep) }, met);
        });
        watch(ep, fd, 0, 1);
        assert_eq!(other.recv().unwrap().join().unwrap(), [(7, IN)]);
        close_all(&[ep, fd]);
    }

    #[test]
    fn a_rearmed_one_shot_is_not_spent_on_old_news() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let (ep, fd) = (epoll_create1(0), event());
        watch(ep, fd, IN | EPOLLONESHOT, 1);
        assert_eq!(eventfd_write(fd, 1), 0);
        // While it is being reported another thread arms the watch again and reads the count.
        let (met, other) = std::sync::mpsc::channel();
        at(Step::Taken, move || meanwhile(move || {
            assert_eq!(ctl(ep, EPOLL_CTL_MOD, fd, IN | EPOLLONESHOT, 2), 0);
            assert_eq!(count_of(fd), Some(1));
            now(ep)
        }, met));
        assert_eq!(now(ep), [(1, IN)]);
        assert_eq!(other.recv().unwrap().join().unwrap(), []);
        assert_eq!(eventfd_write(fd, 1), 0);
        assert_eq!((now(ep), now(ep)), (vec![(2, IN)], vec![]));
        close_all(&[ep, fd]);
    }

    #[test]
    fn a_wait_during_a_change_takes_an_edge_once() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let (ep, fd) = (epoll_create1(0), event());
        watch(ep, fd, IN | EPOLLET, 1);
        let (met, other) = std::sync::mpsc::channel();
        at(Step::Changed, move || {
            assert_eq!(eventfd_write(fd, 1), 0);
            meanwhile(move || now(ep), met);
        });
        assert_eq!(ctl(ep, EPOLL_CTL_MOD, fd, IN | EPOLLET, 2), 0);
        assert_eq!(other.recv().unwrap().join().unwrap(), [(2, IN)]);
        assert_eq!(now(ep), [], "the change queued it again");
        close_all(&[ep, fd]);
    }

    #[test]
    fn memory_that_is_not_there_is_efault_and_costs_no_event() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let bad = core::ptr::without_provenance_mut::<u8>(8);
        let (ep, once, edge) = (epoll_create1(0), event(), event());
        watch(ep, once, IN | EPOLLONESHOT, 1);
        watch(ep, edge, IN | EPOLLET, 2);
        for fd in [once, edge] { assert_eq!(eventfd_write(fd, 1), 0); }
        let mut out = [EpollEvent { events: 0, data: 0 }; 2];
        // SAFETY: the mock of the guarded copy touches nothing at `bad`.
        unsafe {
            assert_eq!((epoll_wait(ep, bad.cast(), 2, 0), last_errno()), (-1, EFAULT));
            assert_eq!((epoll_pwait(ep, out.as_mut_ptr(), 2, 0, bad.cast()), last_errno()), (-1, EFAULT));
            // Room for one: that one is reported, the other stays.
            let second = out.as_ptr().add(1) as usize;
            UNMAPPED.set((second, second + core::mem::size_of::<EpollEvent>()));
            assert_eq!(epoll_wait(ep, out.as_mut_ptr(), 2, 0), 1);
            UNMAPPED.set((0, 0));
            let first = out[0].data;
            assert_eq!(now(ep), [(3 - first, IN)]);
            assert_eq!(now(ep), []);

            assert_eq!((epoll_ctl(ep, EPOLL_CTL_MOD, once, bad.cast()), last_errno()), (-1, EFAULT));
            assert_eq!((write(edge, bad.cast(), 8), last_errno()), (-1, EFAULT));
            assert_eq!(count_of(edge), Some(1), "nothing was added");
            assert_eq!((eventfd_read(once, bad.cast()), last_errno()), (-1, EFAULT));
            for max in [0, -1, MAX_EVENTS + 1, c_int::MAX] {
                assert_eq!((epoll_wait(ep, out.as_mut_ptr(), max, 0), last_errno()), (-1, EINVAL));
            }
            assert_eq!(epoll_wait(ep, out.as_mut_ptr(), MAX_EVENTS, 0), 0);
        }
        close_all(&[ep, once, edge]);
    }

    /// Blocks a new thread in `call` under a handler, and hands out its id once it sleeps.
    fn sleeper<R: Send + 'static>(call: impl FnOnce() -> R + Send + 'static) -> (std::thread::ThreadId, std::thread::JoinHandle<R>) {
        let thread = std::thread::spawn(move || {
            let _hook = signal_hook(|| (), 0);
            call()
        });
        await_parked(1);
        (thread.thread().id(), thread)
    }

    #[test]
    fn a_handler_ends_a_wait_and_a_blocked_signal_does_not() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let blocked = [1u64 << (SIGNAL - 1); 16];
        let (ep, fd, slow) = (epoll_create1(0), event(), eventfd(0, 0));
        watch(ep, fd, IN, 1);
        let mut out = [EpollEvent { events: 0, data: 0 }];
        let (id, waiter) = sleeper(move || (wait_into(ep, &mut out, 5000), last_errno()));
        kick(id);
        assert_eq!(waiter.join().unwrap(), (-1, EINTR));
        let (id, reader) = sleeper(move || (count_of(slow), last_errno()));
        kick(id);
        assert_eq!(reader.join().unwrap(), (None, EINTR));

        // The kick wakes the thread; the signal stays behind the mask and the thread sleeps on.
        // SAFETY: the buffer is one event and the mask lives through the call.
        let (id, waiter) = sleeper(move || unsafe { epoll_pwait(ep, out.as_mut_ptr(), 1, 5000, &blocked) });
        kick(id);
        await_parked(1);
        assert_eq!(eventfd_write(fd, 1), 0);
        assert_eq!(waiter.join().unwrap(), 1);
        assert_eq!(count_of(fd), Some(1));

        let _hook = signal_hook(|| (), 0);
        // SAFETY: as above.
        unsafe {
            // A signal from before the call, that only the call's mask lets in.
            assert_eq!(pthread_sigmask(2, &blocked, core::ptr::null_mut()), 0);
            kick(std::thread::current().id());
            assert_eq!((epoll_pwait(ep, out.as_mut_ptr(), 1, 5000, &[0; 16]), last_errno()), (-1, EINTR));
            let mut mask = [0; 16];
            assert_eq!((pthread_sigmask(2, &[0; 16], &mut mask), mask[0]), (0, blocked[0]), "the mask is back");
            SIGMASK_ERRNO.set(EINVAL);
            assert_eq!((epoll_pwait(ep, out.as_mut_ptr(), 1, 5000, &blocked), last_errno()), (-1, EINVAL));
            SIGMASK_ERRNO.set(0);
        }
        // One whose handler runs after the queue was found empty and before the sleep.
        assert_eq!((eventfd_write(fd, 1), count_of(fd)), (0, Some(1)));
        at(Step::Taken, || inject_kicks_on_hold(1));
        assert_eq!((wait_into(ep, &mut out, 5000), last_errno()), (-1, EINTR));
        close_all(&[ep, fd, slow]);
    }

    #[test]
    fn a_sleep_that_cannot_work_is_an_error_and_no_loop() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let (ep, slow) = (epoll_create1(0), eventfd(0, 0));
        FUTEX_ERRNO.set(EINVAL);
        let waited = (wait_into(ep, &mut [EpollEvent { events: 0, data: 0 }], -1), last_errno());
        let counted = (count_of(slow), last_errno());
        FUTEX_ERRNO.set(0);
        assert_eq!((waited, counted), ((-1, EINVAL), (None, EINVAL)));
        close_all(&[ep, slow]);
    }

    #[test]
    fn epolls_watch_epolls_but_never_in_a_circle() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let eps: Vec<_> = (0..6).map(|_| epoll_create1(0)).collect();
        let fd = event();
        for i in 0..4 { watch(eps[i], eps[i + 1], IN, i as u64); }
        watch(eps[4], fd, IN, 44);
        assert_eq!(ctl(eps[4], EPOLL_CTL_ADD, eps[0], IN, 0), ELOOP, "a circle");
        assert_eq!(ctl(eps[5], EPOLL_CTL_ADD, eps[0], IN, 0), ELOOP, "six in a row");
        assert_eq!(ctl(eps[4], EPOLL_CTL_ADD, eps[5], IN, 0), ELOOP, "six in a row");
        let top = eps[0];
        let waiter = std::thread::spawn(move || wait_max(top, 8, -1));
        await_parked(1);
        assert_eq!(eventfd_write(fd, 1), 0);
        assert_eq!(waiter.join().unwrap(), [(0, IN)]);
        // Looking from above took nothing from below.
        assert_eq!(now(eps[4]), [(44, IN)]);
        assert_eq!(count_of(fd), Some(1));
        assert_eq!((now(top), now(eps[4])), (vec![], vec![]));
        close_all(&[eps[2]]);
        assert_eq!(eventfd_write(fd, 1), 0);
        assert_eq!((now(eps[1]), now(eps[3])), (vec![], vec![(3, IN)]));
        close_all(&[eps[0], eps[1], eps[3], eps[4], eps[5], fd]);
    }

    /// A wait on `a` is about to ask `b` when the watch between them is turned round, and a wait
    /// on `b` meets the new one.
    #[test]
    fn turning_a_nested_watch_round_locks_nobody_out() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let (a, b, [in_a, in_b]) = (epoll_create1(0), epoll_create1(0), [event(), event()]);
        watch(a, in_a, IN, 1);
        watch(b, in_b, IN, 1);
        watch(a, b, IN, 2);
        assert_eq!(eventfd_write(in_b, 1), 0);
        let (done, ended) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (met, others) = std::sync::mpsc::channel();
            at(Step::Taken, move || {
                let turn = std::thread::spawn(move || {
                    assert_eq!(ctl(a, EPOLL_CTL_DEL, b, 0, 0), 0);
                    watch(b, a, IN, 2);
                });
                await_parked(1);
                assert_eq!(eventfd_write(in_a, 1), 0);
                let below = std::thread::spawn(move || now(b));
                while !below.is_finished() && parked() < 2 { std::thread::yield_now(); }
                met.send((turn, below)).unwrap();
            });
            let above = now(a);
            let (turn, below) = others.recv().unwrap();
            turn.join().unwrap();
            done.send((above, below.join().unwrap())).unwrap();
        });
        let got = ended.recv_timeout(Duration::from_secs(5)).expect("the two waits are stuck on each other");
        assert_eq!(got, (vec![(1, IN), (2, IN)], vec![(1, IN)]));
        assert_eq!((now(a), now(b)), (vec![(1, IN)], vec![(1, IN), (2, IN)]));
        close_all(&[a, b, in_a, in_b]);
    }

    /// The poll sleeps on the network's poll sets, for the idle socket's sake.
    #[test]
    fn poll_beside_a_socket_wakes_for_an_edge_on_unread_data() {
        let net = Net::up();
        let ep = epoll_create1(0);
        let ((from, sender), (to, receiver)) = (net.udp(4400), net.udp(4401));
        let idle = install_socket(net.stack.open(2, 2, 0) as u32, true);
        watch(ep, receiver, IN | EPOLLET, 1);
        net.send_udp(from, 4401);
        assert_eq!((now(ep), now(ep)), (vec![(1, IN)], vec![]));
        for order in [[ep, idle], [idle, ep]] {
            let waits = net_sock::WAITS.load(Ordering::SeqCst);
            let (done, polled) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let mut fds = order.map(|fd| PollFd { fd, events: POLLIN, revents: 0 });
                // SAFETY: the two entries live through the call.
                let ready = unsafe { poll(fds.as_mut_ptr(), 2, -1) };
                done.send((ready, fds.map(|f| f.revents))).unwrap();
            });
            while net_sock::WAITS.load(Ordering::SeqCst) == waits { std::thread::yield_now(); }
            net.send_udp(from, 4401);
            let got = polled.recv_timeout(Duration::from_secs(5)).expect("the arrival did not wake the poll");
            assert_eq!(got, (1, order.map(|fd| if fd == ep { POLLIN } else { 0 })));
            assert_eq!((now(ep), now(ep)), (vec![(1, IN)], vec![]));
        }
        assert_eq!(net.recv(to), 1);
        close_all(&[ep, idle, receiver, sender]);
    }

    #[test]
    fn poll_sleeps_on_eventfds_and_epolls() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let (ep, inner, outer) = (epoll_create1(0), event(), event());
        watch(ep, inner, IN, 1);
        for target in [inner, outer] {
            let before = pal_counts()[0];
            let poller = std::thread::spawn(move || {
                let mut fds = [ep, outer].map(|fd| PollFd { fd, events: POLLIN, revents: 0 });
                // SAFETY: the two entries live through the call.
                (unsafe { poll(fds.as_mut_ptr(), 2, -1) }, fds.map(|f| f.revents))
            });
            await_parked(1);
            assert_eq!(eventfd_write(target, 1), 0);
            let ready = [i16::from(target == inner), i16::from(target == outer)];
            assert_eq!(poller.join().unwrap(), (1, ready));
            assert_eq!(pal_counts()[0] - before, 1);
            assert_eq!(count_of(target), Some(1));
        }
        close_all(&[ep, inner, outer]);
    }

    #[test]
    fn closing_an_epoll_ends_its_waits() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let (ep, fd) = (epoll_create1(0), event());
        watch(ep, fd, IN, 1);
        let waiters: Vec<_> = (0..3).map(|_| std::thread::spawn(move || {
            (wait_into(ep, &mut [EpollEvent { events: 0, data: 0 }], -1), last_errno())
        })).collect();
        await_parked(3);
        close_all(&[ep]);
        for waiter in waiters { assert_eq!(waiter.join().unwrap(), (-1, EBADF)); }
        assert_eq!(eventfd_write(fd, 1), 0);
        close_all(&[fd]);
    }

    /// 64 watched sockets, four threads waiting: every datagram is seen by one of them.
    #[test]
    fn sixty_four_sockets_wake_four_waiters() {
        const ROUNDS: u32 = 20;
        let net = Net::up();
        let (ep, stop) = (epoll_create1(0), event());
        let (from, sender) = net.udp(4999);
        let socks: Vec<_> = (0..64).map(|i| net.udp(5000 + i)).collect();
        for &(id, fd) in &socks { watch(ep, fd, IN | EPOLLONESHOT, u64::from(id)); }
        watch(ep, stop, IN, u64::MAX);
        let got = AtomicU32::new(0);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| loop {
                    for (data, events) in wait_max(ep, 3, -1) {
                        if data == u64::MAX { return; }
                        assert_eq!(events, IN);
                        while net.recv(data as u32) == 1 { got.fetch_add(1, Ordering::SeqCst); }
                        let fd = socks.iter().find(|s| u64::from(s.0) == data).unwrap().1;
                        assert_eq!(ctl(ep, EPOLL_CTL_MOD, fd, IN | EPOLLONESHOT, data), 0);
                    }
                });
            }
            for _ in 0..ROUNDS { for i in 0..64 { net.send_udp(from, 5000 + i); } }
            let start = std::time::Instant::now();
            while got.load(Ordering::SeqCst) != 64 * ROUNDS && start.elapsed() < Duration::from_secs(10) { std::thread::yield_now(); }
            assert_eq!(eventfd_write(stop, 1), 0);
        });
        assert_eq!(got.load(Ordering::SeqCst), 64 * ROUNDS, "a datagram woke nobody");
        for (_, fd) in socks { close_all(&[fd]); }
        close_all(&[ep, stop, sender]);
    }

    /// Descriptors are made, watched, written and closed under a waiter, and their numbers, socket
    /// ids and slots used again at once.
    #[test]
    fn rapid_closes_leave_nothing_behind() {
        let net = Net::up();
        let (ep, stop) = (epoll_create1(0), event());
        watch(ep, stop, IN, u64::MAX);
        let start = Barrier::new(5);
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| loop {
                if wait_max(ep, 4, -1).iter().any(|e| e.0 == u64::MAX) { return; }
            });
            let churn: Vec<_> = (0..4u16).map(|t| {
                let (net, start) = (&net, &start);
                scope.spawn(move || {
                    let (from, sender) = net.udp(6100 + t);
                    start.wait();
                    for round in 0..300 {
                        let ((_, sock), fd, [a, b]) = (net.udp(6000 + t), event(), pair());
                        for (i, target) in [sock, fd, b].into_iter().enumerate() {
                            watch(ep, target, IN | if round % 2 == 0 { EPOLLET } else { 0 }, i as u64);
                        }
                        // One is closed by another thread while it becomes ready.
                        std::thread::scope(|s| {
                            s.spawn(move || assert_eq!(close(sock), 0));
                            net.send_udp(from, 6000 + t);
                        });
                        assert_eq!(eventfd_write(fd, 1), 0);
                        put(a, b"x");
                        close_all(&[b, a, fd]);
                    }
                    close_all(&[sender]);
                })
            }).collect();
            start.wait();
            let ended: Vec<_> = churn.into_iter().map(|thread| thread.join()).collect();
            assert_eq!(eventfd_write(stop, 1), 0);
            waiter.join().unwrap();
            for thread in ended { thread.unwrap(); }
        });
        assert_eq!(now(ep), [(u64::MAX, IN)]);
        let opened = file(ep).unwrap();
        let Node::Epoll(epoll) = &opened.node else { unreachable!() };
        {
            let inner = epoll.inner.lock();
            assert_eq!(inner.index.len(), 1);
            assert!(inner.entries.len() <= 3 * 4 + 1, "slots are used again: {}", inner.entries.len());
        }
        drop(opened);
        assert_eq!(SOCK_WATCHERS_COUNT.load(Ordering::SeqCst), 0);
        close_all(&[ep, stop]);
    }
}
