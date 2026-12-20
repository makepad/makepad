#![forbid(unsafe_code)]
//! Exhaustive state-machine check of the compositor ⇄ site-thread protocol.
//!
//! [`CompositorProtocolModel`] is a finite model of one visible tab. The compositor (UI
//! thread) scrolls on its own and sends `SyncScroll`, gates `RenderOpportunity` cycles,
//! fences navigations by `nav_epoch`, presents its installed frame at every vsync deadline
//! and frees a retired resource only once no installed or in-flight GPU frame uses it. The
//! site thread may stall at any time, and the frames it commits arrive late and in any order.
//! [`CompositorProtocolModel::explore`] visits every reachable state breadth-first and checks
//! the six [`Invariant`]s on every state and transition; [`ProtocolBugs`] plants one protocol
//! bug at a time so tests prove each invariant can fail. [`check_trace`] checks a recorded
//! live trace ([`TraceRecorder`], `MAKEPAD_WEB_TRACE_CHECK=1`) against the same invariants.

use crate::site_wire::{SiteCommand, SiteEvent, SiteQuery, SiteReply};
use crate::ResourceOp;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::hash::{BuildHasherDefault, Hasher};
use std::time::{Duration, Instant};

/// Committed frames that may be in transit from the site to the compositor at once.
pub const MAX_TRANSIT: usize = 2;
/// Presented GPU frames that may be in flight at once; a full queue waits on the GPU only.
pub const MAX_GPU_FRAMES: usize = 2;
/// Frames an unblocked site may still commit against an older scroll after the compositor's
/// latest `SyncScroll` before a trace counts as never synchronizing (invariant 6).
pub const TRACE_SYNC_SLACK: u32 = 2;
/// Environment variable that turns [`TraceRecorder::from_env`] on (value `1`).
pub const TRACE_CHECK_ENV: &str = "MAKEPAD_WEB_TRACE_CHECK";
/// Steps the fair drain of invariant 6 may take to bring the compositor back in sync.
const DRAIN_STEPS: usize = 8;
/// Scroll positions closer than this count as equal in traces (layout units).
const SCROLL_EPSILON: f32 = 0.5;
const INBOX_SCROLL: u8 = 1;
const INBOX_RENDER: u8 = 2;
const INBOX_NAV: u8 = 4;
// The packed state key and the queue shifts below are written for two slots each.
const _: () = assert!(MAX_TRANSIT == 2 && MAX_GPU_FRAMES == 2);

/// The protocol's safety and liveness properties.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Invariant {
    /// 1. The displayed scroll never moves back while only forward user scrolls happen.
    NoBackwardScrollSnap,
    /// 2. A frame from a `nav_epoch` older than the current one is never presented.
    NoStaleNavFrame,
    /// 3. No GPU frame uses a resource that was freed before its `GpuFrameDone`.
    NoUseAfterRetire,
    /// 4. At most one unacknowledged `RenderOpportunity` per visible tab.
    SingleInFlightRenderCycle,
    /// 5. A deadline present completes without waiting on the site thread.
    BoundedPresentationLatency,
    /// 6. Once the site runs and no new scrolls arrive, `ack_scroll_seq` reaches
    ///    `latest_scroll_seq` and the in-flight render cycle retires.
    EventualSynchronization,
    /// Trace only. Bounded WebMCP advertisements and correctly paired replies.
    WebMcpProtocol,
}

/// One step of the model. The first eight are the protocol's own; `SiteTurn` and `SiteStall`
/// are the site thread's scheduler, which the compositor does not control.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProtocolTransition {
    /// The user scrolls one step down: the compositor moves its own scroll and sends `SyncScroll`.
    SendScroll,
    /// The compositor sends `RenderOpportunity` for the next `cycle_id`.
    SendRenderOpp,
    /// The committed frame in transit slot `slot` arrives (`SiteEvent::Frame`).
    SiteCommit { slot: u8 },
    /// Vsync deadline: the compositor presents its installed frame at its own scroll.
    DeadlinePresent,
    /// The tab commits a navigation; the compositor fences to the next `nav_epoch`.
    NavCommit,
    /// The site uploads resource `id` (`ResourceOp::Put*`).
    ResourcePut { id: u8 },
    /// The site retires resource `id` (`ResourceOp::Remove*` / `Clear`).
    ResourceRetire { id: u8 },
    /// The GPU finishes the oldest presented frame.
    GpuFrameDone,
    /// The site thread runs one turn over its inbox and commits a frame. This models the Phase 1D
    /// contract: every `RenderOpportunity` gets a `CommittedFrame` or an explicit cycle ack.
    SiteTurn,
    /// The site thread blocks in a long JS turn (`true`) or unblocks (`false`).
    SiteStall { stalled: bool },
}

/// Deliberate protocol bugs, one per invariant, for the mutation tests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProtocolBugs {
    /// 1. Adopt a frame's scroll offset even when `ack_scroll_seq < latest_scroll_seq`.
    pub adopt_stale_scroll: bool,
    /// 2. Install frames without the `nav_epoch < current_nav_epoch` fence.
    pub skip_nav_epoch_guard: bool,
    /// 3. Free a resource at `ResourceRetire` while installed or GPU frames still use it.
    pub free_on_retire: bool,
    /// 4. Send a `RenderOpportunity` while another one is still in flight.
    pub overlap_render_opps: bool,
    /// 5. Hold `DeadlinePresent` while the site is stalled or a render cycle is in flight.
    pub present_waits_for_site: bool,
    /// 6. The site drops a `SyncScroll` that shares a turn with a `RenderOpportunity`.
    pub drop_scroll_with_render: bool,
}

/// How far the model runs: every counter stops at its bound, so the state space is finite.
/// The default reaches ~59k states; `{ scrolls: 3, navs: 1, cycles: 3, resources: 2 }` ~10M.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModelBounds {
    /// User scroll steps (`SendScroll`), at most 7.
    pub scrolls: u8,
    /// Navigations (`NavCommit`), at most 7.
    pub navs: u8,
    /// Render cycles (`SendRenderOpp`), at most 7.
    pub cycles: u8,
    /// Distinct resource ids, at most 3.
    pub resources: u8,
}

impl Default for ModelBounds {
    fn default() -> Self { Self { scrolls: 1, navs: 1, cycles: 2, resources: 1 } }
}

/// A `CommittedFrame` reduced to the fields the protocol reads.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameMsg {
    pub nav_epoch: u8,
    pub cycle_id: u8,
    pub ack_scroll_seq: u8,
    /// The site's scroll y in user scroll steps since its navigation.
    pub scroll_y: u8,
    /// Bit `i` set: the display list uses resource `i`.
    pub resources: u8,
}

impl FrameMsg {
    fn pack(self) -> u128 {
        self.nav_epoch as u128 | (self.cycle_id as u128) << 3 | (self.ack_scroll_seq as u128) << 6
            | (self.scroll_y as u128) << 9 | (self.resources as u128) << 12
    }

    fn age(self) -> (u8, u8, u8) { (self.nav_epoch, self.ack_scroll_seq, self.cycle_id) }
}

/// The whole model state: `Copy`, a few bytes, packed into one `u128` key for the visited set.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProtocolState {
    /// Compositor: the current navigation fence.
    pub nav_epoch: u8,
    /// Compositor: `latest_scroll_seq` at the last navigation (scroll y counts from there).
    pub nav_scroll_base: u8,
    pub latest_scroll_seq: u8,
    /// Highest `ack_scroll_seq` of a frame the compositor installed.
    pub ack_scroll_seq: u8,
    /// The displayed (compositor) scroll y, in user scroll steps.
    pub scroll_y: u8,
    /// Last `cycle_id` sent in a `RenderOpportunity`.
    pub last_cycle: u8,
    /// Highest `cycle_id` a committed frame answered.
    pub acked_cycle: u8,
    pub presented_cycle: u8,
    /// The frame the compositor shows at each deadline.
    pub installed: Option<FrameMsg>,
    /// Resources the compositor holds on the GPU (bit per id).
    pub live_resources: u8,
    /// Live resources the site retired; freed once no installed or GPU frame uses them.
    pub retiring_resources: u8,
    /// Resource masks of presented frames, oldest first, until `GpuFrameDone`.
    pub in_flight_gpu_frames: [u8; MAX_GPU_FRAMES],
    pub gpu_len: u8,
    /// Committed frames on their way to the compositor, kept sorted (a bag: any may arrive next).
    pub transit: [FrameMsg; MAX_TRANSIT],
    pub transit_len: u8,
    pub site_stalled: bool,
    /// Site inbox: `SyncScroll`, `RenderOpportunity` and navigation bits not yet processed.
    pub inbox: u8,
    pub site_epoch: u8,
    pub site_scroll_seq: u8,
    pub site_scroll_y: u8,
    pub site_cycle: u8,
    /// Resource mask of the site's last commit.
    pub site_resources: u8,
}

impl ProtocolState {
    pub fn in_flight_cycle(&self) -> Option<u8> { (self.last_cycle > self.acked_cycle).then_some(self.last_cycle) }
    pub fn gpu_frames(&self) -> &[u8] { &self.in_flight_gpu_frames[..self.gpu_len as usize] }

    fn used_resources(&self) -> u8 {
        self.installed.map_or(0, |f| f.resources) | self.in_flight_gpu_frames[0] | self.in_flight_gpu_frames[1]
    }

    /// Frees retired resources nothing uses any more.
    fn collect(&mut self) {
        let free = self.retiring_resources & !self.used_resources();
        self.live_resources &= !free;
        self.retiring_resources &= !free;
    }

    /// 105 bits: 3 per counter, 15 per frame. Unused slots stay zeroed, so the key is canonical.
    fn key(&self) -> u128 {
        let mut k = self.nav_epoch as u128 | (self.nav_scroll_base as u128) << 3
            | (self.latest_scroll_seq as u128) << 6 | (self.ack_scroll_seq as u128) << 9
            | (self.scroll_y as u128) << 12 | (self.last_cycle as u128) << 15
            | (self.acked_cycle as u128) << 18 | (self.presented_cycle as u128) << 21
            | (self.live_resources as u128) << 24 | (self.retiring_resources as u128) << 27;
        k |= self.installed.map_or(0, |f| f.pack() << 1 | 1) << 30;
        k |= (self.in_flight_gpu_frames[0] as u128 | (self.in_flight_gpu_frames[1] as u128) << 3
            | (self.gpu_len as u128) << 6) << 46;
        k |= (self.transit[0].pack() | self.transit[1].pack() << 15 | (self.transit_len as u128) << 30) << 54;
        k | (self.site_stalled as u128 | (self.inbox as u128) << 1 | (self.site_epoch as u128) << 4
            | (self.site_scroll_seq as u128) << 7 | (self.site_scroll_y as u128) << 10
            | (self.site_cycle as u128) << 13 | (self.site_resources as u128) << 16) << 86
    }
}

/// Multiply-xor hasher with a splitmix64 finish, for the packed `u128` state keys.
#[derive(Default)]
struct KeyHasher(u64);

impl Hasher for KeyHasher {
    fn write(&mut self, bytes: &[u8]) { bytes.iter().for_each(|&b| self.write_u64(b as u64)) }
    fn write_u64(&mut self, x: u64) { self.0 = (self.0.rotate_left(5) ^ x).wrapping_mul(0x9E37_79B9_7F4A_7C15); }
    fn write_u128(&mut self, x: u128) { self.write_u64(x as u64); self.write_u64((x >> 64) as u64) }

    fn finish(&self) -> u64 {
        let z = (self.0 ^ (self.0 >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        let z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

/// How often the explored transitions hit the races the invariants guard against; a zero
/// would mean the corresponding invariant was checked only vacuously.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RaceCoverage {
    /// Commits arriving after a newer `SendScroll` (`ack_scroll_seq < latest_scroll_seq`).
    pub stale_scroll_commits: usize,
    /// Commits from an earlier navigation arriving after `NavCommit`.
    pub stale_nav_commits: usize,
    /// Commits overtaking an older commit still in transit.
    pub reordered_commits: usize,
    /// Retires deferred because the installed frame or a GPU frame still used the resource.
    pub deferred_retires: usize,
    /// Deadline presents while the site was stalled with a render cycle in flight.
    pub stalled_presents: usize,
}

impl RaceCoverage {
    fn note(&mut self, s: &ProtocolState, t: ProtocolTransition) {
        match t {
            ProtocolTransition::SiteCommit { slot } => {
                let f = s.transit[slot as usize];
                self.stale_scroll_commits += (f.ack_scroll_seq < s.latest_scroll_seq) as usize;
                self.stale_nav_commits += (f.nav_epoch < s.nav_epoch) as usize;
                let other = s.transit[1 - slot as usize];
                self.reordered_commits += (s.transit_len == 2 && other.age() < f.age()) as usize;
            }
            ProtocolTransition::ResourceRetire { id } => self.deferred_retires += (s.used_resources() >> id & 1) as usize,
            ProtocolTransition::DeadlinePresent => self.stalled_presents += (s.site_stalled && s.in_flight_cycle().is_some()) as usize,
            _ => {}
        }
    }
}

/// Result of an exhaustive exploration without violations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BfsReport {
    pub states_explored: usize,
    pub transitions_taken: usize,
    pub max_depth: usize,
    pub elapsed: Duration,
    pub races: RaceCoverage,
}

/// A broken invariant, from the model or from a trace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProtocolViolation {
    pub invariant: Invariant,
    /// Trace: index of the offending event. Model: depth of the offending step.
    pub step: usize,
    pub detail: String,
    /// Model only: the shortest transition path from the initial state to the violation.
    pub path: Vec<ProtocolTransition>,
}

impl fmt::Display for ProtocolViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?} violated at step {}: {}", self.invariant, self.step, self.detail)?;
        if !self.path.is_empty() { write!(f, " (path: {:?})", self.path)?; }
        Ok(())
    }
}

impl std::error::Error for ProtocolViolation {}

/// The compositor ⇄ site protocol of one visible tab, with optional planted bugs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CompositorProtocolModel {
    pub bounds: ModelBounds,
    pub bugs: ProtocolBugs,
}

impl CompositorProtocolModel {
    pub fn new() -> Self { Self::default() }

    pub fn with_bounds(mut self, bounds: ModelBounds) -> Self {
        assert!(bounds.scrolls <= 7 && bounds.navs <= 7 && bounds.cycles <= 7 && bounds.resources <= 3,
            "model bounds exceed the packed state key: {bounds:?}");
        self.bounds = bounds;
        self
    }

    pub fn with_bugs(self, bugs: ProtocolBugs) -> Self { Self { bugs, ..self } }

    /// Checks a recorded live trace; see [`check_trace`].
    pub fn check_trace(events: &[ProtocolEvent]) -> Result<(), ProtocolViolation> { check_trace(events) }

    /// Every transition the bounds allow; [`Self::step`] decides which are enabled in a state.
    pub fn transitions(&self) -> Vec<ProtocolTransition> {
        use ProtocolTransition as T;
        let mut moves = vec![T::SendScroll, T::SendRenderOpp, T::SiteCommit { slot: 0 }, T::SiteCommit { slot: 1 },
            T::DeadlinePresent, T::NavCommit, T::GpuFrameDone, T::SiteTurn,
            T::SiteStall { stalled: true }, T::SiteStall { stalled: false }];
        moves.extend((0..self.bounds.resources).flat_map(|id| [T::ResourcePut { id }, T::ResourceRetire { id }]));
        moves
    }

    /// The state after `t`, or `None` when `t` is not enabled in `s`.
    pub fn step(&self, s: &ProtocolState, t: ProtocolTransition) -> Option<ProtocolState> {
        use ProtocolTransition as T;
        let (b, bugs) = (&self.bounds, &self.bugs);
        let mut n = *s;
        match t {
            T::SendScroll => {
                if s.latest_scroll_seq >= b.scrolls { return None; }
                n.latest_scroll_seq += 1;
                n.scroll_y += 1;
                n.inbox |= INBOX_SCROLL;
            }
            T::SendRenderOpp => {
                if s.last_cycle >= b.cycles || (s.in_flight_cycle().is_some() && !bugs.overlap_render_opps) { return None; }
                n.last_cycle += 1;
                n.inbox |= INBOX_RENDER;
            }
            T::SiteCommit { slot } => {
                if slot >= s.transit_len { return None; }
                let f = s.transit[slot as usize];
                if slot == 0 { n.transit[0] = n.transit[1]; }
                n.transit[1] = FrameMsg::default();
                n.transit_len -= 1;
                // Every answer retires its render cycle, also one the fences below drop.
                n.acked_cycle = n.acked_cycle.max(f.cycle_id);
                let stale_nav = f.nav_epoch < s.nav_epoch && !bugs.skip_nav_epoch_guard;
                let stale_cycle = f.cycle_id != 0 && f.cycle_id < s.presented_cycle;
                let stale_content = f.ack_scroll_seq < s.ack_scroll_seq;
                if !(stale_nav || stale_cycle || stale_content) {
                    // An older ack keeps the compositor's newer scroll (shift_scroll on the frame).
                    if f.ack_scroll_seq >= s.latest_scroll_seq || bugs.adopt_stale_scroll { n.scroll_y = f.scroll_y; }
                    n.ack_scroll_seq = f.ack_scroll_seq;
                    n.installed = Some(f);
                    n.collect();
                }
            }
            T::DeadlinePresent => {
                let waits = bugs.present_waits_for_site && (s.site_stalled || s.in_flight_cycle().is_some());
                if s.gpu_len as usize >= MAX_GPU_FRAMES || waits { return None; }
                n.in_flight_gpu_frames[s.gpu_len as usize] = s.installed.map_or(0, |f| f.resources);
                n.gpu_len += 1;
                if let Some(f) = s.installed { n.presented_cycle = s.presented_cycle.max(f.cycle_id); }
            }
            T::NavCommit => {
                if s.nav_epoch >= b.navs { return None; }
                n.nav_epoch += 1;
                n.nav_scroll_base = s.latest_scroll_seq;
                n.scroll_y = 0;
                n.installed = None;
                n.inbox |= INBOX_NAV;
                n.collect();
            }
            T::ResourcePut { id } => {
                if id >= b.resources || s.site_stalled || s.live_resources >> id & 1 != 0 { return None; }
                n.live_resources |= 1 << id;
            }
            T::ResourceRetire { id } => {
                // The retire travels behind every frame committed before it (one ordered channel).
                if id >= b.resources || s.site_stalled || s.transit_len > 0
                    || (s.live_resources & !s.retiring_resources) >> id & 1 == 0 {
                    return None;
                }
                if bugs.free_on_retire { n.live_resources &= !(1 << id); } else { n.retiring_resources |= 1 << id; n.collect(); }
            }
            T::GpuFrameDone => {
                if s.gpu_len == 0 { return None; }
                n.in_flight_gpu_frames = [s.in_flight_gpu_frames[1], 0];
                n.gpu_len -= 1;
                n.collect();
            }
            T::SiteTurn => {
                // A turn commits only with something new: inbox input or changed resources
                // (`site_host` emits a `Frame` only for a new display list or an ack).
                let resources = s.live_resources & !s.retiring_resources;
                if s.site_stalled || s.transit_len as usize >= MAX_TRANSIT || (s.inbox == 0 && resources == s.site_resources) {
                    return None;
                }
                if s.inbox & INBOX_NAV != 0 { (n.site_epoch, n.site_scroll_y) = (s.nav_epoch, 0); }
                let dropped = bugs.drop_scroll_with_render && s.inbox & INBOX_RENDER != 0;
                if s.inbox & INBOX_SCROLL != 0 && !dropped {
                    (n.site_scroll_seq, n.site_scroll_y) = (s.latest_scroll_seq, s.latest_scroll_seq - s.nav_scroll_base);
                }
                if s.inbox & INBOX_RENDER != 0 { n.site_cycle = s.last_cycle; }
                n.inbox = 0;
                n.site_resources = resources;
                n.transit[s.transit_len as usize] = FrameMsg {
                    nav_epoch: n.site_epoch, cycle_id: n.site_cycle, ack_scroll_seq: n.site_scroll_seq,
                    scroll_y: n.site_scroll_y, resources,
                };
                n.transit_len += 1;
                if n.transit_len == 2 && n.transit[0].pack() > n.transit[1].pack() { n.transit.swap(0, 1); }
            }
            T::SiteStall { stalled } => { if s.site_stalled == stalled { return None; } n.site_stalled = stalled; }
        }
        Some(n)
    }

    /// Invariants 1 and 2, which are about a step rather than a state.
    pub fn check_step(&self, pre: &ProtocolState, t: ProtocolTransition, post: &ProtocolState)
        -> Option<(Invariant, &'static str)> {
        if !matches!(t, ProtocolTransition::NavCommit) && post.scroll_y < pre.scroll_y {
            return Some((Invariant::NoBackwardScrollSnap, "the displayed scroll moved back without a navigation"));
        }
        if matches!(t, ProtocolTransition::DeadlinePresent) && pre.installed.is_some_and(|f| f.nav_epoch < pre.nav_epoch) {
            return Some((Invariant::NoStaleNavFrame, "presented a frame of an earlier navigation"));
        }
        None
    }

    /// Invariants 3 to 6 on one state.
    pub fn check_state(&self, s: &ProtocolState) -> Option<(Invariant, &'static str)> {
        if (s.in_flight_gpu_frames[0] | s.in_flight_gpu_frames[1]) & !s.live_resources != 0 {
            return Some((Invariant::NoUseAfterRetire, "an in-flight GPU frame uses a freed resource"));
        }
        if s.last_cycle.saturating_sub(s.acked_cycle) > 1 {
            return Some((Invariant::SingleInFlightRenderCycle, "two RenderOpportunity cycles are unacknowledged"));
        }
        if !self.present_completes(s) {
            return Some((Invariant::BoundedPresentationLatency, "DeadlinePresent cannot complete without the site thread"));
        }
        if !self.sync_converges(s) {
            return Some((Invariant::EventualSynchronization,
                "after the site unblocks, ack_scroll_seq never reaches latest_scroll_seq or the render cycle never retires"));
        }
        None
    }

    /// Invariant 5: a present completes using compositor and GPU steps only, at most
    /// `MAX_GPU_FRAMES` GPU completions later, whatever the site thread does.
    fn present_completes(&self, s: &ProtocolState) -> bool {
        let mut t = *s;
        for _ in 0..=MAX_GPU_FRAMES {
            if self.step(&t, ProtocolTransition::DeadlinePresent).is_some() { return true; }
            let Some(next) = self.step(&t, ProtocolTransition::GpuFrameDone) else { return false };
            t = next;
        }
        false
    }

    /// Invariant 6: with no new input, the fair drain (unblock the site, deliver every frame in
    /// transit, let the site run a turn) syncs the scroll and retires the render cycle within
    /// `DRAIN_STEPS` steps.
    fn sync_converges(&self, s: &ProtocolState) -> bool {
        use ProtocolTransition as T;
        let mut t = *s;
        for _ in 0..DRAIN_STEPS {
            if t.ack_scroll_seq == t.latest_scroll_seq && t.in_flight_cycle().is_none() { return true; }
            let next = if t.site_stalled { T::SiteStall { stalled: false } }
                else if t.transit_len > 0 { T::SiteCommit { slot: 0 } } else { T::SiteTurn };
            let Some(state) = self.step(&t, next) else { return false };
            t = state;
        }
        false
    }

    /// Exhaustive breadth-first search over every state reachable within the bounds, checking
    /// all six invariants. A violation carries the shortest path that reaches it.
    pub fn explore(&self) -> Result<BfsReport, ProtocolViolation> {
        let start = Instant::now();
        let moves = self.transitions();
        let init = ProtocolState::default();
        if let Some((invariant, detail)) = self.check_state(&init) {
            return Err(ProtocolViolation { invariant, step: 0, detail: detail.into(), path: Vec::new() });
        }
        let mut seen: HashSet<u128, BuildHasherDefault<KeyHasher>> =
            HashSet::with_capacity_and_hasher(1 << 17, Default::default());
        seen.insert(init.key());
        let mut states = vec![init];
        let mut parents = vec![(0u32, ProtocolTransition::SiteTurn)];
        let (mut head, mut level_end, mut depth, mut taken) = (0, 1, 0, 0);
        let mut races = RaceCoverage::default();
        while head < states.len() {
            if head == level_end { (depth, level_end) = (depth + 1, states.len()); }
            let s = states[head];
            for &t in &moves {
                let Some(n) = self.step(&s, t) else { continue };
                taken += 1;
                races.note(&s, t);
                if let Some((invariant, detail)) = self.check_step(&s, t, &n) {
                    return Err(counterexample(invariant, detail, &parents, head, t));
                }
                if !seen.insert(n.key()) { continue; }
                if let Some((invariant, detail)) = self.check_state(&n) {
                    return Err(counterexample(invariant, detail, &parents, head, t));
                }
                states.push(n);
                parents.push((head as u32, t));
            }
            head += 1;
        }
        Ok(BfsReport { states_explored: states.len(), transitions_taken: taken, max_depth: depth,
            elapsed: start.elapsed(), races })
    }
}

fn counterexample(invariant: Invariant, detail: &str, parents: &[(u32, ProtocolTransition)], mut at: usize,
    last: ProtocolTransition) -> ProtocolViolation {
    let mut path = vec![last];
    while at != 0 {
        let (parent, t) = parents[at];
        path.push(t);
        at = parent as usize;
    }
    path.reverse();
    ProtocolViolation { invariant, step: path.len(), detail: detail.into(), path }
}

/// A GPU resource named by a `ResourceOp` handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ResourceId {
    Font(u64),
    Image(u64),
    Canvas(u64),
    Svg(u64),
    Video(u64),
}

/// Only routing and lifecycle metadata may enter traces. Arguments, results,
/// descriptions and schemas can contain secrets supplied by a user or site.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebMcpTrace {
    List,
    Invoke { call_id: u64, doc_incarnation: u64 },
    Cancel { call_id: u64 },
    Tools { count: usize },
    Result,
    TransportError,
    UnexpectedReply,
}

/// One observed protocol event of a live session, as the compositor sees it.
#[derive(Clone, Debug, PartialEq)]
pub enum ProtocolEvent {
    WebMcp { tab_id: u64, req_id: u64, sync: bool, message: WebMcpTrace },
    WebMcpToolsChanged { tab_id: u64, doc_incarnation: u64, tool_count: u32 },
    /// `SiteCommand::SyncScroll`: the compositor scrolled to `y` locally.
    SendScroll { tab_id: u64, scroll_seq: u64, y: f32 },
    /// `SiteCommand::RenderOpportunity`.
    SendRenderOpp { tab_id: u64, cycle_id: u64 },
    /// `SiteEvent::Frame` arrived at the compositor.
    SiteCommit { tab_id: u64, nav_epoch: u64, cycle_id: u64, ack_scroll_seq: u64, scroll_y: f32 },
    /// The site answered `RenderOpportunity` `cycle_id` without a new display list.
    RenderAck { tab_id: u64, cycle_id: u64 },
    /// The compositor presented at a deadline: the frame's `nav_epoch` (`None` with no frame
    /// installed), the scroll it showed and the resources the display list used.
    DeadlinePresent { tab_id: u64, nav_epoch: Option<u64>, scroll_y: f32, resources: Vec<ResourceId> },
    /// The compositor fenced to a new navigation.
    NavCommit { tab_id: u64, nav_epoch: u64 },
    /// `ResourceOp::Put*`.
    ResourcePut { tab_id: u64, id: ResourceId },
    /// `ResourceOp::Remove*`; `None` is `ResourceOp::Clear` (every live resource).
    ResourceRetire { tab_id: u64, id: Option<ResourceId> },
    /// The compositor freed a retired resource on the GPU.
    ResourceFreed { tab_id: u64, id: ResourceId },
    /// The GPU finished the oldest presented frame.
    GpuFrameDone { tab_id: u64 },
    /// A vsync beat began; anything changed before the previous beat must be presented by now.
    Vsync { tab_id: u64 },
    /// Checkpoint: the site ran, its frames arrived and no scroll is new, so all is in sync (invariant 6).
    Quiescent { tab_id: u64 },
}

impl ProtocolEvent {
    pub fn tab_id(&self) -> u64 {
        match self {
            Self::WebMcp { tab_id, .. } | Self::WebMcpToolsChanged { tab_id, .. }
            | Self::SendScroll { tab_id, .. } | Self::SendRenderOpp { tab_id, .. } | Self::SiteCommit { tab_id, .. }
            | Self::DeadlinePresent { tab_id, .. } | Self::NavCommit { tab_id, .. } | Self::ResourcePut { tab_id, .. }
            | Self::ResourceRetire { tab_id, .. } | Self::ResourceFreed { tab_id, .. } | Self::GpuFrameDone { tab_id }
            | Self::Vsync { tab_id } | Self::Quiescent { tab_id } | Self::RenderAck { tab_id, .. } => *tab_id,
        }
    }

    /// The protocol event of a command the compositor sends, if it has one.
    pub fn from_site_command(cmd: &SiteCommand) -> Option<Self> {
        match *cmd {
            SiteCommand::Query { tab_id, req_id, ref query } => {
                let message = match query {
                    SiteQuery::WebMcpList => WebMcpTrace::List,
                    SiteQuery::WebMcpInvoke(call) => WebMcpTrace::Invoke {
                        call_id: call.call_id, doc_incarnation: call.expected_doc_incarnation,
                    },
                    SiteQuery::WebMcpCancel { call_id } => WebMcpTrace::Cancel { call_id: *call_id },
                    _ => return None,
                };
                Some(Self::WebMcp { tab_id, req_id, sync: false, message })
            }
            SiteCommand::SyncScroll { tab_id, scroll_seq, y, .. }
            | SiteCommand::Wheel { tab_id, prediction: Some((scroll_seq, makepad_web_types::Point { y, .. })), .. }
            | SiteCommand::SyncLayerScrolls { tab_id, scroll_seq, root: Some(makepad_web_types::Point { y, .. }), .. } => Some(Self::SendScroll { tab_id, scroll_seq, y }),
            SiteCommand::SyncScrolls(ref sync) => sync.updates.iter().find(|update| update.key.scroll_node == 0)
                .map(|update| Self::SendScroll { tab_id: sync.placement_id, scroll_seq: sync.scroll_seq, y: update.offset.y }),
            SiteCommand::RenderOpportunity { tab_id, cycle_id, .. } => Some(Self::SendRenderOpp { tab_id, cycle_id }),
            _ => None,
        }
    }

    /// The protocol events of a site event the compositor receives.
    pub fn from_site_event(event: &SiteEvent) -> Vec<Self> {
        match event {
            SiteEvent::Runtime { tab_id, event: crate::RuntimeEvent::WebMcpToolsChanged { doc_incarnation, tool_count } } =>
                vec![Self::WebMcpToolsChanged { tab_id: *tab_id, doc_incarnation: *doc_incarnation, tool_count: *tool_count }],
            SiteEvent::Frame(f) => vec![Self::SiteCommit { tab_id: f.tab_id, nav_epoch: f.nav_epoch,
                cycle_id: f.cycle_id, ack_scroll_seq: f.ack_scroll_seq, scroll_y: f.scroll_offset.y }],
            SiteEvent::Resources { tab_id, ops, .. } => ops.iter().filter_map(|op| Self::from_resource_op(*tab_id, op)).collect(),
            SiteEvent::RenderAck { tab_id, cycle_id, .. } => vec![Self::RenderAck { tab_id: *tab_id, cycle_id: *cycle_id }],
            _ => Vec::new(),
        }
    }

    pub fn from_resource_op(tab_id: u64, op: &ResourceOp) -> Option<Self> {
        use ResourceId as R;
        let (id, put) = match op {
            ResourceOp::Clear => return Some(Self::ResourceRetire { tab_id, id: None }),
            ResourceOp::SetFontOrder { .. } => return None,
            ResourceOp::PutFont { handle, .. } => (R::Font(handle.0), true),
            ResourceOp::RemoveFont { handle } => (R::Font(handle.0), false),
            ResourceOp::PutCanvasRgba { handle, .. } | ResourceOp::PutCanvasGpu { handle, .. } => (R::Canvas(handle.0), true),
            ResourceOp::RemoveCanvas { handle } => (R::Canvas(handle.0), false),
            ResourceOp::PutImageRgba { handle, .. } | ResourceOp::PutImageEncoded { handle, .. } => (R::Image(handle.0), true),
            ResourceOp::RemoveImage { handle } => (R::Image(handle.0), false),
            ResourceOp::PutSvg { handle, .. } => (R::Svg(handle.0), true),
            ResourceOp::RemoveSvg { handle } => (R::Svg(handle.0), false),
            ResourceOp::PutVideoFrame { handle, .. } => (R::Video(handle.0), true),
            ResourceOp::RemoveVideo { handle } => (R::Video(handle.0), false),
        };
        Some(if put { Self::ResourcePut { tab_id, id } } else { Self::ResourceRetire { tab_id, id: Some(id) } })
    }
}

/// The installed frame; `resources` are its last present's (none before: that present checks them).
#[derive(Debug)]
struct InstalledFrame { nav_epoch: u64, cycle_id: u64, resources: Vec<ResourceId> }

#[derive(Debug, Default)]
struct TabTrace {
    webmcp: HashMap<(u64, bool), WebMcpTrace>,
    nav_epoch: u64,
    latest_scroll_seq: u64,
    /// Highest `ack_scroll_seq` of a commit the navigation fence kept.
    last_ack_scroll_seq: u64,
    /// The scroll the compositor must display.
    scroll_y: f32,
    last_cycle_id: u64,
    in_flight_cycle: Option<u64>,
    /// Highest `cycle_id` of a presented frame; a commit answering an older cycle is stale.
    presented_cycle: u64,
    lagging_commits: u32,
    /// `None` until a frame of the current navigation is committed.
    installed: Option<InstalledFrame>,
    live: HashSet<ResourceId>,
    retiring: HashSet<ResourceId>,
    gpu: VecDeque<Vec<ResourceId>>,
    /// 0: presented; 1: changed since the last present; 2: and a vsync beat began since.
    unpresented: u8,
}

/// Incremental form of [`check_trace`], for checking events as they happen.
#[derive(Debug, Default)]
pub struct TraceChecker {
    tabs: HashMap<u64, TabTrace>,
    step: usize,
}

impl TraceChecker {
    pub fn new() -> Self { Self::default() }

    pub fn observe(&mut self, event: &ProtocolEvent) -> Result<(), ProtocolViolation> {
        use Invariant as I;
        use ProtocolEvent as E;
        let step = self.step;
        self.step += 1;
        let fail = |invariant, detail: String| Err(ProtocolViolation { invariant, step, detail, path: Vec::new() });
        let tab = self.tabs.entry(event.tab_id()).or_default();
        if let E::SiteCommit { cycle_id, .. } | E::RenderAck { cycle_id, .. } = event {
            if *cycle_id > tab.last_cycle_id { return fail(I::SingleInFlightRenderCycle, format!("answered unsent cycle {cycle_id}")); }
            // Every answer retires its cycle, also a frame the fences below drop.
            if tab.in_flight_cycle == Some(*cycle_id) { tab.in_flight_cycle = None; }
        }
        match event {
            E::WebMcpToolsChanged { doc_incarnation, tool_count, .. } => {
                if *doc_incarnation == 0 || *tool_count as usize > makepad_web_types::webmcp::MAX_WEBMCP_TOOLS_PER_DOC {
                    return fail(I::WebMcpProtocol, "invalid WebMCP announcement".into());
                }
            }
            E::WebMcp { req_id, sync, message, .. } => {
                use WebMcpTrace as M;
                let key = (*req_id, *sync);
                let valid = match message {
                    M::Invoke { doc_incarnation: 0, .. } => false,
                    M::List | M::Invoke { .. } | M::Cancel { .. } => tab.webmcp.insert(key, *message).is_none(),
                    M::Tools { count } => *count <= makepad_web_types::webmcp::MAX_WEBMCP_TOOLS_PER_DOC
                        && tab.webmcp.remove(&key) == Some(M::List),
                    M::Result => matches!(tab.webmcp.remove(&key), Some(M::Invoke { .. } | M::Cancel { .. })),
                    M::TransportError => tab.webmcp.remove(&key).is_some(),
                    M::UnexpectedReply => false,
                };
                if !valid { return fail(I::WebMcpProtocol, format!("invalid WebMCP exchange for request {req_id}")); }
            }
            // A re-sent or overtaken older `SyncScroll` changes nothing.
            E::SendScroll { scroll_seq, y, .. } => if *scroll_seq > tab.latest_scroll_seq {
                (tab.latest_scroll_seq, tab.scroll_y, tab.lagging_commits) = (*scroll_seq, *y, 0);
                tab.unpresented = tab.unpresented.max(1);
            },
            E::SendRenderOpp { cycle_id, .. } => {
                if tab.in_flight_cycle.is_some() || *cycle_id <= tab.last_cycle_id {
                    return fail(I::SingleInFlightRenderCycle, format!("RenderOpportunity {cycle_id} sent after cycle {} \
                        with {:?} unacknowledged", tab.last_cycle_id, tab.in_flight_cycle));
                }
                (tab.in_flight_cycle, tab.last_cycle_id) = (Some(*cycle_id), *cycle_id);
                // A deadline present is owed by the next beat, even if the site never answers.
                tab.unpresented = tab.unpresented.max(1);
            }
            E::SiteCommit { nav_epoch, cycle_id, ack_scroll_seq, scroll_y, .. } if *nav_epoch >= tab.nav_epoch => {
                // Frames still draining the FIFO lag only while their acks make no progress.
                let stuck = *ack_scroll_seq < tab.latest_scroll_seq && *ack_scroll_seq <= tab.last_ack_scroll_seq;
                tab.lagging_commits = if stuck { tab.lagging_commits + 1 } else { 0 };
                if tab.lagging_commits > TRACE_SYNC_SLACK {
                    return fail(I::EventualSynchronization, format!("{} commits in a row stuck at ack {} after scroll {} was sent",
                        tab.lagging_commits, tab.last_ack_scroll_seq, tab.latest_scroll_seq));
                }
                tab.last_ack_scroll_seq = tab.last_ack_scroll_seq.max(*ack_scroll_seq);
                // The stale-cycle guard drops an answer to a cycle older than one already presented.
                if *cycle_id == 0 || *cycle_id >= tab.presented_cycle {
                    // In sync: the site's own scroll (`scrollTo`) wins.
                    if *ack_scroll_seq >= tab.latest_scroll_seq { tab.scroll_y = *scroll_y; }
                    tab.installed = Some(InstalledFrame { nav_epoch: *nav_epoch, cycle_id: *cycle_id, resources: Vec::new() });
                    tab.unpresented = tab.unpresented.max(1);
                }
            }
            E::SiteCommit { .. } | E::RenderAck { .. } => {} // cycle retired above; a fenced frame says nothing of sync
            E::DeadlinePresent { nav_epoch, scroll_y, resources, .. } => {
                let installed = tab.installed.as_ref().map(|f| f.nav_epoch);
                if *nav_epoch != installed {
                    return fail(I::NoStaleNavFrame,
                        format!("presented nav_epoch {nav_epoch:?} at nav_epoch {} with {installed:?} installed", tab.nav_epoch));
                }
                // The compositor presents at its own scroll; any other y is a snap back or to a stale scroll.
                if (*scroll_y - tab.scroll_y).abs() > SCROLL_EPSILON {
                    return fail(I::NoBackwardScrollSnap, format!("presented y {scroll_y}, not the compositor's {}", tab.scroll_y));
                }
                if let Some(id) = resources.iter().find(|id| !tab.live.contains(id)) {
                    return fail(I::NoUseAfterRetire, format!("presented a frame using {id:?}, which is not live"));
                }
                if let Some(f) = &mut tab.installed {
                    tab.presented_cycle = tab.presented_cycle.max(f.cycle_id);
                    f.resources = resources.clone();
                }
                tab.gpu.push_back(resources.clone());
                tab.unpresented = 0;
            }
            E::NavCommit { nav_epoch, .. } => {
                tab.nav_epoch = tab.nav_epoch.max(*nav_epoch);
                (tab.scroll_y, tab.installed) = (0.0, None);
                tab.unpresented = tab.unpresented.max(1);
            }
            E::ResourcePut { id, .. } => { tab.live.insert(*id); tab.retiring.remove(id); }
            E::ResourceRetire { id: Some(id), .. } => if tab.live.contains(id) { tab.retiring.insert(*id); },
            E::ResourceRetire { id: None, .. } => tab.retiring.extend(tab.live.iter().copied()),
            E::ResourceFreed { id, .. } => {
                if !tab.retiring.contains(id) {
                    return fail(I::NoUseAfterRetire, format!("freed {id:?} before the site retired it"));
                }
                if tab.gpu.iter().chain(tab.installed.as_ref().map(|f| &f.resources)).any(|frame| frame.contains(id)) {
                    return fail(I::NoUseAfterRetire, format!("freed {id:?} while the installed or a GPU frame uses it"));
                }
                tab.live.remove(id);
                tab.retiring.remove(id);
            }
            E::GpuFrameDone { .. } => { tab.gpu.pop_front(); }
            E::Vsync { .. } => {
                if tab.unpresented >= 2 {
                    return fail(I::BoundedPresentationLatency,
                        "a scroll, render opportunity, commit or navigation waited a whole vsync beat unpresented".into());
                }
                if tab.unpresented == 1 { tab.unpresented = 2; }
            }
            E::Quiescent { .. } => if tab.last_ack_scroll_seq < tab.latest_scroll_seq || tab.in_flight_cycle.is_some() {
                return fail(I::EventualSynchronization, format!("quiescent with scroll {} of {} acked and cycle {:?} in flight",
                    tab.last_ack_scroll_seq, tab.latest_scroll_seq, tab.in_flight_cycle));
            },
        }
        Ok(())
    }
}

/// Checks a recorded live trace against the compositor and WebMCP invariants; the error names the first offending
/// event. A present must show the compositor's scroll and installed frame (none before a commit).
pub fn check_trace(events: &[ProtocolEvent]) -> Result<(), ProtocolViolation> {
    let mut checker = TraceChecker::new();
    events.iter().try_for_each(|event| checker.observe(event))
}

/// Records the protocol events of a live session when enabled (`MAKEPAD_WEB_TRACE_CHECK=1`).
/// The compositor feeds it the commands it sends and the site events it receives, plus its
/// own presents, navigation fences, frees and GPU completions; tests then call [`Self::check`].
/// It keeps every event, so it is for test sessions only.
#[derive(Clone, Debug, Default)]
pub struct TraceRecorder {
    enabled: bool,
    events: Vec<ProtocolEvent>,
    webmcp_tabs: HashMap<(u64, bool), u64>,
}

impl TraceRecorder {
    pub fn from_env() -> Self { Self::new(std::env::var_os(TRACE_CHECK_ENV).is_some_and(|v| v == "1")) }
    pub fn new(enabled: bool) -> Self { Self { enabled, ..Self::default() } }
    pub fn is_enabled(&self) -> bool { self.enabled }
    pub fn set_enabled(&mut self, enabled: bool) { self.enabled = enabled; }
    pub fn record(&mut self, event: ProtocolEvent) {
        if !self.enabled { return; }
        if let ProtocolEvent::WebMcp { tab_id, req_id, sync, message: WebMcpTrace::List
            | WebMcpTrace::Invoke { .. } | WebMcpTrace::Cancel { .. } } = event {
            self.webmcp_tabs.insert((req_id, sync), tab_id);
        }
        self.events.push(event);
    }

    pub(crate) fn record_reply(&mut self, req_id: u64, sync: bool, reply: &SiteReply) {
        let Some(tab_id) = self.webmcp_tabs.remove(&(req_id, sync)) else { return };
        let message = match reply {
            SiteReply::WebMcpTools(tools) => WebMcpTrace::Tools { count: tools.len() },
            SiteReply::WebMcpResult(_) => WebMcpTrace::Result,
            SiteReply::Error(_) => WebMcpTrace::TransportError,
            _ => WebMcpTrace::UnexpectedReply,
        };
        self.record(ProtocolEvent::WebMcp { tab_id, req_id, sync, message });
    }

    pub fn record_command(&mut self, c: &SiteCommand) {
        if self.enabled {
            if let Some(event) = ProtocolEvent::from_site_command(c) { self.record(event); }
        }
    }

    pub fn record_site_event(&mut self, e: &SiteEvent) {
        if !self.enabled { return; }
        if let SiteEvent::QueryReply { req_id, reply } = e {
            self.record_reply(*req_id, false, reply);
        } else {
            self.events.extend(ProtocolEvent::from_site_event(e));
        }
    }
    pub fn events(&self) -> &[ProtocolEvent] { &self.events }
    pub fn check(&self) -> Result<(), ProtocolViolation> { check_trace(&self.events) }
}

/// Extracts all distinct GPU resource handles referenced by a `DisplayList` (images, SVGs,
/// canvases, videos), excluding the synthetic `SvgHandle::DOC_DEFS` filter sentinel.
pub fn display_list_resources(list: &makepad_web_types::DisplayList) -> Vec<ResourceId> {
    use makepad_web_types::{DisplayItem, PictureRef, SvgHandle};
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut push = |id: ResourceId| {
        if seen.insert(id) {
            out.push(id);
        }
    };
    for item in &list.items {
        match item {
            DisplayItem::DrawImage { image, .. } => push(ResourceId::Image(image.0)),
            DisplayItem::DrawSvg { svg, .. } if *svg != SvgHandle::DOC_DEFS => push(ResourceId::Svg(svg.0)),
            DisplayItem::DrawCanvas { canvas, .. } => push(ResourceId::Canvas(canvas.0)),
            DisplayItem::DrawVideo { video, .. } => push(ResourceId::Video(video.0)),
            DisplayItem::FillImage(img) => match img.picture {
                PictureRef::Image(h) => push(ResourceId::Image(h.0)),
                PictureRef::Svg(h) if h != SvgHandle::DOC_DEFS => push(ResourceId::Svg(h.0)),
                PictureRef::Svg(_) => {}
            },
            DisplayItem::PushSvgClipPath(d) if d.svg != SvgHandle::DOC_DEFS => push(ResourceId::Svg(d.svg.0)),
            DisplayItem::PushSvgFilter(d) if d.svg != SvgHandle::DOC_DEFS => push(ResourceId::Svg(d.svg.0)),
            DisplayItem::PushSvgMask(d) if d.svg != SvgHandle::DOC_DEFS => push(ResourceId::Svg(d.svg.0)),
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::site_wire::CommittedFrame;
    use makepad_web_types as wt;
    use Invariant as I;
    use ProtocolEvent as E;

    const TAB: u64 = 3;

    fn scroll(scroll_seq: u64, y: f32) -> E { E::SendScroll { tab_id: TAB, scroll_seq, y } }
    fn opp(cycle_id: u64) -> E { E::SendRenderOpp { tab_id: TAB, cycle_id } }

    fn commit(nav_epoch: u64, cycle_id: u64, ack_scroll_seq: u64, scroll_y: f32) -> E {
        E::SiteCommit { tab_id: TAB, nav_epoch, cycle_id, ack_scroll_seq, scroll_y }
    }

    fn present(nav_epoch: Option<u64>, scroll_y: f32, resources: &[ResourceId]) -> E {
        E::DeadlinePresent { tab_id: TAB, nav_epoch, scroll_y, resources: resources.to_vec() }
    }

    fn vsync() -> E { E::Vsync { tab_id: TAB } }
    fn gpu_done() -> E { E::GpuFrameDone { tab_id: TAB } }
    fn quiescent() -> E { E::Quiescent { tab_id: TAB } }

    /// The bug `plant` sets must surface as exactly `expected`, with a counterexample that
    /// replays from the initial state and that the correct protocol survives.
    fn caught(plant: fn(&mut ProtocolBugs), expected: Invariant) {
        let mut bugs = ProtocolBugs::default();
        plant(&mut bugs);
        let model = CompositorProtocolModel::new().with_bugs(bugs);
        let Err(violation) = model.explore() else { panic!("the {expected:?} bug went unnoticed") };
        println!("protocol_check mutation {bugs:?}: {violation}");
        assert_eq!(violation.invariant, expected, "{violation}");
        violation.path.iter().fold(ProtocolState::default(), |state, &t| model.step(&state, t)
            .unwrap_or_else(|| panic!("{t:?} is not enabled replaying {violation}")));
        let good = CompositorProtocolModel::new();
        let mut state = ProtocolState::default();
        for &t in &violation.path {
            let Some(next) = good.step(&state, t) else { break };
            assert_eq!(good.check_step(&state, t, &next).or(good.check_state(&next)), None,
                "the correct protocol fails the counterexample of {bugs:?}");
            state = next;
        }
    }

    /// The async compositor's protocol (shift on stale acks, nav and cycle fences, deadline
    /// presents, single render cycle) holds all six invariants in every reachable state.
    #[test]
    fn protocol_model_bfs_verifies_all_six_compositor_invariants() {
        let report = CompositorProtocolModel::new().explore().unwrap_or_else(|v| panic!("{v}"));
        println!("protocol_check bfs: states_explored={} transitions_taken={} max_depth={} elapsed_ms={:.2} races={:?}",
            report.states_explored, report.transitions_taken, report.max_depth,
            report.elapsed.as_secs_f64() * 1000.0, report.races);
        assert!(report.states_explored >= 50_000, "only {} states explored", report.states_explored);
        // A zero count would mean the invariant guarding that race held only vacuously.
        let r = report.races;
        assert!([r.stale_scroll_commits, r.stale_nav_commits, r.reordered_commits, r.deferred_retires, r.stalled_presents]
            .iter().all(|&n| n > 0), "a race was never explored: {r:?}");
    }

    #[test]
    fn protocol_check_catches_backward_scroll_snap() { caught(|b| b.adopt_stale_scroll = true, I::NoBackwardScrollSnap) }
    #[test]
    fn protocol_check_catches_stale_nav_frame() { caught(|b| b.skip_nav_epoch_guard = true, I::NoStaleNavFrame) }
    #[test]
    fn protocol_check_catches_use_after_retire() { caught(|b| b.free_on_retire = true, I::NoUseAfterRetire) }
    #[test]
    fn protocol_check_catches_overlapping_render_cycles() { caught(|b| b.overlap_render_opps = true, I::SingleInFlightRenderCycle) }
    #[test]
    fn protocol_check_catches_present_waiting_on_site() { caught(|b| b.present_waits_for_site = true, I::BoundedPresentationLatency) }
    #[test]
    fn protocol_check_catches_lost_scroll_sync() { caught(|b| b.drop_scroll_with_render = true, I::EventualSynchronization) }

    #[test]
    fn w4a_trace_rejects_mismatched_replies_and_unbounded_notices() {
        let request = E::WebMcp { tab_id: TAB, req_id: 2, sync: false, message: WebMcpTrace::List };
        let wrong = E::WebMcp { tab_id: TAB, req_id: 2, sync: false, message: WebMcpTrace::Result };
        let notice = E::WebMcpToolsChanged { tab_id: TAB, doc_incarnation: 8, tool_count: 65 };
        assert_eq!(check_trace(&[request, wrong]).unwrap_err().invariant, I::WebMcpProtocol);
        assert_eq!(check_trace(&[notice]).unwrap_err().invariant, I::WebMcpProtocol);
        let mut trace = TraceRecorder::new(true);
        trace.record_command(&SiteCommand::Query { tab_id: TAB, req_id: 4, query: SiteQuery::WebMcpList });
        trace.record_site_event(&SiteEvent::QueryReply { req_id: 4, reply: SiteReply::Done });
        assert_eq!(trace.check().unwrap_err().invariant, I::WebMcpProtocol);
    }

    #[test]
    fn protocol_check_trace_accepts_valid_races() {
        let img = ResourceId::Image(1);
        // The site is stalled in JS: every scroll still presents on its beat, and a late commit
        // against scroll 1 arriving after scroll 3 must not pull the view back.
        let stalled = [opp(1), scroll(1, 10.), vsync(), present(None, 10., &[]), scroll(2, 20.), vsync(),
            present(None, 20., &[]), scroll(3, 30.), vsync(), present(None, 30., &[]), vsync(),
            commit(0, 1, 1, 10.), vsync(), present(Some(0), 30., &[]), commit(0, 1, 3, 30.), opp(2), vsync(),
            present(Some(0), 30., &[])];
        // A navigation fences the old document's late commit; the new document starts at the top.
        let nav = [commit(0, 0, 0, 0.), present(Some(0), 0., &[]), E::NavCommit { tab_id: TAB, nav_epoch: 1 },
            commit(0, 0, 0, 0.), vsync(), present(None, 0., &[]), commit(1, 0, 0, 0.), present(Some(1), 0., &[])];
        // A retired image stays alive while the installed frame or a GPU frame still uses it.
        let resources = [E::ResourcePut { tab_id: TAB, id: img }, commit(0, 0, 0, 0.), present(Some(0), 0., &[img]),
            E::ResourceRetire { tab_id: TAB, id: Some(img) }, present(Some(0), 0., &[img]), commit(0, 0, 0, 0.),
            present(Some(0), 0., &[]), gpu_done(), gpu_done(), E::ResourceFreed { tab_id: TAB, id: img }, gpu_done()];
        // A re-sent old scroll changes nothing, a FIFO drain with rising acks never lags, a frameless
        // ack retires its cycle, and a late answer to a cycle older than the presented one is dropped.
        let drain = [opp(1), scroll(1, 10.), scroll(2, 20.), scroll(3, 30.), scroll(4, 40.), scroll(3, 30.), vsync(),
            present(None, 40., &[]), commit(0, 0, 1, 10.), commit(0, 0, 2, 20.), commit(0, 0, 3, 30.), commit(0, 0, 4, 40.),
            E::RenderAck { tab_id: TAB, cycle_id: 1 }, opp(2), commit(0, 2, 4, 40.), vsync(), present(Some(0), 40., &[]),
            commit(0, 1, 4, 40.), vsync(), vsync(), quiescent()];
        for trace in [&stalled[..], &nav, &resources, &drain] {
            CompositorProtocolModel::check_trace(trace).unwrap_or_else(|v| panic!("valid trace rejected: {v}"));
        }
        // Live wire messages map onto trace events; a disabled recorder keeps nothing.
        let update = |scroll_node, y| wt::ScrollSync {
            key: wt::ScrollKey { placement_id: TAB, scroll_node }, seq: 3, offset: wt::Point::new(0., y),
        };
        let sync = |updates| E::from_site_command(&SiteCommand::SyncScrolls(wt::SyncScrolls {
            placement_id: TAB, doc_incarnation: 1, nav_epoch: 2, scroll_epoch: 0, scroll_seq: 4, updates,
        }));
        assert_eq!(sync(vec![update(5, 15.)]), None);
        assert_eq!(sync(vec![update(5, 15.), update(0, 40.)]), Some(scroll(4, 40.)));
        let frame = CommittedFrame { tab_id: TAB, nav_epoch: 2, cycle_id: 5, ack_scroll_seq: 4, dpi: 1.0,
            scroll_offset: wt::Point::new(0., 40.), can_shift_scroll: true, ..Default::default() };
        let svg = wt::display_list::SvgHandle(9);
        let (mut recorder, mut off) = (TraceRecorder::new(true), TraceRecorder::new(false));
        for rec in [&mut recorder, &mut off] {
            rec.record_command(&SiteCommand::SyncScroll { tab_id: TAB, nav_epoch: 2, doc_incarnation: 1, scroll_seq: 4, x: 0., y: 40. });
            rec.record_command(&SiteCommand::RenderOpportunity { tab_id: TAB, cycle_id: 5, vsync_ns: 0 });
            rec.record_command(&SiteCommand::SetVisible { tab_id: TAB, visible: true });
            rec.record_site_event(&SiteEvent::Frame(frame.clone()));
            rec.record_site_event(&SiteEvent::Resources { tab_id: TAB, nav_epoch: 2, frame_rev: 1, ops: vec![
                ResourceOp::PutSvg { handle: svg, source: String::new() }, ResourceOp::RemoveSvg { handle: svg },
                ResourceOp::Clear] });
            rec.record(gpu_done());
        }
        assert!(off.events().is_empty(), "a disabled recorder recorded {:?}", off.events());
        assert_eq!(recorder.events(), &[scroll(4, 40.), opp(5), commit(2, 5, 4, 40.),
            E::ResourcePut { tab_id: TAB, id: ResourceId::Svg(9) },
            E::ResourceRetire { tab_id: TAB, id: Some(ResourceId::Svg(9)) },
            E::ResourceRetire { tab_id: TAB, id: None }, gpu_done()]);
        assert_eq!(recorder.check(), Ok(()));
    }

    #[test]
    fn protocol_check_trace_rejects_each_violation() {
        let img = ResourceId::Image(1);
        let put = E::ResourcePut { tab_id: TAB, id: img };
        let retire = E::ResourceRetire { tab_id: TAB, id: Some(img) };
        let freed = E::ResourceFreed { tab_id: TAB, id: img };
        let cases = [
            (I::NoBackwardScrollSnap, vec![scroll(1, 10.), scroll(2, 20.), commit(0, 0, 1, 10.), vsync(),
                present(Some(0), 10., &[])]),
            (I::NoBackwardScrollSnap, vec![scroll(1, 100.), scroll(2, 60.), present(None, 100., &[])]),
            (I::NoStaleNavFrame, vec![commit(0, 0, 0, 0.), E::NavCommit { tab_id: TAB, nav_epoch: 1 },
                present(Some(0), 0., &[])]),
            (I::NoStaleNavFrame, vec![present(Some(0), 0., &[])]),
            (I::NoStaleNavFrame, vec![commit(0, 0, 0, 0.), present(None, 0., &[])]),
            (I::NoUseAfterRetire, vec![put.clone(), commit(0, 0, 0, 0.), present(Some(0), 0., &[img]),
                commit(0, 0, 0, 0.), retire.clone(), freed.clone()]),
            (I::NoUseAfterRetire, vec![put.clone(), commit(0, 0, 0, 0.), present(Some(0), 0., &[img]), gpu_done(),
                retire.clone(), freed.clone()]),
            (I::NoUseAfterRetire, vec![put, commit(0, 0, 0, 0.), retire, freed, present(Some(0), 0., &[img])]),
            (I::SingleInFlightRenderCycle, vec![opp(1), opp(2)]), (I::SingleInFlightRenderCycle, vec![opp(0)]),
            (I::SingleInFlightRenderCycle, vec![opp(1), commit(0, 2, 0, 0.)]),
            (I::BoundedPresentationLatency, vec![scroll(1, 10.), vsync(), vsync()]),
            (I::BoundedPresentationLatency, vec![opp(1), vsync(), vsync()]),
            (I::EventualSynchronization, vec![scroll(1, 10.), scroll(2, 20.), commit(0, 0, 1, 10.),
                commit(0, 0, 1, 10.), commit(0, 0, 1, 10.), commit(0, 0, 1, 10.)]),
            (I::EventualSynchronization, vec![scroll(1, 10.), commit(0, 0, 0, 0.), quiescent()]),
        ];
        for (expected, trace) in cases {
            match check_trace(&trace) {
                Ok(()) => panic!("{expected:?} not caught in {trace:?}"),
                Err(violation) => {
                    assert_eq!(violation.invariant, expected, "{violation}");
                    assert_eq!(violation.step, trace.len() - 1, "{violation}");
                }
            }
        }
    }
}
