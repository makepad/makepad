#![forbid(unsafe_code)]
//! Offscreen targets of effects, kept from frame to frame ([`EffectCache`]).
//!
//! An effect that needs its content in a target of its own (a filter, a backdrop filter, a
//! mask, a clip path, a group opacity) is drawn once and composited from that target for as
//! long as nothing its pixels follow changes. The cache does not look into a target: all a
//! target's pixels follow is in its [`EffectKey`], so a changed dependency is a different key
//! and the old target simply stops being asked for. An effect over a live picture has no
//! such key and is never kept ([`block_backing`]).
//!
//! A key is kept the second frame in a row it is asked for. An effect that changes every
//! frame asks under a new key each time, so it is drawn straight and takes no room.
//!
//! The byte budget bounds what is held between frames. Room is made by dropping the targets
//! used longest ago; one a draw of the current frame reads is never dropped. A target that
//! finds no room, or is larger than the whole budget, is handed back to be drawn from once:
//! the effect still shows, and is redrawn each frame until there is room.
//!
//! Cost: a lookup, an insert and each eviction are O(log targets). A frame start is O(keys
//! missed in the last two frames).

use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, HashMap};
use std::hash::{Hash, Hasher};

use crate::wt::{EffectValue, ExternalSurfaceId, FilterOp, PaintBlock, PaintBlockId, Rect, SceneResource};

/// Everything the pixels of one effect's target follow.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct EffectKey {
    pub placement_id: u64,
    /// The block's ink: a block that is repainted gets a new id.
    pub block_id: PaintBlockId,
    /// The effect's kind and every amount of it ([`DepHasher`]).
    pub effect_params_hash: u64,
    /// The content the block draws from outside itself ([`block_backing`]).
    pub resource_gen: u64,
    /// The rest: the transform and clip the target was drawn under, its sub-pixel phase, and
    /// the keys of the effects drawn into it.
    pub backing_dep_hash: u64,
    pub target_size_px: (u32, u32),
    /// The device pixels per CSS px the target was drawn at, as `f32` bits.
    pub dpi_bits: u32,
}

impl EffectKey {
    /// The key of `effect` over `block`, for a target of `target_size_px` drawn at `dpi`.
    /// `drawn_under` folds what the target was drawn under ([`EffectKey::backing_dep_hash`]);
    /// a scroll or a transform that only moves the finished target is no part of it.
    ///
    /// `None` when the block shows a live picture ([`block_backing`]).
    pub fn of(placement_id: u64, block: &PaintBlock, effect: &EffectValue, drawn_under: u64, target_size_px: (u32, u32),
        dpi: f32, surface_rev: impl Fn(ExternalSurfaceId) -> Option<u64>) -> Option<Self> {
        Some(Self {
            placement_id,
            block_id: block.block_id,
            effect_params_hash: DepHasher::new().effect(effect).finish(),
            resource_gen: block_backing(block, surface_rev)?,
            backing_dep_hash: drawn_under,
            target_size_px,
            dpi_bits: dpi.to_bits(),
        })
    }
}

/// Folds dependencies into one of a key's hashes. A float goes in by its bits: values that
/// draw the same hash the same.
#[derive(Default)]
pub struct DepHasher(DefaultHasher);

impl DepHasher {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn word(mut self, value: u64) -> Self {
        value.hash(&mut self.0);
        self
    }

    pub(crate) fn value(mut self, value: impl Hash) -> Self {
        value.hash(&mut self.0);
        self
    }

    pub fn floats(mut self, values: &[f32]) -> Self {
        values.len().hash(&mut self.0);
        for value in values { value.to_bits().hash(&mut self.0); }
        self
    }

    pub fn rect(self, rect: Rect) -> Self {
        self.floats(&[rect.x, rect.y, rect.width, rect.height])
    }

    pub fn filters(mut self, ops: &[FilterOp]) -> Self {
        ops.len().hash(&mut self.0);
        for op in ops {
            self = match op {
                FilterOp::Blur(sigma) => self.word(0).floats(&[*sigma]),
                FilterOp::ColorMatrix(matrix) => self.word(1).floats(matrix),
                FilterOp::DropShadow { offset, blur, color } => {
                    color.hash(&mut self.0);
                    self.word(2).floats(&[offset.x, offset.y, *blur])
                }
            };
        }
        self
    }

    /// An effect node's whole value.
    pub fn effect(mut self, value: &EffectValue) -> Self {
        (value.blend, value.isolate).hash(&mut self.0);
        self.floats(&[value.opacity]).filters(&value.filters).filters(&value.backdrop_filters)
    }

    pub fn finish(self) -> u64 {
        self.0.finish()
    }
}

/// The [`EffectKey::resource_gen`] of an effect over `block`: every picture and font the
/// block draws, at the revision it draws them. `surface_rev` is the content revision a host
/// canvas shows now.
///
/// `None` when the block's pixels change with no revision to key on, so that an effect over
/// it is drawn each frame: it shows a video or a child document, or a canvas of unknown
/// revision.
pub fn block_backing(block: &PaintBlock, surface_rev: impl Fn(ExternalSurfaceId) -> Option<u64>) -> Option<u64> {
    let mut deps = DepHasher::new();
    for entry in &block.resource_gens {
        let rev = match entry.resource {
            SceneResource::Surface(ExternalSurfaceId::Video(_) | ExternalSurfaceId::Embedded(_)) => return None,
            SceneResource::Surface(surface) => surface_rev(surface)?,
            SceneResource::Image(_) | SceneResource::Svg(_) => 0,
        };
        entry.hash(&mut deps.0);
        deps = deps.word(rev);
    }
    for font in &block.fonts { font.hash(&mut deps.0); }
    Some(deps.finish())
}

struct Entry<T> {
    target: T,
    bytes: u64,
    /// When it was last used: its place in `order`, and the frame.
    tick: u64,
    frame: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EffectCacheStats {
    pub hits: u64,
    pub misses: u64,
    pub inserts: u64,
    pub evictions: u64,
    /// Targets handed back: asked for in one frame only so far.
    pub unsettled: u64,
    /// Targets handed back: larger than the whole budget.
    pub oversize: u64,
    /// Targets handed back: every kept target is read by the current frame.
    pub crowded: u64,
}

/// The kept effect targets of a compositor, of every placement it draws.
pub struct EffectCache<T> {
    budget: u64,
    bytes: u64,
    frame: u64,
    tick: u64,
    entries: HashMap<EffectKey, Entry<T>>,
    /// The kept keys by last use, oldest first.
    order: BTreeMap<u64, EffectKey>,
    /// Keys asked for and not kept: first and latest consecutive requests.
    missed: HashMap<EffectKey, [u64; 2]>,
    /// Some target found no room this frame, and whether that was the case the frame before.
    short: bool,
    was_short: bool,
    stats: EffectCacheStats,
}

impl<T> EffectCache<T> {
    pub fn new(budget_bytes: u64) -> Self {
        Self {
            budget: budget_bytes, bytes: 0, frame: 0, tick: 0, entries: HashMap::new(), order: BTreeMap::new(),
            missed: HashMap::new(), short: false, was_short: false, stats: EffectCacheStats::default(),
        }
    }

    pub fn budget(&self) -> u64 {
        self.budget
    }

    /// Changes the budget. A smaller one drops targets no draw of this frame reads, now.
    pub fn set_budget(&mut self, budget_bytes: u64) {
        self.budget = budget_bytes;
        self.evict_to(budget_bytes);
    }

    /// The bytes of the kept targets.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn stats(&self) -> EffectCacheStats {
        self.stats
    }

    /// A new frame's draws begin: the targets the last frame read may be dropped again.
    pub fn begin_frame(&mut self) {
        if self.short != self.was_short {
            if self.short {
                makepad_widgets::log!("web renderer: effect targets exceed the {} byte budget; some effects are redrawn each frame", self.budget);
            } else {
                makepad_widgets::log!("web renderer: effect targets fit their budget again");
            }
        }
        (self.was_short, self.short) = (self.short, false);
        self.frame += 1;
        let frame = self.frame;
        self.missed.retain(|_, [_, latest]| *latest + 1 >= frame);
    }

    /// The target kept under `key`. Reading it holds it for the rest of the frame.
    pub fn get(&mut self, key: &EffectKey) -> Option<&T> {
        self.get_if(key, |_| true)
    }

    /// A caller with additional proof of identity can refuse a stale target
    /// before it is counted as a hit or pinned for this frame.
    pub(crate) fn get_if(&mut self, key: &EffectKey, valid: impl FnOnce(&T) -> bool) -> Option<&T> {
        use std::collections::hash_map::Entry as MapEntry;
        let entry = match self.entries.entry(*key) {
            MapEntry::Occupied(slot) => {
                if valid(&slot.get().target) { Some(slot.into_mut()) } else {
                    let entry = slot.remove();
                    self.order.remove(&entry.tick);
                    self.bytes -= entry.bytes;
                    self.stats.evictions += 1;
                    None
                }
            }
            MapEntry::Vacant(_) => None,
        };
        let Some(entry) = entry else {
            self.stats.misses += 1;
            let frame = self.frame;
            self.missed.entry(*key).or_insert([frame, frame])[1] = frame;
            return None;
        };
        self.tick += 1;
        self.order.remove(&entry.tick);
        self.order.insert(self.tick, *key);
        (entry.tick, entry.frame) = (self.tick, self.frame);
        self.stats.hits += 1;
        Some(&entry.target)
    }

    /// Avoid even building a pass record on the first miss.
    pub(crate) fn settled(&mut self, key: &EffectKey) -> bool {
        if !self.missed.get(key).is_some_and(|[first, _]| *first < self.frame) {
            self.stats.unsettled += 1;
            return false;
        }
        true
    }

    /// Keeps `target`, of `bytes`, drawn for `key` after [`Self::get`] found none. `Err`
    /// hands it back: draw from it once and let it go.
    pub fn insert(&mut self, key: EffectKey, target: T, bytes: u64) -> Result<&T, T> {
        if !self.settled(&key) { return Err(target); }
        if bytes > self.budget {
            self.stats.oversize += 1;
            self.short = true;
            return Err(target);
        }
        self.evict_to(self.budget - bytes);
        if self.bytes + bytes > self.budget {
            self.stats.crowded += 1;
            self.short = true;
            return Err(target);
        }
        self.missed.remove(&key);
        self.tick += 1;
        self.bytes += bytes;
        self.order.insert(self.tick, key);
        self.stats.inserts += 1;
        let entry = Entry { target, bytes, tick: self.tick, frame: self.frame };
        Ok(&self.entries.entry(key).or_insert(entry).target)
    }

    /// Drops the targets used longest ago that no draw of this frame reads, until at most
    /// `room` bytes are held or only this frame's are left.
    fn evict_to(&mut self, room: u64) {
        while self.bytes > room {
            if self.evict_oldest().is_none() { break; }
        }
    }

    fn evict_oldest(&mut self) -> Option<T> {
        let (&tick, &key) = self.order.iter().next()?;
        // Ticks grow with use: from the first target this frame read on, all were.
        if self.entries.get(&key)?.frame == self.frame { return None; }
        self.order.remove(&tick);
        let entry = self.entries.remove(&key)?;
        self.bytes -= entry.bytes;
        self.stats.evictions += 1;
        Some(entry.target)
    }

    /// The caller can invalidate a recording independently of its key, e.g.
    /// when a draw list was explicitly asked to record again.
    pub(crate) fn retain(&mut self, mut keep: impl FnMut(&EffectKey, &T) -> bool) {
        self.entries.retain(|key, entry| {
            if keep(key, &entry.target) { return true; }
            // Remember the previous frame's request across pixel invalidation.
            // An identical request can retain its fresh recording immediately.
            if entry.frame + 1 == self.frame {
                self.missed.insert(*key, [entry.frame; 2]);
            }
            self.order.remove(&entry.tick);
            self.bytes -= entry.bytes;
            self.stats.evictions += 1;
            false
        });
    }

    /// The currently drawn uncached targets also spend the pool's byte
    /// and pass allowances. Evict idle entries until both fit what is left.
    pub(crate) fn trim_passes(&mut self, bytes: u64, limit: usize, keep: impl Fn(&T) -> bool,
        count: impl Fn(&T) -> usize) -> usize {
        let mut total = 0;
        self.retain(|_, target| {
            if !keep(target) { return false; }
            total += count(target);
            true
        });
        while self.bytes > bytes || total > limit {
            let Some(target) = self.evict_oldest() else { break };
            total -= count(&target);
        }
        total
    }

    /// Drops everything kept for `placement_id`: its document went away, and the next one
    /// numbers its blocks anew.
    pub fn forget(&mut self, placement_id: u64) {
        let (order, bytes) = (&mut self.order, &mut self.bytes);
        self.entries.retain(|key, entry| {
            if key.placement_id != placement_id { return true; }
            order.remove(&entry.tick);
            *bytes -= entry.bytes;
            false
        });
        self.missed.retain(|key, _| key.placement_id != placement_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wt::{
        BlendMode, CanvasHandle, Color, ImageHandle, InternedFontId, LayoutBoxId, Point, PropertyRef, ResourceGenRef,
        SurfaceId, VideoHandle,
    };

    fn key(block: u64) -> EffectKey {
        EffectKey {
            placement_id: 1, block_id: PaintBlockId(block), effect_params_hash: 0, resource_gen: 0, backing_dep_hash: 0,
            target_size_px: (64, 64), dpi_bits: 1f32.to_bits(),
        }
    }

    fn got(cache: &mut EffectCache<&'static str>, block: u64) -> Option<&'static str> {
        cache.get(&key(block)).copied()
    }

    /// Asks for `key` in two frames and keeps a target of `bytes` named `name` in the second.
    fn keep(cache: &mut EffectCache<&'static str>, key: EffectKey, name: &'static str, bytes: u64) -> bool {
        assert!(cache.get(&key).is_none());
        cache.begin_frame();
        assert!(cache.get(&key).is_none());
        cache.insert(key, name, bytes).is_ok()
    }

    #[test]
    fn redraw_replaces_a_settled_effect_without_a_second_warmup() {
        let mut cache = EffectCache::new(1024);
        let k = key(1);
        assert!(keep(&mut cache, k, "old", 300));
        cache.begin_frame();
        cache.retain(|_, _| false);
        assert_eq!(cache.bytes(), 0);
        assert_eq!(cache.get(&k), None);
        assert_eq!(cache.insert(k, "redrawn", 400), Ok(&"redrawn"));
        let changed = EffectKey { resource_gen: 2, ..k };
        assert_eq!(cache.get(&changed), None);
        assert_eq!(cache.insert(changed, "new image", 300), Err("new image"));
        cache.begin_frame();
        assert_eq!(cache.get(&k), Some(&"redrawn"));
        cache.begin_frame();
        cache.retain(|_, _| false);
        cache.begin_frame();
        assert_eq!(cache.get(&k), None);
        assert_eq!(cache.insert(k, "after gap", 300), Err("after gap"));
    }

    #[test]
    fn scratch_pressure_reclaims_idle_effects_before_live_ones() {
        let mut cache = EffectCache::new(1024);
        assert!(keep(&mut cache, key(1), "offscreen", 300));
        assert!(keep(&mut cache, key(2), "live", 400));
        assert_eq!(cache.trim_passes(512, 8, |_| true, |_| 2), 2);
        assert_eq!(cache.bytes(), 400);
        assert_eq!(cache.trim_passes(0, 0, |_| true, |_| 2), 2);
        assert_eq!(got(&mut cache, 2), Some("live"));
        cache.begin_frame();
        assert_eq!(cache.trim_passes(512, 1, |_| true, |_| 2), 0);
        assert_eq!(cache.bytes(), 0);
    }

    #[test]
    fn effect_cache_keeps_a_target_from_its_second_frame_and_never_a_changing_one() {
        let mut cache = EffectCache::new(1000);
        assert_eq!(cache.get(&key(1)), None);
        assert_eq!(cache.insert(key(1), "first", 100), Err("first"), "asked for in one frame only");
        cache.begin_frame();
        assert_eq!(cache.get(&key(1)), None);
        assert_eq!(cache.insert(key(1), "second", 100), Ok(&"second"));
        cache.begin_frame();
        assert_eq!(cache.get(&key(1)), Some(&"second"));

        // An animated blur asks under a new key each frame: drawn straight every time.
        for frame in 0..10u64 {
            let moving = EffectKey { effect_params_hash: DepHasher::new().filters(&[FilterOp::Blur(frame as f32)]).finish(), ..key(2) };
            assert_eq!(cache.get(&moving), None);
            assert_eq!(cache.insert(moving, "blur", 100), Err("blur"));
            cache.begin_frame();
        }
        // A key asked for, left out for a frame and asked for again starts over.
        assert_eq!(cache.get(&key(3)), None);
        cache.begin_frame();
        cache.begin_frame();
        assert_eq!(cache.get(&key(3)), None);
        assert_eq!(cache.insert(key(3), "late", 100), Err("late"));

        let stats = cache.stats();
        assert_eq!((stats.hits, stats.inserts, stats.unsettled, stats.evictions), (1, 1, 12, 0));
        assert_eq!((cache.len(), cache.bytes()), (1, 100));
    }

    #[test]
    fn effect_cache_any_changed_dependency_is_another_target() {
        let mut cache = EffectCache::new(10_000);
        let base = key(1);
        assert!(keep(&mut cache, base, "base", 10));
        let changed = [
            EffectKey { placement_id: 2, ..base },
            EffectKey { block_id: PaintBlockId(2), ..base },
            EffectKey { effect_params_hash: 1, ..base },
            EffectKey { resource_gen: 1, ..base },
            EffectKey { backing_dep_hash: 1, ..base },
            EffectKey { target_size_px: (64, 65), ..base },
            EffectKey { dpi_bits: 2f32.to_bits(), ..base },
        ];
        for other in changed {
            assert_eq!(cache.get(&other), None, "{other:?}");
        }
        assert_eq!(cache.get(&base), Some(&"base"));

        // The hashes tell amounts, kinds and order apart.
        let blur = |sigma: f32| DepHasher::new().filters(&[FilterOp::Blur(sigma)]).finish();
        let shadow = |color| DepHasher::new().filters(&[FilterOp::DropShadow { offset: Point::new(1.0, 2.0), blur: 3.0, color }]).finish();
        let effect = |opacity: f32, blend| DepHasher::new().effect(&EffectValue { opacity, blend, ..Default::default() }).finish();
        assert_eq!(blur(2.0), blur(2.0));
        assert_ne!(blur(2.0), blur(2.5));
        assert_ne!(shadow(Color::rgb(0, 0, 0)), shadow(Color::rgb(0, 0, 1)));
        assert_ne!(effect(0.5, BlendMode::Normal), effect(0.25, BlendMode::Normal));
        assert_ne!(effect(0.5, BlendMode::Normal), effect(0.5, BlendMode::Multiply));
        assert_ne!(DepHasher::new().floats(&[1.0]).floats(&[]).finish(), DepHasher::new().floats(&[]).floats(&[1.0]).finish());
        assert_ne!(DepHasher::new().rect(Rect::new(0.0, 0.0, 1.0, 1.0)).finish(), DepHasher::new().rect(Rect::new(0.5, 0.0, 1.0, 1.0)).finish());
    }

    #[test]
    fn effect_cache_holds_its_budget_by_dropping_what_was_used_longest_ago() {
        let mut cache = EffectCache::new(300);
        for (block, name) in [(1, "a"), (2, "b"), (3, "c")] {
            assert!(keep(&mut cache, key(block), name, 100));
        }
        cache.begin_frame();
        assert_eq!(cache.get(&key(1)), Some(&"a"), "read again: b is now the oldest");
        assert!(keep(&mut cache, key(4), "d", 150));
        assert_eq!((got(&mut cache, 2), got(&mut cache, 3)), (None, None), "150 bytes need two of the old targets gone");
        assert_eq!((got(&mut cache, 1), got(&mut cache, 4)), (Some("a"), Some("d")));
        assert_eq!((cache.bytes(), cache.stats().evictions), (250, 2));

        // A smaller budget drops what the frame does not read, at once.
        cache.begin_frame();
        assert_eq!(cache.get(&key(4)), Some(&"d"));
        cache.set_budget(200);
        assert_eq!((cache.len(), cache.bytes()), (1, 150));
        // A document that went away takes its targets with it.
        let elsewhere = EffectKey { placement_id: 9, ..key(1) };
        assert!(keep(&mut cache, elsewhere, "e", 50));
        cache.forget(1);
        assert_eq!((cache.len(), cache.bytes(), cache.get(&elsewhere)), (1, 50, Some(&"e")));
    }

    #[test]
    fn effect_cache_never_drops_what_the_frame_reads_and_hands_back_what_cannot_fit() {
        let mut cache = EffectCache::new(200);
        assert!(keep(&mut cache, key(1), "a", 100));
        assert!(keep(&mut cache, key(2), "b", 100));
        // Both are read this frame; a third target finds no room and neither is dropped.
        cache.begin_frame();
        assert_eq!((got(&mut cache, 1), got(&mut cache, 2)), (Some("a"), Some("b")));
        assert_eq!(cache.get(&key(3)), None);
        cache.begin_frame();
        assert_eq!((got(&mut cache, 1), got(&mut cache, 2)), (Some("a"), Some("b")));
        assert_eq!(cache.get(&key(3)), None);
        assert_eq!(cache.insert(key(3), "c", 100), Err("c"), "handed back to draw from once");
        assert_eq!((cache.len(), cache.bytes(), cache.stats().crowded, cache.stats().evictions), (2, 200, 1, 0));
        // It keeps asking, and gets in the frame one of the others is no longer read.
        cache.begin_frame();
        assert_eq!(cache.get(&key(1)), Some(&"a"));
        assert_eq!(cache.get(&key(3)), None);
        assert_eq!(cache.insert(key(3), "c", 100), Ok(&"c"));
        assert_eq!(cache.get(&key(2)), None, "b made room");

        // Larger than the whole budget: never kept, and nothing is dropped for it.
        assert!(!keep(&mut cache, key(5), "huge", 201));
        assert_eq!((cache.len(), cache.stats().oversize), (2, 1));
        // The same target fits a budget raised for it.
        cache.set_budget(1000);
        cache.begin_frame();
        assert_eq!(cache.get(&key(5)), None);
        assert_eq!(cache.insert(key(5), "huge", 201), Ok(&"huge"));
        assert_eq!(cache.bytes(), 401);
    }

    #[test]
    fn effect_cache_live_pictures_have_no_key() {
        let block = |resources: Vec<ResourceGenRef>, fonts: Vec<InternedFontId>| PaintBlock {
            block_id: PaintBlockId(1), stacking_owner: LayoutBoxId { slot: 0, gen: 0 }, property: PropertyRef::default(),
            local_bounds: Rect::ZERO, items: Vec::new(), text: String::new(), fonts, resource_gens: resources, subplan_3d: None,
        };
        let drawn = |resource, gen| ResourceGenRef { resource, gen };
        let image = |gen| drawn(SceneResource::Image(ImageHandle(4)), gen);
        let canvas = drawn(SceneResource::Surface(ExternalSurfaceId::Canvas(CanvasHandle(5))), 1);
        let font = |catalog_gen| InternedFontId { catalog_gen, index: 2 };
        let none = |_: ExternalSurfaceId| None;

        let still = block_backing(&block(vec![image(3)], vec![font(1)]), none);
        assert!(still.is_some());
        assert_eq!(still, block_backing(&block(vec![image(3)], vec![font(1)]), none));
        assert_ne!(still, block_backing(&block(vec![image(4)], vec![font(1)]), none), "the picture was put again");
        assert_ne!(still, block_backing(&block(vec![image(3)], vec![font(2)]), none), "the fonts changed");
        // A canvas is keyed by the revision it shows, and by nothing when that is unknown.
        let shows = |rev: u64| block_backing(&block(vec![canvas], Vec::new()), |_| Some(rev));
        assert!(shows(7).is_some() && shows(7) == shows(7) && shows(7) != shows(8));
        assert_eq!(block_backing(&block(vec![canvas], Vec::new()), none), None);
        // A video and a child document change with no revision at all.
        for live in [ExternalSurfaceId::Video(VideoHandle(6)), ExternalSurfaceId::Embedded(SurfaceId(7))] {
            assert_eq!(block_backing(&block(vec![image(3), drawn(SceneResource::Surface(live), 1)], Vec::new()), |_| Some(1)), None);
        }
    }
}
