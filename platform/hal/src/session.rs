//! Sessions and their object tables.
//!
//! A session is one `hal_open`. Every table entry is keyed by (session, index) and carries the
//! generation Cx chose; an id whose generation does not match is *stale*: counted in
//! [`Stats::stale_ids`] and ignored, never a panic. Session 0 is the host. Objects it owns that
//! may be handed to an app (the adoptable window) are *lent* by an attach command
//! (`WindowCreate{adopt}`): the host entry records `lent_to`, the app's table gets an alias entry
//! (`owner_session` 0). Closing the session, or the window, returns a lent object to the host and
//! never frees it; everything the session owns itself is freed.
//!
//! Sessions form a tree (domains, HAL.md 5c / 5d): a session with a parent has *embedded* windows,
//! each a render target in its own table that is lent to the parent as an alias texture (a
//! [`LENT_BASE`] index). Closing, killing or relaunching a session frees exactly its entries, drops
//! the aliases (a parent packet naming one is skipped and counted) and tells the parent.

use crate::board::{session_state, LiveCounts, Published, SessionView, WindowView};
use crate::buffers::{pack_strs, unpack_forward, DomainInfo, EventQueue};
use crate::codec::ArenaSink;
use crate::ledger::{Kind, Ledger, LedgerEntry};
use crate::table::DENSE_MAX;
use crate::types::*;
use crate::FastMap;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// Session 0: the host.
pub const HOST: u32 = 0;

/// A windowless parent. Child windows render to private textures and never
/// acquire the desktop's display or device input.
#[cfg(not(relax))]
pub struct HiddenSession<'a> {
    hal: &'a crate::Hal,
    id: u32,
}

#[cfg(not(relax))]
impl<'a> HiddenSession<'a> {
    pub fn new(hal: &'a crate::Hal) -> Self {
        let id = hal.with_world(|world| world.open_session(0, HOST, false, 1.0));
        Self { hal, id }
    }

    pub fn id(&self) -> u32 { self.id }
}

#[cfg(not(relax))]
impl Drop for HiddenSession<'_> {
    fn drop(&mut self) { self.hal.close(self.id); }
}

/// Who asked for a lent window's next display beat (`WindowObj::beat_asked`).
pub const BEAT_HOST: u8 = 1;
pub const BEAT_BORROWER: u8 = 2;

/// A table slot.
#[derive(Debug)]
pub struct Entry<T> {
    pub gen: u32,
    /// the session that created and frees it (0 = the host)
    pub owner_session: u32,
    /// the session an object of the host is lent to (0 = not lent)
    pub lent_to: u32,
    pub val: T,
}

#[derive(Debug)]
struct Slot<T> {
    live: Option<Entry<T>>,
    /// Last destroyed generation. Zero is a valid generation.
    retired: Option<u32>,
}

impl<T> Default for Slot<T> {
    fn default() -> Self {
        Self { live: None, retired: None }
    }
}

impl<T> Slot<T> {
    fn can_insert(&self, gen: u32) -> bool {
        !self.retired.is_some_and(|g| gen <= g) && !self.live.as_ref().is_some_and(|e| gen < e.gen)
    }
}

/// Objects of one kind in one session, indexed by handle.
#[derive(Debug)]
pub struct Table<T> {
    dense: Vec<Slot<T>>,
    overflow: FastMap<u32, Slot<T>>,
    len: usize,
    #[cfg(debug_assertions)]
    session: Option<u32>,
}

impl<T> Default for Table<T> {
    fn default() -> Self {
        Self {
            dense: Vec::new(),
            overflow: FastMap::default(),
            len: 0,
            #[cfg(debug_assertions)]
            session: None,
        }
    }
}

/// Why an operation on an id did not happen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Miss {
    /// no live object under the id's slot, or an older generation
    Stale,
}

impl<T> Table<T> {
    #[inline]
    fn check_session(&self, _session: u32) {
        #[cfg(debug_assertions)]
        debug_assert!(self.session.is_none_or(|s| s == _session));
    }

    #[inline]
    fn slot(&self, index: u32) -> Option<&Slot<T>> {
        if index < DENSE_MAX {
            self.dense.get(index as usize)
        } else {
            self.overflow.get(&index)
        }
    }

    #[inline]
    fn slot_mut(&mut self, index: u32) -> Option<&mut Slot<T>> {
        if index < DENSE_MAX {
            self.dense.get_mut(index as usize)
        } else {
            self.overflow.get_mut(&index)
        }
    }

    pub(crate) fn can_insert(&self, session: u32, id: Id) -> bool {
        self.check_session(session);
        self.slot(id.index).is_none_or(|slot| slot.can_insert(id.gen))
    }

    /// Replaces a live entry of the same or an older generation and returns its value.
    /// A create must be newer than the slot's last destroyed generation.
    pub fn insert(&mut self, session: u32, id: Id, owner_session: u32, val: T) -> Result<Option<T>, Miss> {
        self.check_session(session);
        let slot = if id.index < DENSE_MAX {
            let i = id.index as usize;
            if i >= self.dense.len() {
                self.dense.resize_with(i + 1, Slot::default);
            }
            &mut self.dense[i]
        } else {
            self.overflow.entry(id.index).or_default()
        };
        if !slot.can_insert(id.gen) {
            return Err(Miss::Stale);
        }
        let old = slot.live.replace(Entry { gen: id.gen, owner_session, lent_to: 0, val });
        if old.is_none() {
            self.len += 1;
        }
        #[cfg(debug_assertions)]
        {
            self.session = Some(session);
        }
        Ok(old.map(|e| e.val))
    }

    #[inline]
    pub fn get(&self, session: u32, id: Id) -> Result<&Entry<T>, Miss> {
        self.check_session(session);
        self.slot(id.index)
            .and_then(|slot| slot.live.as_ref())
            .filter(|e| e.gen == id.gen)
            .ok_or(Miss::Stale)
    }

    #[inline]
    pub fn get_mut(&mut self, session: u32, id: Id) -> Result<&mut Entry<T>, Miss> {
        self.check_session(session);
        self.slot_mut(id.index)
            .and_then(|slot| slot.live.as_mut())
            .filter(|e| e.gen == id.gen)
            .ok_or(Miss::Stale)
    }

    pub fn remove(&mut self, session: u32, id: Id) -> Result<Entry<T>, Miss> {
        self.check_session(session);
        let slot = self.slot_mut(id.index).ok_or(Miss::Stale)?;
        let entry = slot.live.take_if(|e| e.gen == id.gen).ok_or(Miss::Stale)?;
        slot.retired = Some(id.gen);
        self.len -= 1;
        Ok(entry)
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Whether any live entry of the session matches.
    pub fn any_of(&self, session: u32, f: impl Fn(&T) -> bool) -> bool {
        self.iter_of(session).any(|(_, e)| f(&e.val))
    }

    /// Live ids in ascending index order.
    pub fn keys_of(&self, session: u32) -> Vec<Id> {
        let mut ids = Vec::with_capacity(self.len);
        ids.extend(self.iter_of(session).map(|(id, _)| id));
        ids.sort_unstable_by_key(|id| id.index);
        ids
    }

    /// Unordered, allocation-free form of `keys_of` for scanning a session's entries.
    pub fn iter_of(&self, session: u32) -> impl Iterator<Item = (Id, &Entry<T>)> + '_ {
        self.check_session(session);
        self.dense.iter().enumerate().map(|(i, slot)| (i as u32, slot))
            .chain(self.overflow.iter().map(|(&index, slot)| (index, slot)))
            .filter_map(|(index, slot)| slot.live.as_ref().map(|e| (Id::new(index, e.gen), e)))
    }

    /// Frees everything of the session; returns the entries (aliases included) for the caller to
    /// give lent objects back.
    pub fn take_session(&mut self, session: u32) -> Vec<(Id, Entry<T>)> {
        self.check_session(session);
        let table = std::mem::take(self);
        let mut entries = Vec::with_capacity(table.len);
        entries.extend(table.dense.into_iter().enumerate().map(|(i, slot)| (i as u32, slot))
            .chain(table.overflow)
            .filter_map(|(index, slot)| slot.live.map(|e| (Id::new(index, e.gen), e))));
        entries.sort_unstable_by_key(|(id, _)| id.index);
        entries
    }
}

#[cfg(test)]
#[test]
fn table_generation_retirement_dense_and_lent() {
    let mut table = Table::default();
    let sid = 5;
    assert!(table.take_session(sid).is_empty());
    for index in [42, LENT_BASE + 7] {
        for gen in [0, 1] {
            let id = Id::new(index, gen);
            assert_eq!(table.get(sid, id).err(), Some(Miss::Stale));
            assert_eq!(table.insert(sid, id, sid, gen), Ok(None));
            assert_eq!(table.remove(sid, id).unwrap().val, gen);
            assert!(!table.can_insert(sid, id));
            assert_eq!(table.insert(sid, id, sid, gen), Err(Miss::Stale));
        }
        let two = Id::new(index, 2);
        let three = Id::new(index, 3);
        assert_eq!(table.insert(sid, two, sid, 20), Ok(None));
        assert_eq!(table.get(sid, Id::new(index, 1)).err(), Some(Miss::Stale));
        assert_eq!(table.insert(sid, three, sid, 30), Ok(Some(20)));
        assert_eq!(table.get(sid, two).err(), Some(Miss::Stale));
        assert_eq!(table.remove(sid, two).err(), Some(Miss::Stale));
        assert_eq!(table.insert(sid, three, sid, 31), Ok(Some(30)));
        assert_eq!(table.get(sid, three).unwrap().val, 31);
    }
    assert_eq!((table.dense.len(), table.overflow.len(), table.len()), (43, 1, 2));
    let ids = [Id::new(42, 3), Id::new(LENT_BASE + 7, 3)];
    assert_eq!(table.keys_of(sid), ids);
    assert_eq!(table.take_session(sid).into_iter().map(|(id, _)| id).collect::<Vec<_>>(), ids);
    assert!(table.is_empty());
    assert_eq!(table.insert(sid + 1, Id::new(42, 0), sid + 1, 0), Ok(None));
}

// ------------------------------------------------------------------ objects

#[derive(Clone, Debug)]
pub struct TextureObj {
    pub format: u32,
    pub w: u32,
    pub h: u32,
    pub depth: u32,
    pub mips: u32,
    pub usage: u16,
    pub bytes: u64,
    pub imported: bool,
    /// texture updates received (bytes), headless keeps no pixels
    pub uploaded: u64,
    /// set on the parent's alias of a child's embedded window
    pub lent: Option<LentRef>,
}

impl TextureObj {
    pub fn is_volume(&self) -> bool { self.usage & usage::VOLUME != 0 }

    /// The width and height of level `mip`.
    pub fn mip_size(&self, mip: u32) -> [u32; 2] {
        [self.w.checked_shr(mip).unwrap_or(0).max(1), self.h.checked_shr(mip).unwrap_or(0).max(1)]
    }

    /// The slices of level `mip`: a volume's z slices shrink with the level, layers don't.
    pub fn mip_slices(&self, mip: u32) -> u32 {
        if self.is_volume() { self.depth.checked_shr(mip).unwrap_or(0).max(1) } else { self.depth.max(1) }
    }

    /// The levels below 0 can be generated from it: a mip chain of filterable colour.
    pub fn can_generate_mips(&self) -> bool {
        self.mips > 1 && !format::is_depth(self.format) && !format::is_block(self.format) && !format::is_integer(self.format)
    }

    /// A pass into level 0 rebuilds the other levels, unless the texture keeps them
    /// ([`usage::NO_AUTO_MIPS`]).
    pub fn auto_mips(&self) -> bool {
        self.can_generate_mips() && self.usage & usage::NO_AUTO_MIPS == 0
    }

    /// Six square colour layers are a cube, unless the texture was created as an array
    /// ([`usage::ARRAY`]); every other layered texture is a 2D array.
    pub fn is_cube(&self) -> bool {
        self.depth == 6 && self.w == self.h && !format::is_depth(self.format) && self.usage & (usage::ARRAY | usage::VOLUME) == 0
    }
}

/// What an alias texture of the parent stands for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LentRef {
    pub child: u32,
    /// the render target in the child's table
    pub tex: Id,
    /// the child's window it is the surface of
    pub window: Id,
}

/// How the backend wants the render targets of children's embedded windows made
/// ([`crate::backend::Backend::embedded_surfaces`], [`World::surfaces`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SurfaceSpec {
    /// Render targets per window, 1 to [`EMBEDDED_SLOTS_MAX`]. One: the parent samples the
    /// target the child draws into. Two or three: a ring, each frame drawn into a slot the parent
    /// does not sample, which it samples from that frame's completion on. Either way a target
    /// that leaves the window (a resize's old size, a closed window) is named by
    /// [`World::take_retired_surfaces`] once nothing samples it, for the backend to free.
    pub slots: u32,
    /// The targets' [`format`]: the colour layout the backend composes fastest.
    pub format: u32,
}

impl Default for SurfaceSpec {
    fn default() -> Self {
        SurfaceSpec { slots: 1, format: format::RGBA8 }
    }
}

/// The most render targets an embedded window's ring holds ([`SurfaceSpec::slots`]).
pub const EMBEDDED_SLOTS_MAX: usize = 3;

/// Table indices an embedded window's render targets take in its session's table: the ring's
/// and a front of an older size the parent still samples.
const SURFACE_INDICES: u32 = EMBEDDED_SLOTS_MAX as u32 + 1;

/// The table index of render target `k` of embedded window `win`: counted down from the top of
/// the lent range (below [`Id::NONE`]'s index), while [`World::alloc_lent`] counts up from its
/// bottom. The same table holds the session's lent aliases (the font atlases), and an insert
/// replaces a live entry of its generation: a render target there would take an alias's place,
/// and the session would sample its own window, then nothing, where its glyphs are.
fn surface_index(win: Id, k: u32) -> Option<u32> {
    win.index.checked_mul(SURFACE_INDICES).and_then(|i| i.checked_add(k)).and_then(|i| (Id::NONE.index - 1).checked_sub(i)).filter(|&i| i >= LENT_BASE)
}

/// The render targets behind an embedded window: the one the child draws into, and the one its
/// parent samples through `alias`. A resize keeps the parent sampling the old size until the
/// child's first frame at the new size completed, so the parent never shows an empty window.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Embedded {
    /// The render target the child's next frame draws into, in the child's texture table.
    pub tex: Id,
    /// In the parent's texture table: stands for `front`, for as long as the window lives.
    pub alias: Id,
    /// Generation of `tex`.
    pub version: u32,
    pub dpi: f32,
    /// First frame submitted into `tex` since it became the target.
    pub(crate) first_frame: Option<u64>,
    /// frames the child rendered into it, and the id of the last
    pub frames: u64,
    pub last_frame: u64,
    /// The render target the parent samples: the newest whose frame completed, of the old
    /// size while a resize waits for its first frame; NONE until a frame completed.
    pub front: Id,
    /// The ring at the window's size: each slot's render target (NONE: not made yet) and the
    /// newest frame drawing into it that has not completed (0: none).
    pub(crate) ring: [(Id, u64); EMBEDDED_SLOTS_MAX],
}

impl Embedded {
    /// The render target the parent samples now.
    pub fn shown(&self) -> Id {
        if self.front.is_none() { self.tex } else { self.front }
    }

    /// Frame `frame` of the child completed: every slot's frames up to it are done, and the slot
    /// of the newest of them becomes the front. Returns (the new front, the old one).
    ///
    /// While nothing at the ring's size shows yet, a slot that newer frames draw into again
    /// becomes the front too: with one slot, a child that always has a frame queued would
    /// otherwise leave the parent at the old size for as long as it draws.
    fn complete(&mut self, frame: u64) -> Option<(Id, Id)> {
        let done = self.ring.iter().filter(|(t, f)| !t.is_none() && *f != 0 && *f <= frame).max_by_key(|(_, f)| *f).map(|(t, _)| *t);
        let newest = done.or_else(|| {
            let shows = !self.front.is_none() && self.ring.iter().any(|(t, _)| *t == self.front);
            (!shows && self.first_frame.is_some_and(|first| first <= frame)).then_some(self.tex)
        })?;
        for slot in self.ring.iter_mut().filter(|(_, f)| *f != 0 && *f <= frame) {
            slot.1 = 0;
        }
        Some((newest, std::mem::replace(&mut self.front, newest)))
    }
}

#[derive(Clone, Debug)]
pub struct BufferObj {
    pub kind: u16,
    pub size: u64,
    /// what the device holds for it (the ledger's number)
    pub bytes: u64,
    pub evictable: bool,
    pub uploaded: u64,
}

#[derive(Clone, Debug)]
pub struct PipelineObj {
    pub dialect: u32,
    pub desc: PipelineDesc,
    /// Failure shared by all layout probes, including probes made after creation.
    pub(crate) unsupported: Option<&'static str>,
    /// The `PipelineCreate` blob as received (header, code, bindings, vertex layout): frame
    /// capture replays exactly this code.
    pub blob: std::sync::Arc<[u8]>,
}

/// An opaque host panel, or a window layer. Its pixels and the application's pixels have
/// separate lifetimes; an idle or parked application need not redraw to show or dismiss it.
#[derive(Clone, Debug)]
pub struct WindowOverlay {
    pub rect: [f32; 4],
    pub frame: Option<u64>,
    /// the window layer's texture (NONE: an opaque panel)
    pub layer: Id,
    /// a window layer that takes the window's input from the borrower (a panel always does)
    pub input: bool,
    /// The executor composes this panel or window layer as the window's badge layer
    /// (`Gpu::overlays` / `Gpu::layers` false: the backend composes neither itself): while it is
    /// up the borrower's frames render into the window's retained image and never reach the
    /// window; only session 0's frames of the window present.
    pub composed: bool,
    /// A composed window layer: its texture has not taken the borrower's newest frame yet (a new
    /// frame, or one still with the window system); `Gpu::layer_copy` before session 0's next
    /// frame of the window.
    pub fresh: bool,
}

impl WindowObj {
    /// Whether session 0 gets the input of this lent window: the borrower has not presented yet,
    /// or a panel or a layer that takes input is over it.
    fn host_has_input(&self) -> bool {
        !self.borrower_presented || self.overlay.as_ref().is_some_and(|o| o.layer.is_none() || o.input)
    }
}

/// What an adoptable host window's rect is to the app that adopts it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HostGeom {
    /// Nobody chose it (the host's default rect): the app's first window takes the size it
    /// asks for, and the place when it names one.
    #[default]
    Open,
    /// The person's, remembered from an earlier run: kept, unless the app names a place.
    Remembered,
    /// A launch size or a device's own window: kept whatever the app asks.
    Fixed,
}

/// The rect an adopted window is moved to, or `None` when the host's rect stands.
/// `asked` is the app's create rect; a NaN position means it named no place, and a place
/// needs a size too.
pub fn adopted_geom(host: [f32; 4], hold: HostGeom, asked: [f32; 4]) -> Option<[f32; 4]> {
    let [x, y, width, height] = asked;
    let sized = width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0;
    if hold == HostGeom::Fixed || !sized {
        return None;
    }
    if x.is_finite() && y.is_finite() {
        return (asked != host).then_some(asked);
    }
    (hold == HostGeom::Open && (width, height) != (host[2], host[3]))
        .then_some([host[0], host[1], width, height])
}

#[derive(Clone, Debug, Default)]
pub struct WindowObj {
    pub kind: u32,
    pub parent: Id,
    pub geom: [f32; 4],
    /// The host's scale for HOSTED windows; other windows use their OS scale.
    pub hosted_dpi: f32,
    /// Last window-system scale; session defaults cannot describe windows on different displays.
    pub dpi: Option<f32>,
    /// The newest completed window frame. A dropped or offscreen pass
    /// advances the session serial without replacing the displayed image.
    pub presented_frame: Arc<AtomicU64>,
    /// The refresh its window system last said (`Display`), 0 while none did: embedded windows
    /// of child sessions shown in it are paced at it (`World::embedded_frame_ns`).
    pub refresh_hz: f32,
    pub state: u32,
    pub title: StrId,
    pub own_chrome: bool,
    /// An embedded window's keep-on-top request (`WindowTopmost`): the parent keeps it above
    /// its other windows. Kept so every announcement of the window repeats it.
    pub topmost: bool,
    /// a host window an app may take over (session 0 only)
    pub adoptable: bool,
    /// How the host chose this window's rect, for use at adoption.
    pub host_geom: HostGeom,
    /// An alias entry of an app: the complete host window id it stands for.
    pub alias_of: Option<Id>,
    /// a window of a child domain: no OS window, a render target lent to the parent
    pub embedded: Option<Embedded>,
    /// Completed presentations of this physical window, across loans and relaunches.
    pub presentations: u64,
    /// Lending transfers drawing when the borrower submits its first complete frame,
    /// and input when that frame reaches the window.
    pub borrower_frame: bool,
    pub borrower_presented: bool,
    pub overlay: Option<WindowOverlay>,
    /// Last submitted base layer (session, window alias, frame), independent of
    /// presentation counters and the overlay's own frame serial.
    pub base_frame: Option<(u32, Id, u64)>,
    /// Session 0's window: the caption the app drawing it reports (`WindowCaption`).
    pub app_caption: Option<AppCaption>,
    /// Session 0's window: the title the app drawing it gave its window (`WindowTitle` on the
    /// lent window), which `makepad run`'s load screen titles its caption with.
    pub app_title: Option<String>,
    /// Session 0's window: its badge that sees the pointer hover (`window_style::BADGE_HOVER`)
    /// and the badge's rect (window points), and whether the pointer is over it.
    pub badge_hover: Option<(Id, [f32; 4])>,
    pub badge_hovered: bool,
    /// That badge takes a press (`window_style::BADGE_PRESS`).
    pub badge_press: bool,
    /// Session 0's window: the pointer buttons held down on it now (`MouseDown` and `MouseUp`
    /// bits, as they reach the window): a press while another one is down began elsewhere (a
    /// drag across the badge, a second button), never the badge's.
    pub buttons_down: u32,
    /// Session 0's window: its badge layer (`target::BADGES`), drawn over every frame it presents.
    pub badges: Option<std::sync::Arc<KeptFrame>>,
    /// Session 0's window: the backend has its layer on (`Gpu::badge_layer`) for its badges or a
    /// composed panel (`exec::sync_layer` keeps the two in step).
    pub layer_on: bool,
    /// Session 0's lent window: whose `FrameRequest` asked for its next display beat
    /// (`BEAT_HOST`, `BEAT_BORROWER`). The backend has one request per window, made by the
    /// borrower's alias; the beat's `FrameReady` goes to each side that asked
    /// (`World::window_event`), so session 0 draws its layer on the display's beats as the app
    /// draws its frames.
    pub beat_asked: u8,
    /// Session 0's lent window: the beats handed out so far.
    pub beats: u64,
    /// The beat the borrower has and has not drawn a frame with yet.
    pub borrower_beat: Option<u64>,
    /// Session 0's badge frame that rides the borrower's frame (its serial, and the beat the
    /// first of the frames it replaced began to wait at): kept, not presented; the borrower's
    /// next frame shows it, or session 0's next `FrameRequest` two beats on presents it alone.
    pub ride: Option<(u64, u64)>,
    /// Session 0's lent window: the beat its last badge frame showed on (with the borrower's
    /// frame, or presented alone). The next one, drawn on that beat, is the next beat's: it
    /// rides the borrower's next frame (`World::badge_rides`).
    pub shown_beat: Option<u64>,
}

/// A frame kept past its batch (session 0's badge layer): its packet with its own passes and
/// draws (ranges from 0), the batch's arena, and the packet's uniform stream.
#[derive(Debug, Default)]
pub struct KeptFrame {
    frame: FramePacket,
    passes: Vec<Pass>,
    draws: Vec<Draw>,
    layers: Vec<Layer>,
    arena: Vec<u8>,
    uniforms: Vec<u8>,
}

impl KeptFrame {
    /// A copy of packet `packet` of `view`; `None` when its ranges are out of bounds.
    ///
    /// Call only inside the `hal_submit` that received `view` (its slices are still alive).
    pub fn keep(view: &crate::buffers::CmdView, packet: u32) -> Option<Self> {
        let p = *view.frames.get(packet as usize)?;
        let within = |r: Range, len: usize| {
            let a = r.off as usize;
            a.checked_add(r.len as usize).filter(|e| *e <= len).map(|e| a..e)
        };
        let passes = view.passes.get(within(p.passes, view.passes.len())?)?;
        let draws_at = within(p.draws, view.draws.len())?;
        let uniforms = crate::backend::exec::packet_uniforms(view, &p)?.to_vec();
        let mut kept = KeptFrame { arena: view.arena.to_vec(), uniforms, ..Default::default() };
        for pass in passes {
            let r = within(pass.draws, view.draws.len())?;
            if r.start < draws_at.start || r.end > draws_at.end { return None; }
            let mut pass = *pass;
            pass.draws = Range { off: (r.start - draws_at.start) as u32, len: r.len() as u32 };
            kept.passes.push(pass);
        }
        kept.draws.extend_from_slice(&view.draws[draws_at]);
        for layer in view.layers.get(within(p.layers, view.layers.len())?)? {
            let mut layer = *layer;
            if layer.kind == Layer::DRAWS {
                let r = within(layer.draws, view.draws.len())?;
                if r.start < p.draws.off as usize || r.end > p.draws.off as usize + p.draws.len as usize { return None; }
                layer.draws.off -= p.draws.off;
            }
            kept.layers.push(layer);
        }
        kept.frame = FramePacket {
            uniforms: Range { off: 0, len: p.uniforms.len },
            passes: Range { off: 0, len: kept.passes.len() as u32 },
            draws: Range { off: 0, len: kept.draws.len() as u32 },
            layers: Range { off: 0, len: kept.layers.len() as u32 },
            ..p
        };
        Some(kept)
    }

    /// The frame as a batch of one packet (packet 0).
    pub fn view(&self) -> crate::buffers::CmdView<'_> {
        crate::buffers::CmdView { session: HOST, cmds: &[], arena: &self.arena, uniforms: &self.uniforms, frames: std::slice::from_ref(&self.frame), passes: &self.passes, draws: &self.draws, layers: &self.layers }
    }

    /// Whether the frame draws anything (none: the layer ends).
    pub fn draws(&self) -> bool {
        !self.draws.is_empty()
    }
}

/// The room at the right of an app's caption that the host's caption badge (`makepad run`'s
/// JIT ring) takes: just left of window buttons at the caption's right, else at the window's
/// right edge (window points). An app's caption controls keep out of it (`Cx::caption_badge_room`).
pub const CAPTION_BADGE_ROOM: f32 = 32.0;

/// The caption an app draws in its window (`WindowCaption`), in window points.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AppCaption {
    /// the strip that drags the window: its top and height (zero: none)
    pub top: f32,
    pub height: f32,
    /// the window buttons in it (zero: none)
    pub buttons: [f32; 4],
    pub dark: bool,
}

impl WindowObj {
    pub fn is_hosted(&self) -> bool {
        self.kind & 0xff == window_kind::HOSTED
    }
}

#[derive(Clone, Copy, Debug)]
pub struct TimerObj {
    pub interval_ns: u64,
    pub repeat: bool,
    pub due_ns: u64,
}

/// Counters of work the HAL handled or refused for this session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// an id whose slot is empty, freed or of another generation
    pub stale_ids: u64,
    /// arguments out of range (zero size, rect outside the texture, unknown format, ..)
    pub bad_args: u64,
    pub unknown_cmds: u64,
    /// a CmdBuf whose slices could not be read
    pub bad_bufs: u64,
    /// draws skipped because their pipeline was not live
    pub skipped_draws: u64,
    /// passes larger than an attachment, drawn into the attachments' common area
    /// (`exec::clamped_pass`; a pass is sized as its target, so any is a caller's bug)
    pub clamped_passes: u64,
    pub frames: u64,
    /// frames whose GPU work failed on its own (the device stood): finished, never presented,
    /// and drawn again on the next beat
    pub failed_frames: u64,
    /// frames of this session that reached one of its windows, and the newest
    pub window_frames: u64,
    pub last_window_frame: u64,
    /// a control command from a session that may not use it, or about a session that is not its
    /// child (rejected)
    pub denied: u64,
    /// keyboard / IME / cursor / clipboard requests of an embedded session while it had the focus
    pub input_applied: u64,
    /// the same while another child (or none) had it: counted and dropped
    pub input_dropped: u64,
    /// events a parent forwarded into this session
    pub forwarded: u64,
    /// draws skipped because they sampled an alias whose child window is gone
    pub stale_lent_draws: u64,
    /// frames answered with a GPU time, and the sum / longest of them (ns)
    pub gpu_frames: u64,
    pub gpu_ns_total: u64,
    pub gpu_ns_max: u64,
    /// input events a frame answered, the sum / longest time from such an event to the start of
    /// the frame's build (ns), and the newest one's time
    pub input_frames: u64,
    pub input_ns_total: u64,
    pub input_ns_max: u64,
    pub last_input_ns: u64,
    pub passes: u64,
    pub draws: u64,
    /// instance rows the draws drew: each draw's count, or the rows its ranges select
    pub instance_rows: u64,
    /// buffer and texture upload bytes handed to the backend
    pub upload_bytes: u64,
    /// commands the HAL received from this session
    pub commands: u64,
    /// buffer updates handed to the backend (`BufferUpdate`, `BufferUpdateParts`) and the writes
    /// in them: a frame builder sends one update per instance slab a frame writes
    pub buffer_updates: u64,
    pub buffer_parts: u64,
    /// Upload arenas taken from the pool or newly allocated (Vulkan).
    pub arenas_taken: u64,
    /// Buffer copy commands recorded for staged slab writes (Vulkan).
    pub copy_cmds: u64,
    /// Regions in the buffer copy commands recorded for staged slab writes (Vulkan).
    pub copy_regions: u64,
    /// Barriers recorded after staged slab copies (Vulkan).
    pub upload_barriers: u64,
    /// Batches handed to the submit worker (Vulkan) or command buffers committed (Metal); D3D11
    /// and GL report zero.
    pub submissions: u64,
    /// Driver calls that wrote the bytes of buffer updates: `glBufferSubData` (GL; an orphaning
    /// `glBufferData` writes none), `Map` and `UpdateSubresource` (D3D11), and
    /// `vkFlushMappedMemoryRanges` on non-coherent memory (Vulkan). Metal writes mapped memory and
    /// makes none.
    pub driver_uploads: u64,
    /// Packed uniform stream bytes per executed packet, including alignment padding.
    pub uniform_bytes: u64,
    /// CPU time spent handling frames in the backend, in ns
    pub exec_ns: u64,
    /// CPU time the backend spent applying this session's buffer and texture uploads, in ns.
    /// GL includes time on its render thread.
    pub upload_ns: u64,
    /// buffers the backend created for this session (a steady frame creates none)
    pub buffer_creates: u64,
    /// bytes of APPEND updates copied through an upload arena for this session
    pub staged_bytes: u64,
    /// upload arenas created for this session's work, including those made ahead
    pub arena_creates: u64,
    /// time Cx spent building frame packets, in ns
    pub build_ns: u64,
    /// time the app spent walking draws, counted once per beat, in ns
    pub walk_ns: u64,
    /// pipeline and resource binding calls issued for draws
    pub binds: u64,
    /// descriptor set writes issued for draws
    pub set_writes: u64,
    /// the longest CPU time Cx spent building one frame (`FrameMeta` build start to end), ns
    pub max_frame_ns: u64,
    /// upload arenas (uniforms, texture upload staging) the backend had to
    /// allocate for this session's frames and uploads; steady frames reuse theirs and add none
    pub arena_allocs: u64,
    /// command buffer slots made for this session's frames, uploads and readbacks (Vulkan).
    /// Recurring batches reuse their slots once their fences have signalled.
    pub batch_slots_made: u64,
    /// framebuffers the backend made for this session's passes; a pass drawn again into the same
    /// attachments at the same size reuses its framebuffer, so steady frames add none (Vulkan)
    pub framebuffers_made: u64,
    /// media commands a backend without media received
    pub media_unsupported: u64,
    /// WindowOverlay requests a backend could not draw
    pub overlay_unsupported: u64,
    /// pipelines that took the compiled states of an identical one of the app's session before
    /// (a restart in place) instead of compiling
    pub pipelines_taken: u64,
}

impl Stats {
    /// Counts a frame packet that answers the input event of `input_ns` and began its build at
    /// `build_ns`, both on the HAL's clock: its latency, or None when the packet names no event
    /// or one already counted (a beat's packets share it).
    pub fn note_input_frame(&mut self, input_ns: u64, build_ns: u64) -> Option<u64> {
        if input_ns <= self.last_input_ns {
            return None;
        }
        self.last_input_ns = input_ns;
        let ns = build_ns.checked_sub(input_ns)?;
        self.input_frames += 1;
        self.input_ns_total += ns;
        self.input_ns_max = self.input_ns_max.max(ns);
        Some(ns)
    }
}

/// The newest durations of a window, for its percentiles. Fixed storage: its owner alone writes.
#[derive(Clone, Copy)]
pub struct RecentTimes {
    us: [u32; Self::CAP],
    seen: usize,
}

impl Default for RecentTimes {
    fn default() -> Self { Self { us: [0; Self::CAP], seen: 0 } }
}

impl RecentTimes {
    /// Two seconds of frames at 120 Hz.
    const CAP: usize = 256;

    pub fn push(&mut self, ns: u64) {
        self.us[self.seen % Self::CAP] = (ns / 1000).min(u64::from(u32::MAX)) as u32;
        self.seen += 1;
    }

    /// Nearest rank, in nanoseconds. None when nothing was measured.
    pub fn percentile_ns(&self, p: usize) -> Option<u64> {
        let mut us = self.us;
        let us = &mut us[..self.seen.min(Self::CAP)];
        us.sort_unstable();
        Some(u64::from(*us.get((us.len() * p).div_ceil(100).checked_sub(1)?)?) * 1000)
    }
}

/// The tick embedded windows are paced at while no window system said its parent's refresh
/// (60 Hz): they have no display link of their own, their pixels reach the screen through the
/// parent's frames (`World::embedded_frame_ns`).
pub const EMBEDDED_FRAME_NS: u64 = 16_666_667;

/// Submitted compute work, retained until its GPU completion (not merely
/// until command encoding finishes). Indirect dimensions remain GPU-owned;
/// their argument buffer and offset identify the unresolved dispatch exactly.
#[derive(Clone, Copy, Debug)]
pub struct InFlightDispatch {
    pub frame: u64,
    pub kernel: StrId,
    pub groups: [u32; 3],
    pub indirect_buffer: Id,
    pub indirect_offset: u64,
}

/// A session's published events ([`Session::published`]), held.
pub struct Session {
    pub id: u32,
    pub app_key: u64,
    /// the scale a window of this session starts at, until the window system gives the window
    /// its own (each window keeps its own: `WindowObj::dpi`, read by [`Session::window_dpi`]);
    /// set when the session opens or adopts a window, never by one window's geometry (a headset's
    /// XR window at scale 1 beside a retina window at 2)
    pub dpi: f32,
    pub strings: FastMap<StrId, String>,
    pub textures: Table<TextureObj>,
    pub buffers: Table<BufferObj>,
    pub pipelines: Table<PipelineObj>,
    pub windows: Table<WindowObj>,
    pub timers: FastMap<u32, TimerObj>,
    pub ledger: Ledger,
    pub events: EventQueue,
    /// events the HAL published for the session's pump to take while another session's call
    /// holds the HAL ([`World::publish_all`]); the pump delivers them before [`Session::events`]
    pub(crate) published: std::sync::Arc<Published>,
    pub stats: Stats,
    /// start of the last draw walk counted for this session
    pub(crate) last_walk_start_ns: u64,
    /// the frame id of the newest frame submitted / finished
    pub frame: u64,
    pub last_frame_done: u64,
    pub compute_in_flight: std::collections::VecDeque<InFlightDispatch>,
    /// Automation injects one discarded compute packet through the normal completion path.
    pub drop_next_compute: bool,
    /// dropped frames `(wait_for_submitted_serial, target, frame, now)` held until the
    /// preceding submitted frame on this session completes so `FrameDone` stays in order
    pub dropped_frames: Vec<(u64, Id, u64, u64)>,
    /// Headless inspection: the last frame's layer records. Occluder ranges address
    /// `last_frame_occluders`; draw ranges retain the submitted packet's indices.
    pub last_frame_layers: Vec<Layer>,
    pub last_frame_occluders: Vec<[f32; 4]>,
    /// embedded windows (lent to the parent, no OS window: no display link of their own) that
    /// asked for a frame, and when the next one is due: `Hal::pump` paces them at display rate
    pub embedded_frames: Vec<Id>,
    pub embedded_due_ns: u64,
    pub(crate) font_frames: std::sync::Arc<crate::font::FrameProgress>,
    pub quit: bool,
    /// pipelines a backend is still compiling (the app paints again when they are ready)
    pub pipelines_pending: u32,
    /// the targets of passes already reported larger than an attachment (logged once each)
    pub clamped_pass_targets: Vec<Id>,
    /// texture ids whose backend create was refused (logged once each until a later create succeeds)
    pub refused_textures: Vec<Id>,
    pub clipboard: String,
    /// the audio entry changes its running batch began ([`crate::Hal::submit`] finishes them)
    pub(crate) entry_changes: Vec<crate::media::EntryChange>,
    /// (req, bytes) of `QueryReply` commands, taken by automation
    pub replies: Vec<(u32, Vec<u8>)>,
    /// (ns, text) of `TraceMark` commands
    pub marks: Vec<(u64, String)>,
    pub budgets: Vec<(u32, u64)>,
    /// the domain that started this session (0 = none)
    pub parent: u32,
    /// may use the domain control commands (set by the host at creation, never by a command)
    pub privileged: bool,
    /// secondary offscreen GPU session (cannot create/adopt windows or cancel app quit)
    pub auxiliary: bool,
    /// holds the keyboard / IME / cursor / clipboard of its parent's window
    pub focused: bool,
    /// the app has opened it (a domain session exists from its `DomainStart` on)
    pub attached: bool,
    /// closing: no further commands, the close is queued
    pub closing: bool,
    /// the GPU device the session's objects live on (`DeviceLost` / `DeviceReset` name it)
    pub device_generation: u32,
}

impl Session {
    /// The scale of this session's window `id`: its own, or the session's starting one.
    pub fn window_dpi(&self, id: Id) -> f32 {
        self.windows.get(self.id, id).ok().and_then(|w| w.val.dpi).unwrap_or(self.dpi)
    }

    fn new(id: u32, app_key: u64) -> Session {
        Session {
            id,
            app_key,
            parent: 0,
            privileged: false,
            auxiliary: false,
            focused: false,
            dpi: 1.0,
            attached: true,
            closing: false,
            strings: FastMap::default(),
            textures: Table::default(),
            buffers: Table::default(),
            pipelines: Table::default(),
            windows: Table::default(),
            timers: FastMap::default(),
            ledger: Ledger::default(),
            events: {
                let mut events = EventQueue::new();
                let consumers = crate::a11y::consumers();
                if consumers != 0 { events.a11y_state(1, consumers); }
                events
            },
            published: Default::default(),
            stats: Stats::default(),
            last_walk_start_ns: 0,
            frame: 0,
            last_frame_done: 0,
            compute_in_flight: Default::default(),
            drop_next_compute: false,
            dropped_frames: Vec::new(),
            last_frame_layers: Vec::new(),
            last_frame_occluders: Vec::new(),
            embedded_frames: Vec::new(),
            embedded_due_ns: 0,
            font_frames: Default::default(),
            quit: false,
            pipelines_pending: 0,
            clamped_pass_targets: Vec::new(),
            refused_textures: Vec::new(),
            clipboard: String::new(),
            entry_changes: Vec::new(),
            replies: Vec::new(),
            marks: Vec::new(),
            budgets: Vec::new(),
            device_generation: 1,
        }
    }

    pub fn string(&self, id: StrId) -> Option<&str> {
        (id != 0).then(|| self.strings.get(&id).map(|s| s.as_str())).flatten()
    }

    /// Counts a stale id.
    pub fn stale(&mut self) {
        self.stats.stale_ids += 1;
    }

    pub fn bad(&mut self) {
        self.stats.bad_args += 1;
    }
}

/// The clock: real raw-monotonic time, or a manual time automation sets.
#[derive(Clone, Copy, Debug, Default)]
pub struct Clock {
    pub manual: Option<u64>,
}

impl Clock {
    pub fn now(&self) -> u64 {
        self.manual.unwrap_or_else(clock_ns)
    }
}

/// All sessions.
pub struct World {
    sessions: FastMap<u32, Session>,
    #[cfg(any(makepad_os, test))]
    pub(crate) game_host: Option<Box<crate::game_host::GameHost>>,
    next_host_window: u32,
    pub clock: Clock,
    /// the domains (sessions started by `DomainStart`); after its end one stays for its parent to
    /// launch again (`forget_ended_domains`)
    domains: BTreeMap<u32, DomainRec>,
    /// sessions the HAL ended (killed, crashed, parent closed, relaunched app key reused) whose
    /// app has not been told yet: its next pump delivers one quit request
    ended: Vec<(u32, Arc<LiveCounts>)>,
    /// the sessions as the board shows them
    viewed: Arc<[SessionView]>,
    next_lent: u32,
    /// the font service (made at its first command), and the call its workers wake the pumps with
    pub fonts: Option<Box<crate::font::FontService>>,
    pub font_notify: Option<crate::doorbell::Doorbell>,
    /// the largest texture dimension the device takes (`HalInfo::max_texture`), 0 before a backend opens
    pub max_texture: u32,
    next_key: u64,
    /// sessions whose queue got an event from another session's command: the caller wakes them
    notified: Vec<u32>,
    /// who hears of a session's window frames besides itself (its parent for an embedded window,
    /// the host for a window lent by the host): a completion thread wakes them with the owner,
    /// so the news is drained at once and not at the owner's next pump
    pub listeners: crate::doorbell::Listeners,
    /// sessions to close, children before their parent
    close_queue: Vec<(u32, CloseAs)>,
    /// calls to the registered `DomainHost`, made after the command batch (no lock held)
    host_calls: Vec<HostCall>,
    /// the audio entry changes a closing session's backend began ([`crate::Hal::settle`])
    pub(crate) entry_changes: Vec<crate::media::EntryChange>,
    /// record every executed frame in [`World::exec_log`] (tests assert the order from it)
    pub trace_exec: bool,
    pub exec_log: Vec<ExecRecord>,
    /// the current GPU device, from 1; a device reset makes the next
    pub device_generation: u32,
    /// how the backend wants embedded windows' render targets made (set when it is made)
    pub surfaces: SurfaceSpec,
    /// ring slots of embedded windows that left their ring: (session, texture), for the backend
    /// to free (`take_retired_surfaces`)
    retired_surfaces: Vec<(u32, Id)>,
}

/// How a session ends.
#[derive(Clone, Debug)]
pub enum CloseAs {
    /// the app ended its own session with `Quit`: it knows
    Quit,
    Exit(String),
    Crash(String),
    /// frees it and makes it again under the same id for the host to fill
    Relaunch,
}

/// How many ended domains a parent can still launch again. A desktop that runs for months starts
/// more apps than anyone goes back to.
const ENDED_DOMAINS: usize = 64;

/// A domain: what `DomainStart` asked for and where it stands.
#[derive(Clone, Debug)]
pub struct DomainRec {
    pub parent: u32,
    pub req: u32,
    pub app: String,
    pub args: String,
    /// the key the app opens its session with (the proof that the parent asked for it)
    pub app_key: u64,
    pub state: u32,
    pub phase: u32,
    pub pct: f32,
    pub msg: String,
}

/// What the registered host is asked to do for a domain.
#[derive(Clone, Debug)]
pub struct DomainLaunch {
    pub domain: u32,
    pub parent: u32,
    pub req: u32,
    pub app: String,
    /// NUL-terminated argv entries (empty string means no arguments).
    pub args: String,
    /// the app's `hal_open` must carry `parent` and this key
    pub app_key: u64,
}

#[derive(Clone, Debug)]
pub enum HostCall {
    Start(DomainLaunch),
    Relaunch(DomainLaunch),
    Stop { domain: u32, mode: u32 },
}

/// One executed frame (tracing on): which dependencies on other sessions' surfaces it had.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecRecord {
    pub seq: u64,
    pub session: u32,
    pub frame: u64,
    pub target: Id,
    /// (child session, child window, the child frame the sampled surface held)
    pub deps: Vec<(u32, Id, u64)>,
    /// Window composition in back-to-front order. Empty for texture/pick frames.
    pub layers: Vec<(u32, Id, u64)>,
    /// What reached the window with this frame, back to front: the frame itself, or the panel or
    /// badge layer it is composed with. Empty: nothing reached it (a texture or pick frame, or a
    /// borrower's frame under a composed panel, which only renders into the retained image).
    pub shown: Vec<(u32, Id, u64)>,
}

#[relax_api::relax_api(loader = "the HAL's session table: JIT code opens a session with `makepad_hal::hal_open`")]
impl World {
    pub fn new() -> World {
        let mut sessions = FastMap::default();
        sessions.insert(HOST, Session::new(HOST, 0));
        World {
            sessions,
            #[cfg(any(makepad_os, test))]
            game_host: None,
            next_host_window: 0,
            clock: Clock::default(),
            domains: BTreeMap::new(),
            ended: Vec::new(),
            viewed: Arc::new([]),
            next_lent: 0,
            fonts: None,
            font_notify: None,
            max_texture: 0,
            next_key: 1,
            notified: Vec::new(),
            listeners: Default::default(),
            close_queue: Vec::new(),
            host_calls: Vec::new(),
            entry_changes: Vec::new(),
            trace_exec: false,
            exec_log: Vec::new(),
            device_generation: 1,
            surfaces: SurfaceSpec::default(),
            retired_surfaces: Vec::new(),
        }
    }

    pub fn now(&self) -> u64 {
        self.clock.now()
    }

    /// The font service, made on first use.
    pub fn font_service(&mut self) -> &mut crate::font::FontService {
        let notify = self.font_notify.clone();
        self.fonts.get_or_insert_with(|| Box::new(crate::font::FontService::new(notify)))
    }

    /// A shell's `Lifecycle` event on its way to a session: going to the background lets the
    /// font service give back the memory a grown atlas took, and not take more until it's back.
    pub(crate) fn note_lifecycle(&mut self, kind: u32) {
        let Some(fonts) = self.fonts.as_mut() else { return };
        match kind {
            crate::types::lifecycle::BACKGROUND => fonts.app_backgrounded(),
            crate::types::lifecycle::FOREGROUND => fonts.app_foregrounded(),
            _ => {}
        }
    }

    /// A fresh id of the HAL's own (lent) range: what a session samples a host-owned texture by.
    pub fn alloc_lent(&mut self) -> Id {
        let id = Id::new(LENT_BASE + self.next_lent, 1);
        self.next_lent += 1;
        id
    }

    pub fn session(&self, id: u32) -> Option<&Session> {
        self.sessions.get(&id)
    }

    pub fn session_mut(&mut self, id: u32) -> Option<&mut Session> {
        self.sessions.get_mut(&id)
    }

    #[cfg(any(makepad_os, test))]
    pub(crate) fn game_session(&mut self, id: u32) -> Option<(&mut crate::game_host::GameHost, &mut Session)> {
        Some((self.game_host.as_deref_mut()?, self.sessions.get_mut(&id)?))
    }

    pub fn session_ids(&self) -> Vec<u32> {
        let mut v: Vec<u32> = self.sessions.keys().copied().collect();
        v.sort();
        v
    }

    /// The open app session with this non-zero key, if any (a relaunch closes it first).
    pub fn session_with_key(&self, app_key: u64) -> Option<u32> {
        if app_key == 0 {
            return None;
        }
        self.sessions.values().find(|s| s.id != HOST && s.parent == 0 && s.app_key == app_key).map(|s| s.id)
    }

    /// Opens a session and returns its id.
    pub fn open(&mut self, app_key: u64) -> u32 {
        // Mirrors and action completions are process-wide, including for independent HALs.
        // Reusing an id in another World lets its teardown erase a live session's requests.
        static NEXT_SESSION: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
        let id = NEXT_SESSION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        assert!(id != HOST, "session id space exhausted");
        let mut s = Session::new(id, app_key);
        s.device_generation = self.device_generation;
        self.sessions.insert(id, s);
        id
    }

    /// Opens a session under `parent` (0 = none). `privileged` is the host's capability, never a
    /// command's.
    pub fn open_session(&mut self, app_key: u64, parent: u32, privileged: bool, dpi: f32) -> u32 {
        let id = self.open(app_key);
        if let Some(s) = self.sessions.get_mut(&id) {
            s.parent = parent;
            s.privileged = privileged;
            s.dpi = dpi;
        }
        id
    }

    /// Closes a session now: frees all it owns, returns every lent object to the host, closes
    /// its children first. The host cannot be closed. Returns whether there was a session. (The
    /// HAL itself schedules closes so the backend can free its side first, see
    /// [`World::schedule_close`].)
    pub fn close(&mut self, id: u32) -> bool {
        if id == HOST || !self.sessions.contains_key(&id) {
            return false;
        }
        self.schedule_close(id, CloseAs::Exit(String::new()));
        while let Some((id, how)) = self.pop_close() {
            self.finish_close(id, how);
        }
        true
    }

    /// Marks `id` closing (it takes no more commands) and queues it after its children, which
    /// are closed with it (the host is asked to stop their apps).
    pub fn schedule_close(&mut self, id: u32, how: CloseAs) {
        if id == HOST {
            return;
        }
        let Some(s) = self.sessions.get_mut(&id) else { return };
        if s.closing {
            return;
        }
        s.closing = true;
        let mut children: Vec<u32> = self.sessions.values().filter(|c| c.parent == id).map(|c| c.id).collect();
        children.sort();
        for c in children {
            if self.domains.contains_key(&c) {
                self.host_calls.push(HostCall::Stop { domain: c, mode: domain_stop::KILL });
            }
            self.schedule_close(c, CloseAs::Exit("parent closed".into()));
        }
        self.close_queue.push((id, how));
    }

    pub fn pop_close(&mut self) -> Option<(u32, CloseAs)> {
        if self.close_queue.is_empty() {
            None
        } else {
            Some(self.close_queue.remove(0))
        }
    }

    /// Frees the session (its backend side is already freed): windows go (aliases back to the
    /// host, embedded ones away from the parent, which hears `ChildWindowClosed`), and a domain's
    /// record takes the end state and tells its parent. `Relaunch` makes the session again, empty,
    /// under the same id.
    #[relax_api::relax_api(loader = "the HAL ends a session: JIT code ends its own with `Cx::hal_close_session` (a `Quit` command)")]
    pub fn finish_close(&mut self, id: u32, how: CloseAs) -> bool {
        let Some(mut s) = self.sessions.remove(&id) else { return false };
        #[cfg(any(makepad_os, test))]
        if let Some(game) = self.game_host.as_mut() {
            game.session_closed(id);
        }
        crate::a11y::close_session(id);
        crate::gpu_prof::session_closed(id);
        self.listeners.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        // its fonts and its interest in glyphs end; the glyphs stay in the host's atlas
        if let Some(fonts) = self.fonts.as_mut() {
            fonts.session_closed(id, s.font_frames.clone());
        }
        let (parent, dpi, key) = (s.parent, s.dpi, s.app_key);
        let mut gone = Vec::new();
        for (wid, e) in s.windows.take_session(id) {
            if let Some(host) = e.val.alias_of {
                self.unlend(host);
            }
            if let Some(em) = e.val.embedded {
                if let Some(p) = self.sessions.get_mut(&parent) {
                    let _ = p.textures.remove(parent, em.alias);
                }
                gone.push(wid);
            }
        }
        for wid in gone {
            self.to_session(parent, |q| q.child_window_closed(wid, id));
        }
        // textures, buffers, pipelines, timers, ledger, queued events go with `s`
        s.timers.clear();
        if let Some(rec) = self.domains.get_mut(&id) {
            match &how {
                CloseAs::Exit(msg) => {
                    rec.state = domain_state::EXITED;
                    rec.msg = msg.clone();
                }
                CloseAs::Quit => {
                    rec.state = domain_state::EXITED;
                    rec.msg = "quit".into();
                }
                CloseAs::Crash(msg) => {
                    rec.state = domain_state::CRASHED;
                    rec.msg = msg.clone();
                }
                CloseAs::Relaunch => {
                    rec.state = domain_state::COMPILING;
                    rec.msg = "relaunch".into();
                }
            }
            if matches!(how, CloseAs::Relaunch) {
                rec.phase = 0;
                rec.pct = 0.0;
            }
            let rec = rec.clone();
            self.to_session(parent, |q| q.domain_state(id, rec.state, rec.phase, rec.pct, rec.req, &pack_strs(&[&rec.app, &rec.msg])));
        }
        if !matches!(how, CloseAs::Relaunch | CloseAs::Quit) {
            let live = s.published.live.clone();
            live.set_state(session_state::ENDED);
            live.set_quit(true);
            self.ended.push((id, live));
        }
        if matches!(how, CloseAs::Relaunch) {
            let mut ns = Session::new(id, key);
            ns.parent = parent;
            ns.dpi = self.domain_dpi(parent).unwrap_or(dpi);
            ns.attached = false;
            self.sessions.insert(id, ns);
        } else {
            self.forget_ended_domains(id, parent);
        }
        true
    }

    /// Session `id`, which `parent` opened, has ended: nobody launches its own ended domains again,
    /// and of its parent's the newest [`ENDED_DOMAINS`] stay.
    fn forget_ended_domains(&mut self, id: u32, parent: u32) {
        let sessions = &self.sessions;
        // (what its own domains never heard of their end goes too: they ended with it)
        let domains = &self.domains;
        self.ended.retain(|(e, _)| domains.get(e).is_none_or(|r| r.parent != id));
        self.domains.retain(|domain, r| r.parent != id || sessions.contains_key(domain));
        let ended: Vec<u32> = self.domains.iter().filter(|(domain, r)| r.parent == parent && !sessions.contains_key(domain)).map(|(&domain, _)| domain).collect();
        let forgotten = &ended[..ended.len().saturating_sub(ENDED_DOMAINS)];
        for domain in forgotten { self.domains.remove(domain); }
        self.ended.retain(|(e, _)| !forgotten.contains(e));
    }

    /// Recomputes who hears of `sid`'s window frames (after its windows changed): the parent
    /// while it has an embedded window, the host while it presents into a host window.
    pub fn update_listeners(&mut self, sid: u32) {
        let (mut parent, mut host) = (None, None);
        if let Some(s) = self.sessions.get(&sid).filter(|_| sid != HOST) {
            if s.parent != 0 && s.windows.any_of(sid, |w| w.embedded.is_some()) { parent = Some(s.parent); }
            if s.windows.any_of(sid, |w| w.alias_of.is_some()) { host = Some(HOST); }
        }
        let mut l = self.listeners.lock().unwrap_or_else(|e| e.into_inner());
        let same = match l.get(&sid) {
            Some(who) => who.iter().copied().eq(parent.into_iter().chain(host)),
            None => parent.is_none() && host.is_none(),
        };
        if same { return; }
        let who: Vec<u32> = parent.into_iter().chain(host).collect();
        if who.is_empty() { l.remove(&sid); } else { l.insert(sid, who); }
    }

    /// A frame left draws out for a pipeline still being built (`FramePartial`), before its
    /// `frame_done`.
    pub fn frame_partial(&mut self, sid: u32, target: Id, frame: u64) {
        if self.sessions.contains_key(&sid) {
            self.to_session(sid, |q| q.frame_partial(target, frame));
        }
    }

    /// Reports completion through one path so every backend wakes both the presenter and,
    /// for a lent window, its compositor. The target kind disambiguates window/texture ids.
    pub fn frame_done(&mut self, sid: u32, target: Id, kind: u32, frame: u64, gpu_ns: u64, present_ns: u64, gpu_span: [f64; 2]) {
        let Some(s) = self.sessions.get_mut(&sid) else { return };
        s.last_frame_done = s.last_frame_done.max(frame);
        while s.compute_in_flight.front().is_some_and(|d| d.frame <= frame) { s.compute_in_flight.pop_front(); }
        // a window frame (not a pick pass) of a window lent to the parent is also the parent's
        // news: the render target it completed is the one the parent samples from now on
        let lent = if kind & !(crate::types::target::CAPTURE | crate::types::target::SNAPSHOT) == crate::types::target::WINDOW {
            s.windows.get_mut(sid, target).ok().and_then(|w| {
                let lent = w.val.embedded.as_mut().map(|em| (s.parent, em.alias, em.complete(frame)));
                if !matches!(lent, Some((_, _, None))) {
                    w.val.presented_frame.fetch_max(frame, Ordering::Relaxed);
                }
                lent
            })
        } else {
            None
        };
        let done = s.last_frame_done;
        let mut ready = Vec::new();
        let mut i = 0;
        while i < s.dropped_frames.len() {
            if s.dropped_frames[i].0 <= done {
                let (_, d_target, d_frame, d_now) = s.dropped_frames.remove(i);
                s.last_frame_done = s.last_frame_done.max(d_frame);
                ready.push((d_target, d_frame, d_now));
            } else {
                i += 1;
            }
        }
        self.to_session(sid, |q| {
            q.frame_done(target, frame, gpu_ns, present_ns, gpu_span[0], gpu_span[1]);
            for (d_target, d_frame, d_now) in ready {
                q.frame_done(d_target, d_frame, 0, d_now, 0.0, 0.0);
            }
        });
        if let Some((parent, texture, swap)) = lent {
            if let Some((front, old)) = swap.filter(|(front, old)| front != old) {
                self.show_surface(sid, parent, target, texture, front, old);
            }
            self.to_session(parent, |q| q.child_frame(target, sid, texture, frame));
        }
    }

    /// The parent's `alias` of child `sid`'s window `win` stands for `front` from now on (its
    /// frame completed). The `old` front goes unless the ring keeps it; a size the parent has
    /// not seen is announced before the frame.
    fn show_surface(&mut self, sid: u32, parent: u32, win: Id, alias: Id, front: Id, old: Id) {
        let Some(s) = self.sessions.get(&sid) else { return };
        let Ok(t) = s.textures.get(sid, front) else { return };
        let (w, h) = (t.val.w, t.val.h);
        let in_ring = s.windows.get(sid, win).ok().and_then(|e| e.val.embedded).is_some_and(|em| em.ring.iter().any(|(t, _)| *t == old));
        let mut resized = false;
        if let Some(a) = self.sessions.get_mut(&parent).and_then(|p| p.textures.get_mut(parent, alias).ok()) {
            resized = (a.val.w, a.val.h) != (w, h);
            a.val.w = w;
            a.val.h = h;
            a.val.bytes = format::level_bytes(a.val.format, w, h);
            if let Some(l) = a.val.lent.as_mut() { l.tex = front; }
        }
        if !in_ring {
            self.drop_surface(sid, old);
        }
        if resized {
            self.announce_embedded(sid, win);
        }
    }

    /// Render targets of embedded windows that nothing samples or draws into any more, since the
    /// last call: (session, texture), for the backend to free (`Gpu::texture_destroy`).
    pub fn take_retired_surfaces(&mut self) -> Vec<(u32, Id)> {
        std::mem::take(&mut self.retired_surfaces)
    }

    /// A physical window actually received this frame. A skipped drawable or a texture-only
    /// packet may complete GPU work, but must not open the host's first-presentation gate.
    pub fn window_presented(&mut self, sid: u32, target: Id, frame: u64, _gpu_ns: u64, _present_ns: u64) {
        if let Some(stats) = self.sessions.get_mut(&sid).map(|s| &mut s.stats) {
            // a backend reports a frame on its completion and on its present, in any order
            if frame > stats.last_window_frame {
                stats.last_window_frame = frame;
                stats.window_frames += 1;
            }
        }
        let wid = if sid == HOST { Some(target) } else {
            self.session(sid).and_then(|s| s.windows.get(sid, target).ok()).and_then(|w| w.val.alias_of)
        };
        let Some(wid) = wid else { return };
        let Some(host) = self.sessions.get_mut(&HOST) else { return };
        let Ok(w) = host.windows.get_mut(HOST, wid) else { return };
        // session 0's frames of a window under its panel or layer are the overlay's (`target::OVERLAY`),
        // not the window's presentations: they neither open the first-frame gate nor count as the
        // app's frames (a backend reports them by window, not kind)
        if sid == HOST && w.val.overlay.is_some() { return; }
        w.val.presentations += 1;
        if w.lent_to == sid && sid != HOST { w.val.borrower_presented = true; }
        // The owner reads the presentation record above. Do not give its native Cx
        // another session's frame serial: it could retire its own buffers too early.
        if sid != HOST { self.to_session(HOST, |q| q.wake()); }
    }

    // ---- events across sessions

    /// Runs `f` on another session's event queue (stamped with the HAL time) and remembers to
    /// wake it.
    pub fn to_session(&mut self, sid: u32, f: impl FnOnce(&mut EventQueue)) {
        let now = self.clock.now();
        if let Some(s) = self.sessions.get_mut(&sid) {
            s.events.set_time(now);
            f(&mut s.events);
            self.notified.push(sid);
        }
    }

    /// The sessions that got events from other sessions' commands since the last call.
    pub fn take_notified(&mut self) -> Vec<u32> {
        let mut v = std::mem::take(&mut self.notified);
        v.sort();
        v.dedup();
        v
    }

    /// Puts every session's published events back in front of its queue: [`Session::events`]
    /// holds all its pending events again, in order (the state's release publishes them anew).
    pub(crate) fn unpublish_all(&mut self) {
        for s in self.sessions.values_mut() {
            let mut published = s.published.queue();
            if !published.is_empty() {
                published.merge(&mut s.events);
                std::mem::swap(&mut *published, &mut s.events);
            }
        }
    }

    /// Moves every session's queued events to its [`Session::published`] queue, where its pump
    /// takes them without the HAL's state lock: (session, queue) of each that got some.
    /// The numbers its views share follow.
    pub(crate) fn publish_all(&mut self) -> Vec<(u32, Arc<Published>)> {
        let mut published = Vec::new();
        for (id, s) in self.sessions.iter_mut() {
            let live = &s.published.live;
            live.set_frames(s.frame, s.last_frame_done);
            live.set_state(if s.closing { session_state::CLOSING } else if s.attached { session_state::OPEN } else { session_state::WAITING });
            if s.events.is_empty() { continue; }
            s.published.queue().merge(&mut s.events);
            published.push((*id, s.published.clone()));
        }
        published
    }

    /// The sessions as readers without the state see them ([`crate::board`]).
    pub fn views(&self) -> Vec<SessionView> {
        let mut views: Vec<SessionView> = self.sessions.values().map(|s| SessionView {
            id: s.id, parent: s.parent, privileged: s.privileged, domain: self.domains.contains_key(&s.id), dpi: s.dpi,
            windows: s.windows.keys_of(s.id).into_iter().filter_map(|id| {
                let w = &s.windows.get(s.id, id).ok()?.val;
                Some(WindowView { id, dpi: w.dpi, presented: w.presented_frame.clone() })
            }).collect(),
            live: s.published.live.clone(),
        }).collect();
        views.extend(self.ended.iter().map(|(id, live)| SessionView {
            id: *id, parent: 0, privileged: false, domain: self.domains.contains_key(id), dpi: 1.0,
            windows: Arc::new([]), live: live.clone(),
        }));
        views.sort_unstable_by_key(|v| v.id);
        views
    }

    /// Whether `view` still is what [`World::views`] would answer for its session.
    fn is_current(&self, view: &SessionView) -> bool {
        let Some(s) = self.sessions.get(&view.id) else {
            // (a view from before its end still has what it had open)
            return (view.parent, view.privileged, view.dpi, view.windows.len()) == (0, false, 1.0, 0)
                && self.ended.iter().any(|(id, live)| *id == view.id && Arc::ptr_eq(live, &view.live));
        };
        Arc::ptr_eq(&s.published.live, &view.live)
            && (s.parent, s.privileged, s.dpi) == (view.parent, view.privileged, view.dpi)
            && self.domains.contains_key(&s.id) == view.domain
            && s.windows.len() == view.windows.len()
            && view.windows.iter().all(|w| s.windows.get(s.id, w.id).is_ok_and(|e| e.val.dpi == w.dpi && Arc::ptr_eq(&e.val.presented_frame, &w.presented)))
    }

    /// Puts the sessions on the board when the ones it shows changed. (A reader in the way: the
    /// next release finds them changed still.)
    pub(crate) fn publish_views(&mut self, board: &crate::board::Board) {
        if self.viewed.len() == self.sessions.len() + self.ended.len() && self.viewed.iter().all(|v| self.is_current(v)) {
            return;
        }
        let views: Arc<[SessionView]> = self.views().into();
        if board.set_sessions(&views) { self.viewed = views; }
    }

    /// Whether the session was ended by the HAL and its app has not been told (once).
    pub fn take_ended(&mut self, id: u32) -> bool {
        match self.ended.iter().position(|(e, _)| *e == id) {
            Some(i) => {
                self.ended.swap_remove(i).1.set_quit(false);
                true
            }
            None => false,
        }
    }

    pub fn take_host_calls(&mut self) -> Vec<HostCall> {
        std::mem::take(&mut self.host_calls)
    }

    pub fn push_host_call(&mut self, call: HostCall) {
        self.host_calls.push(call);
    }

    // ---- domains

    /// DomainStart names a session, not a window. Its main window supplies the initial
    /// scale; the compositor supplies the destination window's scale through ChildGeom.
    pub fn domain_dpi(&self, parent: u32) -> Option<f32> {
        let s = self.sessions.get(&parent).filter(|s| !s.closing)?;
        let main = s.windows.keys_of(parent).into_iter()
            .filter_map(|id| s.windows.get(parent, id).ok().map(|w| (id, &w.val)))
            .filter(|(_, w)| w.parent.is_none())
            .min_by_key(|(id, _)| id.index);
        Some(main.and_then(|(_, w)| w.dpi).unwrap_or(s.dpi))
    }

    /// The privileged-only half of `DomainStart`: the child's session exists from now (state
    /// compiling), the parent hears it, and the returned launch is what the host is asked to run.
    #[relax_api::relax_api(loader = "the host starts a domain: JIT code has no use for it")]
    pub fn start_domain(&mut self, parent: u32, req: u32, app: String, args: String) -> DomainLaunch {
        let dpi = self.domain_dpi(parent).expect("domain parent");
        let n = self.next_key;
        self.next_key += 1;
        let key = (self.clock.now() ^ n.wrapping_mul(0x9E37_79B9_7F4A_7C15)) | 1;
        let id = self.open_session(key, parent, false, dpi);
        if let Some(s) = self.sessions.get_mut(&id) {
            s.attached = false;
        }
        let rec = DomainRec { parent, req, app: app.clone(), args: args.clone(), app_key: key, state: domain_state::COMPILING, phase: 0, pct: 0.0, msg: String::new() };
        self.to_session(parent, |q| q.domain_state(id, rec.state, 0, 0.0, req, &pack_strs(&[&rec.app, ""])));
        self.domains.insert(id, rec);
        DomainLaunch { domain: id, parent, req, app, args, app_key: key }
    }

    /// The launch for a domain that is being (re)started.
    pub fn launch_of(&self, domain: u32) -> Option<DomainLaunch> {
        let r = self.domains.get(&domain)?;
        Some(DomainLaunch { domain, parent: r.parent, req: r.req, app: r.app.clone(), args: r.args.clone(), app_key: r.app_key })
    }

    pub fn domain(&self, id: u32) -> Option<&DomainRec> {
        self.domains.get(&id)
    }

    /// The domain a not yet attached session waits for: `key` must be the one `start_domain`
    /// handed out and `parent` the one that asked.
    pub fn domain_waiting(&self, key: u64, parent: u32) -> Option<u32> {
        if key == 0 {
            return None;
        }
        let (id, _) = self.domains.iter().find(|(_, r)| r.app_key == key && r.parent == parent)?;
        let s = self.sessions.get(id)?;
        (!s.attached && !s.closing).then_some(*id)
    }

    /// A domain session was opened by its app (or by the host for `open_domain` without a start).
    pub fn attach_domain(&mut self, id: u32, dpi: f32) {
        let Some(s) = self.sessions.get_mut(&id) else { return };
        s.attached = true;
        s.dpi = dpi;
        let parent = s.parent;
        let rec = self.domains.entry(id).or_insert(DomainRec {
            parent,
            req: 0,
            app: String::new(),
            args: String::new(),
            app_key: 0,
            state: domain_state::COMPILING,
            phase: 0,
            pct: 0.0,
            msg: String::new(),
        });
        rec.state = domain_state::RUNNING;
        rec.phase = 0;
        rec.pct = 1.0;
        rec.msg.clear();
        let rec = rec.clone();
        self.to_session(parent, |q| q.domain_state(id, rec.state, 0, 1.0, rec.req, &pack_strs(&[&rec.app, ""])));
    }

    /// Progress or end of a domain as the host sees it (compile phase, a crash message).
    /// Progress that comes after the end of the run it tells of is dropped: nothing follows a
    /// result.
    pub fn report_domain(&mut self, id: u32, state: u32, phase: u32, pct: f32, msg: &str) -> bool {
        let Some(rec) = self.domains.get_mut(&id) else { return false };
        let result = matches!(state, domain_state::CRASHED | domain_state::EXITED);
        if !result && self.sessions.get(&id).is_none_or(|s| s.closing) { return false; }
        rec.state = state;
        rec.phase = phase;
        rec.pct = pct;
        rec.msg = msg.to_string();
        let rec = rec.clone();
        let parent = rec.parent;
        self.to_session(parent, |q| q.domain_state(id, rec.state, rec.phase, rec.pct, rec.req, &pack_strs(&[&rec.app, &rec.msg])));
        true
    }

    /// Frees the domain's session if it still exists and makes it again (same id, empty, waiting
    /// for its app to open it); an exited or crashed domain is made fresh. The launch is what the
    /// host runs.
    pub fn relaunch_domain(&mut self, id: u32) -> Option<DomainLaunch> {
        let rec = self.domains.get(&id)?;
        let parent = rec.parent;
        if self.sessions.contains_key(&id) {
            self.schedule_close(id, CloseAs::Relaunch);
        } else {
            let dpi = self.domain_dpi(parent)?;
            let mut ns = Session::new(id, rec.app_key);
            ns.parent = parent;
            ns.dpi = dpi;
            ns.attached = false;
            self.sessions.insert(id, ns);
            // The ended session's quit belongs to the run that is gone; the
            // new run under this id must never hear it.
            self.ended.retain(|(e, _)| *e != id);
            self.report_domain(id, domain_state::COMPILING, 0, 0.0, "relaunch");
        }
        self.launch_of(id)
    }

    /// The domains `parent` started.
    pub fn domains_of(&self, parent: u32) -> Vec<DomainInfo> {
        self.domains
            .iter()
            .filter(|(_, r)| r.parent == parent)
            .map(|(id, r)| DomainInfo { domain: *id, parent: r.parent, state: r.state, phase: r.phase, pct: r.pct, app: r.app.clone() })
            .collect()
    }

    /// `parent` may act on `child`: it is its child.
    pub fn is_child(&self, parent: u32, child: u32) -> bool {
        self.sessions.get(&child).is_some_and(|c| c.parent == parent && parent != HOST && !c.closing)
    }

    // ---- embedded windows

    /// Makes render target `k` of child `sid`'s window `win` (`w` x `h`): in its table and its
    /// ledger.
    fn make_surface(&mut self, sid: u32, win: Id, k: u32, (w, h): (u32, u32), now: u64) -> Option<Id> {
        let format = self.surfaces.format;
        let s = self.sessions.get_mut(&sid)?;
        let index = surface_index(win, k)?;
        let gen = s.textures.slot(index).and_then(|slot| slot.retired).unwrap_or(0).checked_add(1)?;
        let tex = Id::new(index, gen);
        let bytes = format::level_bytes(format, w, h);
        let obj = TextureObj { format, w, h, depth: 1, mips: 1, usage: usage::RENDER_TARGET | usage::SAMPLED, bytes, imported: false, uploaded: 0, lent: None };
        s.textures.insert(sid, tex, sid, obj).ok()?;
        s.ledger.add(LedgerEntry {
            kind: Kind::Texture,
            detail: "embedded window",
            index: tex.index,
            gen: tex.gen,
            bytes,
            format,
            width: w,
            height: h,
            mips: 1,
            attr: Attr::default(),
            created_ns: now,
            created_frame: s.frame,
            last_used_frame: 0,
            last_used_ns: 0,
            objects: 1,
            note: "",
        });
        Some(tex)
    }

    /// Takes render target `tex` out of child `sid`'s table (once: a stale id is gone already);
    /// the backend hears of it to free its storage (`take_retired_surfaces`).
    fn drop_surface(&mut self, sid: u32, tex: Id) {
        let Some(s) = self.sessions.get_mut(&sid) else { return };
        if tex.is_none() || s.textures.remove(sid, tex).is_err() { return; }
        s.ledger.remove(Kind::Texture, tex.index);
        self.retired_surfaces.push((sid, tex));
    }

    /// The first render target of child `sid`'s new window `win` and its parent's alias of it.
    fn surface(&mut self, sid: u32, parent: u32, win: Id, px: (u32, u32), dpi: f32, now: u64) -> Option<Embedded> {
        let tex = self.make_surface(sid, win, 0, px, now)?;
        let obj = self.sessions.get(&sid)?.textures.get(sid, tex).ok()?.val.clone();
        let alias = Id::new(LENT_BASE + self.next_lent, 1);
        self.next_lent += 1;
        let lent = TextureObj { lent: Some(LentRef { child: sid, tex, window: win }), ..obj };
        let Some(p) = self.sessions.get_mut(&parent) else { self.drop_surface(sid, tex); return None };
        if p.textures.insert(parent, alias, sid, lent).is_err() { self.drop_surface(sid, tex); return None; }
        let mut ring = [(Id::NONE, 0); EMBEDDED_SLOTS_MAX];
        ring[0].0 = tex;
        Some(Embedded { tex, alias, version: tex.gen, dpi, first_frame: None, frames: 0, last_frame: 0, front: Id::NONE, ring })
    }

    /// Every render target of the window and the parent's alias go.
    fn retire_surface(&mut self, sid: u32, parent: u32, em: Embedded) {
        for tex in em.ring.iter().map(|(t, _)| *t).chain([em.front]) {
            self.drop_surface(sid, tex);
        }
        if let Some(p) = self.sessions.get_mut(&parent) {
            let _ = p.textures.remove(parent, em.alias);
        }
    }

    /// The render target window `id`'s frame `frame` draws into: a slot of the ring that the
    /// parent does not sample and no frame is drawing into (made at the ring's size when it has
    /// none yet), else the target of the frame before (one slot: the one the parent samples).
    pub fn embedded_target(&mut self, sid: u32, id: Id, frame: u64, now: u64) -> Option<Id> {
        let slots = (self.surfaces.slots as usize).clamp(1, EMBEDDED_SLOTS_MAX);
        let s = self.sessions.get(&sid)?;
        let mut em = s.windows.get(sid, id).ok()?.val.embedded?;
        let at = em.ring.iter().position(|(t, _)| *t == em.tex).unwrap_or(0);
        let free = |k: usize| em.ring[k].0 != em.front && em.ring[k].1 == 0;
        // the frame's other packets keep its target; then the target if free, then round the ring
        let k = if em.ring[at].1 == frame { at } else { (0..slots).map(|i| (at + i) % slots).find(|&k| free(k)).unwrap_or(at) };
        if em.ring[k].0.is_none() {
            let size = s.textures.get(sid, em.tex).map(|t| (t.val.w, t.val.h)).ok()?;
            let used: Vec<u32> = em.ring.iter().map(|(t, _)| *t).chain([em.front]).filter(|t| !t.is_none()).map(|t| t.index).collect();
            let index = (0..SURFACE_INDICES).find(|&i| surface_index(id, i).is_some_and(|i| !used.contains(&i)))?;
            em.ring[k].0 = self.make_surface(sid, id, index, size, now)?;
        }
        em.ring[k].1 = frame;
        if em.ring[k].0 != em.tex || em.first_frame.is_none() {
            em.first_frame = Some(frame);
        }
        em.tex = em.ring[k].0;
        em.version = em.tex.gen;
        em.frames += 1;
        em.last_frame = frame;
        let s = self.sessions.get_mut(&sid)?;
        s.windows.get_mut(sid, id).ok()?.val.embedded = Some(em);
        s.ledger.touch(Kind::Texture, em.tex.index, em.tex.gen, frame, now);
        Some(em.tex)
    }

    /// Creates the embedded window `id` of a child (no OS window): a render target in the child's
    /// table, lent to the parent under an alias, announced with `ChildWindow`. Returns the
    /// pixel size, or `None` for a stale id or a missing parent.
    pub fn create_embedded(&mut self, sid: u32, id: Id, kind: u32, parent_window: Id, geom: [f32; 4], now: u64) -> Option<(u32, u32)> {
        let s = self.sessions.get(&sid)?;
        if !s.windows.can_insert(sid, id) { return None; }
        let parent = s.parent;
        let old = s.windows.slot(id.index).and_then(|slot| slot.live.as_ref()).and_then(|w| w.val.embedded);
        if let Some(old) = old { self.retire_surface(sid, parent, old); }
        let dpi = self.domain_dpi(parent)?;
        let px: (u32, u32) = crate::window_pixels([geom[2], geom[3]].map(f64::from), dpi as f64).into();
        let em = self.surface(sid, parent, id, px, dpi, now)?;
        let s = self.sessions.get_mut(&sid)?;
        if s.windows.insert(sid, id, sid, WindowObj { kind, parent: parent_window, geom, dpi: Some(dpi), embedded: Some(em), ..Default::default() }).is_err() {
            self.retire_surface(sid, parent, em);
            return None;
        }
        self.announce_embedded(sid, id);
        Some(px)
    }

    /// The display beat embedded windows of `sid` are paced at: the refresh of the screen they
    /// reach through their parent's main window (an embedded parent's own parent's), or
    /// `EMBEDDED_FRAME_NS` while no window system said it.
    pub fn embedded_frame_ns(&self, sid: u32) -> u64 {
        let mut child = self.sessions.get(&sid);
        while let Some(c) = child.filter(|c| c.parent != 0 && c.parent != c.id) {
            let Some(p) = self.sessions.get(&c.parent) else { break };
            let main = p.windows.keys_of(p.id).into_iter()
                .filter_map(|id| p.windows.get(p.id, id).ok().map(|w| (id, &w.val)))
                .filter(|(_, w)| w.parent.is_none())
                .min_by_key(|(id, _)| id.index);
            if let Some((_, w)) = main.filter(|(_, w)| w.refresh_hz > 0.0) {
                return (1e9 / f64::from(w.refresh_hz)) as u64;
            }
            child = Some(p);
        }
        EMBEDDED_FRAME_NS
    }

    /// The first display beat of `sid`'s embedded windows after `now`: on the beats of the
    /// nearest ancestor with a display clock (its newest `FrameReady`'s prediction, stepped by the
    /// frame period), so a child's frames start with its compositor's instead of on a timer of
    /// their own; one period after `now` while no ancestor has had a beat.
    pub fn embedded_beat_after(&self, sid: u32, now: u64) -> u64 {
        let period = self.embedded_frame_ns(sid).max(1);
        let mut child = self.sessions.get(&sid);
        while let Some(c) = child.filter(|c| c.parent != 0 && c.parent != c.id) {
            let Some(p) = self.sessions.get(&c.parent) else { break };
            let phase = p.events.beat_ns();
            if phase != 0 {
                return if phase > now { phase - (phase - now - 1) / period * period } else { phase + ((now - phase) / period + 1) * period };
            }
            child = Some(p);
        }
        now + period
    }

    /// A window's refresh as its window system says it: backends that write `Display`
    /// themselves tell it here (`window_event` reads it from the event).
    pub fn window_refresh(&mut self, sid: u32, id: Id, refresh_hz: f32) {
        if let Some(w) = self.sessions.get_mut(&sid).and_then(|s| s.windows.get_mut(sid, id).ok()) {
            w.val.refresh_hz = refresh_hz;
        }
    }

    /// An embedded window asked for a frame: it is answered by `deliver_embedded_frames` at the
    /// next display beat, never by the window system (the window has no OS window).
    pub fn request_embedded_frame(&mut self, sid: u32, id: Id, now: u64) {
        let frame_ns = self.embedded_frame_ns(sid);
        let Some(s) = self.sessions.get_mut(&sid) else { return };
        if !s.embedded_frames.contains(&id) {
            s.embedded_frames.push(id);
        }
        if s.embedded_due_ns <= now.saturating_sub(frame_ns) {
            // idle since longer than a frame: the next frame is due now
            s.embedded_due_ns = now;
        }
    }

    /// FrameReady for the session's embedded windows that asked for a frame, once due; the next
    /// tick is one display frame later. Returns when the next is due (None: nothing asked).
    pub fn deliver_embedded_frames(&mut self, sid: u32, now: u64) -> Option<u64> {
        let s = self.sessions.get(&sid)?;
        if s.embedded_frames.is_empty() {
            return None;
        }
        if now < s.embedded_due_ns {
            return Some(s.embedded_due_ns);
        }
        let next = self.embedded_beat_after(sid, now);
        let s = self.sessions.get_mut(&sid)?;
        s.embedded_due_ns = next;
        s.events.set_time(now);
        for id in std::mem::take(&mut s.embedded_frames) {
            s.events.frame_ready(id, next);
        }
        None
    }

    /// Tells the parent about the embedded window (again): its alias texture, size and title.
    pub fn announce_embedded(&mut self, sid: u32, id: Id) {
        let Some(s) = self.sessions.get(&sid) else { return };
        let Ok(w) = s.windows.get(sid, id) else { return };
        let Some(em) = w.val.embedded else { return };
        let Ok(t) = s.textures.get(sid, em.shown()) else { return };
        let (pw, ph) = (t.val.w, t.val.h);
        let title = s.string(w.val.title).unwrap_or("").to_string();
        let parent = s.parent;
        let (own_chrome, topmost) = (w.val.own_chrome, w.val.topmost);
        self.to_session(parent, |q| {
            q.child_window(id, sid, em.alias, pw, ph, em.dpi, title.as_bytes());
            if own_chrome { q.child_chrome(id, sid, true); }
            if topmost { q.child_topmost(id, sid, true); }
        });
    }

    /// `ChildGeom`: the parent sets the child window's size (points) and dpi. The child hears
    /// `Display` on scale changes and `Geom`. When the pixels change, the child draws into a new
    /// ring at the new size while the parent goes on sampling the front it has: the parent hears
    /// `ChildWindow` with the new size (the same alias) once the child's first frame at that
    /// size completed, right before that frame's `ChildFrame`, and never an empty window.
    pub fn resize_embedded(&mut self, sid: u32, id: Id, size: [f32; 2], dpi: f32, now: u64) -> bool {
        let refresh = (1e9 / self.embedded_frame_ns(sid) as f64) as f32;
        let Some(s) = self.sessions.get_mut(&sid) else { return false };
        let Ok(w) = s.windows.get_mut(sid, id) else { return false };
        let Some(mut em) = w.val.embedded else { return false };
        let old_dpi = em.dpi;
        w.val.dpi = Some(dpi);
        w.val.geom[2] = size[0];
        w.val.geom[3] = size[1];
        let (geom, state) = (w.val.geom, w.val.state);
        let px: (u32, u32) = crate::window_pixels(size.map(f64::from), dpi as f64).into();
        let same = s.textures.get(sid, em.tex).is_ok_and(|t| (t.val.w, t.val.h) == px);
        em.dpi = dpi;
        if !same {
            // nothing samples the ring's other slots: only the front stays, until the new size shows
            let front = em.shown();
            for (t, _) in em.ring {
                if t != front { self.drop_surface(sid, t); }
            }
            let Some(k) = (0..SURFACE_INDICES).find(|&k| surface_index(id, k) != Some(front.index)) else { return false };
            let Some(tex) = self.make_surface(sid, id, k, px, now) else { return false };
            em.front = front;
            em.ring = [(Id::NONE, 0); EMBEDDED_SLOTS_MAX];
            em.ring[0].0 = tex;
            em.tex = tex;
            em.version = tex.gen;
            em.first_frame = None;
        }
        if let Some(w) = self.sessions.get_mut(&sid).and_then(|s| s.windows.get_mut(sid, id).ok()) {
            w.val.embedded = Some(em);
        }
        self.to_session(sid, |q| {
            // Display precedes geometry so Cx invalidates scale-dependent layout and drawing.
            if old_dpi != dpi { q.display(id, dpi, refresh); }
            q.geom(id, geom[0] as f64, geom[1] as f64, geom[2] as f64, geom[3] as f64, dpi, state);
        });
        if same {
            self.announce_embedded(sid, id);
        }
        true
    }

    /// `Focus{child}`: the child holds the parent's keyboard / IME / cursor / clipboard, its
    /// siblings lose it; every child window hears the change.
    pub fn focus_child(&mut self, parent: u32, child: u32) {
        let mut siblings: Vec<u32> = self.sessions.values().filter(|c| c.parent == parent).map(|c| c.id).collect();
        siblings.sort();
        for id in siblings {
            let on = id == child;
            let Some(s) = self.sessions.get_mut(&id) else { continue };
            if s.focused == on {
                continue;
            }
            s.focused = on;
            #[cfg(any(makepad_os, test))]
            if !on {
                if let Some(game) = self.game_host.as_mut() {
                    game.release(id);
                }
            }
            let wins: Vec<Id> = s.windows.keys_of(id).into_iter().filter(|w| s.windows.get(id, *w).is_ok_and(|e| e.val.embedded.is_some())).collect();
            self.to_session(id, |q| {
                for w in wins {
                    q.focus(w, on);
                }
            });
        }
    }

    /// `Forward`: the event goes into the child's queue under its window id.
    pub fn forward(&mut self, parent: u32, child: u32, window: Id, packed: &[u8]) -> bool {
        if !self.is_child(parent, child) {
            return false;
        }
        let Some((mut e, payload)) = unpack_forward(packed) else { return false };
        e.window = window;
        let now = self.clock.now();
        let Some(s) = self.sessions.get_mut(&child) else { return false };
        s.events.set_time(now);
        e.data = s.events.put_bytes(payload);
        s.events.push(e);
        s.stats.forwarded += 1;
        self.notified.push(child);
        true
    }

    /// Detaches (closes) a window of `session`: an alias goes back to the host, an owned window
    /// is freed, an embedded one is taken from the parent (which hears `ChildWindowClosed`).
    /// Stale id -> `Err`.
    pub fn release_window(&mut self, session: u32, id: Id) -> Result<(), Miss> {
        let s = self.sessions.get_mut(&session).ok_or(Miss::Stale)?;
        let parent = s.parent;
        let e = s.windows.remove(session, id)?;
        crate::a11y::drop_window(session, id.index);
        if let Some(host) = e.val.alias_of {
            self.unlend(host);
        }
        if let Some(em) = e.val.embedded {
            self.retire_surface(session, parent, em);
            self.to_session(parent, |q| q.child_window_closed(id, session));
        }
        Ok(())
    }

    // ---- host-owned windows (session 0) and lending

    /// A geometry notification updates the canonical host window too. Its host hears changes
    /// while the window is lent, so persistence never depends on the app surviving a crash.
    /// The scale is the window's own: a session's windows can sit at different scales.
    pub fn window_geom(&mut self, sid: u32, id: Id, geom: [f32; 4], dpi: f32, state: u32) {
        let Some(s) = self.sessions.get_mut(&sid) else { return };
        let Ok(w) = s.windows.get_mut(sid, id) else { return };
        w.val.geom = geom;
        w.val.dpi = Some(dpi);
        w.val.state = state;
        let Some(hid) = w.val.alias_of else { return };
        if let Some(host) = self.sessions.get_mut(&HOST) {
            if let Ok(w) = host.windows.get_mut(HOST, hid) {
                w.val.geom = geom;
                w.val.dpi = Some(dpi);
                w.val.state = state;
            }
        }
        self.to_session(HOST, |q| q.geom(hid, geom[0] as f64, geom[1] as f64, geom[2] as f64, geom[3] as f64, dpi, state));
    }

    /// A fresh id for a window of session 0 the session makes itself (a badge: `window_kind::BADGE`).
    pub fn host_window_id(&mut self) -> Id {
        let id = Id::new(self.next_host_window, 1);
        self.next_host_window += 1;
        id
    }

    /// Creates an adoptable host window with an open, remembered or fixed rect.
    pub fn host_window(&mut self, geom: [f32; 4], host_geom: HostGeom) -> Id {
        let id = Id::new(self.next_host_window, 1);
        self.next_host_window += 1;
        let host = self.sessions.get_mut(&HOST).expect("host session");
        let _ = host.windows.insert(HOST, id, HOST, WindowObj { geom, adoptable: true, host_geom, ..Default::default() });
        id
    }

    /// Lends the first available adoptable host window to `session` under its own `id`.
    /// Returns the host rect and its [`HostGeom`] for [`adopted_geom`] when the alias is created.
    pub fn adopt_window(&mut self, session: u32, id: Id) -> Option<([f32; 4], HostGeom)> {
        if session == HOST || !self.sessions.get(&session)?.windows.can_insert(session, id) {
            return None;
        }
        let host = self.sessions.get_mut(&HOST)?;
        let pick = host.windows.keys_of(HOST).into_iter().find(|hid| host.windows.get(HOST, *hid).is_ok_and(|e| e.val.adoptable && e.lent_to == 0))?;
        let e = host.windows.get_mut(HOST, pick).ok()?;
        let dpi = e.val.dpi.unwrap_or(host.dpi);
        e.lent_to = session;
        e.val.borrower_frame = false;
        e.val.borrower_presented = false;
        e.val.beat_asked = 0;
        e.val.borrower_beat = None;
        e.val.shown_beat = None;
        let alias = WindowObj { alias_of: Some(pick), overlay: None, presented_frame: Arc::new(AtomicU64::new(e.val.presented_frame.load(Ordering::Relaxed))), ..e.val.clone() };
        let lent = (e.val.geom, e.val.host_geom);
        let s = self.sessions.get_mut(&session)?;
        s.dpi = dpi;
        s.windows.insert(session, id, HOST, alias).ok()?;
        Some(lent)
    }

    fn unlend(&mut self, id: Id) {
        let mut ride = None;
        if let Some(host) = self.sessions.get_mut(&HOST) {
            for hid in host.windows.keys_of(HOST) {
                if hid == id {
                    if let Ok(e) = host.windows.get_mut(HOST, hid) {
                        e.lent_to = 0;
                        e.val.borrower_frame = false;
                        e.val.borrower_presented = false;
                        e.val.overlay = None;
                        e.val.beat_asked = 0;
                        e.val.borrower_beat = None;
                        e.val.shown_beat = None;
                        ride = e.val.ride.take();
                    }
                }
            }
        }
        // a badge frame that waited for the borrower's frame stays the window's layer (the next
        // frame shows it); session 0 hears it is done, and stops asking beats for it
        if let Some((frame, _)) = ride {
            let now = self.now();
            self.retire_frame(HOST, id, frame, now);
        }
    }

    /// Frame `frame` of `target` is done without a completion of its own (dropped before the
    /// GPU, or a badge frame shown with another session's frame): its `FrameDone`, held while
    /// an earlier frame of the session is still on the GPU, so completion serials never run
    /// ahead of in-flight work.
    pub(crate) fn retire_frame(&mut self, sid: u32, target: Id, frame: u64, now: u64) {
        if frame == 0 { return; }
        if let Some(s) = self.session_mut(sid) {
            if s.last_frame_done < s.frame {
                s.dropped_frames.push((s.frame, target, frame, now));
                return;
            }
            s.last_frame_done = s.last_frame_done.max(frame);
        }
        self.to_session(sid, |q| q.frame_done(target, frame, 0, now, 0.0, 0.0));
    }

    /// A badge frame of session 0's lent window `hid` drawn now rides the borrower's frame: the
    /// borrower draws with its beat (or with the one before: its frame is still coming), or the
    /// last badge frame showed on this beat and the borrower asked for the next (the new one is
    /// that beat's, so session 0 draws it as soon as the last one showed, a frame ahead).
    pub fn badge_rides(&self, hid: Id) -> bool {
        let Some(w) = self.sessions.get(&HOST).and_then(|s| s.windows.get(HOST, hid).ok()) else { return false };
        w.lent_to != 0 && (w.val.borrower_beat.is_some_and(|b| b + 1 >= w.val.beats)
            || w.val.shown_beat == Some(w.val.beats) && w.val.beat_asked & BEAT_BORROWER != 0)
    }

    /// Whether the host window `id` is lent, and to whom.
    pub fn lent_to(&self, id: Id) -> Option<u32> {
        let e = self.sessions.get(&HOST)?.windows.get(HOST, id).ok()?;
        (e.lent_to != 0).then_some(e.lent_to)
    }

    pub fn host_window_alive(&self, id: Id) -> bool {
        self.sessions.get(&HOST).is_some_and(|h| h.windows.get(HOST, id).is_ok())
    }

    /// Native input follows the visible owner through adoption. Geometry is mirrored
    /// regardless of ownership; frame beats keep reaching the borrower so it can boot, and
    /// reach session 0 too when it asked for one (`lent_beat`).
    pub fn window_event(&mut self, sid: u32, mut event: RawEvent, payload: &[u8]) {
        let alias = self.session(sid).and_then(|s| s.windows.get(sid, event.window).ok())
            .and_then(|w| w.val.alias_of);
        if let Some(crate::HalEvent::Geom { window, x, y, w, h, dpi, state }) = event.decode(payload) {
            self.window_geom(sid, window, [x as f32, y as f32, w as f32, h as f32], dpi, state);
        }
        // the window buttons' rect goes to the host too, like the geometry: the host draws its
        // run-state view (a caption strip that leaves the native buttons room) in the lent window
        if let (Some(crate::HalEvent::Chrome { x, y, w, h, topmost, .. }), Some(hid)) = (event.decode(payload), alias) {
            self.to_session(HOST, |q| q.chrome(hid, x, y, w, h, topmost));
        }
        if let Some(crate::HalEvent::Display { window, dpi, refresh }) = event.decode(payload) {
            if let Some(w) = self.session(sid).and_then(|s| s.windows.get(sid, window).ok()) {
                let (geom, state) = (w.val.geom, w.val.state);
                self.window_geom(sid, window, geom, dpi, state);
                self.window_refresh(sid, window, refresh);
            }
        }
        if let Some(crate::HalEvent::Lifecycle { kind }) = event.decode(payload) {
            self.note_lifecycle(kind);
        }
        if let (Some(hid), Some(crate::HalEvent::FrameReady { next_ns, .. })) = (alias, event.decode(payload)) {
            if !self.lent_beat(sid, hid, next_ns) {
                return;
            }
        }
        if let Some(hid) = alias {
            self.badge_hover(hid, &event, payload);
            let pressed = self.badge_pressed(hid, &event, payload);
            self.note_buttons(hid, &event, payload);
            if pressed {
                return;
            }
        }
        use crate::events::event_tag as tag;
        let input = matches!(event.tag, tag::MouseDown | tag::MouseMove | tag::MouseUp | tag::MouseLeave
            | tag::Scroll | tag::Pinch | tag::Touch | tag::KeyDown | tag::KeyUp | tag::Text | tag::Ime
            | tag::Focus | tag::CloseRequested | tag::PopupDismissed
            | tag::DragQuery | tag::DragOver | tag::DragDrop);
        let host = alias.filter(|_| input).filter(|id| self.session(HOST)
                .and_then(|s| s.windows.get(HOST, *id).ok()).is_some_and(|w| w.val.host_has_input()));
        // the system's quit has no window: session 0 answers it for a borrower its view is over
        let quit = matches!(event.decode(payload), Some(crate::HalEvent::Lifecycle { kind: crate::types::lifecycle::QUIT_REQUESTED }))
            && sid != HOST && self.session(HOST).is_some_and(|h| h.windows.keys_of(HOST).into_iter()
                .any(|id| h.windows.get(HOST, id).is_ok_and(|w| w.lent_to == sid && w.val.host_has_input())));
        let recipient = if let Some(id) = host { event.window = id; HOST } else if quit { HOST } else { sid };
        self.to_session(recipient, |q| {
            event.data = q.put_bytes(payload);
            q.push(event);
        });
    }

    /// A display beat of lent window `hid` (its `FrameReady` to borrower `sid`'s alias): to
    /// session 0 when it asked for it, to the borrower when it asked or no one did (a backend's
    /// own beat). False: it is not the borrower's.
    fn lent_beat(&mut self, sid: u32, hid: Id, next_ns: u64) -> bool {
        let Some(w) = self.sessions.get_mut(&HOST).and_then(|s| s.windows.get_mut(HOST, hid).ok()) else { return true };
        if w.lent_to != sid {
            return true;
        }
        let asked = std::mem::take(&mut w.val.beat_asked);
        w.val.beats += 1;
        let host = asked & BEAT_HOST != 0;
        let borrower = asked & BEAT_BORROWER != 0 || !host;
        if borrower {
            w.val.borrower_beat = Some(w.val.beats);
        }
        if host {
            self.to_session(HOST, |q| q.frame_ready(hid, next_ns));
        }
        borrower
    }

    /// An injected pointer event on a borrowed window (`Hal::inject`) meets the window's badges as
    /// the OS's does ([`Self::window_event`]). True: it was a press on one, no longer the session's.
    pub(crate) fn injected_on_badge(&mut self, sid: u32, event: &RawEvent) -> bool {
        let alias = self.session(sid).and_then(|s| s.windows.get(sid, event.window).ok()).and_then(|w| w.val.alias_of);
        let Some(hid) = alias else { return false };
        self.badge_hover(hid, event, &[]);
        let pressed = self.badge_pressed(hid, event, &[]);
        self.note_buttons(hid, event, &[]);
        pressed
    }

    /// The buttons held down on lent window `hid` ([`WindowObj::buttons_down`]) after `event`.
    fn note_buttons(&mut self, hid: Id, event: &RawEvent, payload: &[u8]) {
        let Some(w) = self.sessions.get_mut(&HOST).and_then(|s| s.windows.get_mut(HOST, hid).ok()) else { return };
        match event.decode(payload) {
            Some(crate::HalEvent::MouseDown { button, .. }) => w.val.buttons_down |= button,
            Some(crate::HalEvent::MouseUp { button, .. } | crate::HalEvent::MouseCancel { button, .. }) => w.val.buttons_down &= !button,
            // (a release the window never saw, as it lost the focus, holds nothing down)
            Some(crate::HalEvent::Focus { focused: false, .. }) => w.val.buttons_down = 0,
            _ => {}
        }
    }

    /// A press on lent window `hid`'s badge that takes presses (`window_style::BADGE_PRESS`): it
    /// goes to session 0 as an event of the badge. True: it is not the window owner's. Only a
    /// press that begins on the badge is: one while another press that began elsewhere is still
    /// down (a drag across the badge, a second button) is the app's. A press held as the badge
    /// came reaches it as no press at all: its release is the app's, as its press was.
    fn badge_pressed(&mut self, hid: Id, event: &RawEvent, payload: &[u8]) -> bool {
        let Some(crate::HalEvent::MouseDown { x, y, button, .. }) = event.decode(payload) else { return false };
        let Some(w) = self.session(HOST).and_then(|s| s.windows.get(HOST, hid).ok()) else { return false };
        let Some((badge, [bx, by, bw, bh])) = w.val.badge_hover.filter(|_| w.val.badge_press) else { return false };
        let (fx, fy) = (x as f32, y as f32);
        if !(fx >= bx && fy >= by && fx < bx + bw && fy < by + bh) {
            return false;
        }
        let held = w.val.buttons_down & !button;
        if held != 0 {
            eprintln!("makepad-hal: a press on window {}'s badge is the app's: a press that began elsewhere is still down (buttons {held:#x})", hid.index);
            return false;
        }
        let mut copy = *event;
        copy.window = badge;
        self.to_session(HOST, |q| {
            copy.data = q.put_bytes(payload);
            q.push(copy);
        });
        true
    }

    /// The pointer over lent window `hid`'s hover badge (`window_style::BADGE_HOVER`): session 0
    /// gets a copy of each move over it (as an event of the badge) and a `MouseLeave` of it when
    /// the pointer leaves it or the window. The badge never takes input: every event still goes
    /// on to the window's owner (a press, a scroll and the caption question there are the app's).
    fn badge_hover(&mut self, hid: Id, event: &RawEvent, payload: &[u8]) {
        use crate::events::event_tag as tag;
        if !matches!(event.tag, tag::MouseMove | tag::MouseLeave) {
            return;
        }
        let Some(w) = self.sessions.get_mut(&HOST).and_then(|s| s.windows.get_mut(HOST, hid).ok()) else { return };
        let Some((badge, [bx, by, bw, bh])) = w.val.badge_hover else { return };
        let (x, y) = match event.decode(payload) {
            Some(crate::HalEvent::MouseMove { x, y, .. } | crate::HalEvent::MouseLeave { x, y, .. }) => (x, y),
            _ => return,
        };
        let (fx, fy) = (x as f32, y as f32);
        let inside = event.tag == tag::MouseMove && fx >= bx && fy >= by && fx < bx + bw && fy < by + bh;
        let left = w.val.badge_hovered && !inside;
        w.val.badge_hovered = inside;
        if inside {
            let mut copy = *event;
            copy.window = badge;
            self.to_session(HOST, |q| {
                copy.data = q.put_bytes(payload);
                q.push(copy);
            });
        } else if left {
            self.to_session(HOST, |q| q.mouse_leave(badge, x, y));
        }
    }

    /// Objects alive of one kind, summed over all sessions.
    pub fn count(&self, kind: Kind) -> usize {
        self.sessions
            .values()
            .map(|s| match kind {
                Kind::Texture => s.textures.len(),
                Kind::Buffer => s.buffers.len(),
                Kind::Pipeline => s.pipelines.len(),
                Kind::Window => s.windows.len(),
                // no table: the backend's pools are rows only
                Kind::Backend => 0,
            })
            .sum()
    }
}

#[test]
fn an_input_event_is_timed_once_by_the_first_frame_that_answers_it() {
    let mut stats = Stats::default();
    let frames = [(0, 50), (100, 400), (100, 400), (90, 500), (1_000, 900), (2_000, 2_100)];
    assert_eq!(frames.map(|(input, build)| stats.note_input_frame(input, build)), [None, Some(300), None, None, None, Some(100)]);
    assert_eq!((stats.input_frames, stats.input_ns_total, stats.input_ns_max), (2, 400, 300));
}

#[test]
fn recent_times_rank_the_newest_window() {
    let mut t = RecentTimes::default();
    assert_eq!(t.percentile_ns(95), None);
    t.push(7_000);
    assert_eq!((t.percentile_ns(50), t.percentile_ns(99)), (Some(7_000), Some(7_000)));
    for us in 1..=1_000u64 { t.push(us * 1_000); }
    // 745..=1000 are left.
    assert_eq!(t.percentile_ns(95), Some((744 + 244) * 1_000));
    assert_eq!(t.percentile_ns(100), Some(1_000_000));
    t.push(u64::MAX);
    assert_eq!(t.percentile_ns(100), Some(u64::from(u32::MAX) * 1_000));
}

#[cfg(test)]
mod texture_kind_tests {
    use super::*;

    fn tex(w: u32, h: u32, layers: u32, fmt: u32, usage: u16) -> TextureObj {
        TextureObj { format: fmt, w, h, depth: layers, mips: 1, usage, bytes: 0, imported: false, uploaded: 0, lent: None }
    }

    #[test]
    fn six_square_colour_layers_are_a_cube_unless_made_as_an_array() {
        assert!(tex(64, 64, 6, format::BGRA8, usage::SAMPLED).is_cube());
        assert!(!tex(64, 64, 6, format::BGRA8, usage::SAMPLED | usage::ARRAY).is_cube());
        for depth in [1, 6] {
            let volume = tex(64, 64, depth, format::RGBA8, usage::SAMPLED | usage::VOLUME);
            assert!(volume.is_volume() && !volume.is_cube());
        }
        assert!(!tex(64, 32, 6, format::BGRA8, usage::SAMPLED).is_cube());
        assert!(!tex(64, 64, 4, format::BGRA8, usage::SAMPLED).is_cube());
        assert!(!tex(64, 64, 6, format::DEPTH32F, usage::SAMPLED).is_cube());
    }
}

#[cfg(test)]
mod embedded_ring_tests {
    use super::*;
    use crate::events::HalEvent;

    const WIN: Id = Id { index: 0, gen: 1 };

    fn child_window(world: &mut World) -> (u32, u32) {
        let parent = world.open_session(1, 0, true, 1.0);
        let child = world.open_session(2, parent, false, 1.0);
        world.create_embedded(child, WIN, window_kind::NORMAL, Id::NONE, [0.0, 0.0, 200.0, 100.0], 0).unwrap();
        (parent, child)
    }

    fn alias(world: &World, child: u32) -> Id {
        world.session(child).unwrap().windows.get(child, WIN).unwrap().val.embedded.unwrap().alias
    }

    /// What the parent's alias samples: (child texture, w, h).
    fn shown(world: &World, parent: u32, alias: Id) -> (Id, u32, u32) {
        let t = &world.session(parent).unwrap().textures.get(parent, alias).unwrap().val;
        (t.lent.as_ref().unwrap().tex, t.w, t.h)
    }

    fn draw(world: &mut World, child: u32, frame: u64) -> Id {
        world.embedded_target(child, WIN, frame, 0).unwrap()
    }

    fn done(world: &mut World, child: u32, frame: u64) {
        world.frame_done(child, WIN, target::WINDOW, frame, 0, 0, [0.0; 2]);
    }

    /// The parent's queued ChildWindow (alias, w, h) and ChildFrame (alias, frame) events.
    fn parent_news(world: &mut World, parent: u32) -> Vec<(u16, Id, u64)> {
        let mut news = Vec::new();
        world.session_mut(parent).unwrap().events.drain_with(|e, payload| match e.decode(payload) {
            Some(HalEvent::ChildWindow { texture, w, h, .. }) => news.push((e.tag, texture, (w as u64) << 32 | h as u64)),
            Some(HalEvent::ChildFrame { texture, frame, .. }) => news.push((e.tag, texture, frame)),
            _ => {}
        });
        news
    }

    #[test]
    fn a_resize_keeps_the_shown_surface_until_a_frame_at_the_new_size_completes() {
        let mut world = World::new();
        let (parent, child) = child_window(&mut world);
        let alias = alias(&world, child);
        let first = draw(&mut world, child, 1);
        done(&mut world, child, 1);
        assert_eq!(shown(&world, parent, alias), (first, 200, 100));
        parent_news(&mut world, parent);
        assert!(world.resize_embedded(child, WIN, [300.0, 150.0], 1.0, 0));
        assert_eq!(shown(&world, parent, alias), (first, 200, 100), "the parent samples the old surface on");
        assert!(world.session(child).unwrap().textures.get(child, first).is_ok());
        let next = draw(&mut world, child, 2);
        assert_ne!(next, first);
        assert_eq!(shown(&world, parent, alias).0, first, "a frame in flight at the new size shows nothing yet");
        assert!(world.take_retired_surfaces().is_empty());
        assert!(parent_news(&mut world, parent).is_empty(), "no size change before the new size has a frame");
        done(&mut world, child, 2);
        assert_eq!(shown(&world, parent, alias), (next, 300, 150));
        assert_eq!(world.take_retired_surfaces(), [(child, first)]);
        assert!(world.session(child).unwrap().textures.get(child, first).is_err());
        use crate::events::event_tag::{ChildFrame, ChildWindow};
        assert_eq!(parent_news(&mut world, parent), [(ChildWindow, alias, 300 << 32 | 150), (ChildFrame, alias, 2)],
            "the same alias at its new size, announced right before the frame");
    }

    #[test]
    fn a_child_that_always_has_a_frame_queued_still_shows_its_new_size() {
        let mut world = World::new();
        let (parent, child) = child_window(&mut world);
        let alias = alias(&world, child);
        let first = draw(&mut world, child, 1);
        draw(&mut world, child, 2);
        done(&mut world, child, 1);
        assert_eq!(shown(&world, parent, alias), (first, 200, 100));
        assert!(world.resize_embedded(child, WIN, [300.0, 150.0], 1.0, 0));
        let next = draw(&mut world, child, 3);
        done(&mut world, child, 2);
        assert_eq!(shown(&world, parent, alias), (first, 200, 100), "the old size's last frame shows nothing new");
        draw(&mut world, child, 4);
        done(&mut world, child, 3);
        assert_eq!(shown(&world, parent, alias), (next, 300, 150), "frame 4 is still in flight");
        assert_eq!(world.take_retired_surfaces(), [(child, first)]);
        draw(&mut world, child, 5);
        done(&mut world, child, 4);
        assert_eq!(shown(&world, parent, alias), (next, 300, 150));
    }

    #[test]
    fn a_three_slot_ring_never_draws_into_the_shown_surface() {
        let mut world = World::new();
        world.surfaces = SurfaceSpec { slots: 3, ..Default::default() };
        let (parent, child) = child_window(&mut world);
        let alias = alias(&world, child);
        let a = draw(&mut world, child, 1);
        done(&mut world, child, 1);
        let b = draw(&mut world, child, 2);
        assert_ne!(b, a, "frame 2 draws beside the shown frame 1");
        let c = draw(&mut world, child, 3);
        assert!(c != a && c != b, "one surface shown and two frames in flight: three surfaces");
        assert_eq!(shown(&world, parent, alias).0, a);
        done(&mut world, child, 3);
        assert_eq!(shown(&world, parent, alias).0, c, "the newest completed frame shows");
        assert_eq!(draw(&mut world, child, 4), a, "the ring reuses its free surface");
        assert!(world.take_retired_surfaces().is_empty(), "turning the ring frees nothing");
        // one slot (the default): one surface per window, drawn where the parent samples
        let mut single = World::new();
        let (_, child) = child_window(&mut single);
        let only = draw(&mut single, child, 1);
        done(&mut single, child, 1);
        assert_eq!(draw(&mut single, child, 2), only);
    }

    #[test]
    fn ring_surfaces_never_take_the_ids_of_lent_aliases_in_their_table() {
        let mut world = World::new();
        world.surfaces = SurfaceSpec { slots: 3, ..Default::default() };
        let (_, child) = child_window(&mut world);
        // the font service lends its atlases into the child's table from the same lent range
        let lent = LentRef { child: HOST, tex: Id::new(7, 1), window: Id::NONE };
        let atlas = TextureObj { format: format::BGRA8, w: 64, h: 64, depth: 1, mips: 1, usage: usage::SAMPLED, bytes: 0, imported: false, uploaded: 0, lent: Some(lent) };
        let aliases: Vec<Id> = (0..2 * SURFACE_INDICES).map(|_| {
            let alias = world.alloc_lent();
            world.session_mut(child).unwrap().textures.insert(child, alias, HOST, atlas.clone()).unwrap();
            alias
        }).collect();
        // a ring of three slots, then a resize: every render target the window takes
        draw(&mut world, child, 1);
        done(&mut world, child, 1);
        let mut targets = vec![draw(&mut world, child, 2), draw(&mut world, child, 3)];
        assert!(world.resize_embedded(child, WIN, [300.0, 150.0], 1.0, 0));
        targets.push(draw(&mut world, child, 4));
        let s = world.session(child).unwrap();
        for target in targets {
            assert!(!aliases.iter().any(|a| a.index == target.index), "render target {target:?} took an alias's index");
        }
        for alias in aliases {
            assert_eq!(s.textures.get(child, alias).ok().and_then(|e| e.val.lent), Some(lent), "alias {alias:?} still stands for the atlas");
        }
    }

    #[test]
    fn embedded_frames_start_on_the_compositors_beat() {
        let mut world = World::new();
        let (parent, child) = child_window(&mut world);
        let period = world.embedded_frame_ns(child);
        assert_eq!(world.embedded_beat_after(child, 5_000), 5_000 + period, "no beat yet: one period on");
        world.session_mut(parent).unwrap().events.frame_ready(WIN, 1_000_000_000);
        assert_eq!(world.embedded_beat_after(child, 1_000_000_000 + 10), 1_000_000_000 + period);
        assert_eq!(world.embedded_beat_after(child, 1_000_000_000 - 10), 1_000_000_000);
        assert_eq!(world.embedded_beat_after(child, 1_000_000_000 + 3 * period), 1_000_000_000 + 4 * period, "a beat itself is past");
    }

    /// A parent's ended domains can be launched again, the newest of them; with the parent they
    /// all go. One that runs is never forgotten.
    #[test]
    fn ended_domains_are_forgotten() {
        let mut world = World::new();
        let w = &mut world;
        let desktop = w.open_session(1, HOST, true, 1.0);
        let runs = w.start_domain(desktop, 0, "runs".into(), String::new()).domain;
        let ended: Vec<u32> = (0..ENDED_DOMAINS as u32 + 2).map(|n| {
            let id = w.start_domain(desktop, n, "app".into(), String::new()).domain;
            assert!(w.finish_close(id, CloseAs::Crash("crashed".into())));
            id
        }).collect();
        assert!(w.domain(ended[0]).is_none() && w.domain(ended[1]).is_none());
        assert_eq!(w.domains_of(desktop).len(), ENDED_DOMAINS + 1);
        assert!(w.relaunch_domain(ended[1]).is_none());
        assert_eq!(w.relaunch_domain(ended[2]).unwrap().app, "app");
        assert_eq!(w.domain(runs).unwrap().state, domain_state::COMPILING);
        for id in [runs, ended[2], desktop] { assert!(w.finish_close(id, CloseAs::Quit)); }
        assert!(w.domains_of(desktop).is_empty());
        assert!(w.ended.is_empty(), "nor what the sessions' views show of them");
    }
}
