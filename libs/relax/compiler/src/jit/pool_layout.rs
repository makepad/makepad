//! Final-address placement of one pool link batch (the v3 linker contract, steps 4 and 5).
//!
//! `plan_link` gives every body, thunk and wrapper of a batch its final executable address, gives
//! every direct branch that cannot reach its target a branch island it does reach, and lays the
//! batch out again until nothing moves. It is pure: it reserves, writes and publishes nothing, so
//! a refused or cancelled plan leaves nothing behind. Every extent, alignment and offset sum is
//! checked. A pc-relative data or page field that cannot reach is refused, never given an island.
//!
//! Islands live in pools beside the item whose branch needs them: after the item, new islands
//! appended, or (for a site near the start of an item longer than the branch's reach) before it,
//! new islands prepended. A later island therefore never moves an earlier one away from the item
//! it serves, and an island placed with a margin for the alignment padding keeps reaching the site
//! it was made for in every later layout. Each far site makes at most one island, so the passes
//! end: at most one more than there are far branch sites.
#![forbid(unsafe_code)]

use std::ops::Range;

use relax_backend::asm::TargetArch::{self, Arm64, X64};
use relax_pool_wire::{Cancel, RelocField, RelocRole, WireReloc};

use crate::cache::pool_reloc::Local;
use crate::fxhash::{HashMap, HashSet};

/// Bytes of one branch island: an absolute jump through the literal it holds (the backends'
/// `veneer`: arm64 `ldr x16, 8; br x16; .quad`, x64 `jmp [rip]; .quad; int3 int3`).
pub const ISLAND_SIZE: u64 = 16;

/// Island pools start at this alignment (it keeps the arm64 literal 8-aligned).
pub const ISLAND_ALIGN: u64 = 16;

/// How far one window of code with its data, statics and symbol words may extend: the reach of a
/// pc-relative data access (x64 rel32 +-2 GiB, arm64 ADRP +-4 GiB), as `UNIT_CODE_SIZE` budgets it.
pub const fn addressing_window(arch: TargetArch) -> u64 {
    match arch {
        X64 => 2 << 30,
        Arm64 => 4 << 30,
    }
}

/// The bytes of a branch island for a target accepted by `plan_link`.
pub fn island_code(arch: TargetArch, target: u64) -> Vec<u8> {
    match arch {
        #[cfg(any(not(target_arch = "aarch64"), feature = "cross-backends"))]
        X64 => relax_backend::x64::veneer(target),
        #[cfg(any(target_arch = "aarch64", feature = "cross-backends"))]
        Arm64 => relax_backend::arm64::veneer(target),
        #[cfg(not(feature = "cross-backends"))]
        _ => unreachable!("only native link plans can be installed"),
    }
}

/// Where a field points.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Target {
    /// A final address outside the batch: a host or runtime entry, a slot's thunk or word, data.
    Abs(u64),
    /// `off` bytes from the start of item `item` of this batch.
    Item { item: u32, off: i64 },
}

/// A pc-relative field of an item: a direct branch (`X64Branch32`, `A64Branch26`), which may go
/// through an island, or a data or page field (`X64Rel32`, `A64Adrp`), which must reach itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Site {
    pub off: u32,
    pub field: RelocField,
    pub target: Target,
    /// The caller's name for the field (`sites_of`: the relocation's index in its record).
    pub reloc: u32,
}

/// One piece of code to place.
#[derive(Clone, Copy, Debug)]
pub struct Item<'a> {
    /// Bytes kept free right before its first one (an entry pad): no island or item is there.
    pub lead: u64,
    pub len: u64,
    pub align: u64,
    /// The independently revocable group the item belongs to (None: never revoked on its own).
    pub group: Option<u32>,
    /// Its pc-relative fields, in any order.
    pub sites: &'a [Site],
}

/// A batch and the window it may occupy.
#[derive(Clone, Copy, Debug)]
pub struct LayoutRequest<'a> {
    pub arch: TargetArch,
    /// The window's first byte: the earliest address of the first item.
    pub base: u64,
    /// The window's end (exclusive), at most `addressing_window(arch)` past `base`.
    pub end: u64,
    /// Separate revocable groups: each run of one group's items, with its islands, gets pages of
    /// its own of this size, so revoking a group never touches a neighbour's bytes.
    pub separate_groups: Option<u64>,
    pub items: &'a [Item<'a>],
}

/// Why a batch cannot be placed. No variant leaves anything behind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayoutError {
    /// The caller's cancel token fired.
    Cancelled,
    /// The batch has no item.
    Empty,
    /// A size, address or offset sum does not fit 64 bits.
    Overflow,
    /// An alignment or page size that is zero or not a power of two, or an arm64 item aligned below
    /// its instructions (`item` is u32::MAX for the group page size).
    Align { item: u32, align: u64 },
    /// An item that cannot be placed as given.
    Item { item: u32, what: &'static str },
    /// The window is empty, inverted or wider than this target's addressing window.
    Window,
    /// The batch needs `need` bytes from the window's base and the window has `room`: place it
    /// elsewhere (another window, after a restart) or take a slower path.
    RelayoutRequired { need: u64, room: u64 },
    /// A pc-relative data or page field cannot reach its target from this placement. No island
    /// fixes that: relayout, a far-address encoding or a miss.
    DataOutOfRange { item: u32, off: u32, pc: u64, target: u64 },
    /// A direct branch out of range with no island position in its reach: its item is longer than
    /// the branch reaches on both sides of the site.
    IslandUnreachable { item: u32, off: u32, pc: u64, target: u64 },
    /// The passes did not settle within their proven bound (a planner fault, never accepted).
    Unstable,
}

impl std::fmt::Display for LayoutError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            LayoutError::Cancelled => f.write_str("cancelled"),
            LayoutError::Empty => f.write_str("the batch has no code"),
            LayoutError::Overflow => f.write_str("a size or address overflows"),
            LayoutError::Align { item, align } => write!(f, "item {item}: alignment {align} is not usable"),
            LayoutError::Item { item, what } => write!(f, "item {item}: {what}"),
            LayoutError::Window => f.write_str("the window is empty or wider than the addressing window"),
            LayoutError::RelayoutRequired { need, room } => write!(f, "the batch needs {need} bytes and the window has {room}"),
            LayoutError::DataOutOfRange { item, off, pc, target } =>
                write!(f, "item {item}: the data field at {off} (pc {pc:#x}) cannot reach {target:#x}"),
            LayoutError::IslandUnreachable { item, off, pc, target } =>
                write!(f, "item {item}: no island position reaches the branch at {off} (pc {pc:#x}) to {target:#x}"),
            LayoutError::Unstable => f.write_str("the layout did not settle"),
        }
    }
}

impl std::error::Error for LayoutError {}

/// A placed branch island.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Island {
    pub at: u64,
    /// The final address it jumps to.
    pub target: u64,
    /// The group whose pages hold it: only that group's branches use it.
    pub group: Option<u32>,
}

/// A branch site that goes through an island: site `site` of item `item` (its index in the
/// item's `sites`) to `islands[island]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Redirect {
    pub item: u32,
    pub site: u32,
    pub island: u32,
}

/// A run of consecutive items of one group: [start, end) holds them and their islands, on pages
/// of their own when the request separated groups.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Run {
    pub group: Option<u32>,
    pub start: u64,
    pub end: u64,
}

/// One worker's share of the fill: [rx, rx + len) at final addresses, the items and islands in it.
/// The ranges of one plan are disjoint and together cover the batch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FillRange {
    pub rx: u64,
    pub len: u64,
    pub items: Range<u32>,
    pub islands: Range<u32>,
}

/// Where everything of a batch goes.
#[derive(Clone, Debug)]
pub struct LinkPlan {
    pub arch: TargetArch,
    pub base: u64,
    /// Bytes from `base` to the end of the last item, island or run page.
    pub len: u64,
    /// The final address of each item.
    pub at: Vec<u64>,
    /// In address order.
    pub islands: Vec<Island>,
    /// In (item, site) order.
    pub redirects: Vec<Redirect>,
    pub runs: Vec<Run>,
    /// How many layouts it took (the last one changed nothing).
    pub passes: u32,
    /// Where each item's share of the batch starts (its run page, island pool and padding).
    units: Vec<u64>,
    /// The first island (address order) of each item's share.
    unit_islands: Vec<u32>,
}

/// What a local of an unlinked record is bound to at this placement.
#[derive(Clone, Copy, Debug)]
pub enum Bind {
    /// A final address outside the batch, as the receiver resolves it.
    Fixed(Local),
    /// The start of an item of this batch (code: only a `Sym` or `Call` role names it).
    Item(u32),
}

const CANCEL_EVERY: usize = 1024;

fn add(a: u64, b: u64) -> Result<u64, LayoutError> {
    a.checked_add(b).ok_or(LayoutError::Overflow)
}

fn mul(a: u64, b: u64) -> Result<u64, LayoutError> {
    a.checked_mul(b).ok_or(LayoutError::Overflow)
}

/// `align` is a checked power of two.
fn align_up(v: u64, align: u64) -> Result<u64, LayoutError> {
    Ok(add(v, align - 1)? & !(align - 1))
}

fn is_branch(f: RelocField) -> bool {
    matches!(f, RelocField::X64Branch32 | RelocField::A64Branch26)
}

/// The fields whose reach depends on placement, per target.
fn placed_field(arch: TargetArch, f: RelocField) -> bool {
    matches!((arch, f), (X64, RelocField::X64Branch32 | RelocField::X64Rel32) | (Arm64, RelocField::A64Branch26 | RelocField::A64Adrp))
}

/// The pc a field counts from: the end of an x64 rel32, the instruction itself on arm64.
fn site_pc(at: u64, s: &Site) -> Result<u64, LayoutError> {
    let pc = add(at, u64::from(s.off))?;
    match s.field {
        RelocField::X64Branch32 | RelocField::X64Rel32 => add(pc, 4),
        _ => Ok(pc),
    }
}

/// Whether the field at `pc` encodes `target` (no wrapping: the patcher's arithmetic).
fn reaches(field: RelocField, pc: u64, target: u64) -> bool {
    let d = i128::from(target) - i128::from(pc);
    match field {
        RelocField::X64Branch32 | RelocField::X64Rel32 => i32::try_from(d).is_ok(),
        RelocField::A64Branch26 => d & 3 == 0 && (-(1i128 << 27)..1i128 << 27).contains(&d),
        RelocField::A64Adrp => (-(1i128 << 20)..1i128 << 20).contains(&(i128::from(target >> 12) - i128::from(pc >> 12))),
        _ => true,
    }
}

/// How far a branch field reaches (forward, back) from its pc.
pub(super) fn branch_reach(field: RelocField) -> (u64, u64) {
    match field {
        RelocField::A64Branch26 => ((1 << 27) - 4, 1 << 27),
        _ => (i32::MAX as u64, 1 << 31),
    }
}

fn check_items(arch: TargetArch, items: &[Item<'_>], separate_groups: Option<u64>, cancel: &dyn Cancel) -> Result<(), LayoutError> {
    if items.is_empty() {
        return Err(LayoutError::Empty);
    }
    #[cfg(not(feature = "cross-backends"))]
    if arch != relax_backend::asm::Arch::host().into() {
        return Err(LayoutError::Item { item: 0, what: "no native backend for this batch" });
    }
    u32::try_from(items.len()).map_err(|_| LayoutError::Overflow)?;
    if let Some(page) = separate_groups {
        if !page.is_power_of_two() {
            return Err(LayoutError::Align { item: u32::MAX, align: page });
        }
    }
    for (k, it) in items.iter().enumerate() {
        if k % CANCEL_EVERY == 0 && cancel.cancelled() {
            return Err(LayoutError::Cancelled);
        }
        let item = k as u32;
        let bad = |what| Err(LayoutError::Item { item, what });
        if !it.align.is_power_of_two() || (arch == Arm64 && it.align < 4) {
            return Err(LayoutError::Align { item, align: it.align });
        }
        if it.len == 0 {
            return bad("it has no bytes");
        }
        u32::try_from(it.sites.len()).map_err(|_| LayoutError::Overflow)?;
        for s in it.sites {
            if !placed_field(arch, s.field) {
                return bad("a field that is not pc-relative on this target");
            }
            if u64::from(s.off) + s.field.width() > it.len {
                return bad("a field outside the item");
            }
            if arch == Arm64 && s.off & 3 != 0 {
                return bad("an unaligned instruction");
            }
            match s.target {
                Target::Item { item: t, .. } if t as usize >= items.len() => return bad("a target item outside the batch"),
                Target::Abs(t) if s.field == RelocField::A64Branch26 && t & 3 != 0 => return bad("an unaligned branch target"),
                _ => {}
            }
        }
    }
    Ok(())
}

/// An upper bound of `plan_link`'s `len` for these items wherever they go: every alignment's
/// worst padding and an island for every branch site (each lands beside its own site's item).
/// Checks the items as `plan_link` does: reserve this much, then plan at the reservation.
pub fn bound(arch: TargetArch, items: &[Item<'_>], separate_groups: Option<u64>, cancel: &dyn Cancel) -> Result<u64, LayoutError> {
    check_items(arch, items, separate_groups, cancel)?;
    let mut need = 0u64;
    for (k, it) in items.iter().enumerate() {
        let far = it.sites.iter().filter(|s| is_branch(s.field)).count() as u64;
        need = add(need, 2 * (ISLAND_ALIGN - 1))?;
        need = add(need, add(it.lead, it.align - 1)?)?;
        need = add(need, it.len)?;
        need = add(need, mul(far, ISLAND_SIZE)?)?;
        if let Some(page) = separate_groups {
            if k == 0 || items[k - 1].group != it.group {
                need = add(need, page - 1)?;
            }
            if k + 1 == items.len() || items[k + 1].group != it.group {
                need = add(need, page - 1)?;
            }
        }
    }
    Ok(need)
}

/// Places a batch: final addresses, islands until stable, the data fields checked at the end.
pub fn plan_link(req: &LayoutRequest<'_>, cancel: &dyn Cancel) -> Result<LinkPlan, LayoutError> {
    check_items(req.arch, req.items, req.separate_groups, cancel)?;
    if req.end <= req.base || req.end - req.base > addressing_window(req.arch) {
        return Err(LayoutError::Window);
    }
    let far: usize = req.items.iter().map(|it| it.sites.iter().filter(|s| is_branch(s.field)).count()).sum();
    let mut l = Layout::new(req);
    let mut passes = 0u32;
    loop {
        if cancel.cancelled() {
            return Err(LayoutError::Cancelled);
        }
        passes = passes.checked_add(1).ok_or(LayoutError::Unstable)?;
        l.place()?;
        if let Some(redirects) = l.scan(cancel)? {
            l.check_data(cancel)?;
            return l.finish(redirects, passes);
        }
        // Each island serves the site that made it for good: there are never more than far sites.
        if l.keys.len() > far {
            return Err(LayoutError::Unstable);
        }
    }
}

/// An island's identity: what it jumps to and which group's pages hold it.
type IslandKey = (Target, Option<u32>);

struct Layout<'r> {
    req: &'r LayoutRequest<'r>,
    /// per item: the islands of the pool after it, in address order
    after: Vec<Vec<u32>>,
    /// per item: the islands of the pool before it, oldest first (laid out newest first)
    before: Vec<Vec<u32>>,
    /// per island (in the order they were made)
    keys: Vec<IslandKey>,
    // The last `place`.
    at: Vec<u64>,
    island_at: Vec<u64>,
    units: Vec<u64>,
    runs: Vec<Run>,
    len: u64,
}

impl<'r> Layout<'r> {
    fn new(req: &'r LayoutRequest<'r>) -> Self {
        let n = req.items.len();
        Layout {
            req,
            after: vec![Vec::new(); n],
            before: vec![Vec::new(); n],
            keys: Vec::new(),
            at: vec![0; n],
            island_at: Vec::new(),
            units: vec![0; n],
            runs: Vec::new(),
            len: 0,
        }
    }

    fn place(&mut self) -> Result<(), LayoutError> {
        let req = self.req;
        let items = req.items;
        self.runs.clear();
        let mut cur = req.base;
        let mut run_start = cur;
        for (k, it) in items.iter().enumerate() {
            self.units[k] = cur;
            if k == 0 || items[k - 1].group != it.group {
                if let Some(page) = req.separate_groups {
                    cur = align_up(cur, page)?;
                }
                run_start = cur;
            }
            if !self.before[k].is_empty() {
                cur = align_up(cur, ISLAND_ALIGN)?;
                for &i in self.before[k].iter().rev() {
                    self.island_at[i as usize] = cur;
                    cur = add(cur, ISLAND_SIZE)?;
                }
            }
            cur = align_up(add(cur, it.lead)?, it.align)?;
            self.at[k] = cur;
            cur = add(cur, it.len)?;
            if !self.after[k].is_empty() {
                cur = align_up(cur, ISLAND_ALIGN)?;
                for &i in &self.after[k] {
                    self.island_at[i as usize] = cur;
                    cur = add(cur, ISLAND_SIZE)?;
                }
            }
            if k + 1 == items.len() || items[k + 1].group != it.group {
                if let Some(page) = req.separate_groups {
                    cur = align_up(cur, page)?;
                }
                self.runs.push(Run { group: it.group, start: run_start, end: cur });
            }
        }
        let (need, room) = (cur - req.base, req.end - req.base);
        if need > room {
            return Err(LayoutError::RelayoutRequired { need, room });
        }
        self.len = need;
        Ok(())
    }

    fn target(&self, t: Target) -> Result<u64, LayoutError> {
        match t {
            Target::Abs(v) => Ok(v),
            Target::Item { item, off } => self.at[item as usize].checked_add_signed(off).ok_or(LayoutError::Overflow),
        }
    }

    /// Checks every branch of the current layout. Some(redirects): all reach, the layout is final.
    /// None: it made islands, lay out again.
    fn scan(&mut self, cancel: &dyn Cancel) -> Result<Option<Vec<Redirect>>, LayoutError> {
        let req = self.req;
        let mut laid: HashMap<IslandKey, Vec<u32>> = HashMap::default();
        for k in 0..req.items.len() {
            for &i in self.before[k].iter().rev().chain(&self.after[k]) {
                laid.entry(self.keys[i as usize]).or_default().push(i);
            }
        }
        let mut made: HashSet<IslandKey> = HashSet::default();
        let mut redirects = Vec::new();
        let mut grew = false;
        for (k, it) in req.items.iter().enumerate() {
            if cancel.cancelled() {
                return Err(LayoutError::Cancelled);
            }
            for (s, site) in it.sites.iter().enumerate() {
                if !is_branch(site.field) {
                    continue;
                }
                let pc = site_pc(self.at[k], site)?;
                let target = self.target(site.target)?;
                if req.arch == Arm64 && target & 3 != 0 {
                    return Err(LayoutError::Item { item: k as u32, what: "an unaligned branch target" });
                }
                if reaches(site.field, pc, target) {
                    continue;
                }
                let key = (site.target, it.group);
                if let Some(i) = laid.get(&key).and_then(|v| self.reaching(v, site.field, pc)) {
                    redirects.push(Redirect { item: k as u32, site: s as u32, island: i });
                    continue;
                }
                grew = true;
                // One new island per target and pass: the next pass sees whom it serves.
                if made.insert(key) {
                    self.add_island(k, site, pc, target, key)?;
                }
            }
        }
        Ok((!grew).then_some(redirects))
    }

    /// The island nearest `pc` on either side among `v` (one key's, in address order), if it reaches.
    fn reaching(&self, v: &[u32], field: RelocField, pc: u64) -> Option<u32> {
        let j = v.partition_point(|&i| self.island_at[i as usize] <= pc);
        [j.checked_sub(1), Some(j)].into_iter().flatten()
            .filter_map(|j| v.get(j).copied())
            .find(|&i| reaches(field, pc, self.island_at[i as usize]))
    }

    /// A new island for the branch at `pc` in item `k`, beside the item, with room for every later
    /// change of the padding between the two.
    fn add_island(&mut self, k: usize, site: &Site, pc: u64, target: u64, key: IslandKey) -> Result<(), LayoutError> {
        let it = &self.req.items[k];
        let (ahead_max, behind_max) = branch_reach(site.field);
        let id = u32::try_from(self.keys.len()).map_err(|_| LayoutError::Overflow)?;
        let end = add(self.at[k], it.len)?;
        let ahead = add(add(end - pc, ISLAND_ALIGN - 1)?, mul(ISLAND_SIZE, self.after[k].len() as u64)?)?;
        if ahead <= ahead_max {
            self.after[k].push(id);
        } else {
            let pool = mul(ISLAND_SIZE, self.before[k].len() as u64 + 1)?;
            let behind = add(add(add(pc - self.at[k], pool)?, it.lead)?, it.align.max(ISLAND_ALIGN))?;
            if behind > behind_max {
                return Err(LayoutError::IslandUnreachable { item: k as u32, off: site.off, pc, target });
            }
            self.before[k].push(id);
        }
        self.keys.push(key);
        self.island_at.push(0);
        Ok(())
    }

    fn check_data(&self, cancel: &dyn Cancel) -> Result<(), LayoutError> {
        for (k, it) in self.req.items.iter().enumerate() {
            if k % CANCEL_EVERY == 0 && cancel.cancelled() {
                return Err(LayoutError::Cancelled);
            }
            for site in it.sites.iter().filter(|s| !is_branch(s.field)) {
                let pc = site_pc(self.at[k], site)?;
                let target = self.target(site.target)?;
                if !reaches(site.field, pc, target) {
                    return Err(LayoutError::DataOutOfRange { item: k as u32, off: site.off, pc, target });
                }
            }
        }
        Ok(())
    }

    fn finish(self, mut redirects: Vec<Redirect>, passes: u32) -> Result<LinkPlan, LayoutError> {
        let mut order: Vec<u32> = (0..self.keys.len() as u32).collect();
        order.sort_unstable_by_key(|&i| self.island_at[i as usize]);
        let mut index = vec![0u32; order.len()];
        let mut islands = Vec::with_capacity(order.len());
        for (j, &i) in order.iter().enumerate() {
            index[i as usize] = j as u32;
            let (target, group) = self.keys[i as usize];
            islands.push(Island { at: self.island_at[i as usize], target: self.target(target)?, group });
        }
        for r in &mut redirects {
            r.island = index[r.island as usize];
        }
        let unit_islands = self.units.iter().map(|&u| islands.partition_point(|i| i.at < u) as u32).collect();
        Ok(LinkPlan {
            arch: self.req.arch,
            base: self.req.base,
            len: self.len,
            at: self.at,
            islands,
            redirects,
            runs: self.runs,
            passes,
            units: self.units,
            unit_islands,
        })
    }
}

impl LinkPlan {
    /// Up to `workers` disjoint ranges that cover the batch, cut at item boundaries with about the
    /// same bytes each. A worker owns its range's bytes alone: no state is shared while filling.
    pub fn fill_ranges(&self, workers: usize) -> Vec<FillRange> {
        let n = self.at.len();
        let workers = workers.clamp(1, n);
        let end = self.base + self.len;
        let mut out = Vec::with_capacity(workers);
        let mut lo = 0;
        for w in 1..=workers {
            let hi = if w == workers {
                n
            } else {
                let goal = self.base + (u128::from(self.len) * w as u128 / workers as u128) as u64;
                self.units.partition_point(|&u| u < goal).clamp(lo + 1, n - (workers - w))
            };
            let (start, stop) = (self.units[lo], if hi == n { end } else { self.units[hi] });
            let islands = self.unit_islands[lo]..if hi == n { self.islands.len() as u32 } else { self.unit_islands[hi] };
            out.push(FillRange { rx: start, len: stop - start, items: lo as u32..hi as u32, islands });
            lo = hi;
        }
        out
    }

    /// The relocations and locals that link item `item` at its final address for
    /// `pool_reloc::patch_reloc`: batch items bound to their placed addresses (a `Call` of an item
    /// becomes a `Sym` of it) and each redirected branch bound to its own island. `sites` are the
    /// item's sites as planned (`sites_of` of the same record).
    pub fn link_inputs(&self, item: u32, relocs: &[WireReloc], binds: &[Bind], sites: &[Site]) -> Result<(Vec<WireReloc>, Vec<Local>), LayoutError> {
        let (mut out, mut locals) = (Vec::new(), Vec::new());
        self.link_inputs_into(item, relocs, binds, sites, &mut out, &mut locals)?;
        Ok((out, locals))
    }

    pub(super) fn link_inputs_into(&self, item: u32, relocs: &[WireReloc], binds: &[Bind], sites: &[Site],
        out: &mut Vec<WireReloc>, locals: &mut Vec<Local>) -> Result<(), LayoutError> {
        let bad = |what| LayoutError::Item { item, what };
        out.clear();
        locals.clear();
        locals.reserve(binds.len());
        for &bind in binds {
            locals.push(match bind {
                Bind::Fixed(l) => l,
                Bind::Item(t) => self.at.get(t as usize).map(|&a| Local::Symbol(a)).ok_or(bad("a target item outside the batch"))?,
            });
        }
        out.extend_from_slice(relocs);
        for r in out.iter_mut() {
            if r.role == RelocRole::Call && matches!(binds.get(r.local as usize), Some(Bind::Item(_))) {
                r.role = RelocRole::Sym;
            }
        }
        let lo = self.redirects.partition_point(|d| d.item < item);
        for d in self.redirects[lo..].iter().take_while(|d| d.item == item) {
            let site = sites.get(d.site as usize).ok_or(bad("a redirect of a site the plan does not have"))?;
            let r = out.get_mut(site.reloc as usize).ok_or(bad("a site of a relocation the record does not have"))?;
            let local = u32::try_from(locals.len()).map_err(|_| LayoutError::Overflow)?;
            *r = WireReloc { role: RelocRole::Sym, local, addend: 0, ..*r };
            locals.push(Local::Symbol(self.islands[d.island as usize].at));
        }
        Ok(())
    }
}

/// The placement sites of one unlinked record (`pool_reloc::validate_relocs` accepted it): its
/// pc-relative fields with their targets, each named by its relocation's index. Also checks that
/// a batch item is bound only to a role that names code.
pub fn sites_of(
    arch: TargetArch, item: u32, relocs: &[WireReloc], binds: &[Bind], tls_slow: Option<u64>, resume: Option<u64>,
) -> Result<Vec<Site>, LayoutError> {
    let bad = |what| LayoutError::Item { item, what };
    let mut sites = Vec::new();
    let mut tls_base = false;
    for (j, r) in relocs.iter().enumerate() {
        let bind = match r.local {
            WireReloc::NO_LOCAL => None,
            l => Some(*binds.get(l as usize).ok_or(bad("a relocation of a local it does not bind"))?),
        };
        if matches!(bind, Some(Bind::Item(_))) && !matches!(r.role, RelocRole::Sym | RelocRole::Call) {
            return Err(bad("a batch item bound to a role that names no code"));
        }
        tls_base |= matches!(bind, Some(Bind::Fixed(Local::TlsBase)));
        if !placed_field(arch, r.field) {
            continue;
        }
        let abs = Target::Abs;
        let target = match (r.role, bind) {
            (RelocRole::Sym | RelocRole::Call, Some(Bind::Item(t))) => Target::Item { item: t, off: r.addend },
            (RelocRole::Sym, Some(Bind::Fixed(Local::Symbol(v)))) => abs(v.checked_add_signed(r.addend).ok_or(LayoutError::Overflow)?),
            (RelocRole::Slot, Some(Bind::Fixed(Local::Function { table, .. }))) => abs(table),
            (RelocRole::Body, Some(Bind::Fixed(Local::Function { body, .. }))) => abs(body),
            (RelocRole::Thunk, Some(Bind::Fixed(Local::Function { callable, .. }))) => abs(callable),
            (RelocRole::Call, Some(Bind::Fixed(Local::Function { thunk, .. }))) => abs(thunk),
            (RelocRole::TlsSlow, None) => abs(tls_slow.ok_or(bad("a TLS slow path the receiver does not have"))?),
            (RelocRole::Resume, None) => abs(resume.ok_or(bad("a resume point the receiver does not have"))?),
            _ => return Err(bad("a pc-relative field whose target is no address")),
        };
        let reloc = u32::try_from(j).map_err(|_| LayoutError::Overflow)?;
        sites.push(Site { off: r.off, field: r.field, target, reloc });
    }
    // Check before a branch island can replace the TlsSlow relocation.
    if tls_base && (!relocs.iter().any(|r| r.role == RelocRole::TlsKey) || !relocs.iter().any(|r| r.role == RelocRole::TlsSlow)) {
        return Err(bad("incomplete TLS block access"));
    }
    Ok(sites)
}

#[cfg(test)]
mod tests {
    use super::*;
    use relax_backend::rir::{branch_reaches, RelocKind};
    use relax_pool_wire::NeverCancel;
    use std::cell::Cell;

    const MIB: u64 = 1 << 20;
    const GIB: u64 = 1 << 30;

    /// Cancelled from its `n`th poll on.
    struct CancelAfter(Cell<u32>);

    impl Cancel for CancelAfter {
        fn cancelled(&self) -> bool {
            let n = self.0.get();
            self.0.set(n.saturating_sub(1));
            n == 0
        }
    }

    fn call(arch: TargetArch, off: u32, target: Target) -> Site {
        let field = if arch == Arm64 { RelocField::A64Branch26 } else { RelocField::X64Branch32 };
        Site { off, field, target, reloc: off }
    }

    fn item(len: u64, align: u64, sites: &[Site]) -> Item<'_> {
        Item { lead: 0, len, align, group: None, sites }
    }

    fn request<'a>(arch: TargetArch, base: u64, items: &'a [Item<'a>]) -> LayoutRequest<'a> {
        LayoutRequest { arch, base, end: base + addressing_window(arch), separate_groups: None, items }
    }

    fn plan(req: &LayoutRequest<'_>) -> LinkPlan {
        let p = plan_link(req, &NeverCancel).unwrap();
        verify(req, &p);
        p
    }

    /// An independent check of a plan: items and islands in order, aligned, disjoint and inside
    /// the batch, and every branch site reaching its target directly or through an island of its
    /// group that reaches from that very site (the backend's own reach test) and jumps to it.
    fn verify(req: &LayoutRequest<'_>, p: &LinkPlan) {
        let end = p.base + p.len;
        let mut spans: Vec<(u64, u64)> = req.items.iter().zip(&p.at).map(|(it, &at)| {
            assert_eq!(at % it.align, 0, "item aligned");
            (at - it.lead, at + it.len)
        }).collect();
        for i in &p.islands {
            assert_eq!(i.at % ISLAND_ALIGN, 0, "island aligned");
            spans.push((i.at, i.at + ISLAND_SIZE));
        }
        assert!(p.islands.windows(2).all(|w| w[0].at < w[1].at), "islands in address order");
        assert!(p.at.windows(2).all(|w| w[0] < w[1]), "items in request order");
        spans.sort_unstable();
        assert!(spans.first().unwrap().0 >= p.base && spans.last().unwrap().1 <= end, "inside the batch");
        assert!(spans.windows(2).all(|w| w[0].1 <= w[1].0), "no two pieces overlap");
        let mut redirects = p.redirects.iter().peekable();
        for (k, it) in req.items.iter().enumerate() {
            for (s, site) in it.sites.iter().enumerate() {
                if !is_branch(site.field) { continue; }
                let kind = if site.field == RelocField::A64Branch26 { RelocKind::A64Branch26 } else { RelocKind::X64Branch32 };
                let pc = p.at[k] + site.off as u64 + if kind == RelocKind::X64Branch32 { 4 } else { 0 };
                let target = match site.target {
                    Target::Abs(v) => v,
                    Target::Item { item, off } => p.at[item as usize].checked_add_signed(off).unwrap(),
                };
                let redirect = redirects.next_if(|d| (d.item, d.site) == (k as u32, s as u32));
                match redirect {
                    None => assert!(branch_reaches(kind, pc, target), "item {k} site {s} reaches {target:#x} from {pc:#x}"),
                    Some(d) => {
                        let island = p.islands[d.island as usize];
                        assert!(!branch_reaches(kind, pc, target), "only a far branch goes through an island");
                        assert!(branch_reaches(kind, pc, island.at), "item {k} site {s}: its island at {:#x} is in reach of {pc:#x}", island.at);
                        assert_eq!((island.target, island.group), (target, it.group), "the island jumps to the site's target in its group");
                    }
                }
            }
        }
        assert!(redirects.next().is_none(), "every redirect names a branch site");
    }

    fn island_of(p: &LinkPlan, item: u32, site: u32) -> Option<Island> {
        p.redirects.iter().find(|d| (d.item, d.site) == (item, site)).map(|d| p.islands[d.island as usize])
    }

    /// More than 128 MiB of arm64 code calling forward and back, inside and outside the batch:
    /// every caller has an island in its own reach, the first and the last caller of one far target
    /// never share an island neither reaches from both (one veneer per target would strand the
    /// first), and one island serves all callers it reaches from.
    #[test]
    fn arm64_islands_reach_every_caller_of_a_long_batch() {
        let base = 64 * GIB;
        let (fwd, back) = (Target::Abs(base + 3 * GIB + 0x40), Target::Abs(base - GIB));
        let to = |item| Target::Item { item, off: 0 };
        let a: Vec<Site> = (0..8).flat_map(|i| [call(Arm64, 8 * i, fwd), call(Arm64, 8 * i + 4, back)]).chain([call(Arm64, 64, to(4))]).collect();
        let b = [call(Arm64, 0, fwd), call(Arm64, 4, back), call(Arm64, 8, to(0)), call(Arm64, 12, to(4))];
        let c = [call(Arm64, 0, to(0)), call(Arm64, 4, fwd), call(Arm64, 8, back), call(Arm64, 12, to(2))];
        let d = [call(Arm64, 0, fwd), call(Arm64, 4, back), call(Arm64, 4092, fwd)];
        let items = [item(64 << 10, 16, &a), item(100 * MIB, 4, &[]), item(4096, 16, &b), item(100 * MIB, 4, &[]),
            item(4096, 64, &c), item(60 * MIB, 4, &[]), item(4096, 16, &d)];
        let req = request(Arm64, base, &items);
        let p = plan(&req);
        assert!(p.at[6] - p.at[0] > 256 * MIB, "a span past two branch reaches");
        let first = island_of(&p, 0, 0).unwrap();
        let last = island_of(&p, 6, 2).unwrap();
        let (first_pc, last_pc) = (p.at[0], p.at[6] + 4092);
        assert_ne!(first.at, last.at, "the first and the last caller of a far target need islands of their own");
        assert!(!branch_reaches(RelocKind::A64Branch26, last_pc, first.at), "the first caller's island is out of the last caller's reach");
        assert!(!branch_reaches(RelocKind::A64Branch26, first_pc, last.at), "and the last one's out of the first caller's");
        assert!(first.at < p.at[1], "beside its first caller");
        let shared: Vec<_> = (0..8).map(|i| island_of(&p, 0, 2 * i).unwrap()).collect();
        assert!(shared.iter().all(|i| *i == first), "one island serves every caller it reaches from");
        assert!(island_of(&p, 0, 16).is_some() && island_of(&p, 4, 0).is_some(), "internal calls past the reach go through islands, both ways");
        assert!(island_of(&p, 2, 2).is_none() && island_of(&p, 4, 3).is_none(), "calls in reach stay direct");
        let per_target = |t: u64| p.islands.iter().filter(|i| i.target == t).count();
        let Target::Abs(f) = fwd else { unreachable!() };
        assert!(per_target(f) >= 2 && per_target(f) <= 4, "a few islands per far target, not one per call");
        assert!(p.passes >= 2);
        // Deterministic, and the same at the bound's reservation size.
        let again = plan_link(&LayoutRequest { end: base + bound(Arm64, &items, None, &NeverCancel).unwrap(), ..req }, &NeverCancel).unwrap();
        assert_eq!((again.at, again.islands, again.redirects), (p.at.clone(), p.islands.clone(), p.redirects.clone()));
    }

    /// An island moves every later item. A branch that reached exactly at the edge of its range
    /// before the move is checked again and gets an island too: back to an outside target on both
    /// targets, and on arm64 forward to an item of the batch past another item's island.
    #[test]
    fn islands_rechecked_after_they_shift_later_code() {
        for arch in [Arm64, X64] {
            let base = if arch == Arm64 { 64 * GIB } else { 0x7f00_0000_0000 };
            // Item 0's far call needs an island, which moves item 1 by 16 bytes. Before the move
            // item 1 starts at base + 64, and its first site reaches back exactly to the edge.
            let s0 = [call(arch, if arch == Arm64 { 0 } else { 1 }, Target::Abs(base + 64 * GIB))];
            let (edge_pc, behind) = if arch == Arm64 { (base + 64 + 4, 1u64 << 27) } else { (base + 64 + 8, 1 << 31) };
            let back = call(arch, 4, Target::Abs(edge_pc - behind));
            if arch == X64 {
                let s1 = [back];
                let items = [item(64, 16, &s0), item(64, 16, &s1)];
                let p = plan(&request(arch, base, &items));
                assert_eq!(p.at[1], base + 64 + ISLAND_SIZE, "x64: item 0's island moved item 1");
                assert!(island_of(&p, 1, 0).is_some(), "x64: the edge branch back is redirected after the move");
                assert_eq!(p.passes, 3, "x64: found only by laying out again");
                continue;
            }
            // Item 1's last word reaches item 3 exactly at the edge before the moves. Item 2 calls
            // far too: its island (before it) moves item 3 away from item 1.
            let forward = call(arch, 60, Target::Item { item: 3, off: 0 });
            let s1 = [back, forward];
            let s2 = [call(arch, 0, Target::Abs(base + 65 * GIB))];
            let filler = (1 << 27) - 8;
            let items = [item(64, 16, &s0), item(64, 16, &s1), item(filler, 16, &s2), item(64, 4, &[])];
            let req = request(arch, base, &items);
            let unmoved = base + 64 + 60 + (1 << 27) - 4;
            let p = plan(&req);
            assert_eq!(p.at[1], base + 64 + ISLAND_SIZE, "arm64: item 0's island moved item 1");
            assert!(p.at[3] > unmoved + ISLAND_SIZE, "arm64: islands moved item 3 away from item 1");
            assert!(island_of(&p, 1, 0).is_some(), "arm64: the edge branch back is redirected after the move");
            assert!(island_of(&p, 1, 1).is_some(), "arm64: the edge branch forward is redirected after the move");
            assert!(island_of(&p, 2, 0).is_some_and(|i| i.at < p.at[2]), "arm64: a site at the start of a long item uses the pool before it");
            assert_eq!(p.passes, 3, "arm64: found only by laying out again");
        }
    }

    /// More than 2 GiB between x64 callers and their targets on both sides: one island per target
    /// serves every caller of a small batch, repeated calls included; a rel32 data field that far
    /// is refused, never given an island.
    #[test]
    fn x64_far_calls_share_islands_and_far_data_is_refused() {
        let base = 0x7f00_0000_0000u64;
        let (fwd, back) = (Target::Abs(base + 3 * GIB), Target::Abs(base - 3 * GIB));
        let sites: Vec<Site> = (0..16).map(|i| call(X64, 1 + 8 * i, if i % 2 == 0 { fwd } else { back })).collect();
        let items = [item(256, 1, &sites), item(4096, 16, &sites), item(32, 32, &sites[..2])];
        let p = plan(&request(X64, base, &items));
        assert_eq!(p.islands.len(), 2, "two far targets, two islands");
        assert_eq!(p.redirects.len(), 16 + 16 + 2, "every far call goes through them");
        assert!(p.islands.iter().all(|i| i.at < p.at[1]), "made beside the first caller, reused by the rest");

        let data = [Site { off: 3, field: RelocField::X64Rel32, target: fwd, reloc: 0 }];
        let near = [Site { off: 3, field: RelocField::X64Rel32, target: Target::Abs(base + GIB), reloc: 0 }];
        let refused = plan_link(&request(X64, base, &[item(16, 16, &data)]), &NeverCancel);
        assert_eq!(refused.unwrap_err(), LayoutError::DataOutOfRange { item: 0, off: 3, pc: base + 7, target: base + 3 * GIB });
        assert!(plan(&request(X64, base, &[item(16, 16, &near)])).islands.is_empty());
    }

    /// An ADRP whose page is past +-4 GiB is refused with its pc and target, while a branch to the
    /// same place gets an island; an ADRP within reach, outside or inside the batch, is placed.
    #[test]
    fn arm64_far_pages_are_refused_not_veneered() {
        let base = 64 * GIB;
        let far = base + 5 * GIB;
        let page = |off, target| Site { off, field: RelocField::A64Adrp, target, reloc: off };
        let refused = [page(8, Target::Abs(far))];
        let err = plan_link(&request(Arm64, base, &[item(16, 16, &refused)]), &NeverCancel).unwrap_err();
        assert_eq!(err, LayoutError::DataOutOfRange { item: 0, off: 8, pc: base + 8, target: far });
        let branch = [call(Arm64, 8, Target::Abs(far))];
        assert_eq!(plan(&request(Arm64, base, &[item(16, 16, &branch)])).islands.len(), 1);
        let near = [page(0, Target::Abs(base + 4 * GIB - 4096)), page(4, Target::Item { item: 1, off: 8 })];
        assert!(plan(&request(Arm64, base, &[item(16, 16, &near), item(16, 16, &[])])).islands.is_empty());
    }

    /// Bad sizes, alignments, windows and sites, and cancellation at any point, fail with their
    /// reason and leave nothing behind: the same request then plans as if nothing happened.
    #[test]
    fn checked_extents_alignments_and_cancellation() {
        let base = 64 * GIB;
        let s = [call(Arm64, 0, Target::Abs(base + 8 * GIB))];
        let ok = [item(64, 16, &s), item(4096, 4, &s)];
        let try_plan = |items: &[Item<'_>]| plan_link(&request(Arm64, base, items), &NeverCancel).err();
        assert_eq!(try_plan(&[]), Some(LayoutError::Empty));
        assert_eq!(try_plan(&[item(64, 0, &[])]), Some(LayoutError::Align { item: 0, align: 0 }));
        assert_eq!(try_plan(&[item(64, 16, &[]), item(64, 24, &[])]), Some(LayoutError::Align { item: 1, align: 24 }));
        assert_eq!(try_plan(&[item(64, 2, &[])]), Some(LayoutError::Align { item: 0, align: 2 }), "arm64 code is word aligned");
        assert_eq!(try_plan(&[item(0, 16, &[])]), Some(LayoutError::Item { item: 0, what: "it has no bytes" }));
        assert_eq!(try_plan(&[item(u64::MAX - 8, 16, &[])]), Some(LayoutError::Overflow));
        assert_eq!(try_plan(&[item(u64::MAX / 2, 16, &[]), item(u64::MAX / 2, 16, &[])]), Some(LayoutError::Overflow));
        assert!(try_plan(&[item(4 * GIB, 16, &[])]).is_none(), "exactly the window");
        assert_eq!(try_plan(&[item(4 * GIB + 16, 16, &[])]), Some(LayoutError::RelayoutRequired { need: 4 * GIB + 16, room: 4 * GIB }));
        let x64_on_arm = [Site { off: 0, field: RelocField::X64Branch32, target: Target::Abs(0), reloc: 0 }];
        let outside = [call(Arm64, 64, Target::Abs(0))];
        let unaligned = [call(Arm64, 2, Target::Abs(0))];
        let no_item = [call(Arm64, 0, Target::Item { item: 9, off: 0 })];
        let no_word = [call(Arm64, 0, Target::Abs(base + 2))];
        let wraps = [call(Arm64, 0, Target::Item { item: 0, off: i64::MIN })];
        for (sites, what) in [(&x64_on_arm[..], "a field that is not pc-relative on this target"), (&outside, "a field outside the item"),
            (&unaligned, "an unaligned instruction"), (&no_item, "a target item outside the batch"), (&no_word, "an unaligned branch target")]
        {
            assert_eq!(try_plan(&[item(64, 16, sites)]), Some(LayoutError::Item { item: 0, what }));
        }
        assert_eq!(try_plan(&[item(64, 16, &wraps)]), Some(LayoutError::Overflow));
        let mut window = request(Arm64, base, &ok);
        window.end = base + 4 * GIB + 1;
        assert_eq!(plan_link(&window, &NeverCancel).err(), Some(LayoutError::Window), "wider than the ADRP window");
        window.end = base;
        assert_eq!(plan_link(&window, &NeverCancel).err(), Some(LayoutError::Window));
        window.end = base + 4096;
        assert!(matches!(plan_link(&window, &NeverCancel), Err(LayoutError::RelayoutRequired { room: 4096, .. })), "exhausted, not truncated");
        let x64 = request(X64, 0x7f00_0000_0000, &[]);
        assert_eq!(plan_link(&LayoutRequest { end: x64.base + 2 * GIB + 1, items: &[item(16, 1, &[])], ..x64 }, &NeverCancel).err(), Some(LayoutError::Window));
        let paged = LayoutRequest { separate_groups: Some(12288), ..request(Arm64, base, &ok) };
        assert_eq!(plan_link(&paged, &NeverCancel).err(), Some(LayoutError::Align { item: u32::MAX, align: 12288 }));
        assert_eq!(bound(Arm64, &[item(u64::MAX - 16, 16, &[])], None, &NeverCancel).err(), Some(LayoutError::Overflow));
        // A site in the middle of an item longer than twice the reach has no island position.
        let middle = [call(Arm64, (150 * MIB) as u32, Target::Abs(base + 8 * GIB))];
        assert!(matches!(try_plan(&[item(300 * MIB, 16, &middle)]), Some(LayoutError::IslandUnreachable { item: 0, .. })));
        // Its first word still has the pool before the item, its last the pool after it.
        let edges = [call(Arm64, 0, Target::Abs(base + 8 * GIB)), call(Arm64, (300 * MIB - 4) as u32, Target::Abs(base - 8 * GIB))];
        let long = [item(300 * MIB, 16, &edges)];
        let p = plan(&request(Arm64, base, &long));
        assert!(p.islands[0].at < p.at[0] && p.islands[1].at > p.at[0], "one before, one after");

        let req = request(Arm64, base, &ok);
        let clean = plan(&req);
        for n in 0..12 {
            match plan_link(&req, &CancelAfter(Cell::new(n))) {
                Err(LayoutError::Cancelled) => {}
                Ok(p) => assert_eq!((p.at, p.islands), (clean.at.clone(), clean.islands.clone()), "a late cancel changes nothing"),
                Err(e) => panic!("{e}"),
            }
        }
        assert_eq!(plan_link(&req, &CancelAfter(Cell::new(0))).err(), Some(LayoutError::Cancelled));
        assert_eq!(bound(Arm64, &ok, None, &CancelAfter(Cell::new(0))).err(), Some(LayoutError::Cancelled));
        let again = plan(&req);
        assert_eq!((again.at, again.islands, again.redirects), (clean.at, clean.islands, clean.redirects));
    }

    /// Each run of a revocable group gets pages of its own with its islands inside them, and a
    /// group's branch never uses another group's island, even to the same target: revoking one
    /// group never takes a neighbour's code or islands with it.
    #[test]
    fn revocable_groups_own_their_pages_and_islands() {
        let base = 64 * GIB;
        let page = 16384;
        let far = Target::Abs(base + 8 * GIB);
        let s = [call(Arm64, 0, far), call(Arm64, 4, far)];
        let grouped = |group, len| Item { lead: 0, len, align: 16, group, sites: &s };
        let items = [grouped(Some(1), 100), grouped(Some(1), 5000), grouped(Some(2), 64), grouped(None, 64), grouped(Some(2), 20000)];
        let req = LayoutRequest { separate_groups: Some(page), ..request(Arm64, base + 64, &items) };
        let p = plan(&req);
        let groups: Vec<_> = p.runs.iter().map(|r| r.group).collect();
        assert_eq!(groups, [Some(1), Some(2), None, Some(2)]);
        for r in &p.runs {
            assert!(r.start % page == 0 && r.end % page == 0 && r.start < r.end, "a run on whole pages: {r:?}");
            for (k, it) in items.iter().enumerate().filter(|(_, it)| it.group == r.group) {
                if p.at[k] >= r.start && p.at[k] < r.end { assert!(p.at[k] + it.len <= r.end); }
            }
            for i in p.islands.iter().filter(|i| i.at >= r.start && i.at < r.end) {
                assert_eq!(i.group, r.group, "only the run's own islands on its pages");
            }
        }
        assert!(p.runs.windows(2).all(|w| w[0].end <= w[1].start), "no page holds two runs");
        assert_eq!(p.islands.iter().map(|i| i.group).collect::<Vec<_>>(), [Some(1), Some(2), None], "one island per group for the same target");
        assert_eq!(island_of(&p, 4, 0), island_of(&p, 2, 0), "a group's later run may use its own earlier island: they are revoked together");
        let ungrouped = plan(&request(Arm64, base, &items.map(|it| Item { group: None, ..it })));
        assert_eq!(ungrouped.islands.len(), 1, "without separation all calls share one island");
        assert!(bound(Arm64, &items, Some(page), &NeverCancel).unwrap() >= p.len);
    }

    /// Fill ranges are disjoint, cover the batch exactly, hold each item and island once, and keep
    /// every island in the range of the item beside it.
    #[test]
    fn fill_ranges_cover_the_batch_disjointly() {
        let base = 64 * GIB;
        let far = Target::Abs(base + 8 * GIB);
        let s = [call(Arm64, 0, far)];
        let items: Vec<Item<'_>> = (0..9).map(|i| Item { lead: 8 * (i % 2), len: 1000 + 3000 * i, align: 64, group: Some(i as u32 % 2), sites: &s }).collect();
        let plans = [4096, 16384].map(|page| {
            let req = LayoutRequest { separate_groups: Some(page), ..request(Arm64, base + 8, &items) };
            let p = plan(&req);
            assert!(p.runs.iter().all(|r| r.start % page == 0 && r.end % page == 0));
            p
        });
        for (p, workers) in plans.iter().flat_map(|p| [0, 1, 2, 4, 9, 64].map(|n| (p, n))) {
            let ranges = p.fill_ranges(workers);
            assert_eq!(ranges.len(), workers.clamp(1, items.len()));
            assert_eq!(ranges[0].rx, p.base);
            assert_eq!(ranges.last().map(|r| (r.rx + r.len, r.items.end, r.islands.end)), Some((p.base + p.len, 9, p.islands.len() as u32)));
            for w in ranges.windows(2) {
                assert_eq!((w[0].rx + w[0].len, w[0].items.end, w[0].islands.end), (w[1].rx, w[1].items.start, w[1].islands.start));
            }
            for r in &ranges {
                assert!(!r.items.is_empty());
                for k in r.items.clone() { assert!(p.at[k as usize] - items[k as usize].lead >= r.rx && p.at[k as usize] + items[k as usize].len <= r.rx + r.len); }
                for i in r.islands.clone() { let at = p.islands[i as usize].at; assert!(at >= r.rx && at + ISLAND_SIZE <= r.rx + r.len); }
            }
        }
    }

    fn words(w: &[u32]) -> Vec<u8> {
        w.iter().flat_map(|x| x.to_le_bytes()).collect()
    }

    /// The bridge to the relocation oracle: a record's relocations become sites, the plan rebinds
    /// batch items and far branches, and `patch_reloc` then links the item at its final address:
    /// the far call lands on its island, which jumps to the target, the internal call and page pair
    /// on the other item. Out-of-batch roles map to their receiver's address.
    #[test]
    fn records_link_through_their_islands() {
        use crate::cache::pool_reloc::{patch_reloc, validate_relocs, Receiver};
        let base = 64 * GIB;
        let far = base + 8 * GIB;
        let r = |off, field, role, local, addend| WireReloc { off, field, role, local, addend };
        let code = words(&[0x9400_0000, 0x1400_0000, 0x9000_0000, 0x9100_0000, 0x9400_0000, 0x9400_0000]);
        let relocs = [
            r(0, RelocField::A64Branch26, RelocRole::Sym, 0, 16),
            r(4, RelocField::A64Branch26, RelocRole::TlsSlow, WireReloc::NO_LOCAL, 0),
            r(8, RelocField::A64Adrp, RelocRole::Sym, 1, 8),
            r(12, RelocField::A64AddLo12, RelocRole::Sym, 1, 8),
            r(16, RelocField::A64Branch26, RelocRole::Call, 1, 0),
            r(20, RelocField::A64Branch26, RelocRole::Call, 2, 0),
        ];
        let thunk = base - 64;
        let binds = [Bind::Fixed(Local::Symbol(far - 16)), Bind::Item(1), Bind::Fixed(Local::Function { table: 0, body: 0, callable: 0, thunk })];
        validate_relocs(Arm64, &code, &relocs, binds.len() as u64).unwrap();
        let sites = sites_of(Arm64, 0, &relocs, &binds, Some(far + 64), None).unwrap();
        assert_eq!(sites.iter().map(|s| (s.reloc, s.target)).collect::<Vec<_>>(), [(0, Target::Abs(far)), (1, Target::Abs(far + 64)),
            (2, Target::Item { item: 1, off: 8 }), (4, Target::Item { item: 1, off: 0 }), (5, Target::Abs(thunk))]);
        let items = [item(code.len() as u64, 16, &sites), item(64, 16, &[])];
        let p = plan(&request(Arm64, base, &items));
        assert_eq!(p.islands.len(), 2);
        let (wire, locals) = p.link_inputs(0, &relocs, &binds, &sites).unwrap();
        let (mut out, mut scratch) = (Vec::new(), Vec::new());
        assert!(p.link_inputs_into(0, &relocs, &binds, &[], &mut out, &mut scratch).is_err());
        p.link_inputs_into(1, &[], &[], &[], &mut out, &mut scratch).unwrap();
        assert!(out.is_empty() && scratch.is_empty());
        p.link_inputs_into(0, &relocs, &binds, &sites, &mut out, &mut scratch).unwrap();
        assert_eq!(out, wire);
        assert_eq!(scratch.len(), locals.len());
        let mut linked = code.clone();
        patch_reloc(Arm64, &mut linked, p.at[0], &wire, &Receiver { locals: &locals, tls_slow: Some(far + 64), ..Receiver::default() }).unwrap();
        let mut again = code.clone();
        patch_reloc(Arm64, &mut again, p.at[0], &out, &Receiver { locals: &scratch, tls_slow: Some(far + 64), ..Receiver::default() }).unwrap();
        assert_eq!(again, linked);
        let word = |off: usize| u32::from_le_bytes(linked[off..off + 4].try_into().unwrap());
        let dest = |off: usize| (p.at[0] + off as u64).wrapping_add_signed(((word(off) as i32) << 6 >> 6) as i64 * 4);
        let island = |off: usize| p.islands.iter().find(|i| i.at == dest(off)).map(|i| i.target);
        assert_eq!((island(0), island(4)), (Some(far), Some(far + 64)), "far branches land on islands that jump to their targets");
        assert_eq!((dest(16), dest(20)), (p.at[1], thunk), "the near ones branch directly");
        let page_of = |w: u32| ((((w >> 5) & 0x7ffff) << 2 | (w >> 29) & 3) as i32) << 11 >> 11;
        assert_eq!((p.at[0] + 8) as i64 / 4096 + page_of(word(8)) as i64, (p.at[1] + 8) as i64 / 4096);
        assert_eq!((word(12) >> 10) & 0xfff, ((p.at[1] + 8) & 0xfff) as u32);
        for (i, island) in p.islands.iter().enumerate() {
            let bytes = island_code(Arm64, island.target);
            assert_eq!((bytes.len() as u64, &bytes[8..]), (ISLAND_SIZE, &island.target.to_le_bytes()[..]), "island {i}");
        }
        assert_eq!(island_code(X64, far).len() as u64, ISLAND_SIZE);
        // The A1.9 immutable island links to the same bytes.
        #[cfg(any(target_arch = "aarch64", feature = "cross-backends"))]
        {
            let (mut glue, fix) = relax_backend::arm64::immutable_veneer(relax_backend::rir::Reloc::Sym(relax_backend::rir::Sym { id: 0, off: 0 }));
            relax_backend::rir::link(&mut glue, base, &fix, &|_: relax_backend::rir::Reloc| far).unwrap();
            assert_eq!(glue, island_code(Arm64, far));
        }

        let bad = |relocs: &[WireReloc], binds: &[Bind]| sites_of(Arm64, 3, relocs, binds, None, None).unwrap_err();
        assert_eq!(bad(&[r(0, RelocField::Pool64, RelocRole::Slot, 0, 0)], &[Bind::Item(1)]),
            LayoutError::Item { item: 3, what: "a batch item bound to a role that names no code" });
        assert_eq!(bad(&[r(0, RelocField::Pool64, RelocRole::Sym, 0, 0)], &[Bind::Fixed(Local::TlsBase)]),
            LayoutError::Item { item: 3, what: "incomplete TLS block access" });
        assert_eq!(bad(&relocs[1..2], &[]), LayoutError::Item { item: 3, what: "a TLS slow path the receiver does not have" });
        assert_eq!(bad(&relocs[..1], &[]), LayoutError::Item { item: 3, what: "a relocation of a local it does not bind" });
        assert_eq!(bad(&[r(0, RelocField::A64Branch26, RelocRole::Sym, 0, 0)], &[Bind::Fixed(Local::Domain(8))]),
            LayoutError::Item { item: 3, what: "a pc-relative field whose target is no address" });
        assert_eq!(bad(&[r(0, RelocField::A64Branch26, RelocRole::Sym, 0, -8)], &[Bind::Fixed(Local::Symbol(4))]), LayoutError::Overflow);
    }
}
