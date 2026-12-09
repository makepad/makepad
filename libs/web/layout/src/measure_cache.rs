#![forbid(unsafe_code)]
//! Per-box layout caches for one layout pass, keyed by the exact bits of every input.
//!
//! Grid row sizing and flex basis measurement probe the same item at the same
//! constraints at every level of a nested tree. Without a cache a nested grid lays its
//! whole subtree out again for each ancestor, 2^depth times.
//!
//! [`MeasureCache`] keeps the measurement of a box (border-box size, margins, baselines,
//! whether its height was definite) under a [`MeasureKey`]: one inline slot, then an
//! 8-slot CLOCK table on the heap once a second distinct key arrives. [`IntrinsicCache`]
//! keeps intrinsic widths measured at a given height or bounds, on the heap only once
//! such a query happens. Keys compare `f32` inputs by their bits: `-0.0` and `+0.0` are
//! distinct keys and a NaN finds the entry stored under its own bits.
//!
//! A result is a function of its key only when the layout reads no other state. A
//! subgrid reads its parent's tracks through `grid_subgrid`'s inherited binding; query
//! containers, vertical writing modes and table cells go through their own paths.
//! [`cacheable`] leaves those boxes out, and a box whose margins and floats may interact
//! with its parent's (`!independent`) is never cached.

use crate::bfc::{Constraint, Ctx, Pass, WidthMode};
use crate::box_tree::{BoxKind, BoxNode};
use crate::paintable::{Collapse, Frag};
use makepad_web_types::{EdgeSizes, Size};
use std::cell::Cell;

/// A fixed table of eight entries evicted by the CLOCK (second chance) policy.
#[derive(Clone)]
pub(crate) struct Clock8<K: Copy + Eq, V: Copy> {
    entries: [Option<(K, V)>; 8],
    used_mask: u8,
    clock: u8,
}

impl<K: Copy + Eq, V: Copy> Clock8<K, V> {
    pub(crate) fn new() -> Self {
        Self { entries: [None; 8], used_mask: 0, clock: 0 }
    }

    /// Looks `key` up and marks its slot recently used.
    pub(crate) fn get(&mut self, key: &K) -> Option<V> {
        let i = self.entries.iter().position(|e| e.as_ref().is_some_and(|(k, _)| k == key))?;
        self.used_mask |= 1 << i;
        self.entries[i].map(|(_, v)| v)
    }

    pub(crate) fn insert(&mut self, key: K, val: V) {
        let slot = self.entries.iter().position(|e| e.as_ref().is_some_and(|(k, _)| *k == key))
            .or_else(|| self.entries.iter().position(Option::is_none));
        if let Some(i) = slot {
            self.entries[i] = Some((key, val));
            self.used_mask |= 1 << i;
            return;
        }
        // Every slot is taken: clear used bits until the hand finds one without.
        while self.used_mask & (1 << self.clock) != 0 {
            self.used_mask &= !(1 << self.clock);
            self.clock = (self.clock + 1) & 7;
        }
        self.entries[usize::from(self.clock)] = Some((key, val));
        self.used_mask |= 1 << self.clock;
        self.clock = (self.clock + 1) & 7;
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.iter().flatten().count()
    }
}

fn bits(v: Option<f32>) -> u32 {
    v.map_or(0, f32::to_bits)
}

/// Which entry point produced a measurement: the same constraint means different
/// things to a grid item (edges on the grid's inline size, ratio transfer) and to a
/// plain box.
#[derive(Clone, Copy)]
pub(crate) enum Entry {
    /// `bfc::measure_intrinsic_height`: edges resolved on `cb_width`.
    Bfc = 0,
    /// `grid_wm::layout_grid_item`: edges resolved on the grid's inline size.
    GridItem = 1,
}

/// Every input of a box's measurement, with each `f32` as its bits.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct MeasureKey([u32; 8]);

impl MeasureKey {
    const STRETCH: u32 = 0;
    const FIT_CONTENT: u32 = 1;
    const FORCED: u32 = 2;
    const HAS_CB_HEIGHT: u32 = 1 << 2;
    const HAS_FORCED_HEIGHT: u32 = 1 << 3;
    const HAS_CB_INLINE: u32 = 1 << 4;
    const IGNORE_RATIO: u32 = 1 << 5;
    const INTRINSIC_HEIGHT: u32 = 1 << 6;
    const FORCED_WIDTH_DEFINITE: u32 = 1 << 7;
    const CB_WIDTH_DEFINITE: u32 = 1 << 8;
    const KEEP_EDGES: u32 = 1 << 9;
    const INDEPENDENT: u32 = 1 << 10;
    /// The entry has baselines (a full layout, or a measurement asked for them).
    const BASELINES: u32 = 1 << 11;
    const DEFER_BALANCE: u32 = 1 << 12;
    const SPLIT_SPACES: u32 = 1 << 13;
    const ENTRY_SHIFT: u32 = 14;

    pub(crate) fn new(ctx: &Ctx<'_>, c: &Constraint, entry: Entry, cb_inline: Option<f32>, pass: Pass) -> Self {
        let (tag, forced_w) = match c.width {
            WidthMode::Stretch => (Self::STRETCH, None),
            WidthMode::FitContent => (Self::FIT_CONTENT, None),
            WidthMode::Forced(w) => (Self::FORCED, Some(w)),
        };
        let flag = |on: bool, bit: u32| if on { bit } else { 0 };
        let flags = tag
            | flag(c.cb_height.is_some(), Self::HAS_CB_HEIGHT)
            | flag(c.forced_height.is_some(), Self::HAS_FORCED_HEIGHT)
            | flag(cb_inline.is_some(), Self::HAS_CB_INLINE)
            | flag(pass.ignore_ratio, Self::IGNORE_RATIO)
            | flag(pass.intrinsic_height, Self::INTRINSIC_HEIGHT)
            | flag(pass.forced_width_definite, Self::FORCED_WIDTH_DEFINITE)
            | flag(pass.cb_width_definite, Self::CB_WIDTH_DEFINITE)
            | flag(pass.keep_edges, Self::KEEP_EDGES)
            | flag(c.independent, Self::INDEPENDENT)
            | flag(!pass.measure_only || pass.needs_baselines, Self::BASELINES)
            | flag(ctx.clamp.defer_balance, Self::DEFER_BALANCE)
            | flag(ctx.clamp.split_spaces, Self::SPLIT_SPACES)
            | (entry as u32) << Self::ENTRY_SHIFT;
        Self([
            flags,
            bits(forced_w),
            c.cb_width.to_bits(),
            bits(c.cb_height),
            bits(c.forced_height),
            bits(cb_inline),
            ctx.viewport.width.to_bits(),
            ctx.viewport.height.to_bits(),
        ])
    }

    fn has_baselines(&self) -> bool {
        self.0[0] & Self::BASELINES != 0
    }

    fn with_baselines(mut self) -> Self {
        self.0[0] |= Self::BASELINES;
        self
    }
}

/// What a caller that only measures a box reads of its fragment.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) struct MeasureVal {
    size: [f32; 2],
    /// Top, right, bottom, left.
    margin: [f32; 4],
    baselines: [f32; 2],
    flags: u8,
}

impl MeasureVal {
    const FIRST: u8 = 1;
    const LAST: u8 = 2;
    const DEFINITE: u8 = 4;

    pub(crate) fn of(f: &Frag<'_>) -> Self {
        let m = f.margin;
        let flag = |on: bool, bit: u8| if on { bit } else { 0 };
        Self {
            size: [f.size.width, f.size.height],
            margin: [m.top, m.right, m.bottom, m.left],
            baselines: [f.first_baseline.unwrap_or(0.0), f.last_baseline.unwrap_or(0.0)],
            flags: flag(f.first_baseline.is_some(), Self::FIRST) | flag(f.last_baseline.is_some(), Self::LAST)
                | flag(f.definite_height, Self::DEFINITE),
        }
    }

    /// A fragment carrying the measurement only: no children, lines or out-of-flow boxes.
    pub(crate) fn frag<'a>(&self, b: &BoxNode<'_>) -> Frag<'a> {
        let mut f = Frag::new(b);
        let [top, right, bottom, left] = self.margin;
        f.size = Size::new(self.size[0], self.size[1]);
        f.margin = EdgeSizes { top, right, bottom, left };
        f.mt = Collapse::of(top);
        f.mb = Collapse::of(bottom);
        f.first_baseline = (self.flags & Self::FIRST != 0).then_some(self.baselines[0]);
        f.last_baseline = (self.flags & Self::LAST != 0).then_some(self.baselines[1]);
        f.definite_height = self.flags & Self::DEFINITE != 0;
        f
    }
}

/// Measurements of one box: an inline slot holding the most recent entry, and a CLOCK
/// table on the heap from the second distinct key on.
#[derive(Default)]
pub(crate) struct MeasureCache {
    fast: Cell<Option<(MeasureKey, MeasureVal)>>,
    extra: Cell<Option<Box<Clock8<MeasureKey, MeasureVal>>>>,
}

impl MeasureCache {
    pub(crate) fn get(&self, key: &MeasureKey) -> Option<MeasureVal> {
        if let Some((k, v)) = self.fast.get() {
            if k == *key {
                return Some(v);
            }
        }
        let mut extra = self.extra.take()?;
        let hit = extra.get(key);
        self.extra.set(Some(extra));
        if let Some(v) = hit {
            self.fast.set(Some((*key, v)));
        }
        hit
    }

    pub(crate) fn insert(&self, key: MeasureKey, val: MeasureVal) {
        let mut extra = self.extra.take();
        if extra.is_none() {
            if let Some((k, v)) = self.fast.get().filter(|(k, _)| *k != key) {
                let mut table = Box::new(Clock8::new());
                table.insert(k, v);
                extra = Some(table);
            }
        }
        if let Some(table) = extra.as_mut() {
            table.insert(key, val);
        }
        self.extra.set(extra);
        self.fast.set(Some((key, val)));
    }

    /// True once a second distinct key moved the entries to the heap.
    #[cfg(test)]
    fn spilled(&self) -> bool {
        let extra = self.extra.take();
        let spilled = extra.is_some();
        self.extra.set(extra);
        spilled
    }
}

/// The intrinsic width queries that take a height or bounds.
#[derive(Clone, Copy)]
pub(crate) enum IntrinsicKind {
    /// `intrinsic_content_widths_with_own_h`.
    OwnH = 0,
    /// `grid::intrinsic_grid_with_bounds`.
    GridBounds = 1,
    /// `intrinsic_flex_with_cb`.
    FlexCb = 2,
    /// `outer_intrinsic_widths_in`.
    OuterIn = 3,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct IntrinsicKey {
    kind: u8,
    /// Presence of each argument (bits 0-4), then the clamp context (bits 5-6).
    flags: u8,
    /// The arguments' bits, then the viewport's.
    args: [u32; 7],
}

impl IntrinsicKey {
    fn new(ctx: &Ctx<'_>, kind: IntrinsicKind, args: [Option<f32>; 5]) -> Self {
        let mut flags = 0u8;
        let mut out = [0u32; 7];
        for (i, a) in args.iter().enumerate() {
            flags |= u8::from(a.is_some()) << i;
            out[i] = bits(*a);
        }
        flags |= u8::from(ctx.clamp.defer_balance) << 5 | u8::from(ctx.clamp.split_spaces) << 6;
        out[5] = ctx.viewport.width.to_bits();
        out[6] = ctx.viewport.height.to_bits();
        Self { kind: kind as u8, flags, args: out }
    }
}

/// Intrinsic widths of one box under parameterized queries, on the heap from the first one.
#[derive(Default)]
pub(crate) struct IntrinsicCache(Cell<Option<Box<Clock8<IntrinsicKey, (f32, f32)>>>>);

impl IntrinsicCache {
    fn get(&self, key: &IntrinsicKey) -> Option<(f32, f32)> {
        let mut table = self.0.take()?;
        let hit = table.get(key);
        self.0.set(Some(table));
        hit
    }

    fn insert(&self, key: IntrinsicKey, val: (f32, f32)) {
        let mut table = self.0.take().unwrap_or_else(|| Box::new(Clock8::new()));
        table.insert(key, val);
        self.0.set(Some(table));
    }
}

#[cfg(test)]
thread_local! {
    /// Turns every cache and measure-only shortcut off, for comparing against plain layout.
    static BYPASS: Cell<bool> = const { Cell::new(false) };
}

#[inline]
pub(crate) fn enabled() -> bool {
    #[cfg(test)]
    {
        !BYPASS.get()
    }
    #[cfg(not(test))]
    {
        true
    }
}

/// Whether a box's layout and intrinsic widths depend only on their arguments.
pub(crate) fn cacheable(b: &BoxNode<'_>) -> bool {
    !b.has_stretch_adjoin_dep
        && !matches!(b.kind, BoxKind::TableCell { .. })
        && !b.style.box_style.is_query_container()
        && !b.style.inherited.writing_mode().is_vertical()
        && !crate::grid_subgrid::is_subgrid(b)
}

/// Lays `b` out through `run`, or answers a measurement from `b`'s cache. With
/// `pass.measure_only` the caller reads only the measurement (and baselines when
/// `pass.needs_baselines`): a hit returns a fragment without children. A full layout
/// returns `run`'s fragment and records its measurement for later probes.
pub(crate) fn layout_cached<'a>(
    ctx: &mut Ctx<'_>,
    b: &'a BoxNode<'a>,
    c: &Constraint,
    entry: Entry,
    cb_inline: Option<f32>,
    pass: Pass,
    run: impl FnOnce(&mut Ctx<'_>, Pass) -> Frag<'a>,
) -> Frag<'a> {
    if !enabled() {
        return run(ctx, Pass { measure_only: false, needs_baselines: false, ..pass });
    }
    if !c.independent || pass.keep_edges || !cacheable(b) {
        return run(ctx, pass);
    }
    let key = MeasureKey::new(ctx, c, entry, cb_inline, pass);
    if pass.measure_only {
        // A full layout's entry also answers a probe that does not need baselines.
        let hit = b.measured.get(&key)
            .or_else(|| (!key.has_baselines()).then(|| b.measured.get(&key.with_baselines())).flatten());
        if let Some(v) = hit {
            return v.frag(b);
        }
    }
    let frag = run(ctx, pass);
    b.measured.insert(key, MeasureVal::of(&frag));
    frag
}

/// Intrinsic widths of `b` from `run`, cached under `kind` and its arguments.
pub(crate) fn intrinsic_cached(
    ctx: &mut Ctx<'_>,
    b: &BoxNode<'_>,
    kind: IntrinsicKind,
    args: [Option<f32>; 5],
    run: impl FnOnce(&mut Ctx<'_>) -> (f32, f32),
) -> (f32, f32) {
    if !enabled() || !cacheable(b) {
        return run(ctx);
    }
    let key = IntrinsicKey::new(ctx, kind, args);
    if let Some(v) = b.intrinsic_keyed.get(&key) {
        return v;
    }
    let v = run(ctx);
    b.intrinsic_keyed.insert(key, v);
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{compute_layout_profiled, LayoutInputNode, LayoutProfile, PaintableTree};
    use makepad_web_css::{
        AlignItems, AlignSelf, ComputedStyle, Display, FlexDirection, JustifyItems, LengthOrAuto,
        LengthPercentage, TrackBreadth, TrackEntry, TrackSize,
    };
    use makepad_web_types::FixedTextMeasurer;

    fn ctx(measurer: &mut FixedTextMeasurer) -> Ctx<'_> {
        Ctx { measurer, viewport: Size::new(1280.0, 800.0), clamp: Default::default(), fonts: Default::default() }
    }

    fn key(ctx: &Ctx<'_>, cb_width: f32) -> MeasureKey {
        let c = Constraint { cb_width, cb_height: None, width: WidthMode::FitContent, forced_height: None, independent: true };
        MeasureKey::new(ctx, &c, Entry::GridItem, Some(cb_width), Pass { measure_only: true, ..Pass::default() })
    }

    fn val(height: f32) -> MeasureVal {
        MeasureVal { size: [10.0, height], margin: [0.0; 4], baselines: [0.0; 2], flags: 0 }
    }

    #[test]
    fn measure_clock8_caches_multiple_probe_sizes_with_clock_eviction_and_exact_bit_keys() {
        // CLOCK: a full table evicts the first slot whose used bit is clear, and a hit
        // gives its entry a second chance.
        let mut clock = Clock8::<u32, u32>::new();
        for k in 0..8 {
            clock.insert(k, k * 10);
        }
        assert_eq!(clock.len(), 8, "eight distinct keys fill the table");
        assert_eq!(clock.get(&5), Some(50), "every inserted key is found");
        clock.insert(8, 80);
        assert_eq!(clock.get(&0), None, "with every used bit set the sweep wraps and evicts the hand's slot");
        assert_eq!(clock.get(&8), Some(80), "the new key takes the evicted slot");
        assert_eq!(clock.get(&1), Some(10), "a hit sets the used bit of slot 1");
        clock.insert(9, 90);
        assert_eq!(clock.get(&1), Some(10), "the recently used entry survives the next eviction");
        assert_eq!(clock.get(&2), None, "the hand evicts the first entry without its used bit");
        assert_eq!(clock.len(), 8, "eviction keeps the table full, never larger");
        clock.insert(9, 91);
        assert_eq!((clock.get(&9), clock.len()), (Some(91), 8), "re-inserting a key updates it in place");

        // Keys compare the bits of every f32 input.
        let mut m = FixedTextMeasurer;
        let cx = ctx(&mut m);
        assert_ne!(key(&cx, 0.0), key(&cx, -0.0), "-0.0 and +0.0 are distinct keys");
        assert_eq!(key(&cx, f32::NAN), key(&cx, f32::NAN), "a NaN key equals itself by its bits");
        assert_ne!(key(&cx, f32::NAN), key(&cx, f32::from_bits(0x7fc0_0001)), "NaN payloads stay distinct");
        assert_ne!(key(&cx, f32::INFINITY), key(&cx, f32::NEG_INFINITY), "the infinities are distinct keys");
        let full = key(&cx, 1.0).with_baselines();
        assert!(!key(&cx, 1.0).has_baselines() && full.has_baselines(), "a probe without baselines keys apart from a full layout");

        // One inline slot, the heap only from the second distinct key on.
        let cache = MeasureCache::default();
        assert!(!cache.spilled() && cache.get(&key(&cx, 0.0)).is_none(), "an unmeasured box holds nothing");
        cache.insert(key(&cx, 0.0), val(1.0));
        cache.insert(key(&cx, 0.0), val(1.0));
        assert!(!cache.spilled(), "one key, even inserted twice, needs no heap table");
        let probes = [0.0, -0.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 7.5];
        for (i, &w) in probes.iter().enumerate() {
            cache.insert(key(&cx, w), val(i as f32));
        }
        assert!(cache.spilled(), "a second distinct key moves the entries to the heap");
        for (i, &w) in probes.iter().enumerate() {
            assert_eq!(cache.get(&key(&cx, w)), Some(val(i as f32)), "probe {i} ({w}) finds its own entry");
        }
        assert_eq!(cache.fast.get().map(|e| e.1), Some(val(5.0)), "the inline slot mirrors the last hit");
        cache.insert(key(&cx, 0.0), val(9.0));
        assert_eq!(cache.get(&key(&cx, 7.5)), Some(val(5.0)), "a table hit refreshes the inline slot");
        assert_eq!(cache.get(&key(&cx, 0.0)), Some(val(9.0)), "an update reaches the heap table too");

        let intrinsic = IntrinsicCache::default();
        let k = IntrinsicKey::new(&cx, IntrinsicKind::OwnH, [Some(-0.0), None, None, None, None]);
        let k2 = IntrinsicKey::new(&cx, IntrinsicKind::OwnH, [Some(0.0), None, None, None, None]);
        let k3 = IntrinsicKey::new(&cx, IntrinsicKind::OuterIn, [Some(0.0), None, None, None, None]);
        intrinsic.insert(k, (1.0, 2.0));
        assert_eq!((intrinsic.get(&k), intrinsic.get(&k2), intrinsic.get(&k3)), (Some((1.0, 2.0)), None, None),
            "intrinsic keys separate the signed zeros and the query kinds");

        let sizes = [
            std::mem::size_of::<BoxNode<'static>>(),
            std::mem::size_of::<MeasureCache>(),
            std::mem::size_of::<IntrinsicCache>(),
            std::mem::size_of::<Cell<Option<([f32; 3], f32)>>>(),
        ];
        eprintln!("size_of BoxNode={} MeasureCache={} IntrinsicCache={} (single-slot measured was {})",
            sizes[0], sizes[1], sizes[2], sizes[3]);
        assert_eq!(sizes[2], std::mem::size_of::<usize>(), "the intrinsic cache is one pointer until used");
        assert!(sizes[1] <= 88, "the measure cache is one inline entry and one pointer: {}", sizes[1]);
    }

    fn tracks(entries: [TrackSize; 2]) -> Vec<TrackEntry> {
        entries.into_iter().map(TrackEntry::Size).collect()
    }

    fn text_block(id: &mut u32, style: ComputedStyle, text: &str) -> LayoutInputNode {
        let (block, words) = (*id, *id + 1);
        *id += 2;
        LayoutInputNode::element(block, "div", style, vec![LayoutInputNode::text(words, text)])
    }

    /// A leaf of one of four kinds: a stretched row flexbox, a column flexbox with a
    /// flexible item, a block whose child takes a percentage of its height, and a
    /// baseline-aligned block.
    fn leaf(id: &mut u32, kind: u32) -> LayoutInputNode {
        let words = ["Rust programming language systems reliability", "memory safety", "performance"];
        let this = *id;
        *id += 1;
        let mut style = ComputedStyle::default();
        let mut child = ComputedStyle::default();
        child.box_style.padding.left = LengthPercentage::Px(4.0);
        let children = match kind {
            0 => {
                style.box_style.display = Display::Flex;
                style.box_style.align_items = AlignItems::Stretch;
                vec![text_block(id, child, words[0])]
            }
            1 => {
                style.box_style.display = Display::Flex;
                style.box_style.flex_direction = FlexDirection::Column;
                let mut grow = child.clone();
                grow.box_style.flex_grow = 1.0;
                grow.box_style.flex_basis = LengthOrAuto::px(0.0);
                vec![text_block(id, child, words[1]), text_block(id, grow, words[0])]
            }
            2 => {
                child.box_style.display = Display::Block;
                child.box_style.height = LengthOrAuto::Length(LengthPercentage::Percent(50.0));
                vec![text_block(id, child, words[2]), text_block(id, ComputedStyle::default(), words[0])]
            }
            _ => {
                style.box_style.align_self = AlignSelf::Baseline;
                vec![text_block(id, child, words[1])]
            }
        };
        LayoutInputNode::element(this, "div", style, children)
    }

    fn nested_grid(id: &mut u32, depth: u32, fanout: u32) -> LayoutInputNode {
        if depth == 0 {
            let kind = *id % 4;
            return leaf(id, kind);
        }
        let this = *id;
        *id += 1;
        let mut style = ComputedStyle::default();
        style.box_style.display = Display::Grid;
        style.box_style.align_items = AlignItems::Stretch;
        style.box_style.justify_items = JustifyItems::Stretch;
        style.box_style.grid_template_columns = tracks([
            TrackSize::Single(TrackBreadth::Auto),
            TrackSize::MinMax(TrackBreadth::Length(LengthPercentage::Px(0.0)), TrackBreadth::Fr(1.0)),
        ]);
        style.box_style.grid_template_rows = tracks([TrackSize::Single(TrackBreadth::Auto), TrackSize::Single(TrackBreadth::Auto)]);
        let children = (0..fanout).map(|_| nested_grid(id, depth - 1, fanout)).collect();
        LayoutInputNode::element(this, "div", style, children)
    }

    fn layout(root: &LayoutInputNode, bypass: bool) -> (PaintableTree, LayoutProfile) {
        BYPASS.set(bypass);
        let mut profile = LayoutProfile::default();
        let tree = compute_layout_profiled(root, Size::new(1280.0, 800.0), &mut FixedTextMeasurer, Some(&mut profile));
        BYPASS.set(false);
        (tree, profile)
    }

    #[test]
    fn nested_grid_layout_avoids_exponential_remeasurement_and_matches_uncached_exactly() {
        let (depth, fanout) = (5, 3);
        let mut id = 1;
        let mut body = ComputedStyle::default();
        body.box_style.width = LengthOrAuto::px(960.0);
        let root = LayoutInputNode::element(100_000, "body", body, vec![nested_grid(&mut id, depth, fanout)]);
        let grids: u32 = (0..depth).map(|d| fanout.pow(d)).sum();
        let leaves = fanout.pow(depth);

        let (cached, fast) = layout(&root, false);
        let (plain, slow) = layout(&root, true);
        assert!(cached == plain, "cached layout differs from plain layout");
        assert!(cached.nodes.len() as u32 > grids + leaves, "every box is laid out: {}", cached.nodes.len());
        let boxes = |p: &LayoutProfile| p.bfc_boxes + p.flex_boxes + p.grid_boxes + p.ifc_boxes + p.table_boxes;
        // Each grid is measured once in its parent's row sizing and laid out once at its
        // final row height; plain layout repeats both for every ancestor.
        assert!(fast.grid_boxes <= 2 * grids, "grid layouts stay linear: {} for {grids} grids", fast.grid_boxes);
        assert!(boxes(&fast) <= 12 * (grids + leaves), "all layouts stay linear: {}", boxes(&fast));
        eprintln!("nested grid layouts: cached grid={} all={}, plain grid={} all={}",
            fast.grid_boxes, boxes(&fast), slow.grid_boxes, boxes(&slow));
        // Plain layout repeats both for every ancestor level: (2 * fanout)^depth per level.
        assert!(slow.grid_boxes > 3 * fast.grid_boxes, "the tree exercises nested re-measurement: {} vs {}",
            slow.grid_boxes, fast.grid_boxes);
        let (again, _) = layout(&root, false);
        assert!(again == cached, "a second pass over a fresh box tree gives the same layout");
    }

    #[test]
    fn stretch_adjoin_mutation_does_not_return_stale_intrinsic_width() {
        // Horizontal grid (200px col x 100px row) -> grid item (height: 100%)
        // -> borderless block (width: max-content; height: 100px)
        // -> block-level square image (width: auto; height: stretch; margin-top: 20px).
        // Pass 1 computes 80px before stretch_adjoin is set; Pass 2 must compute 100px,
        // matching uncached layout rather than returning a stale 80px cached width.
        let mut img_style = ComputedStyle::default();
        img_style.box_style.display = Display::Block;
        img_style.box_style.width = LengthOrAuto::Auto;
        img_style.box_style.height = LengthOrAuto::Stretch(None);
        img_style.box_style.margin.top = LengthOrAuto::px(20.0);
        let mut img = LayoutInputNode::element(4, "img", img_style, Vec::new());
        if let LayoutInputNode::Element { intrinsic_size, natural, .. } = &mut img {
            *intrinsic_size = Some(Size::new(50.0, 50.0));
            *natural = Some(crate::NaturalDims { width: Some(50.0), height: Some(50.0), ratio: Some(1.0) });
        }

        let mut inner_block = ComputedStyle::default();
        inner_block.box_style.display = Display::Block;
        inner_block.box_style.width = LengthOrAuto::MaxContent;
        inner_block.box_style.height = LengthOrAuto::px(100.0);
        let inner = LayoutInputNode::element(3, "div", inner_block, vec![img]);

        let mut item_style = ComputedStyle::default();
        item_style.box_style.display = Display::Block;
        item_style.box_style.height = LengthOrAuto::Length(LengthPercentage::Percent(100.0));
        let item = LayoutInputNode::element(2, "div", item_style, vec![inner]);

        let mut grid_style = ComputedStyle::default();
        grid_style.box_style.display = Display::Grid;
        grid_style.box_style.grid_template_columns = vec![TrackEntry::Size(TrackSize::Single(TrackBreadth::Length(LengthPercentage::Px(200.0))))];
        grid_style.box_style.grid_template_rows = vec![TrackEntry::Size(TrackSize::Single(TrackBreadth::Length(LengthPercentage::Px(100.0))))];
        let root = LayoutInputNode::element(1, "div", grid_style, vec![item]);

        let (cached, _) = layout(&root, false);
        let (plain, _) = layout(&root, true);
        assert!(cached == plain, "cached layout must match plain layout after stretch_adjoin updates");
        let inner_node = cached.nodes.iter().find(|n| n.id == Some(crate::LayoutNodeId(3))).expect("inner block");
        assert!((inner_node.border_box.width - 100.0).abs() < 0.01, "expected 100px width, got {}", inner_node.border_box.width);
    }
}
