use crate::scan::ScanSpawned;
use {
    crate::{
        animator::AnimatorImpl,
        event::{DigitId, FingerCancelEvent, ScrollDirection, ScrollEvent, ScrollPhase, TouchState, TAP_COUNT_DISTANCE},
        flat_list::WidgetItem,
        makepad_derive_widget::*,
        makepad_draw::*,
        next_frame_gate::NextFrameGate,
        scroll_bar::{ScrollAxis, ScrollBar, ScrollBarAction},
        scroll_motion::{
            drag_origin, estimate_release_velocity, press_settles_finger_scroll, push_sample,
            touch_drag_slop, touch_fling_limits,
            rubber_band_bounce, soften_bounce_velocity, stretch_displayed, stretch_raw, Fling,
            FrameClock, MomentumStream, ScrollSample, CATCH_PRESS_WINDOW, FLING_BOOST_MAX_DWELL,
            FLING_DECEL_RATE_PER_MS, FLING_MIN_TOTAL_DELTA, PER_FRAME_TO_PER_SECOND,
            RUBBER_BAND_TOUCH_RANGE,
        },
        widget::*,
        widget_async::CxSplashVmExt,
        widget_tree::CxWidgetExt,
    },
    std::ops::Range,
};

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    // The quad one continuation row is drawn with. It carries no colours of
    // its own, so nothing anybody can see is drawn until a list says what its
    // ruling is.
    set_type_default() do #(DrawFillerQuad::script_shader(vm)){
        ..mod.draw.DrawQuad
        color_row: uniform(#0000)
        color_row_alt: uniform(#0000)
        pixel: fn() {
            return self.color_row.mix(self.color_row_alt, self.alternate)
        }
    }

    mod.widgets.PortalListBase = #(PortalList::register_widget(vm))

    mod.widgets.PortalList = set_type_default() do mod.widgets.PortalListBase {
        width: Fill
        height: Fill
        capture_overload: true
        scroll_bar: mod.widgets.ScrollBar {}
        flow: Down

        // The ruling the continuation rows carry on with: the same theme pair
        // every other ruled list in the library stripes by, so a list whose
        // own rows use the house colours agrees with its own filler for free.
        // Drawn only when `filler_rows` is on, which it is not by default.
        filler +: {
            color_row: theme.color_bg_even
            color_row_alt: theme.color_bg_odd
        }

        // The kinetic knobs, restated here so the design overlay can reach
        // them. A `#[live]` default alone gives the panel a value with no
        // bounds, so it renders as a bare number with no scrubber; the
        // bounds live in the annotation, and the annotation lives in the
        // DSL. These are the only such knobs the overlay can reach at all:
        // it expands an object one level, so a View's `scroll_bars.` rows
        // stop at the bar itself, while this list's are its own fields.
        /** the slowest release that still throws the list 0.05..2 step 0.05 */
        flick_scroll_minimum: 0.2
        /** the fastest a hard flick may throw it 20..600 step 10 */
        flick_scroll_maximum: 240.0
        // Interpolated rather than copied: the default is one number in
        // scroll_motion.rs and restating it here by hand is how the two
        // quietly stop agreeing.
        /** how fast a flick runs down, per millisecond 0.98..0.9999 step 0.0005 */
        fling_decel: #(crate::scroll_motion::FLING_DECEL_RATE_PER_MS)
        /** rubber-band past the top edge 0..1 step 1 */
        bounce_at_start: true
        /** rubber-band past the bottom edge 0..1 step 1 */
        bounce_at_end: true
        /** how fast the tail follows new content 0.05..1 step 0.05 */
        smooth_tail_speed: 0.25
        // Named here only so the panel can say what they are. Both are read
        // by nothing: a knob that silently does nothing is worse than one
        // that says it does nothing.
        /** DEAD: the fling speed comes from the measured release now */
        flick_scroll_scaling: 0.005
        /** DEAD: the run-down rate is fling_decel now */
        flick_scroll_decay: 0.97
    }
}

/// The maximum number of items that will be shown as part of a smooth scroll animation.
const SMOOTH_SCROLL_MAXIMUM_WINDOW: usize = 20;

/// How many frames a `smooth_scroll_to_end` animation takes, whatever the
/// distance, so a long list doesn't crawl at a fixed pixels-per-frame rate.
const SMOOTH_SCROLL_TO_END_FRAMES: f64 = 24.0;
/// How close (in pixels) a smooth scroll's target has to get to its goal for the scroll to finish.
///
/// This keeps float drift from making the scroll creep along forever.
const SMOOTH_SCROLL_TOLERANCE: f64 = 0.1;
/// How far past the end of the viewport an item can end and still count as fitting.
///
/// This absorbs float drift from adding up item sizes.
const VIEWPORT_END_TOLERANCE: f64 = 1.0;

/// Returns how far one frame of a smooth scroll moves the list (positive moves the content down).
///
/// The step is at most `speed`, and brings the target's `top` toward `goal` without passing it.
/// Both are measured from the viewport's top. Returns `None` once the target is at `goal`, or if
/// the list can't scroll any further that way.
fn smooth_scroll_step(
    top: f64,
    goal: f64,
    speed: f64,
    at_start: bool,
    at_end: bool,
) -> Option<f64> {
    let remaining = goal - top;
    let blocked = if remaining > 0.0 { at_start } else { at_end };
    (remaining.abs() > SMOOTH_SCROLL_TOLERANCE && !blocked)
        .then(|| remaining.max(-speed).min(speed))
}

/// The quad one continuation row is drawn with.
///
/// `alternate` is `0.0` on an even row index and `1.0` on an odd one, which is
/// the parity a host's own row background stripes by, so the ruling carries on
/// in the colour the next real row would have had.
#[derive(Script, ScriptHook)]
#[repr(C)]
struct DrawFillerQuad {
    #[deref]
    draw_super: DrawQuad,
    #[live]
    alternate: f32,
}

/// The most continuation rows one draw will put in the gap. A pitch smaller
/// than [`FILLER_MIN_PITCH`] is refused outright, so this only ever bites on a
/// viewport tall enough to want hundreds of rows, where the ones past it are
/// off screen anyway.
const MAX_FILLER_ROWS: usize = 256;

/// The smallest gap worth ruling, and the smallest row pitch worth ruling it
/// with, in pixels. Below either, the filler draws nothing: sub-pixel rows are
/// a hairline of the wrong colour, not a table.
const FILLER_MIN_PITCH: f64 = 0.5;

/// Where a short list's continuation rows go, relative to the viewport's own
/// start along the scroll axis.
#[derive(Clone, Copy, Debug, PartialEq)]
struct FillerBand {
    /// The edge of the content the rows continue from.
    origin: f64,
    /// How much room there is to rule.
    gap: f64,
    /// `1` when the rows run on past the content, `-1` when they run back
    /// before it.
    step: isize,
}

/// How many continuation rows fit in a gap, and how tall the last one is.
#[derive(Clone, Copy, Debug, PartialEq)]
struct FillerRun {
    /// The number of rows to draw, the last of them clamped.
    rows: usize,
    /// The size of the final row, which is what was left over.
    last: f64,
}

/// Everything the continuation rows need, worked out while the drawn rows are
/// still on hand and used once the borrow on them is released.
#[derive(Clone, Copy)]
struct FillerPlan {
    /// The viewport the rows run inside.
    viewport: Rect,
    /// Which way they run, from where, and how far.
    band: FillerBand,
    /// One row's size along the scroll axis, taken from the row the filler
    /// continues from: this list has no uniform row height, so the pitch can
    /// only come from a row that was actually measured.
    pitch: f64,
    /// The index of that row, which is where the striping's parity continues
    /// from.
    from_index: usize,
}

#[doc(hidden)]
pub enum ScrollState {
    Stopped,
    Drag {
        samples: Vec<ScrollSample>,
        /// The initial touch position along the scroll axis at FingerDown.
        initial_abs: f64,
        /// Whether this drag has exceeded the minimum threshold to be treated
        /// as scroll rather than a tap. Until committed, no scroll deltas are applied.
        committed: bool,
        /// Whether the press has traveled the tap distance our way, so it's a scroll and not a tap.
        /// Unlike `committed`, a press away from interactive items doesn't start out with it.
        has_traveled: bool,
    },
    Flick {
        /// The momentum-fling animation state (native iOS-style exponential decay,
        /// frame-rate-independent). Shared with ScrollBar via [`crate::scroll_motion`]
        /// so every scrollable widget decelerates identically.
        fling: Fling,
        next_frame: NextFrame,
        /// True while the fling is pinned at a non-bouncing edge: it keeps
        /// decaying silently (no movement, no redraws, presses are ordinary
        /// clicks), and resumes if content grows past the edge — the same
        /// contract as `MomentumStream::Pinned`, so a touch flick also
        /// continues naturally through pagination.
        parked: bool,
    },
    Pulldown {
        next_frame: NextFrame,
        /// Overscroll offset when the bounce began.
        x0: f64,
        /// Overscroll speed (px/s, positive into the overscroll) when the bounce began,
        /// carried in from the fling. Softened against the overscroll headroom on the
        /// bounce's first frame (see `scroll_motion::soften_bounce_velocity`).
        v0: f64,
        /// Jitter-smoothed animation time, started on the first bounce frame.
        clock: FrameClock,
        /// Whether this bounce is at the start (top) edge or the end (bottom) edge.
        at_start: bool,
        /// Whether a finger on the screen caused this bounce (touch/mouse drag or
        /// the flick it released), which springs back with the stronger iOS curve,
        /// rather than trackpad momentum (see `scroll_motion`).
        touch: bool,
    },
    ScrollingTo {
        target_id: usize,
        delta: f64,
        next_frame: NextFrame,
        /// Pixel offset from the top of the viewport where the target item's
        /// top edge should end up once scrolling completes.
        top_offset: f64,
        /// Whether this scroll goes to the end of the list instead of to the top of `target_id`.
        ///
        /// See `smooth_scroll_to_end()`. If the end moves during the scroll (e.g., new items get
        /// added), the scroll keeps going to the new end.
        to_end: bool,
        /// The list went out of sight mid-scroll, so the scroll waits for its next draw to finish.
        waits_for_draw: bool,
    },
    Tailing {
        next_frame: NextFrame,
        /// Current scroll velocity for smooth animation
        velocity: f64,
    },
}

/// Auto-scroll state while selecting text beyond viewport bounds
struct SelectScrollState {
    next_frame: NextFrame,
    last_abs: DVec2,
}

#[derive(Clone)]
enum ListDrawState {
    Begin,
    Down {
        index: usize,
        pos: f64,
        viewport: Rect,
    },
    Up {
        index: usize,
        pos: f64,
        /// Where the last drawn item in the range ends, if drawing down ran out of items.
        ///
        /// That usually means the list ends above the bottom of the viewport. `end()` then moves
        /// everything down so that item ends at the bottom of the viewport.
        list_bottom: Option<f64>,
        viewport: Rect,
    },
    DownAgain {
        index: usize,
        pos: f64,
        viewport: Rect,
    },
    End {
        viewport: Rect,
    },
}

#[derive(Clone, Debug, Default)]
pub enum PortalListAction {
    /// The viewport position or `at_end` state changed since the last settled
    /// draw. Emitted at most once per frame, from the draw, so every kind of
    /// scrolling (events, animations, draw-side renormalization, or content
    /// resizing) reports identically.
    Scroll,
    /// The start of the list is now on screen (within `reached_start_margin`
    /// items). Sent once; not repeated while the start stays on screen. Sent
    /// again after the start goes off screen and comes back, or after
    /// [`PortalListRef::forget_reached_edges`]. Infinite lists load more
    /// history when they get this.
    ReachedStart,
    /// The end of the list is now on screen (within `reached_end_margin`
    /// items); same behavior as [`Self::ReachedStart`].
    ReachedEnd,
    SmoothScrollReached,
    /// A primary click or tap on bare content. Empty list space has no item id.
    /// `taps` is the consecutive tap count at the press (one for a single click).
    ItemClicked {
        item_id: Option<usize>,
        abs: DVec2,
        taps: u32,
        /// Modifier keys held when the pointer was released.
        modifiers: KeyModifiers,
    },
    /// A secondary press or touch long-press on an item, in window coordinates.
    ItemContextMenu { item_id: usize, abs: DVec2 },
    #[default]
    None,
}

impl ListDrawState {
    fn is_down_again(&self) -> bool {
        matches!(self, Self::DownAgain { .. })
    }
}

struct AlignItem {
    align_range: TurtleAlignRange,
    size: Vec2d,
    /// Where the item is along the list, from the start of the viewport: where it got drawn,
    /// then where `end()` moved it to.
    shift: f64,
    index: usize,
}

/// An item that `keep_nearby_items` kept alive, but that wasn't drawn last time.
struct ParkedItem {
    item_id: usize,
    /// Whether it still needs an `Event::ClearHover`, since it left the viewport without its hover-outs.
    needs_clear_hover: bool,
    frame_gate: NextFrameGate,
}

/// Where an item was in a list's last draw (see [`PortalList::drawn_slot()`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DrawnSlot {
    /// Where the item's slot started along the list, from the start of the viewport.
    ///
    /// That's the outer edge of the item's margin, like [`PortalList::set_first_id_and_scroll()`] takes.
    pub start: f64,
    /// How much room the item took up along the list, margins included.
    pub size: f64,
}

/// Cache for computing average item height
#[derive(Default)]
struct HeightCache {
    /// Running sum of measured heights
    measured_sum: f64,
    /// Count of measured items
    measured_count: usize,
}

impl HeightCache {
    fn record_height(&mut self, height: f64) {
        self.measured_sum += height;
        self.measured_count += 1;
    }

    fn average(&self) -> f64 {
        if self.measured_count > 0 {
            self.measured_sum / self.measured_count as f64
        } else {
            30.0 // reasonable default
        }
    }

    fn _reset(&mut self) {
        self.measured_sum = 0.0;
        self.measured_count = 0;
    }
}

/// Fenwick tree (Binary Indexed Tree) for O(log n) prefix sum queries on item heights.
/// Enables fast mapping between virtual scroll position and item index.
struct HeightTree {
    /// 1-indexed tree array storing partial sums
    tree: Vec<f64>,
    /// Number of items
    size: usize,
    /// Default height for unmeasured items
    default_height: f64,
    /// Tracks which items have been measured
    measured: Vec<bool>,
}

impl HeightTree {
    /// Create a new tree for `size` items, all initialized to `default_height`
    fn new(size: usize, default_height: f64) -> Self {
        if size == 0 {
            return HeightTree {
                tree: Vec::new(),
                size: 0,
                default_height,
                measured: Vec::new(),
            };
        }

        // Build the tree with all items having default_height
        let mut tree = vec![0.0; size + 1]; // 1-indexed

        // Initialize: each position contributes default_height
        for i in 1..=size {
            tree[i] += default_height;
            let parent = i + (i & i.wrapping_neg());
            if parent <= size {
                tree[parent] += tree[i];
            }
        }

        HeightTree {
            tree,
            size,
            default_height,
            measured: vec![false; size],
        }
    }

    /// Lets `edit` change each item's height and whether it was measured, then sums the tree back up.
    ///
    /// This works on the tree in place in O(n), which beats updating lots of items one at a time.
    fn edit_heights(&mut self, edit: impl FnOnce(&mut [f64], &mut [bool])) {
        // Undo `sum_up()`: take each node out of the next node up, going down.
        for i in (1..=self.size).rev() {
            let parent = i + (i & i.wrapping_neg());
            if parent <= self.size {
                self.tree[parent] -= self.tree[i];
            }
        }
        edit(self.tree.get_mut(1..).unwrap_or_default(), &mut self.measured);
        self.sum_up();
    }

    /// Splices plain heights in O(n), keeping surviving measurements and estimating new items.
    fn splice(&mut self, at: usize, removed: usize, added: usize) {
        let at = at.min(self.size);
        let removed = removed.min(self.size - at);
        if removed == 0 && added == 0 {
            return;
        }
        // Undo the sums in place, just as `edit_heights` does.
        for i in (1..=self.size).rev() {
            let parent = i + (i & i.wrapping_neg());
            if parent <= self.size {
                self.tree[parent] -= self.tree[i];
            }
        }
        if self.tree.is_empty() {
            self.tree.push(0.0);
        }
        drop(self.tree.splice(at + 1..at + removed + 1, std::iter::repeat_n(self.default_height, added)));
        drop(self.measured.splice(at..at + removed, std::iter::repeat_n(false, added)));
        self.size = self.measured.len();
        self.sum_up();
    }

    /// Starts the tree over with `size` unmeasured items at the default height, which `edit` can then change.
    ///
    /// Unlike [`Self::new()`], this reuses the tree's memory.
    fn reset(&mut self, size: usize, edit: impl FnOnce(&mut [f64], &mut [bool])) {
        self.tree.clear();
        self.tree.resize(size + 1, self.default_height);
        self.tree[0] = 0.0;
        self.measured.clear();
        self.measured.resize(size, false);
        self.size = size;
        edit(&mut self.tree[1..], &mut self.measured);
        self.sum_up();
    }

    /// Turns `tree[1..]` from each item's own height into the sums the tree keeps.
    fn sum_up(&mut self) {
        // Each node holds the sum of the items it covers, so add each one into the next node up.
        for i in 1..=self.size {
            let parent = i + (i & i.wrapping_neg());
            if parent <= self.size {
                self.tree[parent] += self.tree[i];
            }
        }
    }

    /// Forgets the height measured at index `i`, so it's estimated with the default height again.
    fn forget(&mut self, i: usize) {
        if i >= self.size || !self.measured[i] {
            return;
        }
        self.update(i, self.default_height);
        self.measured[i] = false;
    }

    /// Get the prefix sum of heights from index 0 to i (inclusive)
    fn prefix_sum(&self, i: usize) -> f64 {
        if self.size == 0 {
            return 0.0;
        }
        let i = i.min(self.size - 1);
        let mut sum = 0.0;
        let mut j = i + 1; // convert to 1-indexed
        while j > 0 {
            sum += self.tree[j];
            j -= j & j.wrapping_neg(); // clear lowest set bit
        }
        sum
    }

    /// Get the height at a specific index
    fn point_query(&self, i: usize) -> f64 {
        if i >= self.size {
            return self.default_height;
        }
        if i == 0 {
            self.prefix_sum(0)
        } else {
            self.prefix_sum(i) - self.prefix_sum(i - 1)
        }
    }

    /// Update the height at index i to new_height.
    /// Returns true when this is the item's first measurement or its stored
    /// height actually changed, so callers can react only to real changes.
    fn update(&mut self, i: usize, new_height: f64) -> bool {
        if i >= self.size {
            return false;
        }

        let first_measurement = !self.measured[i];
        let old_height = self.point_query(i);
        let delta = new_height - old_height;

        self.measured[i] = true;

        if delta.abs() < 0.001 {
            // No significant change
            return first_measurement;
        }

        let mut j = i + 1; // convert to 1-indexed
        while j <= self.size {
            self.tree[j] += delta;
            j += j & j.wrapping_neg(); // add lowest set bit
        }
        true
    }

    /// Get the total sum of all heights
    fn total(&self) -> f64 {
        if self.size == 0 {
            return 0.0;
        }
        self.prefix_sum(self.size - 1)
    }

    /// Binary search to find the item index where cumulative height reaches target.
    /// Returns (item_index, offset_within_item)
    fn find_position(&self, target: f64) -> (usize, f64) {
        if self.size == 0 || target <= 0.0 {
            return (0, 0.0);
        }

        let total = self.total();
        if target >= total {
            // Beyond the end
            return (
                self.size.saturating_sub(1),
                self.point_query(self.size.saturating_sub(1)),
            );
        }

        // Binary search using the Fenwick tree structure
        let mut pos = 0usize;
        let mut sum = 0.0;
        let mut bit = (self.size + 1).next_power_of_two() >> 1;

        while bit > 0 {
            let next_pos = pos + bit;
            if next_pos <= self.size && sum + self.tree[next_pos] < target {
                pos = next_pos;
                sum += self.tree[pos];
            }
            bit >>= 1;
        }

        // pos is now the index (1-indexed) where prefix_sum < target
        // The target falls within item at index pos (0-indexed)
        let item_idx = pos; // convert back to 0-indexed
        let offset = target - sum;

        (item_idx.min(self.size.saturating_sub(1)), offset.max(0.0))
    }

    /// Resize the tree when range changes - extends efficiently, only recreates if shrinking
    fn resize(&mut self, new_size: usize) {
        if new_size == self.size {
            return;
        }

        if new_size > self.size {
            // Extend the tree - add new items with default_height
            let old_size = self.size;
            self.size = new_size;
            self.tree.resize(new_size + 1, 0.0);
            self.measured.resize(new_size, false);

            // New parent nodes start at zero, so first add in the old heights they cover.
            let mut i = old_size;
            while i > 0 {
                let sum = self.tree[i];
                let mut j = i + (i & i.wrapping_neg());
                while j <= new_size {
                    self.tree[j] += sum;
                    j += j & j.wrapping_neg();
                }
                i -= i & i.wrapping_neg();
            }

            // Add each new item to the tree
            for i in old_size..new_size {
                let mut j = i + 1; // 1-indexed
                while j <= new_size {
                    self.tree[j] += self.default_height;
                    j += j & j.wrapping_neg();
                }
            }
        } else {
            // Shrinking - rebuild (rare case, e.g., clearing chat)
            *self = HeightTree::new(new_size, self.default_height);
        }
    }

    /// Update the default height for unmeasured items
    fn update_default_height(&mut self, new_default: f64) {
        // Re-applying the default walks every unmeasured item, which is costly
        // on large lists, so only do it once the average has drifted noticeably.
        // Unmeasured heights are estimates anyway, so sub-pixel drift is fine.
        if (new_default - self.default_height).abs() < 0.5 {
            return;
        }

        let delta = new_default - self.default_height;
        self.default_height = new_default;

        // Update all unmeasured items
        for i in 0..self.size {
            if !self.measured[i] {
                let mut j = i + 1;
                while j <= self.size {
                    self.tree[j] += delta;
                    j += j & j.wrapping_neg();
                }
            }
        }
    }
}

/// The ranges of item ids to skip, in order and not overlapping.
///
/// See [`PortalList::set_skipped_ranges()`].
#[derive(Default)]
struct SkippedRanges(Vec<Range<usize>>);

impl SkippedRanges {
    /// Shifts surviving skipped items, clipping removed portions and leaving new items unskipped.
    fn splice(&mut self, at: usize, removed: usize, added: usize) {
        if removed == 0 && added == 0 {
            return;
        }
        let mut ranges = Vec::with_capacity(self.0.len() + 1);
        for range in &self.0 {
            let before_end = range.end.min(at);
            if range.start < before_end {
                ranges.push(range.start..before_end);
            }
            let after_start = range.start.max(at.saturating_add(removed));
            if after_start < range.end {
                let start = spliced_id(after_start, at, removed, added).unwrap();
                let end = spliced_id(range.end, at, removed, added).unwrap();
                if start < end {
                    ranges.push(start..end);
                }
            }
        }
        self.0 = ranges;
    }

    /// Returns the skipped range that item `id` is in, if any.
    fn range_containing(&self, id: usize) -> Option<&Range<usize>> {
        let i = self.0.partition_point(|range| range.end <= id);
        self.0.get(i).filter(|range| range.start <= id)
    }

    /// Returns the first item after `id` that isn't skipped.
    fn next_unskipped_after(&self, id: usize) -> usize {
        let mut next = id + 1;
        // Ranges can touch, so keep jumping until `next` isn't in any of them.
        while let Some(range) = self.range_containing(next) {
            next = range.end;
        }
        next
    }

    /// Returns the last item before `id` that isn't skipped, or item 0 if there isn't one.
    fn prev_unskipped_before(&self, id: usize) -> usize {
        let mut prev = id.saturating_sub(1);
        while let Some(range) = self.range_containing(prev) {
            let Some(before) = range.start.checked_sub(1) else { return 0 };
            prev = before;
        }
        prev
    }

    /// Switches to the given ranges and updates `tree` (whose first item is `range_start`) to match.
    ///
    /// Newly skipped items take up no space, and items that aren't skipped anymore get an estimated
    /// height again until they're drawn, since their old measured height wasn't kept.
    fn set(&mut self, ranges: &[Range<usize>], range_start: usize, tree: Option<&mut HeightTree>) {
        debug_assert!(
            ranges.windows(2).all(|pair| pair[0].end <= pair[1].start),
            "skipped ranges must be in order, with no overlaps: {ranges:?}"
        );
        if let Some(tree) = tree {
            let unskipped = ranges_minus(&self.0, ranges);
            let newly_skipped = ranges_minus(ranges, &self.0);
            let num_changed: usize = unskipped.iter().chain(&newly_skipped)
                .map(|range| tree_indices(range.clone(), range_start, tree.size).len())
                .sum();
            // Each item costs O(log n) to update, so once about an eighth of them change at once (like every
            // range moving after items get added before them), it's quicker to rebuild the tree in O(n).
            if num_changed > tree.size / 8 {
                let (size, default_height) = (tree.size, tree.default_height);
                tree.edit_heights(|heights, measured| {
                    for range in unskipped {
                        for index in tree_indices(range, range_start, size) {
                            heights[index] = default_height;
                            measured[index] = false;
                        }
                    }
                    for range in newly_skipped {
                        for index in tree_indices(range, range_start, size) {
                            heights[index] = 0.0;
                            measured[index] = true;
                        }
                    }
                });
            } else {
                for range in unskipped {
                    for index in tree_indices(range, range_start, tree.size) {
                        tree.forget(index);
                    }
                }
                for range in newly_skipped {
                    for index in tree_indices(range, range_start, tree.size) {
                        tree.update(index, 0.0);
                    }
                }
            }
        }
        self.0.clear();
        self.0.extend_from_slice(ranges);
    }

    /// Resizes `tree` (whose first item is `range_start`) to `size` items, keeping skipped items at zero.
    ///
    /// Any entries the resize adds or rebuilds start at the default height, so this sets the
    /// skipped ones among them back to zero.
    fn resize_tree(&self, tree: &mut HeightTree, range_start: usize, size: usize) {
        // Growing keeps what's there, but shrinking starts the tree over, like a new one.
        // Those get built at once, with the skipped items already at zero.
        if tree.size == 0 || size < tree.size {
            tree.reset(size, |heights, measured| {
                for range in &self.0 {
                    for index in tree_indices(range.clone(), range_start, size) {
                        heights[index] = 0.0;
                        measured[index] = true;
                    }
                }
            });
            return;
        }
        let old_size = tree.size;
        tree.resize(size);
        for range in &self.0 {
            let indices = tree_indices(range.clone(), range_start, size);
            for index in indices.start.max(old_size)..indices.end {
                tree.update(index, 0.0);
            }
        }
    }
}

/// Returns the indices of `ids` in a height tree of `size` items whose first item is `range_start`.
fn tree_indices(ids: Range<usize>, range_start: usize, size: usize) -> Range<usize> {
    ids.start.saturating_sub(range_start)..ids.end.saturating_sub(range_start).min(size)
}

/// Where id `id` went in a splice: unchanged before `at`, `None` inside the removed range,
/// shifted after it.
fn spliced_id(id: usize, at: usize, removed: usize, added: usize) -> Option<usize> {
    if id < at {
        Some(id)
    } else if id - at < removed {
        None
    } else {
        Some((id - removed).saturating_add(added))
    }
}

/// Returns the parts of `ranges` that aren't in `minus`.
///
/// Both must be in order, with no overlaps.
fn ranges_minus(ranges: &[Range<usize>], minus: &[Range<usize>]) -> Vec<Range<usize>> {
    let mut remaining = Vec::new();
    let mut passed = 0;
    for range in ranges {
        // A `minus` range that ends before this range can't overlap any later range either,
        // so skip past it for good.
        while minus.get(passed).is_some_and(|cut| cut.end <= range.start) {
            passed += 1;
        }
        let mut start = range.start;
        for cut in minus[passed..].iter().take_while(|cut| cut.start < range.end) {
            if start < cut.start {
                remaining.push(start..cut.start);
            }
            start = start.max(cut.end);
        }
        if start < range.end {
            remaining.push(start..range.end);
        }
    }
    remaining
}

#[derive(Script, WidgetRegister, WidgetRef, WidgetSet)]
pub struct PortalList {
    #[uid]
    uid: WidgetUid,
    #[source]
    source: ScriptObjectRef,

    #[rust]
    #[doc(hidden)]
    pub area: Area,
    #[walk]
    walk: Walk,
    #[layout]
    layout: Layout,

    #[rust]
    range_start: usize,
    #[rust(usize::MAX)]
    range_end: usize,
    #[rust(0usize)]
    view_window: usize,
    #[rust(0usize)]
    visible_items: usize,

    /// The minimum release speed for a fling, in per-frame pixels at a nominal 60fps
    /// (×60 → px/s). Below this a finger lift is a stop, not a flick; an active fling
    /// also stops once it decays below this speed.
    #[live(0.2)]
    flick_scroll_minimum: f64,
    /// The maximum fling speed, in per-frame pixels at a nominal 60fps (×60 → px/s).
    /// 240 → 14,400 px/s. This is the ceiling on how fast a hard flick can throw the
    /// list; raise it for even faster flicks, lower it to tame them.
    #[live(240.0)]
    flick_scroll_maximum: f64,
    /// Deprecated: unused. The fling speed now comes directly from the tracked release
    /// velocity (see [`crate::scroll_motion`]); kept only so existing DSL doesn't break.
    #[live(0.005)]
    flick_scroll_scaling: f64,
    /// Deprecated: unused. The deceleration rate is now `fling_decel`; kept so existing DSL
    /// doesn't break.
    #[live(0.97)]
    flick_scroll_decay: f64,
    /// Per-ms velocity decay of a touch-drag flick; lower stops sooner (see `scroll_motion`).
    #[live(FLING_DECEL_RATE_PER_MS)]
    fling_decel: f64,
    /// Where the OS trackpad momentum stream stands for this list (see `scroll_motion`).
    /// While it is `Live`, deltas move the list even though `scroll_state` stays `Stopped`.
    #[rust] momentum: MomentumStream,
    /// Current rubber-band overshoot past the end (bottom) edge, in pixels. Driven by
    /// the bounce animation and applied by the draw as an extra upward shift.
    #[rust] bounce_overshoot: f64,
    /// True while a finger-driven gesture is actively stretching the rubber band at
    /// either edge, so the draw displays the stretch instead of pinning it flush.
    #[rust] stretching: bool,
    /// When a trackpad touch stopped live scroll motion. The press belonging to that
    /// same tap (arriving separately, at finger lift) is consumed as the stop rather
    /// than delivered as a click.
    #[rust] touch_caught_motion_at: Option<f64>,
    /// Wall-clock time of the last finger-driven scroll delta (trackpad Began/Changed),
    /// so presses during active scrolling count as stops rather than clicks. `None` until
    /// a finger has actually scrolled this list — see [`press_settles_finger_scroll`].
    #[rust] last_finger_scroll_time: Option<f64>,
    /// The `(velocity, time)` of a fling the user just caught with a press. A quick
    /// same-direction re-flick adds this speed back (fling boost), so repeated
    /// flicks build up speed; consumed by the press's release either way.
    #[rust] caught_fling: Option<(f64, f64)>,
    /// Viewport position (`first_id`, `first_scroll`, `bounce_overshoot`) of the most
    /// recent `Scroll` action, compared at the end of each settled draw. Scrolling of
    /// every kind funnels through a draw, so this coalesces notification to at most one
    /// action per frame in which the viewport moved or its `at_end` state changed,
    /// wherever the change came from (events, animations, draw-side renormalization, or
    /// content resizing).
    #[rust] last_notified_pos: (usize, f64, f64),
    /// `at_end` state of the most recent `Scroll` action (see [`Self::last_notified_pos`]).
    #[rust] last_notified_at_end: bool,
    /// Whether we already told the app the start of the list is on screen
    /// (so `ReachedStart` is sent once, not on every draw).
    #[rust] told_reached_start: bool,
    /// Whether we already told the app the end of the list is on screen.
    #[rust] told_reached_end: bool,
    /// Whether the last mouse move was inside the list, so the move that leaves
    /// is still forwarded to items (their hover-out) before fan-out stops.
    #[rust] pointer_was_inside: bool,
    /// Whether content rubber-bands past the start (top) edge. The stretch and the
    /// bounce follow the incoming gesture's momentum (see `scroll_motion`); there is
    /// no fixed cap.
    #[live(true)]
    pub bounce_at_start: bool,
    /// Whether content rubber-bands past the end (bottom) edge.
    #[live(true)]
    pub bounce_at_end: bool,
    /// Whether to emit [`PortalListAction::Scroll`] whenever the viewport moves or
    /// its `at_end` state changes, at most once per frame. Off by default, since each
    /// one is another event through the whole widget tree, so a list turns it on when
    /// something reads its scroll actions. The one-shot edge sentinels are controlled
    /// separately by [`Self::reached_start_margin`] and [`Self::reached_end_margin`].
    #[live(false)]
    emit_scroll_actions: bool,
    /// Whether (and how early) to emit [`PortalListAction::ReachedStart`]:
    /// `Some(0)` (the default) fires exactly when the first item is drawn; a
    /// small margin lets an infinite list prefetch (e.g. paginate history)
    /// shortly before the user actually hits the top; `nil`/`None` never emits.
    #[live(Some(0u32))]
    reached_start_margin: Option<u32>,
    /// Whether (and how early) to emit [`PortalListAction::ReachedEnd`]
    /// (see [`Self::reached_start_margin`]). `Some(0)` is the default.
    #[live(Some(0u32))]
    reached_end_margin: Option<u32>,
    #[live(true)]
    align_top_when_empty: bool,
    #[live(false)]
    grab_key_focus: bool,
    #[live(true)]
    #[doc(hidden)]
    pub drag_scrolling: bool,
    /// Whether a scroll that starts at this list's limit stays here instead of going on to a
    /// scrollable around it, like CSS `overscroll-behavior: contain`.
    #[live(false)]
    contain_scroll: bool,
    /// Whether a drag that scrolls us hides the soft keyboard when it ends (the focused text input loses its focus),
    /// like a tap elsewhere does. It's off by default, since most apps keep the keyboard up while you scroll.
    #[live]
    hide_keyboard_on_scroll: bool,
    /// Whether a horizontal list also scrolls sideways on vertical scrolls, like a mouse wheel's.
    #[live]
    use_vertical_finger_scroll: bool,
    /// The minimum distance (in pixels) a finger/mouse must move before a drag is
    /// "committed" and treated as a scroll gesture rather than a tap/click.
    /// This prevents accidental micro-scrolling when tapping interactive items.
    /// Defaults to `TAP_COUNT_DISTANCE`, keeping it consistent with the
    /// platform's tap-vs-drag distinction.
    #[rust(TAP_COUNT_DISTANCE)]
    #[doc(hidden)]
    pub drag_scroll_threshold: f64,

    /// Whether the current gesture should be suppressed from child widgets.
    /// Set when either:
    /// - A drag scroll commits (finger moves past threshold), or
    /// - A finger-down/click occurs while a scroll animation was in progress
    ///   (the tap-to-stop-scroll gesture).
    /// Cleared on the next finger-down that arrives when not scrolling.
    #[rust]
    suppress_child_events: bool,
    /// This press's drag claimed the finger (`Cx::claim_finger_gesture`)
    /// when it began to scroll: the one owner of the gesture, its children's
    /// presses cancelled.
    #[rust]
    drag_claimed: bool,
    /// Rows a live press landed in, with its finger: a row recycled while
    /// pressed has its press cancelled first (see `draw_walk`), so it never
    /// keeps a pressed look or a pending click into its next life.
    #[rust]
    pressed_rows: Vec<(usize, DigitId)>,

    #[rust]
    first_id: usize,
    #[rust]
    first_scroll: f64,
    #[rust(Vec2Index::X)]
    vec_index: Vec2Index,

    #[live]
    #[doc(hidden)]
    pub scroll_bar: ScrollBar,
    #[live]
    #[doc(hidden)]
    pub capture_overload: bool,
    #[live(false)]
    keep_invisible: bool,
    /// Whether items that scroll out of view stay alive while they're within a viewport's length
    /// of it, so scrolling back to them doesn't rebuild them. `reuse_items` recycles them instead.
    #[live(false)]
    keep_nearby_items: bool,
    #[live(true)]
    search_scope: bool,

    #[rust]
    draw_state: DrawStateWrap<ListDrawState>,
    #[rust]
    draw_align_list: Vec<AlignItem>,
    /// The items to skip, see [`Self::set_skipped_ranges()`].
    #[rust]
    skipped: SkippedRanges,
    /// The largest item id in the range that was on screen in the last draw.
    ///
    /// Skipped items leave gaps in the drawn ids, so `first_id + visible_items` can't be used to find it.
    #[rust]
    last_visible_id: Option<usize>,
    /// Scratch list of the live item ids, for sending events to them in order.
    #[rust]
    event_item_ids: Vec<usize>,
    /// The items that `keep_nearby_items` kept alive but that weren't drawn last time, by item id.
    ///
    /// They get every event except pointer events, and their animations wait until they're drawn again.
    #[rust]
    parked_items: Vec<ParkedItem>,
    #[rust]
    detect_tail_in_draw: bool,
    /// Whether the list drew since a smooth scroll last moved it.
    #[rust]
    drawn_since_scroll_step: bool,
    /// The list's size at its last draw. Scrolling goes by this since the area has no rect once
    /// the list's draw list gets redrawn without it, like when it's out of sight.
    #[rust]
    drawn_size: Vec2d,

    #[live(false)]
    auto_tail: bool,

    #[live(false)]
    smooth_tail: bool,
    /// Speed factor for smooth tail animation (0.0-1.0, lower = slower). Default 0.25.
    #[live(0.25)]
    smooth_tail_speed: f64,
    /// Whether the end of the list stays put when the viewport gets shorter or longer, like a chat
    /// timeline whose latest messages stay right above its input as the soft keyboard shrinks it.
    #[live(false)]
    keep_end_on_resize: bool,
    #[rust]
    last_viewport_size: f64,

    #[rust(false)]
    tail_range: bool,
    #[rust(0.0)]
    tail_adjustment_needed: f64,
    #[rust(false)]
    at_end: bool,
    #[rust(true)]
    not_filling_viewport: bool,
    #[live(false)]
    reuse_items: bool,

    /// Whether a list whose rows don't fill the viewport carries its ruling on
    /// past the last row, so the leftover space reads as blank paper rather
    /// than as the list stopping mid-air.
    ///
    /// Off by default, and worth turning on only for a list that is already
    /// ruled: a table, a ledger, a directory listing. On a list drawn over a
    /// plain ground it would sprout stripes out of nowhere.
    ///
    /// The rows are drawn with [`Self::filler`], at the pitch of the row the
    /// filler continues from — this list has no uniform row height, so the
    /// pitch can only come from a row that was measured — and the last one is
    /// clamped to whatever room is left. A list resting at its end instead of
    /// its start (`align_top_when_empty: false`) keeps its gap at the leading
    /// edge, so the ruling runs the other way, back before the first row. An
    /// empty list draws none of this: an empty state is what answers that.
    #[live(false)]
    #[doc(hidden)]
    pub filler_rows: bool,
    /// The quad one continuation row is drawn with; see [`Self::filler_rows`].
    #[live]
    filler: DrawFillerQuad,

    /// A row the host asked to keep on screen, honoured at the end of the next
    /// draw and then forgotten. `None` — the default — leaves the list
    /// positioned by scrolling alone.
    #[rust]
    keep_visible_in_draw: Option<usize>,
    /// How many rows a recalled row lands short of the edge it came back over
    /// (see [`Self::keep_index_visible`]). One row by default: a row pinned
    /// flush against an edge reads as the end of the list, with nothing beyond
    /// it to say the list goes on.
    #[live(1)]
    keep_visible_lead: usize,

    /// The rows a collect run spawns (`scan: [@Row, @Header]` names templates; an object is one
    /// itself); without it, every template. The scan hook reads it from the source object
    /// (`crate::scan::scan_list`).
    #[live]
    scan: ScriptValue,

    // Templates stored as rooted ScriptObjectRef - populated in on_after_apply
    #[rust]
    templates: FastHashMap<LiveId, ScriptObjectRef>,
    /// A collect run's variants of this list (its `scan:` list, else every
    /// template), drawn with it until the run ends (see `crate::scan`).
    #[rust]
    scan_spawned: ScanSpawned,
    #[rust]
    items: ComponentMap<usize, WidgetItem>,
    #[rust]
    reusable_items: FastHashMap<LiveId, Vec<WidgetItem>>,

    #[rust(ScrollState::Stopped)]
    #[doc(hidden)]
    pub scroll_state: ScrollState,
    /// Whether the PortalList was actively scrolling during the most recent finger down hit.
    #[rust]
    was_scrolling: bool,
    /// The running total of all user-driven scrolling of this list.
    /// See [`PortalListRef::user_scroll_travel()`].
    #[rust]
    user_scroll_travel: f64,

    /// Report item clicks and context menus. Touch drags scroll and long presses request a menu.
    #[live] emit_item_actions: bool,
    #[rust] item_press: Option<(DigitId, Option<usize>, u32)>,

    /// A triple click selects the newline-delimited paragraph under the pointer.
    #[live] triple_click_paragraph: bool,

    // Cross-boundary text selection support
    /// Enable text selection across items (for TextFlow content)
    #[live(false)]
    pub selectable: bool,
    /// Select all takes the entry holding the caret first, and the whole list
    /// when that entry is already selected (a list of messages, not of lines).
    #[live(false)]
    pub select_all_entry_first: bool,
    /// Selection anchor point (item_id, char_index)
    #[rust]
    selection_anchor: Option<(usize, usize)>,
    /// Selection cursor point (item_id, char_index)
    #[rust]
    selection_cursor: Option<(usize, usize)>,
    /// Whether currently in a selection drag
    #[rust]
    #[doc(hidden)]
    pub is_selecting: bool,
    /// Auto-scroll state during selection
    #[rust]
    select_scroll_state: Option<SelectScrollState>,
    /// A double- or triple-click selected this range (a word, a paragraph or a whole
    /// entry): a drag from it keeps it whole and extends past it.
    #[rust]
    select_unit: Option<((usize, usize), (usize, usize))>,

    // Pixel-based scrollbar support
    /// Height tree for O(log n) scroll position lookups
    #[rust]
    height_tree: Option<HeightTree>,
    /// Cache for computing average item height
    #[rust]
    height_cache: HeightCache,
}

impl ScriptHook for PortalList {
    fn on_before_apply(
        &mut self,
        _vm: &mut ScriptVm,
        apply: &Apply,
        _scope: &mut Scope,
        _value: ScriptValue,
    ) {
        if apply.is_reload() {
            self.templates.clear();
        }
    }

    fn on_after_apply(
        &mut self,
        vm: &mut ScriptVm,
        apply: &Apply,
        scope: &mut Scope,
        value: ScriptValue,
    ) {
        // Collect templates from the object's vec - only vec key IDs (name) end up in the vec
        // Only collect during template applies (not eval) to avoid storing temporary objects
        if !apply.is_eval() {
            if let Some(obj) = value.as_object() {
                vm.vec_with(obj, |vm, vec| {
                    for kv in vec {
                        // Templates use vec key ids (name) - they end up in the vec
                        if let Some(id) = kv.key.as_id() {
                            if let Some(template_obj) = kv.value.as_object() {
                                // Root the template object so it survives GC
                                self.templates
                                    .insert(id, vm.new_object_ref(template_obj));
                            }
                        }
                    }
                });
            }
        }

        // Update existing items if templates changed
        if apply.is_reload() {
            for (_, item) in self.items.iter_mut() {
                if let Some(template_ref) = self.templates.get(&item.template) {
                    let template_value: ScriptValue = template_ref.as_object().into();
                    item.widget.script_apply(vm, apply, scope, template_value);
                }
            }
        }

        // Set vec_index based on flow
        if let Flow::Down = self.layout.flow {
            self.vec_index = Vec2Index::Y;
        } else {
            self.vec_index = Vec2Index::X;
        }
        // Dragging our scroll bar scrolls us too.
        self.scroll_bar.hide_keyboard_on_scroll = self.hide_keyboard_on_scroll;

        // Only a new list starts out following its end; a reload keeps the user's scroll intent.
        if self.auto_tail && apply.is_new() {
            self.tail_range = true;
        }
    }
}

impl PortalList {
    /// Whether this list was scrolling when the most recent finger hit
    /// occurred -- a press that stopped a coast, which the list keeps
    /// from its rows, so nothing on them has had it.
    pub fn was_scrolling(&self) -> bool {
        self.was_scrolling
    }

    fn begin(&mut self, cx: &mut Cx2d, walk: Walk) {
        // The outer turtle wraps the inner item turtle (Fill cross-axis, Fit
        // main-axis). If we let `self.layout.align` apply here, a non-zero
        // main-axis align would shift the inner turtle as a whole when items
        // don't fill the viewport — showing up as leading empty space at the
        // start of the list. Drop align on the outer turtle: the user's
        // `align` config is reserved for the inner item turtle (cross-axis
        // only — see `next_visible_item`).
        let outer_layout = Layout {
            align: Align::default(),
            ..self.layout
        };
        cx.begin_turtle(walk, outer_layout);
        self.draw_align_list.clear();
    }

    fn end(&mut self, cx: &mut Cx2d) {
        // Preserve `at_end` until a draw reaches End and can report its layout.
        self.not_filling_viewport = false;

        let vi = self.vec_index;
        let mut visible_items = 0;
        let mut tail_jumped = false;
        let mut filler_plan = None;
        let mut last_visible_id: Option<usize> = None;
        let mut nearby_ids = 0..0;

        if let Some(ListDrawState::End { viewport }) = self.draw_state.get() {
            let list = &mut self.draw_align_list;
            if list.is_empty() {
                self.at_end = false;
                self.not_filling_viewport = viewport.size.index(vi) > 0.0;
            } else {
                list.sort_by(|a, b| a.index.cmp(&b.index));
                let first_index = list.partition_point(|v| v.index < self.first_id);

                let mut first_pos = self.first_scroll;
                for i in (0..first_index).rev() {
                    let item = &list[i];
                    first_pos -= item.size.index(vi);
                }

                let mut last_pos = self.first_scroll;
                let mut last_item_pos = None;
                let mut last_drawn_index = None;
                for i in first_index..list.len() {
                    let item = &list[i];
                    last_pos += item.size.index(vi);
                    if item.index < self.range_end {
                        last_item_pos = Some(last_pos);
                        last_drawn_index = Some(item.index);
                    } else {
                        break;
                    }
                }
                // If first_id drew nothing, the last row drawn above it ends at first_scroll.
                if last_item_pos.is_none() && first_index > 0 {
                    let prev = &list[first_index - 1];
                    if prev.index < self.range_end {
                        last_item_pos = Some(self.first_scroll);
                        last_drawn_index = Some(prev.index);
                    }
                }
                // Whether the very last item in the range was actually drawn.
                // The draw loop can stop early when it encounters a zero-size
                // item (e.g., an empty placeholder widget), which would leave
                // `last_item_pos` far short of the viewport bottom. Without
                // this guard, `at_end` could become a false positive whenever
                // a zero-size item appears in the middle of the visible range.
                let drew_last_item = last_drawn_index == Some(self.range_end.saturating_sub(1));

                // How far the two branches below move the whole run of rows
                // from where `first_pos`/`last_item_pos` measured it. Adding it
                // back is what puts the content's two edges in the viewport's
                // own coordinates, which is all the filler needs. Both branches
                // set it before anything reads it.
                let content_shift;
                let mut total_at_start = None;
                if list[0].index == self.range_start {
                    let mut total = 0.0;
                    for item in list.iter() {
                        if item.index >= self.range_end {
                            break;
                        }
                        total += item.size.index(vi);
                    }
                    self.not_filling_viewport = total < viewport.size.index(vi);
                    total_at_start = Some(total);
                }

                if list.first().unwrap().index == self.range_start && first_pos > 0.0 {
                    // We're at the top of the list with a gap above the first item.
                    // We're also at the end if all content fits in the viewport.
                    self.at_end = self.not_filling_viewport && drew_last_item;

                    // Content shorter than the viewport with bottom alignment rests
                    // with a deliberate gap above the first item (the else-branch
                    // below creates it); that gap is layout, not overscroll, so the
                    // pin must leave it alone instead of snapping the content back
                    // to the top on alternating draws.
                    let resting_gap = match total_at_start {
                        Some(total) if !self.align_top_when_empty && self.not_filling_viewport => {
                            (viewport.size.index(vi) - total).max(0.0)
                        }
                        _ => 0.0,
                    };

                    let min = match &self.scroll_state {
                        // The bounce spring and a live drag own the gap; its size comes
                        // from the rubber-band math, not a fixed cap. Only when this
                        // edge bounces, though: every legitimate start gap is created
                        // under bounce_at_start, so on a non-bouncing start edge any
                        // gap is renormalization backlog and pins immediately.
                        ScrollState::Pulldown { .. } | ScrollState::Drag { .. }
                            if self.bounce_at_start =>
                        {
                            f64::INFINITY
                        }
                        // A finger-driven stretch (trackpad fingers still down) also
                        // displays its gap; anything else pins to the edge, because a
                        // renormalization backlog from a fast coast is a layout artifact,
                        // not physical travel, and must not show as a giant bounce.
                        _ if self.stretching && self.bounce_at_start => f64::INFINITY,
                        _ => resting_gap,
                    };

                    let mut pos = first_pos.min(min);
                    content_shift = pos - first_pos;
                    for item in list.iter_mut() {
                        let shift = Vec2d::from_index_pair(vi, pos, 0.0);
                        cx.shift_align_range(
                            &item.align_range,
                            shift - Vec2d::from_index_pair(vi, item.shift, 0.0),
                        );
                        item.shift = pos;
                        pos += item.size.index(vi);
                        visible_items += 1;
                        if item.index < self.range_end {
                            last_visible_id = last_visible_id.max(Some(item.index));
                        }
                    }
                    self.first_scroll = first_pos.min(min);
                    self.first_id = self.range_start;
                } else {
                    let shift = if let Some(last_item_pos) = last_item_pos {
                        if self.align_top_when_empty && self.not_filling_viewport {
                            // All items fit in the viewport without filling it.
                            self.at_end = drew_last_item;
                            -first_pos
                        } else {
                            let ret = viewport.size.index(vi) - last_item_pos;
                            // Use a small tolerance for floating-point accumulation
                            // errors across item sizes, and require that the last
                            // item in the range was actually drawn.
                            self.at_end = ret >= -VIEWPORT_END_TOLERANCE && drew_last_item;
                            if self.bounce_overshoot > 0.0
                                && self.at_end
                                && matches!(
                                    self.scroll_state,
                                    ScrollState::Pulldown { at_start: false, .. }
                                        | ScrollState::Stopped
                                        | ScrollState::Drag { .. }
                                )
                            {
                                // The bottom rubber band shifts the content up past
                                // flush, opening a gap below the last item.
                                ret.max(0.0) - self.bounce_overshoot
                            } else {
                                ret.max(0.0)
                            }
                        }
                    } else {
                        self.at_end = false;
                        0.0
                    };

                    content_shift = shift;
                    let mut first_id_changed = false;
                    let start_pos = self.first_scroll + shift;
                    let mut pos = start_pos;
                    for i in (0..first_index).rev() {
                        let item = &mut list[i];
                        let visible = pos > 0.0;
                        pos -= item.size.index(vi);
                        let shift = Vec2d::from_index_pair(vi, pos, 0.0);
                        cx.shift_align_range(
                            &item.align_range,
                            shift - Vec2d::from_index_pair(vi, item.shift, 0.0),
                        );
                        item.shift = pos;
                        if visible {
                            self.first_scroll = pos;
                            self.first_id = item.index;
                            first_id_changed = true;
                            if item.index < self.range_end {
                                visible_items += 1;
                                last_visible_id = last_visible_id.max(Some(item.index));
                            }
                        }
                    }

                    let mut pos = start_pos;
                    for i in first_index..list.len() {
                        let item = &mut list[i];
                        let shift = Vec2d::from_index_pair(vi, pos, 0.0);
                        cx.shift_align_range(
                            &item.align_range,
                            shift - Vec2d::from_index_pair(vi, item.shift, 0.0),
                        );
                        item.shift = pos;
                        pos += item.size.index(vi);
                        let invisible = pos < 0.0;
                        if invisible {
                            self.first_scroll = pos - item.size.index(vi);
                            self.first_id = item.index;
                            first_id_changed = true;
                        } else if item.index < self.range_end {
                            visible_items += 1;
                            last_visible_id = last_visible_id.max(Some(item.index));
                        }
                    }

                    if !first_id_changed {
                        self.first_scroll = start_pos;
                    }
                }

                // Where the continuation rows go, worked out here where the
                // drawn rows and their settled positions are both on hand. The
                // drawing itself waits for the borrow on the rows to be
                // released, at the end of this block.
                if self.filler_rows && self.not_filling_viewport {
                    if let (Some(last_index), Some(last_pos)) =
                        (last_drawn_index, last_item_pos)
                    {
                        let first = &list[0];
                        // The pitch comes from the drawn row nearest the gap that isn't skipped,
                        // since skipped rows are drawn at zero size (and the range's first and
                        // last rows, and `first_id`, get drawn even when they're skipped).
                        let unskipped = |item: &&AlignItem| {
                            item.index < self.range_end && self.skipped.range_containing(item.index).is_none()
                        };
                        let (from_index, pitch_row) = if self.align_top_when_empty {
                            (last_index, list.iter().rev().find(unskipped))
                        } else {
                            (first.index, list.iter().find(unskipped))
                        };
                        let pitch = pitch_row.map_or(0.0, |item| item.size.index(vi));
                        filler_plan = filler_band(
                            self.align_top_when_empty,
                            first_pos + content_shift,
                            last_pos + content_shift,
                            viewport.size.index(vi),
                        )
                        .map(|band| FillerPlan {
                            viewport,
                            band,
                            pitch,
                            from_index,
                        });
                    }
                }

                // Capture measured heights into height_tree and height_cache
                for item in list.iter() {
                    if item.index >= self.range_start && item.index < self.range_end {
                        let height = item.size.index(vi);
                        let idx = item.index - self.range_start;

                        if let Some(ref mut tree) = self.height_tree {
                            // Add the height to the running average only on first
                            // measurement or a real change; re-recording every visible
                            // item per frame would weight the average by on-screen time.
                            if tree.update(idx, height) {
                                self.height_cache.record_height(height);
                            }
                        } else {
                            self.height_cache.record_height(height);
                        }
                    }
                }

                // Update unmeasured items with new average if it changed significantly
                if let Some(ref mut tree) = self.height_tree {
                    let new_avg = self.height_cache.average();
                    tree.update_default_height(new_avg);
                }

                // With `keep_nearby_items`, we keep the items within a viewport's length above
                // or below the viewport, so a short scroll back and forth never rebuilds them.
                if let Some(tree) = self.height_tree.as_ref().filter(|tree| self.keep_nearby_items && tree.size > 0) {
                    let viewport_size = viewport.size.index(vi);
                    let first_idx = self.first_id.saturating_sub(self.range_start);
                    let height_before = if first_idx > 0 { tree.prefix_sum(first_idx - 1) } else { 0.0 };
                    let viewport_start = height_before - self.first_scroll;
                    let (first_nearby, _) = tree.find_position(viewport_start - viewport_size);
                    let (last_nearby, _) = tree.find_position(viewport_start + 2.0 * viewport_size);
                    nearby_ids = self.range_start + first_nearby..self.range_start + last_nearby + 1;
                }

                // An active scroll gesture/animation — a momentum fling, a pulldown bounce, or a
                // finger drag — owns `first_scroll` directly. The tail auto-scroll below re-asserts
                // position by subtracting `overflow` from `first_scroll` on every draw; during such
                // an animation that races and cancels its smooth sub-pixel motion. At the slow end of
                // a flick (or while dragging near the bottom), where the real per-frame motion is
                // sub-pixel, this snap-back dominates and the content shakes in place instead of
                // moving cleanly. So skip computing/applying the tail adjustment while a gesture owns
                // the scroll position (symmetrical with the scroll-bar guard above); auto-tail
                // re-evaluates cleanly once the gesture settles.
                let animation_owns_scroll = matches!(
                    self.scroll_state,
                    ScrollState::Flick { .. } | ScrollState::Pulldown { .. } | ScrollState::Drag { .. }
                );

                // When tail_range is true and we're not already at the end, we need to scroll
                // down to keep the bottom of the content visible
                if self.tail_range && !self.at_end {
                    // Calculate how much we need to scroll to get to the end
                    // The shift calculation above tells us: viewport_height - last_item_pos
                    // When this is negative, content extends beyond viewport
                    if let Some(last_pos) = last_item_pos {
                        let viewport_height = viewport.size.index(vi);
                        let overflow = last_pos - viewport_height;
                        // Don't store an adjustment while an animation owns the scroll position —
                        // applying it would fight the active fling/drag (see note above).
                        if overflow > 0.5 && !animation_owns_scroll {
                            // Content extends beyond viewport, store the adjustment needed
                            self.tail_adjustment_needed = overflow;
                        }
                    }
                }

                // Apply tail scroll adjustment - scroll down to keep bottom visible
                if self.tail_adjustment_needed > 0.5 {
                    if animation_owns_scroll {
                        // Discard any pending adjustment so it can't apply mid-fling (or on the
                        // first post-fling frame), which would fight the momentum animation.
                        self.tail_adjustment_needed = 0.0;
                    } else if self.smooth_tail {
                        // Start or continue smooth tailing animation via scroll state
                        if !matches!(self.scroll_state, ScrollState::Tailing { .. }) {
                            // Start new tailing animation with initial velocity
                            self.scroll_state = ScrollState::Tailing {
                                next_frame: cx.new_next_frame(),
                                velocity: 0.0,
                            };
                        }
                        // Note: if already Tailing, the event handler will schedule next frames
                        // and the velocity will naturally adapt to the accumulated tail_adjustment_needed
                    } else {
                        // Instant jump: adjust first_scroll to scroll down
                        self.first_scroll -= self.tail_adjustment_needed;
                        self.tail_adjustment_needed = 0.0;
                        tail_jumped = true;
                    }
                }
            }
        }

        // After the rows and before the scroll bar: the ruling is the ground
        // the rows sit on, and the bar sits over both.
        if let Some(plan) = filler_plan {
            self.draw_filler_rows(cx, plan);
        }

        let rect = cx.turtle().rect();
        if self.at_end || self.view_window == 0 || self.view_window > visible_items {
            self.view_window = visible_items.max(4) - 3;
        }
        if self.detect_tail_in_draw {
            self.detect_tail_in_draw = false;
            if self.auto_tail && self.at_end {
                self.tail_range = true;
            }
        }

        // Use pixel-based total from height_tree, fallback to old calculation
        let virtual_total = if let Some(ref tree) = self.height_tree {
            tree.total()
        } else {
            let total_views =
                (self.range_end - self.range_start) as f64 / self.view_window.max(1) as f64;
            rect.size.index(vi) * total_views
        };

        // Position first so the handle drawn THIS frame already reflects a
        // programmatic reposition (set_first_id_and_scroll) instead of
        // lagging one frame; re-asserted after the draw once view_total is
        // known so the clamp is exact.
        if !self.scroll_bar.animator_in_state(cx, ids!(hover.drag)) {
            self.update_scroll_bar(cx);
        }
        match self.vec_index {
            Vec2Index::Y => {
                self.scroll_bar.draw_scroll_bar(
                    cx,
                    ScrollAxis::Vertical,
                    rect,
                    dvec2(100.0, virtual_total),
                );
            }
            Vec2Index::X => {
                self.scroll_bar.draw_scroll_bar(
                    cx,
                    ScrollAxis::Horizontal,
                    rect,
                    dvec2(virtual_total, 100.0),
                );
            }
        }

        // Update scroll bar position AFTER draw_scroll_bar sets view_total
        // This ensures the position is clamped correctly
        if !self.scroll_bar.animator_in_state(cx, ids!(hover.drag)) {
            self.update_scroll_bar(cx);
        }

        // Keep items when selecting so we can copy text from scrolled-out items.
        // When a selection is active (but drag finished), keep selected items alive
        // so their selection state persists when scrolled back into view.
        if !self.keep_invisible && !self.is_selecting {
            let selection_range = self.get_selection_range();
            // A pressed row leaving view is recycled (or dropped) only after
            // its press is taken away: its captures are cancelled (the list
            // keeps its own) and a FingerCancel follows right after this
            // draw, which this list also hands to its recycled rows.
            let area = self.area;
            let keep_selected = |id: &usize| {
                !self.reuse_items && selection_range.is_some_and(|(start, end)| *id >= start.0 && *id <= end.0)
            };
            let items = &self.items;
            let (leaving, staying): (Vec<_>, Vec<_>) = std::mem::take(&mut self.pressed_rows)
                .into_iter()
                .partition(|(id, _)| items.contains_key(id) && !items.is_visible(id) && !keep_selected(id));
            self.pressed_rows = staying;
            for (_, digit) in leaving {
                cx.fingers.cancel_digit_except(digit, area);
            }
            // Skipped items never stay around, even near the viewport.
            let skipped = &self.skipped;
            let is_nearby = |item_id: &usize| {
                nearby_ids.contains(item_id) && skipped.range_containing(*item_id).is_none()
            };
            if self.reuse_items {
                let reusable_items = &mut self.reusable_items;
                self.items.retain_visible_with(|v: WidgetItem| {
                    reusable_items.entry(v.template).or_default().push(v);
                });
            } else if let Some((start, end)) = selection_range {
                self.items.retain_visible_and(|item_id, _| {
                    (*item_id >= start.0 && *item_id <= end.0) || is_nearby(item_id)
                });
            } else {
                self.items.retain_visible_and(|item_id, _| is_nearby(item_id));
            }
            cx.widget_tree_mark_dirty(self.uid);
        }
        let mut was_parked = std::mem::take(&mut self.parked_items);
        if self.keep_nearby_items {
            let drawn = &self.draw_align_list;
            self.parked_items.extend(
                self.items.keys()
                    .filter(|item_id| !drawn.iter().any(|row| row.index == **item_id))
                    .map(|&item_id| ParkedItem {
                        item_id,
                        needs_clear_hover: true,
                        frame_gate: NextFrameGate::default(),
                    })
            );
            self.parked_items.sort_unstable_by_key(|parked| parked.item_id);
            // Parked rows never see a finger-up, so a press on one has to end now,
            // even if a selection or `keep_invisible` is what kept the row alive.
            for (row, digit) in std::mem::take(&mut self.pressed_rows) {
                if self.is_parked(row) {
                    cx.fingers.cancel_digit_except(digit, self.area);
                } else {
                    self.pressed_rows.push((row, digit));
                }
            }
        }
        for old in &mut was_parked {
            match self.parked_items.binary_search_by_key(&old.item_id, |parked| parked.item_id) {
                // An item that stays parked keeps its gate and any ClearHover it still needs.
                Ok(index) => std::mem::swap(&mut self.parked_items[index], old),
                // A parked item that we just drew again gets a frame for any it skipped.
                Err(_) if self.items.contains_key(&old.item_id) => old.frame_gate.mark_drawn(cx),
                Err(_) => {}
            }
        }

        self.drawn_size = cx.end_turtle_with_area(&mut self.area).size;
        // A tail jump only shows in the next draw, and a plain redraw does nothing mid-draw.
        if tail_jumped {
            cx.redraw_area_in_draw(self.area);
        }
        self.visible_items = visible_items;
        self.last_visible_id = last_visible_id;

        // The coast is over the instant the list is drawn at the edge it was headed
        // toward; the rest of the OS stream (which can outlive the edge by a second
        // or more) must not keep moving it. A bouncing edge takes the remaining
        // momentum into the rubber-band spring. A non-bouncing edge pins, with the
        // stream left running silently: if content grows past the edge (e.g.
        // pagination prepending items), the same stream resumes moving the list, so
        // the original flick continues naturally through the load.
        if let MomentumStream::Live { last_delta_time, velocity, direction } = self.momentum {
            let reached_end = direction < 0.0 && self.at_end;
            let reached_start = direction > 0.0
                && self.first_id == self.range_start
                && self.first_scroll >= 0.0;
            if reached_end || reached_start {
                let edge_bounces = if reached_start {
                    self.bounce_at_start
                } else {
                    self.bounce_at_end && !self.is_pinned_to_top()
                };
                if edge_bounces && velocity.abs() > 0.0 {
                    self.momentum = MomentumStream::Idle;
                    if reached_start {
                        self.first_scroll = 0.0;
                    }
                    self.scroll_state = ScrollState::Pulldown {
                        next_frame: cx.new_next_frame(),
                        x0: 0.0,
                        v0: velocity.abs(),
                        clock: FrameClock::default(),
                        at_start: reached_start,
                        touch: false,
                    };
                } else {
                    self.momentum = MomentumStream::Pinned { last_delta_time };
                }
            }
        }

        // Tell the app when an end of the list comes on screen — once, not on
        // every draw. While it stays on screen we stay quiet; once it goes off
        // screen, coming back gets announced again.
        if let Some(margin) = self.reached_start_margin {
            let start_on_screen = self.first_id <= self.range_start + margin as usize;
            if start_on_screen && !self.told_reached_start {
                cx.widget_action(self.widget_uid(), PortalListAction::ReachedStart);
            }
            self.told_reached_start = start_on_screen;
        }
        if let Some(margin) = self.reached_end_margin {
            let end_on_screen = self.at_end
                || self.last_visible_id.map_or(self.first_id, |id| id + 1) + margin as usize >= self.range_end;
            if end_on_screen && !self.told_reached_end {
                cx.widget_action(self.widget_uid(), PortalListAction::ReachedEnd);
            }
            self.told_reached_end = end_on_screen;
        }

        // Scrolling of every kind funnels through a draw, so one comparison here
        // notifies every viewport move or `at_end` transition — event-driven,
        // animated, draw-side renormalization, or content resizing — at most once
        // per frame. Skip frames that just performed an instant tail jump: their
        // `first_scroll` already points at the next draw while `at_end` still
        // describes the overflowing draw, and `redraw_area_in_draw` above has
        // already queued the settled catch-up frame that will notify once.
        if self.emit_scroll_actions && !tail_jumped {
            let pos = (self.first_id, self.first_scroll, self.bounce_overshoot);
            if pos != self.last_notified_pos || self.at_end != self.last_notified_at_end {
                self.last_notified_pos = pos;
                self.last_notified_at_end = self.at_end;
                cx.widget_action(self.widget_uid(), PortalListAction::Scroll);
            }
        }

        // A row the host asked to hold, judged last of all: against the window
        // this draw actually landed on, so a list whose rows moved under it is
        // measured where it now is rather than where it was, and after the
        // notifications above, which belong to the position just drawn.
        self.apply_keep_visible(cx);

        // A smooth scroll that went on out of sight finishes from where this draw put the list.
        self.drawn_since_scroll_step = true;
        if let ScrollState::ScrollingTo { next_frame, waits_for_draw: waits @ true, .. } = &mut self.scroll_state {
            *waits = false;
            *next_frame = cx.new_next_frame();
        }
}

    /// Draws the continuation rows of a short list: one quad per row, at the
    /// pitch of the row the ruling continues from, with the row nearest the
    /// viewport edge clamped to what is left. Nothing is allocated here — the
    /// run is two numbers and the quad is reused for every row.
    fn draw_filler_rows(&mut self, cx: &mut Cx2d, plan: FillerPlan) {
        let vi = self.vec_index;
        let run = filler_run(plan.band.gap, plan.pitch, MAX_FILLER_ROWS);
        let mut pos = plan.band.origin;
        for n in 0..run.rows {
            let size = if n + 1 == run.rows { run.last } else { plan.pitch };
            // Running backwards, a row is laid out from its own far edge.
            let start = if plan.band.step > 0 { pos } else { pos - size };
            self.filler.alternate =
                filler_alternate(plan.from_index, plan.band.step * (n as isize + 1));
            let rect = match vi {
                Vec2Index::Y => Rect {
                    pos: dvec2(plan.viewport.pos.x, plan.viewport.pos.y + start),
                    size: dvec2(plan.viewport.size.x, size),
                },
                Vec2Index::X => Rect {
                    pos: dvec2(plan.viewport.pos.x + start, plan.viewport.pos.y),
                    size: dvec2(size, plan.viewport.size.y),
                },
            };
            self.filler.draw_abs(cx, rect);
            pos += if plan.band.step > 0 { size } else { -size };
        }
    }

    /// Returns the index of the next visible item that will be drawn by this PortalList.
    pub fn next_visible_item(&mut self, cx: &mut Cx2d) -> Option<usize> {
        let vi = self.vec_index;
        // Propagate only the cross-axis component of the PortalList's own
        // `align` to the inner item turtle, so items shorter than the bar's
        // cross-axis size get centered. Main-axis align is intentionally
        // dropped: items are stacked along the flow direction and may
        // overflow (PortalList scrolls), so main-axis centering would either
        // create leading empty space when items don't fill the viewport or
        // misalign with the scroll origin. The default Align{x:0,y:0}
        // preserves prior top-left item behavior.
        let layout = if vi == Vec2Index::Y {
            Layout::flow_down().with_align_x(self.layout.align.x)
        } else {
            Layout::flow_right().with_align_y(self.layout.align.y)
        };

        if let Some(draw_state) = self.draw_state.get() {
            match draw_state {
                ListDrawState::Begin => {
                    // If the range shrank past the item we last showed first, we'd only draw items outside of it,
                    // so we show the last items instead.
                    if self.first_id >= self.range_end && self.range_end > self.range_start {
                        self.first_id = self.range_end - 1;
                        self.first_scroll = 0.0;
                    }
                    let viewport = cx.turtle().inner_rect();
                    let viewport_size = viewport.size.index(vi);
                    // A list with no size isn't laid out yet, so it has no end to keep in place.
                    if viewport_size > 0.0 {
                        if self.keep_end_on_resize && self.last_viewport_size > 0.0 {
                            let mut delta = viewport_size - self.last_viewport_size;
                            // Growing taller can't pull down more content than there is above the viewport.
                            if delta > 0.0 {
                                let first_index = self.first_id.saturating_sub(self.range_start);
                                let height_before = match &self.height_tree {
                                    Some(tree) if first_index > 0 => tree.prefix_sum(first_index - 1),
                                    _ => 0.0,
                                };
                                delta = delta.min((height_before - self.first_scroll).max(0.0));
                            }
                            self.first_scroll += delta;
                        }
                        self.last_viewport_size = viewport_size;
                    }
                    self.draw_state.set(ListDrawState::Down {
                        index: self.first_id,
                        pos: self.first_scroll,
                        viewport,
                    });
                    match vi {
                        Vec2Index::Y => {
                            cx.begin_turtle(
                                Walk {
                                    abs_pos: Some(dvec2(
                                        viewport.pos.x,
                                        viewport.pos.y + self.first_scroll,
                                    )),
                                    margin: Default::default(),
                                    width: Size::fill(),
                                    height: Size::fit(),
                                    ..Default::default()
                                },
                                layout,
                            );
                        }
                        Vec2Index::X => {
                            cx.begin_turtle(
                                Walk {
                                    abs_pos: Some(dvec2(
                                        viewport.pos.x + self.first_scroll,
                                        viewport.pos.y,
                                    )),
                                    margin: Default::default(),
                                    width: Size::fit(),
                                    height: Size::fill(),
                                    ..Default::default()
                                },
                                layout,
                            );
                        }
                    }
                    return Some(self.first_id);
                }
                ListDrawState::Down {
                    index,
                    pos,
                    viewport,
                }
                | ListDrawState::DownAgain {
                    index,
                    pos,
                    viewport,
                } => {
                    let is_down_again = draw_state.is_down_again();
                    let did_draw = cx.turtle_has_align_items();
                    let align_range = cx.get_turtle_align_range();
                    let rect = cx.end_turtle();
                    if did_draw {
                        self.draw_align_list.push(AlignItem {
                            align_range,
                            shift: pos,
                            size: rect.size,
                            index,
                        });
                    }

                    if !did_draw || pos + rect.size.index(vi) > viewport.size.index(vi) + VIEWPORT_END_TOLERANCE {
                        if self.first_id > self.range_start && !is_down_again {
                            let above = self.prev_drawn_before(self.first_id);
                            // Find the list's bottom like `end()` does, only counting items in the range.
                            let ran_out = !did_draw || index >= self.range_end;
                            let list_bottom = (ran_out && self.first_id < self.range_end).then(|| {
                                self.draw_align_list.iter()
                                    .filter(|item| item.index < self.range_end)
                                    .fold(self.first_scroll, |pos, item| pos + item.size.index(vi))
                            });
                            self.draw_state.set(ListDrawState::Up {
                                index: above,
                                pos: self.first_scroll,
                                list_bottom,
                                viewport,
                            });
                            match vi {
                                Vec2Index::Y => {
                                    cx.begin_turtle(
                                        Walk {
                                            abs_pos: Some(dvec2(viewport.pos.x, viewport.pos.y)),
                                            margin: Default::default(),
                                            width: Size::fill(),
                                            height: Size::fit(),
                                            ..Default::default()
                                        },
                                        layout,
                                    );
                                }
                                Vec2Index::X => {
                                    cx.begin_turtle(
                                        Walk {
                                            abs_pos: Some(dvec2(viewport.pos.x, viewport.pos.y)),
                                            margin: Default::default(),
                                            width: Size::fit(),
                                            height: Size::fill(),
                                            ..Default::default()
                                        },
                                        layout,
                                    );
                                }
                            }
                            return Some(above);
                        } else {
                            self.draw_state.set(ListDrawState::End { viewport });
                            return None;
                        }
                    }
                    let next = self.next_drawn_after(index);
                    if is_down_again {
                        self.draw_state.set(ListDrawState::DownAgain {
                            index: next,
                            pos: pos + rect.size.index(vi),
                            viewport,
                        });
                    } else {
                        self.draw_state.set(ListDrawState::Down {
                            index: next,
                            pos: pos + rect.size.index(vi),
                            viewport,
                        });
                    }
                    match vi {
                        Vec2Index::Y => {
                            cx.begin_turtle(
                                Walk {
                                    abs_pos: Some(dvec2(
                                        viewport.pos.x,
                                        viewport.pos.y + pos + rect.size.index(vi),
                                    )),
                                    margin: Default::default(),
                                    width: Size::fill(),
                                    height: Size::fit(),
                                    ..Default::default()
                                },
                                layout,
                            );
                        }
                        Vec2Index::X => {
                            cx.begin_turtle(
                                Walk {
                                    abs_pos: Some(dvec2(
                                        viewport.pos.x + pos + rect.size.index(vi),
                                        viewport.pos.y,
                                    )),
                                    margin: Default::default(),
                                    width: Size::fit(),
                                    height: Size::fill(),
                                    ..Default::default()
                                },
                                layout,
                            );
                        }
                    }
                    return Some(next);
                }
                ListDrawState::Up {
                    index,
                    pos,
                    list_bottom,
                    viewport,
                } => {
                    let did_draw = cx.turtle_has_align_items();
                    let align_range = cx.get_turtle_align_range();
                    let rect = cx.end_turtle();
                    if did_draw {
                        self.draw_align_list.push(AlignItem {
                            align_range,
                            size: rect.size,
                            shift: 0.0,
                            index,
                        });
                    }
                    if index == self.range_start {
                        if pos - rect.size.index(vi) > 0.0 {
                            if let Some(last_index) =
                                self.draw_align_list.iter().map(|v| v.index).max()
                            {
                                let next = self.next_drawn_after(last_index);
                                let total_height: f64 =
                                    self.draw_align_list.iter().map(|v| v.size.index(vi)).sum();
                                self.draw_state.set(ListDrawState::DownAgain {
                                    index: next,
                                    pos: total_height,
                                    viewport,
                                });
                                // Axis-aware like the Down path: a horizontal
                                // list's re-entry item must NOT be a Fill-wide
                                // row — it was measured at the whole viewport
                                // width, which poisoned the size tree (the
                                // scrollbar handle changed length while
                                // scrolling a horizontal list).
                                match vi {
                                    Vec2Index::Y => cx.begin_turtle(
                                        Walk {
                                            abs_pos: Some(dvec2(
                                                viewport.pos.x,
                                                viewport.pos.y + total_height,
                                            )),
                                            margin: Default::default(),
                                            width: Size::fill(),
                                            height: Size::fit(),
                                            ..Default::default()
                                        },
                                        layout,
                                    ),
                                    Vec2Index::X => cx.begin_turtle(
                                        Walk {
                                            abs_pos: Some(dvec2(
                                                viewport.pos.x + total_height,
                                                viewport.pos.y,
                                            )),
                                            margin: Default::default(),
                                            width: Size::fit(),
                                            height: Size::fill(),
                                            ..Default::default()
                                        },
                                        layout,
                                    ),
                                }
                                return Some(next);
                            }
                        }
                        self.draw_state.set(ListDrawState::End { viewport });
                        return None;
                    }

                    // If drawing down ran out of items, `end()` moves everything down so the last item ends at
                    // the viewport's bottom. That move can be more than a viewport's height (e.g., the last item
                    // just got a lot shorter), so draw enough items above to still fill the viewport afterward.
                    let stop_above = match list_bottom {
                        Some(bottom) => bottom.min(0.0) - viewport.size.index(vi),
                        None => 0.0,
                    };
                    if !did_draw || pos < stop_above {
                        self.draw_state.set(ListDrawState::End { viewport });
                        return None;
                    }

                    let above = self.prev_drawn_before(index);
                    self.draw_state.set(ListDrawState::Up {
                        index: above,
                        list_bottom,
                        pos: pos - rect.size.index(vi),
                        viewport,
                    });

                    // Same axis rule for every further "before first_id" item.
                    match vi {
                        Vec2Index::Y => cx.begin_turtle(
                            Walk {
                                abs_pos: Some(dvec2(viewport.pos.x, viewport.pos.y)),
                                margin: Default::default(),
                                width: Size::fill(),
                                height: Size::fit(),
                                ..Default::default()
                            },
                            layout,
                        ),
                        Vec2Index::X => cx.begin_turtle(
                            Walk {
                                abs_pos: Some(dvec2(viewport.pos.x, viewport.pos.y)),
                                margin: Default::default(),
                                width: Size::fit(),
                                height: Size::fill(),
                                ..Default::default()
                            },
                            layout,
                        ),
                    }

                    return Some(above);
                }
                _ => (),
            }
        }
        None
    }

    /// Creates a new widget from the given `template` or returns an existing widget,
    /// if one already exists with the same `entry_id`.
    pub fn item(&mut self, cx: &mut Cx, entry_id: usize, template: LiveId) -> WidgetRef {
        self.item_with_existed(cx, entry_id, template).0
    }

    /// Creates a new widget from the given `template` or returns an existing widget,
    /// if one already exists with the same `entry_id` and `template`.
    pub fn item_with_existed(
        &mut self,
        cx: &mut Cx,
        entry_id: usize,
        template: LiveId,
    ) -> (WidgetRef, bool) {
        let (widget, existed) = self.item_with_existed_raw(cx, entry_id, template);
        // A new or recycled row takes this entry's part of the selection
        // (none, part or all), never what its widget showed before.
        if !existed && self.selectable {
            self.apply_selection_to(entry_id, &widget);
        }
        (widget, existed)
    }

    fn apply_selection_to(&self, item_id: usize, widget: &WidgetRef) {
        let Some((start, end)) = self.get_selection_range() else {
            widget.selection_clear();
            return;
        };
        let len = widget.selection_text_len();
        if item_id < start.0 || item_id > end.0 {
            widget.selection_clear();
        } else if item_id == start.0 && item_id == end.0 {
            widget.selection_set(start.1.min(len), end.1.min(len));
        } else if item_id == start.0 {
            widget.selection_set(start.1.min(len), len);
        } else if item_id == end.0 {
            widget.selection_set(0, end.1.min(len));
        } else {
            widget.selection_select_all();
        }
    }

    fn item_with_existed_raw(
        &mut self,
        cx: &mut Cx,
        entry_id: usize,
        template: LiveId,
    ) -> (WidgetRef, bool) {
        use std::collections::hash_map::Entry;

        if let Some(template_ref) = self.templates.get(&template) {
            let template_value: ScriptValue = template_ref.as_object().into();
            // Instantiate items in the VM whose heap actually minted the template.
            // Using `cx.with_vm` (the main VM) here would dereference an isolate-heap
            // object id against the main heap and panic out-of-bounds. Resolving from
            // the template ref itself is exact; for a non-isolated (main-app) list it
            // yields MAIN_SPLASH_VM_ID, i.e. exactly `cx.with_vm`, so normal usage is
            // unchanged.
            let Some(vm_id) = cx.script_ref_vm_id(template_ref) else {
                // The isolate that minted this template has been reclaimed, so
                // the list is on its way out too. An empty item is the only
                // honest answer: instantiating from a dead heap is what the
                // comment above warns about.
                return (WidgetRef::empty(), false);
            };
            match self.items.entry(entry_id) {
                Entry::Occupied(mut occ) => {
                    if occ.get().template == template {
                        (occ.get().widget.clone(), true)
                    } else {
                        let widget_ref = if let Some(reused) = self
                            .reusable_items
                            .get_mut(&template)
                            .and_then(|pool| pool.pop())
                        {
                            let widget_ref = reused.widget;
                            // Reused items must be reset to template defaults, otherwise
                            // stale instance/animator state (e.g. selected) can leak to a new entry.
                            cx.with_script_vm_id(vm_id, |vm| {
                                let mut widget_ref = widget_ref.clone();
                                widget_ref.script_apply(
                                    vm,
                                    &Apply::Reload,
                                    &mut Scope::empty(),
                                    template_value,
                                );
                            });
                            widget_ref
                        } else {
                            cx.with_script_vm_id(vm_id, |vm| {
                                WidgetRef::script_from_value(vm, template_value)
                            })
                        };
                        occ.insert(WidgetItem {
                            template,
                            widget: widget_ref.clone(),
                        });
                        cx.widget_tree_insert_child(
                            self.uid,
                            LiveId(entry_id as u64),
                            widget_ref.clone(),
                        );
                        (widget_ref, false)
                    }
                }
                Entry::Vacant(vac) => {
                    let widget_ref = if let Some(reused) = self
                        .reusable_items
                        .get_mut(&template)
                        .and_then(|pool| pool.pop())
                    {
                        let widget_ref = reused.widget;
                        // Reused items must be reset to template defaults, otherwise
                        // stale instance/animator state (e.g. selected) can leak to a new entry.
                        cx.with_script_vm_id(vm_id, |vm| {
                            let mut widget_ref = widget_ref.clone();
                            widget_ref.script_apply(
                                vm,
                                &Apply::Reload,
                                &mut Scope::empty(),
                                template_value,
                            );
                        });
                        widget_ref
                    } else {
                        cx.with_script_vm_id(vm_id, |vm| {
                            WidgetRef::script_from_value(vm, template_value)
                        })
                    };
                    vac.insert(WidgetItem {
                        template,
                        widget: widget_ref.clone(),
                    });
                    cx.widget_tree_insert_child(
                        self.uid,
                        LiveId(entry_id as u64),
                        widget_ref.clone(),
                    );
                    (widget_ref, false)
                }
            }
        } else {
            error!("Template not found: {template}. Did you add it to the <PortalList> instance?");
            (WidgetRef::empty(), false)
        }
    }

    /// Returns a reference to the template and widget for the given `entry_id`.
    pub fn get_item(&self, entry_id: usize) -> Option<(LiveId, WidgetRef)> {
        self.items
            .get(&entry_id)
            .map(|item| (item.template, item.widget.clone()))
    }

    /// Returns the current in-use items in this PortalList, keyed by entry id.
    ///
    /// This excludes widgets in the reusable pool.
    pub fn items(&self) -> &ComponentMap<usize, WidgetItem> {
        &self.items
    }

    /// Move one item's ink after the list has laid it out: `offset` slides
    /// it, `lift` raises it out of the paint order so it draws over the
    /// items the list painted after it. `false` when that entry drew
    /// nothing this pass.
    ///
    /// For a list that carries a row under a pointer. The list's own layout
    /// knows nothing of it: this runs once the draw pass is done, the item
    /// ranges are still the ones this pass recorded, and the next pass
    /// starts from an untouched list. The areas move with the ink, so an
    /// offset item hit-tests where it is drawn — a caller that needs the
    /// unmoved geometry takes it before it calls this.
    pub fn offset_drawn_item(
        &self,
        cx: &mut Cx2d,
        entry_id: usize,
        offset: DVec2,
        lift: f32,
    ) -> bool {
        let Some(item) = self.draw_align_list.iter().find(|item| item.index == entry_id) else {
            return false;
        };
        if offset.x != 0.0 || offset.y != 0.0 {
            cx.shift_align_range(&item.align_range, offset);
        }
        if lift != 0.0 {
            cx.lift_align_range(&item.align_range, lift);
        }
        true
    }

    pub fn set_item_range(&mut self, cx: &mut Cx, range_start: usize, range_end: usize) {
        let range_changed = self.range_start != range_start || self.range_end != range_end;
        self.range_start = range_start;

        if range_changed {
            self.range_end = range_end;

            // Initialize or resize the height tree, where skipped items take up no space.
            let size = range_end.saturating_sub(range_start);
            let average = self.height_cache.average();
            let tree = self.height_tree.get_or_insert_with(|| HeightTree::new(0, average));
            self.skipped.resize_tree(tree, range_start, size);

            if self.tail_range {
                self.first_id = self.range_end.max(1) - 1;
                self.first_scroll = 0.0;
                self.last_viewport_size = 0.0;
            }
            self.update_scroll_bar(cx);
        }
    }

    /// The host's items changed places from `at` on: the `removed` items at `at` are gone, `added`
    /// new ones stand there now, and every item after them is the same item under an id shifted by
    /// `added - removed`. For a list over a document whose edits insert and remove rows in its
    /// middle. Keeps each other item's measured height (a new item is estimated with the average
    /// until it is drawn), the widgets of the items before and after the splice (those after are
    /// re-keyed; the removed items' widgets are dropped, or parked for reuse where `reuse_items`
    /// says so, the way items leaving the list already are), the viewport anchor (`first_id`
    /// shifts with its item; inside the removed range it becomes `at`, keeping `first_scroll`),
    /// the skipped ranges and the selection (shifted, clipped at the splice, and cleared if
    /// nothing remains), and the range end (`range_end` moves by `added - removed`). A pending
    /// item press follows its item and clears if that item was removed. Nothing is drawn;
    /// the next draw lays the list out from the new state.
    pub fn splice_items(&mut self, cx: &mut Cx, at: usize, removed: usize, added: usize) {
        let at = at.clamp(self.range_start, self.range_end);
        let removed = removed.min(self.range_end - at);
        let added = added.min(usize::MAX - (self.range_end - removed));
        if removed == 0 && added == 0 {
            return;
        }
        let remap = |id| spliced_id(id, at, removed, added);

        if let Some(tree) = &mut self.height_tree {
            tree.splice(at - self.range_start, removed, added);
        }
        self.range_end = remap(self.range_end).unwrap();
        self.first_id = remap(self.first_id).unwrap_or(at);
        self.last_notified_pos.0 = remap(self.last_notified_pos.0).unwrap_or(at);
        self.last_visible_id = self.last_visible_id.and_then(remap);
        self.keep_visible_in_draw = self.keep_visible_in_draw.and_then(remap);
        self.skipped.splice(at, removed, added);
        if let ScrollState::ScrollingTo { target_id, .. } = &mut self.scroll_state {
            *target_id = remap(*target_id).unwrap_or(at);
        }
        match self.draw_state.as_mut() {
            Some(ListDrawState::Down { index, .. }
                | ListDrawState::Up { index, .. }
                | ListDrawState::DownAgain { index, .. }) => {
                *index = remap(*index).unwrap_or(at);
            }
            _ => {}
        }
        // These slots still describe the surviving widgets' last drawn geometry.
        self.draw_align_list.retain_mut(|item| {
            let Some(id) = remap(item.index) else { return false };
            item.index = id;
            true
        });
        self.parked_items.retain_mut(|item| {
            let Some(id) = remap(item.item_id) else { return false };
            item.item_id = id;
            true
        });
        self.event_item_ids.retain_mut(|id| {
            let Some(new_id) = remap(*id) else { return false };
            *id = new_id;
            true
        });
        self.pressed_rows.retain_mut(|(id, digit)| {
            if let Some(new_id) = remap(*id) {
                *id = new_id;
                true
            } else {
                cx.fingers.cancel_digit_except(*digit, self.area);
                false
            }
        });
        self.item_press = self.item_press.and_then(|(digit, item_id, taps)| match item_id {
            Some(id) => remap(id).map(|new_id| (digit, Some(new_id), taps)),
            None => Some((digit, None, taps)),
        });

        // Rebuild both the keys and ComponentMap's visible set, without collisions between old and new ids.
        let mut old_items = std::mem::take(&mut self.items);
        let ids: Vec<_> = old_items.keys().copied().collect();
        for id in ids {
            let visible = old_items.is_visible(&id);
            let item = old_items.remove(&id).unwrap();
            if let Some(new_id) = remap(id) {
                if visible {
                    self.items.entry(new_id).or_insert(item);
                } else {
                    self.items.insert(new_id, item);
                }
            } else if self.reuse_items {
                self.reusable_items.entry(item.template).or_default().push(item);
            }
        }
        let had_selection = self.selection_anchor.is_some()
            || self.selection_cursor.is_some()
            || self.select_unit.is_some()
            || self.is_selecting;
        if had_selection {
            let remap_position = |(id, character)| {
                let (id, character) = remap(id).map_or((at, 0), |id| (id, character));
                if id >= self.range_end && self.range_end > self.range_start {
                    let last = self.range_end - 1;
                    let len = self.items.get(&last).map_or(usize::MAX, |item| item.widget.selection_text_len());
                    (last, len)
                } else {
                    (id, character)
                }
            };
            self.selection_anchor = self.selection_anchor.map(remap_position);
            self.selection_cursor = self.selection_cursor.map(remap_position);
            self.select_unit = self.select_unit
                .map(|(start, end)| (remap_position(start), remap_position(end)))
                .filter(|(start, end)| start != end);
            if self.range_end == self.range_start || !self.has_selection() {
                self.clear_selection(cx);
            } else {
                self.update_item_selections(cx);
            }
        }
        cx.widget_tree_mark_dirty(self.uid);
        self.update_scroll_bar(cx);
    }

    /// Every area this list owns for the question "whose press is this": its
    /// own area and its scroll bar's handle.
    ///
    /// [`CxFingers::is_mouse_held_outside`] is asked with the areas the host
    /// owns, and a bar of its own is one of them — a reader grabbing this
    /// list's bar is working this list, not some outside control, so the list
    /// still takes the key focus that press carries. The helper matches
    /// captures by owner, so a handle redrawn mid-drag still counts even
    /// though its `redraw_id` has moved on.
    ///
    /// This set is deliberately NOT used for the list's own raw-press gestures
    /// (drag-to-scroll, the selection drag). Those must stand down against the
    /// list's own bar just as they stand down against a slider: the bar is a
    /// continuously dragged control holding the pointer, and a drag of the bar
    /// that also drag-scrolled the list would move it twice, in opposite
    /// directions. They ask with `self.area` alone.
    pub fn own_press_areas(&self) -> [Area; 2] {
        [self.area, self.scroll_bar.area()]
    }

    pub fn update_scroll_bar(&mut self, cx: &mut Cx) {
        // Use pixel-based position from height_tree
        if let Some(ref tree) = self.height_tree {
            let first_idx = self.first_id.saturating_sub(self.range_start);

            // Get cumulative height up to (but not including) first_id
            let height_before = if first_idx > 0 {
                tree.prefix_sum(first_idx - 1)
            } else {
                0.0
            };

            // first_scroll is typically 0 or negative (item partially scrolled off top)
            // Negate it because negative first_scroll means we've scrolled down into the item
            let scroll_pos = (height_before - self.first_scroll).max(0.0);
            self.scroll_bar.set_scroll_pos_no_action(cx, scroll_pos);
        } else {
            // Fallback to old integer-based calculation
            let scroll_pos = ((self.first_id - self.range_start) as f64
                / ((self.range_end - self.range_start).max(self.view_window + 1) - self.view_window)
                    as f64)
                * self.scroll_bar.get_scroll_view_total();
            self.scroll_bar.set_scroll_pos_no_action(cx, scroll_pos);
        }
    }

    /// Applies a wheel or trackpad scroll event that this list owns (see [`Cx::is_scroll_owner`]).
    fn handle_scroll(&mut self, cx: &mut Cx, e: &ScrollEvent, delta: f64) {
        // Trackpad scrolling on macOS is a gesture with phases: user-driven deltas
        // while the fingers move (`Began`/`Changed`), then the OS's own decaying
        // `Momentum` deltas after they lift. Both are applied exactly as delivered,
        // so the feel and the deceleration are the native ones, and the OS ending
        // its stream on a touch gives the native instant stop. Phase-less events
        // (`None`: wheels, X11, Windows) apply their delta directly.
        match e.phase {
            ScrollPhase::Momentum => {
                // Only a stream this list is expecting, applying, or riding
                // pinned at an edge is processed; a stray stream (e.g. one whose
                // coast a press already caught) can't restart motion.
                if self.momentum.accepts_deltas(e.time)
                    && matches!(self.scroll_state, ScrollState::Stopped)
                    && delta != 0.0
                {
                    self.tail_range = false;
                    self.detect_tail_in_draw = true;
                    self.was_scrolling = false;
                    let before = (self.first_id, self.first_scroll);
                    // Overscroll at the top enters the pulldown bounce, like a
                    // touch flick does, seeded with the stream's velocity.
                    let dt = self
                        .momentum
                        .prev_delta_time()
                        .map_or(1.0 / 240.0, |prev| (e.time - prev).max(1.0 / 240.0));
                    let max_v = self.flick_scroll_maximum * PER_FRAME_TO_PER_SECOND;
                    let velocity = (delta / dt).clamp(-max_v, max_v);
                    self.delta_top_scroll(cx, delta, false, true, velocity, false, false);
                    if matches!(self.scroll_state, ScrollState::Pulldown { .. }) {
                        // The bounce owns the motion now; drop the rest of the
                        // stream so it can't fight the spring.
                        self.momentum = MomentumStream::Idle;
                    } else if (self.first_id, self.first_scroll) == before
                        || (self.at_end && delta < 0.0)
                    {
                        // Pinned at a non-bouncing edge: the delta had no effect
                        // and presses here are ordinary clicks, but the stream
                        // stays armed. If content grows past the edge (e.g.
                        // pagination prepending items), the next delta moves the
                        // list again and the flick continues naturally.
                        self.momentum =
                            MomentumStream::Pinned { last_delta_time: e.time };
                    } else {
                        self.momentum = MomentumStream::Live {
                            last_delta_time: e.time,
                            velocity,
                            direction: delta.signum(),
                        };
                    }
                    // A pinned stream's deltas change nothing; skip the redraw
                    // so a stream outliving the edge doesn't spin no-op frames.
                    if (self.first_id, self.first_scroll) != before
                        || !matches!(self.momentum, MomentumStream::Pinned { .. })
                    {
                        self.area.redraw(cx);
                    }
                }
            }
            ScrollPhase::MomentumEnded => {
                // A stream that ends while still live was cut by a touch (or
                // faded on its final delta); one that ends pinned or merely
                // expected just goes idle. The cut is kept because the touch
                // that caused it can be delivered after this event, and a
                // duplicate end event must not erase a fresh cut first.
                self.momentum = if self.momentum.is_live(e.time) {
                    MomentumStream::Cut { at: e.time }
                } else if matches!(self.momentum, MomentumStream::Cut { .. }) {
                    self.momentum
                } else {
                    MomentumStream::Idle
                };
            }
            ScrollPhase::Touched => {
                // A finger contacted the trackpad: instantly stop any kinetic
                // scrolling, like the native catch. The zero delta is not applied
                // and a drag in progress is left alone. If the touch stopped real
                // motion — including a stream whose end event already marked it
                // cut, in whichever order the two were delivered — its own press
                // (arriving separately at finger lift) is the second half of the
                // catch, not a click. During the rubber-band bounce the press is
                // likewise a catch, and the spring settles on its own.
                let was_moving =
                    self.motion_live(e.time) || self.momentum.cut_near(e.time);
                self.momentum = MomentumStream::Idle;
                if matches!(self.scroll_state, ScrollState::Flick { .. }) {
                    self.scroll_state = ScrollState::Stopped;
                    self.was_scrolling = false;
                    self.area.redraw(cx);
                }
                if was_moving {
                    self.touch_caught_motion_at = Some(e.time);
                }
            }
            ScrollPhase::Ended => {
                // Fingers lifted. Apply the final delta; the OS momentum stream
                // that may follow is now expected. A stretched rubber band
                // springs back from here instead (and takes no momentum).
                self.was_scrolling = false;
                self.scroll_state = ScrollState::Stopped;
                self.momentum = MomentumStream::Expected { since: e.time };
                self.stretching = false;
                if self.bounce_at_start
                    && self.first_id == self.range_start
                    && self.first_scroll > 0.0
                {
                    self.momentum = MomentumStream::Idle;
                    self.scroll_state = ScrollState::Pulldown {
                        next_frame: cx.new_next_frame(),
                        x0: self.first_scroll,
                        v0: 0.0,
                        clock: FrameClock::default(),
                        at_start: true,
                        touch: false,
                    };
                } else if self.bounce_at_end && self.bounce_overshoot > 0.0 {
                    self.momentum = MomentumStream::Idle;
                    self.scroll_state = ScrollState::Pulldown {
                        next_frame: cx.new_next_frame(),
                        x0: self.bounce_overshoot,
                        v0: 0.0,
                        clock: FrameClock::default(),
                        at_start: false,
                        touch: false,
                    };
                }
                if delta != 0.0 {
                    self.tail_range = false;
                    self.detect_tail_in_draw = true;
                    self.delta_top_scroll(cx, delta, true, false, 0.0, false, true);
                    self.area.redraw(cx);
                }
            }
            // Finger-driven deltas apply directly, stretching the rubber band
            // past an edge. A user-driven delta also stops any in-progress
            // momentum fling, so putting fingers back on the pad catches the
            // scroll.
            ScrollPhase::Began | ScrollPhase::Changed => {
                self.tail_range = false;
                self.detect_tail_in_draw = true;
                self.was_scrolling = false;
                self.momentum = MomentumStream::Idle;
                if delta != 0.0 {
                    self.last_finger_scroll_time = Some(e.time);
                }
                self.scroll_state = ScrollState::Stopped;
                self.delta_top_scroll(cx, delta, false, false, 0.0, false, true);
                self.area.redraw(cx);
            }
            // `None` (wheels) applies the delta directly and clips at the edges.
            _ => {
                self.tail_range = false;
                self.detect_tail_in_draw = true;
                self.was_scrolling = false;
                self.momentum = MomentumStream::Idle;
                self.bounce_overshoot = 0.0;
                self.scroll_state = ScrollState::Stopped;
                // Clip to the top and don't transition to pulldown; overscroll bounce
                // is only for touch drag/flick.
                self.delta_top_scroll(cx, delta, true, false, 0.0, false, true);
                // Note: we intentionally do NOT reset `at_end` here.
                // `at_end` is authoritatively recalculated each draw cycle
                // in `end()`, and the redraw is already triggered below.
                // Eagerly resetting it here would create a stale `false` value
                // visible to any code that checks `is_at_end()` before the
                // next draw completes.
                self.area.redraw(cx);
            }
        }
    }

    /// Instantly stops every kind of scroll motion — drag/fling/bounce animation,
    /// rubber-band overshoot, and any OS momentum stream — returning the list to its
    /// resting state. Explicit navigation (keyboard, programmatic scrolls) calls this
    /// first, so no leftover motion resumes from wherever the viewport lands.
    /// Give up every scroll this list has in flight, the drag a press just
    /// began included: for a widget built on this one whose own gesture
    /// takes a press over once the rows have had it.
    pub(crate) fn stop_all_scroll_motion(&mut self) {
        self.scroll_state = ScrollState::Stopped;
        self.momentum = MomentumStream::Idle;
        self.bounce_overshoot = 0.0;
        self.stretching = false;
        self.was_scrolling = false;
        self.caught_fling = None;
    }

    /// Whether this list takes a new scroll gesture that starts with `scroll` along its axis, judged from
    /// where it rests now: it can move that way (see [`list_keeps_scroll_delta`]), or it contains its scrolls.
    fn takes_new_scroll(&self, scroll: f64) -> bool {
        // Positive toward the start.
        let delta = -scroll;
        let empty = self.range_start == self.range_end;
        let at_start = empty || (self.first_id == self.range_start && self.first_scroll >= 0.0);
        let at_end = empty || self.at_end;
        let band = !empty
            && ((self.first_id == self.range_start && self.first_scroll > 0.0) || self.bounce_overshoot > 0.0);
        self.is_scrollable()
            && (self.contain_scroll || delta == 0.0 || list_keeps_scroll_delta(delta, at_start, at_end, band))
    }

    /// Whether a press at `time` belongs to a touch that just stopped live motion.
    fn press_is_catch(&self, time: f64) -> bool {
        self.touch_caught_motion_at
            .is_some_and(|at| time - at < CATCH_PRESS_WINDOW)
    }

    /// Whether anything is moving the list at `time`: an animation state, a live
    /// coast, or active finger-driven scrolling. Presses during any of these are
    /// stops, not clicks.
    fn motion_live(&self, time: f64) -> bool {
        matches!(
            self.scroll_state,
            ScrollState::Flick { parked: false, .. }
                | ScrollState::Pulldown { .. }
                | ScrollState::ScrollingTo { .. }
                | ScrollState::Tailing { .. }
        ) || self.momentum.is_live(time)
            || press_settles_finger_scroll(self.last_finger_scroll_time, time)
    }

    /// Builds the bounce that springs back a stretch past either edge when a press lets go,
    /// starting with the press's release `velocity`, or `None` if nothing is stretched.
    fn build_release_bounce(&self, cx: &mut Cx, velocity: f64) -> Option<ScrollState> {
        if self.bounce_at_start
            && self.first_id == self.range_start
            && self.first_scroll > 0.0
        {
            Some(ScrollState::Pulldown {
                next_frame: cx.new_next_frame(),
                x0: self.first_scroll,
                v0: velocity,
                clock: FrameClock::default(),
                at_start: true,
                touch: true,
            })
        } else if self.bounce_at_end && self.bounce_overshoot > 0.0 {
            // The lift velocity carries into the bounce here too:
            // positive into the overscroll, so a flick released
            // mid-stretch springs farther before returning.
            Some(ScrollState::Pulldown {
                next_frame: cx.new_next_frame(),
                x0: self.bounce_overshoot,
                v0: -velocity,
                clock: FrameClock::default(),
                at_start: false,
                touch: true,
            })
        } else {
            None
        }
    }

    fn delta_top_scroll(
        &mut self,
        cx: &mut Cx,
        delta: f64,
        clip_top: bool,
        transition_to_pulldown: bool,
        bounce_velocity: f64,
        touch: bool,
        user_driven: bool,
    ) {
        let mut delta = delta;
        if user_driven {
            self.user_scroll_travel += delta;
        }
        let fingers_down = !clip_top && !transition_to_pulldown;
        let extent = self.drawn_size.index(self.vec_index);
        let pinned_to_top = self.is_pinned_to_top();

        // A finger-driven gesture past the end edge stretches the rubber band
        // instead of scrolling. A finger on the screen follows the loose iOS
        // curve, a trackpad finger the stiffer linear one (see `scroll_motion`);
        // movement back toward the content unwinds along the same curve first.
        if fingers_down
            && self.bounce_at_end
            && !pinned_to_top
            && self.at_end
            && (delta < 0.0 || self.bounce_overshoot > 0.0)
        {
            let raw = stretch_raw(self.bounce_overshoot, extent, touch) - delta;
            if raw >= 0.0 {
                self.bounce_overshoot = stretch_displayed(raw, extent, touch);
                delta = 0.0;
            } else {
                self.bounce_overshoot = 0.0;
                delta = -raw;
            }
        }

        if self.range_start == self.range_end {
            self.first_scroll = 0.0;
        } else if self.first_id == self.range_start
            && self.bounce_at_start
            && fingers_down
            && delta > 0.0
            && self.first_scroll + delta > 0.0
        {
            // Same rubber band past the start edge: split the delta at the edge
            // and damp only the part beyond it.
            let into = (-self.first_scroll).max(0.0).min(delta);
            let over = delta - into;
            let raw = stretch_raw(self.first_scroll.max(0.0), extent, touch) + over;
            self.first_scroll =
                self.first_scroll.min(0.0) + into + stretch_displayed(raw, extent, touch);
        } else if self.first_id == self.range_start
            && self.bounce_at_start
            && fingers_down
            && touch
            && delta < 0.0
            && self.first_scroll > 0.0
        {
            // A finger moving back toward the content unwinds the stretch along
            // the same curve it stretched by, so the content tracks the finger;
            // only travel beyond the unwind scrolls the content again.
            let raw = stretch_raw(self.first_scroll, extent, true) + delta;
            if raw >= 0.0 {
                self.first_scroll = stretch_displayed(raw, extent, true);
            } else {
                self.first_scroll = raw;
            }
        } else {
            self.first_scroll += delta;
        }
        // A finger pushing pinned rows toward the end can only unwind a stretch at the top.
        // The rest of that push goes nowhere, so the drag carries on.
        if fingers_down && pinned_to_top && delta < 0.0 {
            self.first_scroll = self.first_scroll.max(0.0);
            delta = 0.0;
        }

        // One huge downward wheel delta (a fast coast) used to leave the whole
        // travel as negative first_scroll backlog: the draw loop then
        // instantiates and draws every row between the old viewport and the
        // new one (dy=8000 drew ~200 live rows down to y=-7391), only for
        // end() to renormalise afterwards. Convert any beyond-a-viewport
        // backlog into a first_id jump through the height tree first — the
        // same mapping a scroll-bar drag lands by — so the draw only ever
        // walks the rows around the viewport.
        // Scrolling up out of sight (a fling or a smooth scroll) leaves the same backlog above
        // `first_id`, except at the start, where a gap is overscroll.
        if extent > 0.0
            && (self.first_scroll < -extent || (self.first_scroll > extent && self.first_id > self.range_start))
        {
            if let Some(tree) = self.height_tree.as_ref() {
                let first_idx = self.first_id.saturating_sub(self.range_start);
                let height_before =
                    if first_idx > 0 { tree.prefix_sum(first_idx - 1) } else { 0.0 };
                let target = (height_before - self.first_scroll).max(0.0);
                let (item_idx, offset) = tree.find_position(target);
                self.first_id = self.range_start + item_idx;
                self.first_scroll = -offset;
            }
        }

        if self.first_id == self.range_start {
            if !self.bounce_at_start {
                self.first_scroll = self.first_scroll.min(0.0);
            }
            if transition_to_pulldown && self.bounce_at_start && self.first_scroll > 0.0 {
                self.scroll_state = ScrollState::Pulldown {
                    next_frame: cx.new_next_frame(),
                    x0: self.first_scroll,
                    v0: bounce_velocity,
                    clock: FrameClock::default(),
                    at_start: true,
                    touch,
                };
            }
        }
        if clip_top && self.first_id == self.range_start && self.first_scroll > 0.0 {
            self.first_scroll = 0.0;
        }
        if self.at_end && delta < 0.0 {
            self.was_scrolling = false;
            if transition_to_pulldown
                && self.bounce_at_end
                && !pinned_to_top
                && bounce_velocity < 0.0
                && !matches!(self.scroll_state, ScrollState::Pulldown { .. })
            {
                // A fling reaching the end bounces there too, seeded with the
                // remaining momentum.
                self.scroll_state = ScrollState::Pulldown {
                    next_frame: cx.new_next_frame(),
                    x0: 0.0,
                    v0: -bounce_velocity,
                    clock: FrameClock::default(),
                    at_start: false,
                    touch,
                };
            } else {
                self.scroll_state = ScrollState::Stopped;
            }
        }
        self.stretching = fingers_down
            && ((self.first_id == self.range_start && self.first_scroll > 0.0)
                || self.bounce_overshoot > 0.0);
        self.update_scroll_bar(cx);
    }

    /// Returns `true` if currently at the end of the list.
    pub fn is_at_end(&self) -> bool {
        self.at_end
    }

    /// Whether the items don't all fit in the viewport, so the list has somewhere to scroll.
    pub fn is_scrollable(&self) -> bool {
        let is_at_start = self.first_id <= self.range_start && self.first_scroll > -0.5;
        self.range_end > self.range_start && !(is_at_start && self.at_end)
    }

    /// Whether the rows sit at the top of a list they don't fill. The draw never lets them move
    /// up from there, so they can't stretch, bounce or fling toward the end.
    fn is_pinned_to_top(&self) -> bool {
        self.align_top_when_empty && self.not_filling_viewport && self.at_end
    }

    /// Whether a press may drag-scroll this list: a nested scrollable that took the drag keeps
    /// it. A list with nothing to scroll only rubber-bands, so any scrollable around it goes first.
    fn is_drag_scroll_allowed(&self, cx: &mut Cx, digit_id: DigitId) -> bool {
        if self.is_scrollable() {
            cx.is_scroll_drag_owner(digit_id, self.vec_index, self.area)
        } else {
            cx.fingers.scroll_drag_owner(digit_id, self.vec_index).is_none()
        }
    }

    /// Whether something else holds the mouse, so our drag scroll leaves the press to it. A widget inside us
    /// that didn't claim its drag, like a button, doesn't count, since we take its press over once it's a drag.
    fn is_mouse_held_outside_drag_scroll(&self, cx: &Cx) -> bool {
        let mouse: DigitId = live_id!(mouse).into();
        if cx.fingers.is_drag_claimed(mouse) || cx.fingers.is_press_held_outside(mouse, self.area) {
            cx.fingers.is_mouse_held_outside_scrollers(&[self.area])
        } else {
            cx.fingers.is_mouse_held_outside_drag_scroller(self.area)
        }
    }

    /// Enables or disables auto-tracking the last item in the list.
    pub fn set_tail_range(&mut self, tail_range: bool) {
        self.tail_range = tail_range;
    }

    /// Keeps the row at `index` on screen.
    ///
    /// A row that is already showing holds the list exactly where it is: this
    /// is the whole point of asking for it rather than scrolling to the row,
    /// which would move a list that had no need to move. A row that has gone
    /// off either edge is brought back the shortest way, landing
    /// `keep_visible_lead` rows short of the edge it came back over so it is
    /// not pinned flush against it.
    ///
    /// Ask for this whenever the row the host cares about may have moved under
    /// the list: after rows were inserted or removed above it (its index has
    /// changed, so the list is showing a different stretch of the data than
    /// the host thinks), or when the current item is chosen somewhere else
    /// entirely and this list is one of the places that shows it. It is a
    /// one-shot request, honoured at the end of the next draw and then
    /// forgotten, so the user is free to scroll the row off afterwards — the
    /// list never drags it back on its own.
    ///
    /// Two positions the list already holds win over the request, and it is
    /// dropped rather than fought: a list that is tailing (`auto_tail` or
    /// [`Self::set_tail_range`]) is already following its last row, and a
    /// finger or a fling that owns the scroll is the user's, not the host's.
    pub fn keep_index_visible(&mut self, cx: &mut Cx, index: usize) {
        self.keep_visible_in_draw = Some(index);
        self.area.redraw(cx);
    }

    /// Consumes a [`Self::keep_index_visible`] request at the end of a draw,
    /// where the window that was actually drawn is known.
    fn apply_keep_visible(&mut self, cx: &mut Cx2d) {
        let Some(index) = self.keep_visible_in_draw.take() else {
            return;
        };
        if index >= self.range_end {
            return;
        }
        // The tail owns a tailing list, and a gesture owns a list being
        // scrolled; either way the request has nothing to correct.
        if self.tail_range
            || matches!(
                self.scroll_state,
                ScrollState::Flick { .. }
                    | ScrollState::Pulldown { .. }
                    | ScrollState::Drag { .. }
            )
        {
            return;
        }
        if let Some(first_id) = first_id_keeping_index_visible(
            index,
            self.first_id,
            self.visible_items,
            self.last_visible_id,
            self.range_start,
            self.keep_visible_lead,
            |id| self.prev_drawn_before(id),
        ) {
            self.first_id = first_id;
            self.first_scroll = 0.0;
            // The list was repositioned by code, so showing an end of it now
            // is news again — the same rule `set_first_id_and_scroll` follows.
            self.forget_reached_edges();
            cx.redraw_area_in_draw(self.area);
        }
    }

    /// Sets the flow direction, e.g. to switch a list between a vertical
    /// (`Flow::Down`) and horizontal (`Flow::right()`) layout at runtime.
    pub fn set_flow(&mut self, cx: &mut Cx, flow: Flow) {
        if self.layout.flow != flow {
            self.layout.flow = flow;
            // `vec_index` is the axis the list actually lays out along; it's normally
            // derived from `flow` in `on_after_apply`, so keep it in sync here too.
            self.vec_index = if let Flow::Down = flow { Vec2Index::Y } else { Vec2Index::X };
            self.redraw(cx);
        }
    }

    /// Tells the list which items to skip, e.g. the ones in a collapsed group, besides its summary item.
    ///
    /// `ranges` are ranges of item ids, which must be in order with no overlaps. The list skips right over
    /// those items while drawing (so it doesn't keep them around or send them events), and counts
    /// them as taking up no space for scrolling. Items that aren't skipped anymore get an estimated
    /// height again until they're drawn.
    ///
    /// The list still asks for a skipped item in a few cases: a draw always starts at `first_id`, and
    /// the list never skips the first or last item in the range, since drawing those is how it knows
    /// it reached an end. Draw any skipped item it asks for at zero size.
    ///
    /// Call this before drawing any items, e.g. right after [`Self::set_item_range()`].
    /// It's cheap when nothing changed, so it's fine to call it on every draw.
    pub fn set_skipped_ranges(&mut self, ranges: &[Range<usize>]) {
        if ranges != self.skipped.0.as_slice() {
            self.skipped.set(ranges, self.range_start, self.height_tree.as_mut());
        }
    }

    /// Returns the item to draw after `index` on the way down.
    ///
    /// That's the next one that isn't skipped (see [`Self::set_skipped_ranges()`]), but it never
    /// skips past the last item in the range.
    fn next_drawn_after(&self, index: usize) -> usize {
        self.skipped.next_unskipped_after(index).min(self.range_end.saturating_sub(1)).max(index + 1)
    }

    /// Returns the item to draw before `index` on the way up.
    ///
    /// That's the last one before `index` that isn't skipped, but it never skips past the first
    /// item in the range.
    fn prev_drawn_before(&self, index: usize) -> usize {
        self.skipped.prev_unskipped_before(index).max(self.range_start)
    }

    /// Sets the first visible item and scroll offset.
    pub fn set_first_id_and_scroll(&mut self, first_id: usize, first_scroll: f64) {
        self.set_first_id_and_scroll_in_place(first_id, first_scroll);
        // The list was repositioned by code, so showing the start/end now is
        // news again (e.g. a list re-purposed for other content).
        self.forget_reached_edges();
        // The new position is meant for the viewport we'll draw next, not the last one.
        self.last_viewport_size = 0.0;
    }

    /// Sets the first visible item and scroll offset to keep showing the same content.
    ///
    /// This is for when the items changed but the view shouldn't move, e.g. after items got added
    /// above the first one. Unlike [`Self::set_first_id_and_scroll()`], a start or end of the list
    /// that's already on screen doesn't get announced again (see [`PortalListAction::ReachedStart`]).
    pub fn set_first_id_and_scroll_in_place(&mut self, first_id: usize, first_scroll: f64) {
        self.first_id = first_id;
        // A positive offset on the first item means a gap above the start edge;
        // when that edge doesn't bounce, pin to it rather than letting a
        // programmatic reposition conjure overscroll no gesture could create.
        self.first_scroll = if first_id == self.range_start && !self.bounce_at_start {
            first_scroll.min(0.0)
        } else {
            first_scroll
        };
    }

    /// Forget that we already announced the start/end being on screen, so the
    /// next draw that shows one announces it again.
    fn forget_reached_edges(&mut self) {
        self.told_reached_start = false;
        self.told_reached_end = false;
    }

    /// Returns the number of items that are currently visible in the viewport.
    pub fn visible_items(&self) -> usize {
        self.visible_items
    }

    /// The item currently shown first. A list whose content shrank under it
    /// needs this to notice that its viewport is now past the end.
    /// One past the last item id set by `set_item_range`.
    pub fn range_end(&self) -> usize {
        self.range_end
    }

    /// The current scroll offset of `first_id`'s top relative to the
    /// viewport start (paired with [`Self::set_first_id_and_scroll`] for
    /// programmatic nudges; the draw pass renormalizes and clamps).
    pub fn first_scroll(&self) -> f64 {
        self.first_scroll
    }

    pub fn first_id(&self) -> usize {
        self.first_id
    }

    /// Returns the viewport's length along the list, inside its padding.
    ///
    /// `end()` uses this same size when it moves the bottom of the list to the bottom of the viewport.
    fn viewport_size(&self) -> f64 {
        let vi = self.vec_index;
        (self.drawn_size.index(vi) - self.layout.padding.size().index(vi)).max(0.0)
    }

    /// Computes the top position of `target_id` relative to the viewport top
    /// using `first_id`, `first_scroll`, and the height tree.
    ///
    /// Returns `None` if the height tree is not yet available (before the first draw).
    /// A return value of `0.0` means the item's top is exactly at the viewport top;
    /// negative means it is above the viewport, positive means below.
    fn item_top_from_height_tree(&self, target_id: usize) -> Option<f64> {
        let tree = self.height_tree.as_ref()?;
        let first_idx = self.first_id.saturating_sub(self.range_start);
        let target_idx = target_id.saturating_sub(self.range_start);

        let prefix = |i: usize| if i > 0 { tree.prefix_sum(i - 1) } else { 0.0 };

        if target_id >= self.first_id {
            Some(self.first_scroll + prefix(target_idx) - prefix(first_idx))
        } else {
            Some(self.first_scroll - (prefix(first_idx) - prefix(target_idx)))
        }
    }

    /// Initiates a smooth scrolling animation to the specified target item.
    ///
    /// If the target item's top is already visible within the viewport, no scrolling
    /// occurs and [`PortalListAction::SmoothScrollReached`] is emitted immediately.
    ///
    /// Otherwise, the list animates until the target item's top edge is positioned at
    /// `top_offset` pixels below the viewport's top edge, or as close as the start or end
    /// of the list lets it get. A value of `0.0` places the item flush with the viewport
    /// top; `20.0` leaves a 20 px margin. Negative values are clamped to `0.0`.
    /// This also stops the list from following its end (see `set_tail_range()`). If `auto_tail`
    /// is on, the list follows its end again once it's scrolled back to the end.
    pub fn smooth_scroll_to(
        &mut self,
        cx: &mut Cx,
        target_id: usize,
        speed: f64,
        max_items_to_show: Option<usize>,
        top_offset: f64,
    ) {
        self.start_smooth_scroll(cx, target_id, speed, max_items_to_show, top_offset, false);
    }

    /// Starts a smooth scroll to the top of `target_id`, or to the end of the list if `to_end`.
    fn start_smooth_scroll(
        &mut self,
        cx: &mut Cx,
        target_id: usize,
        speed: f64,
        max_items_to_show: Option<usize>,
        top_offset: f64,
        to_end: bool,
    ) {
        if self.items.is_empty() {
            return;
        }
        if target_id < self.range_start || target_id > self.range_end {
            return;
        }

        // Check if the target item's top is already visible in the viewport.
        // Compute the target's top position relative to viewport using first_id,
        // first_scroll, and the height_tree — this avoids relying on widget rects
        // which may be clipped for partially-visible items.
        let viewport_size = self.viewport_size();
        let item_top = self.item_top_from_height_tree(target_id);
        if viewport_size > 0.0 {
            if let Some(item_top) = item_top {
                // A scroll to the end is already done if the list is at its end,
                // even if the last item is tall and its top is above the viewport.
                let settled = if to_end {
                    self.at_end
                } else {
                    item_top >= 0.0 && item_top < viewport_size
                };
                if settled {
                    // Stop any earlier smooth scroll that's still heading somewhere else,
                    // or it'd carry the list right past this target.
                    if matches!(self.scroll_state, ScrollState::ScrollingTo { target_id: id, to_end: was_to_end, .. }
                        if id != target_id || was_to_end != to_end)
                    {
                        self.scroll_state = ScrollState::Stopped;
                        self.was_scrolling = false;
                    }
                    // The list is already at its end, so follow its end from now on. Don't wait for the
                    // next draw to check: if new items were just added, that draw won't be at the end.
                    if self.at_end && self.auto_tail {
                        self.tail_range = true;
                    }
                    cx.widget_action(self.widget_uid(), PortalListAction::SmoothScrollReached);
                    return;
                }
            }
        }

        let max_items_to_show = max_items_to_show.unwrap_or(SMOOTH_SCROLL_MAXIMUM_WINDOW);

        // Determine scroll direction from the item's actual pixel position
        // relative to the viewport, not from index comparison alone.
        // When first_scroll is very negative, items with target_id > first_id
        // can still be above the viewport.
        let scroll_direction: f64 = if let Some(item_top) = item_top {
            if item_top < 0.0 {
                1.0
            } else {
                -1.0
            }
        } else {
            // Height tree unavailable; fall back to index comparison.
            if target_id > self.first_id {
                -1.0
            } else {
                1.0
            }
        };

        let starting_id: Option<usize>;
        if target_id > self.first_id {
            starting_id = ((target_id.saturating_sub(self.first_id)) > max_items_to_show)
                .then_some(target_id.saturating_sub(max_items_to_show));
        } else {
            starting_id = ((self.first_id.saturating_sub(target_id)) > max_items_to_show)
                .then_some(target_id + max_items_to_show);
        }

        if let Some(start) = starting_id {
            self.first_id = start;
        }
        // A programmatic scroll stops every other kind of motion first, so a
        // leftover fling, bounce, or OS momentum stream can't fight or resume
        // after it finishes.
        self.stop_all_scroll_motion();
        // Scrolling to anywhere but the end also stops the list from following its end,
        // otherwise each draw would pull the list right back down to the end.
        if !to_end {
            self.tail_range = false;
            self.tail_adjustment_needed = 0.0;
            self.detect_tail_in_draw = false;
        }
        self.scroll_state = ScrollState::ScrollingTo {
            target_id,
            delta: speed.abs() * scroll_direction,
            next_frame: cx.new_next_frame(),
            top_offset,
            to_end,
            waits_for_draw: false,
        };
    }

    /// Triggers a scrolling animation to the end of the list.
    ///
    /// The scroll ends with the bottom of the last item at the bottom of the viewport (even if that
    /// item is taller than the viewport). With `auto_tail`, the list follows its end from then on.
    pub fn smooth_scroll_to_end(
        &mut self,
        cx: &mut Cx,
        speed: f64,
        max_items_to_show: Option<usize>,
    ) {
        if self.items.is_empty() {
            return;
        }
        // `range_end` is exclusive, so the last item is one before it.
        let target_id = self.range_end.saturating_sub(1);
        // `speed` is a per-frame pixel delta. Scale it to the distance so the
        // animation takes the same time from anywhere in the list. Measure from the bottom
        // of the list to the bottom of the viewport, since that's where this scroll stops.
        let viewport_size = self.viewport_size();
        let speed = match self.item_top_from_height_tree(self.range_end) {
            Some(bottom) => ((bottom - viewport_size).abs() / SMOOTH_SCROLL_TO_END_FRAMES).max(speed),
            None => speed,
        };
        // By default, scroll the whole way instead of jumping to within a few items of the end first,
        // since that jump would be most of the distance and the scroll wouldn't look smooth.
        self.start_smooth_scroll(
            cx,
            target_id,
            speed,
            max_items_to_show.or(Some(usize::MAX)),
            0.0,
            true,
        );
    }

    /// Returns whether this PortalList is currently filling the viewport.
    pub fn is_filling_viewport(&self) -> bool {
        !self.not_filling_viewport
    }

    /// Returns where the item `item_id` was in the list's last draw, if it got drawn.
    ///
    /// Unlike [`Self::position_of_item()`], this doesn't need a `Cx`, and it goes from the start of the
    /// viewport like [`Self::first_scroll()`] does. So passing its `start` to [`Self::set_first_id_and_scroll()`]
    /// puts the item right back where it was drawn, e.g. to keep it in place when items get added above it.
    pub fn drawn_slot(&self, item_id: usize) -> Option<DrawnSlot> {
        let vi = self.vec_index;
        self.draw_align_list.iter()
            .find(|item| item.index == item_id)
            .map(|item| DrawnSlot { start: item.shift, size: item.size.index(vi) })
    }

    /// Returns the "start" position of the item with the given `entry_id`.
    pub fn position_of_item(&self, cx: &Cx, entry_id: usize) -> Option<f64> {
        const ZEROED: Rect = Rect {
            pos: Vec2d { x: 0.0, y: 0.0 },
            size: Vec2d { x: 0.0, y: 0.0 },
        };

        if let Some(item) = self.items.get(&entry_id) {
            let item_rect = item.widget.area().rect(cx);
            if self.is_parked(entry_id) || item_rect == ZEROED {
                return None;
            }
            let self_rect = self.area.rect(cx);
            if self_rect == ZEROED {
                return None;
            }
            let vi = self.vec_index;
            Some(item_rect.pos.index(vi) - self_rect.pos.index(vi))
        } else {
            None
        }
    }

    // ---- Cross-boundary text selection methods ----

    /// Whether the endpoints enclose a range (a single caret selects no text).
    pub fn has_selection(&self) -> bool {
        self.get_selection_range().is_some_and(|(a, b)| a != b)
    }

    /// Clear the selection state
    pub fn clear_selection(&mut self, cx: &mut Cx) {
        self.selection_anchor = None;
        self.selection_cursor = None;
        self.select_unit = None;
        self.is_selecting = false;
        self.select_scroll_state = None;

        // Clear selection on all items
        for item in self.items.values() {
            item.widget.selection_clear();
        }
        cx.hide_clipboard_actions();
        self.area.redraw(cx);
    }

    /// Find which item and character index is at the given absolute position
    fn hit_test_selection(&self, cx: &Cx, abs: DVec2) -> Option<(usize, usize)> {
        let vi = self.vec_index;
        let mouse_pos = abs.index(vi);
        if self.items.is_empty() {
            return None;
        }

        // Get the PortalList's own rect to check viewport bounds
        let list_rect = self.area.rect(cx);
        let list_top = list_rect.pos.index(vi);
        let list_bottom = list_top + list_rect.size.index(vi);

        // Find visible items (those with non-zero rects) and their bounds
        // Items in the map may include non-visible items with zero rects
        let mut first_visible_id: Option<usize> = None;
        let mut last_visible_id: Option<usize> = None;
        let mut bottom_edge = list_top;

        for (&item_id, item) in self.items.iter() {
            let rect = item.widget.area().clipped_rect(cx);
            if !self.is_parked(item_id) && rect.size.index(vi) > 0.0 {
                if first_visible_id.is_none() || item_id < first_visible_id.unwrap() {
                    first_visible_id = Some(item_id);
                }
                if last_visible_id.is_none() || item_id > last_visible_id.unwrap() {
                    last_visible_id = Some(item_id);
                }
                let item_bottom = rect.pos.index(vi) + rect.size.index(vi);
                if item_bottom > bottom_edge {
                    bottom_edge = item_bottom;
                }
            }
        }

        let first_id = first_visible_id.unwrap_or(self.first_id);
        let last_id = last_visible_id.unwrap_or(self.first_id);

        // Check if mouse is above or below the viewport
        if mouse_pos < list_top {
            return Some((first_id, 0));
        } else if mouse_pos > list_bottom {
            let text_len = self
                .items
                .get(&last_id)
                .map(|item| item.widget.selection_text_len())
                .unwrap_or(0);
            return Some((last_id, text_len));
        }

        // Mouse is within the viewport - find which item contains this position
        for (item_id, item) in self.items.iter() {
            let item_rect = item.widget.area().rect(cx);
            if !self.is_parked(*item_id) && item_rect.contains(abs) {
                // Found the item, now get char index
                let char_idx = item.widget.selection_point_to_char_index(cx, abs);
                if let Some(char_idx) = char_idx {
                    return Some((*item_id, char_idx));
                }
            }
        }
        // Mouse is inside viewport but not in any item (gap between items or empty space)
        // Find the closest item boundary and snap to it

        // Snap to end of last item if below all items
        if mouse_pos > bottom_edge {
            let text_len = self
                .items
                .get(&last_id)
                .map(|item| item.widget.selection_text_len())
                .unwrap_or(0);
            return Some((last_id, text_len));
        }

        // Mouse is in a gap between items - find the item directly above
        // For selection purposes, gaps belong to the item above (snap to end of that item)
        let mut item_above: Option<(usize, f64)> = None; // (item_id, bottom_edge)

        for (item_id, item) in self.items.iter() {
            let item_rect = item.widget.area().rect(cx);
            let item_top = item_rect.pos.index(vi);
            let item_bottom = item_top + item_rect.size.index(vi);

            // Skip items with zero-size rects (not currently visible)
            if self.is_parked(*item_id) || item_rect.size.index(vi) <= 0.0 {
                continue;
            }

            // Item is above the mouse position
            if item_bottom <= mouse_pos {
                if item_above.is_none() || item_bottom > item_above.unwrap().1 {
                    item_above = Some((*item_id, item_bottom));
                }
            }
        }

        // Snap to end of item above
        if let Some((above_id, _)) = item_above {
            let text_len = self
                .items
                .get(&above_id)
                .map(|item| item.widget.selection_text_len())
                .unwrap_or(0);
            return Some((above_id, text_len));
        }

        // No item above - snap to start of first item
        Some((first_id, 0))
    }

    fn extend_selection_to(&mut self, cx: &mut Cx, abs: DVec2) {
        if let Some(at) = self.hit_test_selection(cx, abs) {
            let (anchor, cursor) = extend_from_unit(self.select_unit, self.selection_anchor, at);
            if self.selection_cursor == Some(cursor) && self.selection_anchor == anchor { return }
            self.selection_anchor = anchor;
            self.selection_cursor = Some(cursor);
            self.item_press = None;
            self.update_item_selections(cx);
        }
    }

    /// Selected endpoints in reading order, as (item id, byte offset).
    pub fn get_selection_range(&self) -> Option<((usize, usize), (usize, usize))> {
        selection_range(self.selection_anchor, self.selection_cursor)
    }
}

/// The selection between `anchor` and `cursor` (item, byte index), in
/// reading order.
fn selection_range(
    anchor: Option<(usize, usize)>,
    cursor: Option<(usize, usize)>,
) -> Option<((usize, usize), (usize, usize))> {
    let anchor = anchor?;
    let cursor = cursor?;
    // Reading order: by entry, then by index in it.
    Some(if anchor <= cursor { (anchor, cursor) } else { (cursor, anchor) })
}

/// A drag that started on a double/triple-click unit keeps the unit whole:
/// the anchor is the unit's far end from the pointer.
fn extend_from_unit(
    unit: Option<((usize, usize), (usize, usize))>,
    anchor: Option<(usize, usize)>,
    at: (usize, usize),
) -> (Option<(usize, usize)>, (usize, usize)) {
    match unit {
        Some((start, end)) if at < start => (Some(end), at),
        Some((start, end)) if at > end => (Some(start), at),
        Some((start, end)) => (Some(start), end),
        None => (anchor, at),
    }
}

/// The word around byte `at` of `text`: a run of letters, digits and `_`,
/// else a run of whitespace, else the one character there. `at` is a caret
/// position (the nearest character boundary to the pointer), so a word
/// ending right there is the word clicked.
fn word_bounds(text: &str, at: usize) -> (usize, usize) {
    let mut at = at.min(text.len());
    while at > 0 && !text.is_char_boundary(at) {
        at -= 1;
    }
    let Some(c) = text[at..].chars().next().or_else(|| text[..at].chars().next_back()) else {
        return (0, 0);
    };
    if at == text.len() {
        at -= c.len_utf8();
    }
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let class = |x: char| if word(x) { 0 } else if x.is_whitespace() { 1 } else { 2 };
    let (at, c) = match text[..at].chars().next_back() {
        Some(prev) if !word(c) && word(prev) => (at - prev.len_utf8(), prev),
        _ => (at, c),
    };
    let k = class(c);
    if k == 2 {
        return (at, at + c.len_utf8());
    }
    let start = text[..at].char_indices().rev().take_while(|(_, x)| class(*x) == k).last().map_or(at, |(i, _)| i);
    let end = text[at..].char_indices().find(|(_, x)| class(*x) != k).map_or(text.len(), |(i, _)| at + i);
    (start, end)
}

#[cfg(test)]
mod selection_unit_tests {
    use super::{extend_from_unit, selection_range, word_bounds};

    #[test]
    fn words_whitespace_and_punctuation() {
        let t = "read apps/code/src/main.rs:1-80";
        assert_eq!(word_bounds(t, 1), (0, 4));
        // A caret right after a word is on that word.
        assert_eq!(word_bounds(t, 4), (0, 4));
        assert_eq!(word_bounds(t, 6), (5, 9));
        assert_eq!(word_bounds(t, 9), (5, 9));
        assert_eq!(word_bounds(t, 10), (10, 14));
        assert_eq!(word_bounds("a  b", 2), (1, 3));
        assert_eq!(word_bounds("x->y", 2), (2, 3));
        assert_eq!(word_bounds(t, t.len()), (29, 31));
        assert_eq!(word_bounds("", 0), (0, 0));
        assert_eq!(word_bounds("héllo wörld", 8), (7, 13));
    }

    #[test]
    fn ranges_read_in_order_and_units_stay_whole() {
        assert_eq!(selection_range(Some((5, 3)), Some((2, 9))), Some(((2, 9), (5, 3))));
        assert_eq!(selection_range(Some((4, 9)), Some((4, 2))), Some(((4, 2), (4, 9))));
        assert_eq!(selection_range(None, Some((1, 1))), None);
        let word = Some(((3, 5), (3, 9)));
        assert_eq!(extend_from_unit(word, Some((3, 5)), (6, 2)), (Some((3, 5)), (6, 2)));
        assert_eq!(extend_from_unit(word, Some((3, 5)), (1, 0)), (Some((3, 9)), (1, 0)));
        assert_eq!(extend_from_unit(word, Some((3, 5)), (3, 7)), (Some((3, 5)), (3, 9)));
        assert_eq!(extend_from_unit(None, Some((2, 2)), (4, 4)), (Some((2, 2)), (4, 4)));
    }
}

impl PortalList {

    /// Collect selected text from all items in the selection range
    pub fn get_selected_text(&self) -> String {
        self.selected_text_with(&|_| None)
    }

    /// The selected text, one line per entry; `undrawn` gives the plain
    /// text of an entry that has no widget right now (scrolled away), or
    /// `None` to leave it out.
    pub fn selected_text_with(&self, undrawn: &dyn Fn(usize) -> Option<String>) -> String {
        let Some((start, end)) = self.get_selection_range() else {
            return String::new();
        };
        let mut parts: Vec<String> = Vec::new();
        for item_id in start.0..=end.0 {
            let text = match self.items.get(&item_id) {
                Some(item) => {
                    let len = item.widget.selection_text_len();
                    let a = if item_id == start.0 { start.1.min(len) } else { 0 };
                    let b = if item_id == end.0 { end.1.min(len) } else { len };
                    if a == 0 && b == len {
                        item.widget.selection_get_full_text()
                    } else {
                        item.widget.selection_get_text_for_range(a, b)
                    }
                }
                None => undrawn(item_id).unwrap_or_default(),
            };
            if !text.is_empty() {
                parts.push(text);
            }
        }
        parts.join("\n")
    }

    fn selection_clipboard_rect(&self, cx: &Cx) -> Rect {
        let Some((start, end)) = self.get_selection_range() else {
            return self.area.rect(cx);
        };

        let mut out: Option<Rect> = None;
        for item_id in start.0..=end.0 {
            if let Some(item) = self.items.get(&item_id) {
                let rect = item.widget.area().rect(cx);
                if self.is_parked(item_id) || rect.size.x <= 0.0 || rect.size.y <= 0.0 {
                    continue;
                }
                out = Some(if let Some(acc) = out {
                    let x0 = acc.pos.x.min(rect.pos.x);
                    let y0 = acc.pos.y.min(rect.pos.y);
                    let x1 = (acc.pos.x + acc.size.x).max(rect.pos.x + rect.size.x);
                    let y1 = (acc.pos.y + acc.size.y).max(rect.pos.y + rect.size.y);
                    Rect {
                        pos: dvec2(x0, y0),
                        size: dvec2((x1 - x0).max(1.0), (y1 - y0).max(1.0)),
                    }
                } else {
                    rect
                });
            }
        }

        out.unwrap_or_else(|| self.area.rect(cx))
    }

    /// Every entry of the list, drawn or not: rows drawn later show it, and
    /// a copy asks the owner for the text of rows never drawn
    /// (`selected_text_with`).
    /// Select the whole of the one entry the selection lies in. False when it spans
    /// entries, or has that entry whole already.
    fn select_entry(&mut self, cx: &mut Cx) -> bool {
        let Some(((item, a), (end, b))) = self.get_selection_range() else {
            return false;
        };
        let Some(len) = self.items.get(&item).map(|i| i.widget.selection_text_len()) else {
            return false;
        };
        if item != end || (a == 0 && b >= len) {
            return false;
        }
        self.selection_anchor = Some((item, 0));
        self.selection_cursor = Some((item, len));
        self.update_item_selections(cx);
        true
    }

    fn select_all(&mut self, cx: &mut Cx) {
        let first = self.range_start;
        let last = if self.range_end == usize::MAX {
            self.items.keys().copied().max().unwrap_or(first)
        } else {
            self.range_end.saturating_sub(1).max(first)
        };
        self.selection_anchor = Some((first, 0));
        self.selection_cursor = Some((last, usize::MAX));
        self.update_item_selections(cx);
        self.area.redraw(cx);
    }

    fn update_item_selections(&mut self, cx: &mut Cx) {
        if self.get_selection_range().is_none() {
            return;
        }
        for (item_id, item) in self.items.iter() {
            self.apply_selection_to(*item_id, &item.widget);
            // Required for cached item templates (e.g. View with new_batch),
            // where selection mutations do not automatically invalidate draw caches.
            item.widget.redraw(cx);
        }
        self.area.redraw(cx);
    }

    fn item_at(&self, cx: &Cx, abs: DVec2) -> Option<usize> {
        self.items.iter().find_map(|(id, item)|
            (!self.is_parked(*id) && item.widget.point_hits_area(cx, abs)).then_some(*id))
    }

    /// Check if a point hits any interactive widget (link, button, etc.) in any of the visible items.
    fn point_hits_interactive_item(&self, cx: &Cx, abs: DVec2) -> bool {
        for (item_id, item) in self.items.iter() {
            // The item's root counts too: a row that IS a control (`Row :=
            // Button{}`) is interactive, not just its descendants.
            if !self.is_parked(*item_id)
                && ((item.widget.is_interactive() && item.widget.point_hits_area(cx, abs))
                    || item
                        .widget
                        .find_interactive_widget_from_point(cx, abs)
                        .is_some())
            {
                return true;
            }
        }
        false
    }

    fn secondary_menu_item(&self, cx: &Cx, abs: DVec2) -> Option<usize> {
        let target = self.item_at(cx, abs)?;
        let mut allowed = vec![self.area];
        let blocked = self.items.iter().any(|(id, item)| {
            if self.is_parked(*id) { return false }
            let mut blocked = false;
            item.widget.find_widgets_from_point(cx, abs, &mut |widget| {
                if widget.lets_secondary_press_through() {
                    allowed.push(widget.area());
                } else if widget.is_interactive() {
                    blocked = true;
                }
            });
            blocked
        });
        (!blocked && !cx.fingers.is_mouse_held_outside(&allowed)).then_some(target)
    }

    /// Returns whether `keep_nearby_items` kept this item alive without drawing it last time.
    fn is_parked(&self, item_id: usize) -> bool {
        self.parked_items.binary_search_by_key(&item_id, |parked| parked.item_id).is_ok()
    }
}

impl WidgetNode for PortalList {
    fn widget_uid(&self) -> WidgetUid {
        self.uid
    }
    fn walk(&mut self, _cx: &mut Cx) -> Walk {
        self.walk
    }

    fn area(&self) -> Area {
        self.area
    }

    fn redraw(&mut self, cx: &mut Cx) {
        self.area.redraw(cx);
    }

    fn children(&self, visit: &mut dyn FnMut(LiveId, WidgetRef)) {
        for (item_id, item) in self.items.iter() {
            visit(LiveId(*item_id as u64), item.widget.clone());
        }
    }

    fn cancel_children_impl(&self, visit: &mut dyn FnMut(LiveId, WidgetRef)) -> bool {
        let Some(last) = self.last_visible_id else { return true };
        let first = self.first_id.max(self.range_start);
        for row in &self.draw_align_list {
            if (first..=last).contains(&row.index) {
                if let Some(item) = self.items.get(&row.index) {
                    visit(LiveId(row.index as u64), item.widget.clone());
                }
            }
        }
        true
    }

    fn search_scope(&self) -> bool {
        self.search_scope
    }

    fn find_widgets_from_point(&self, cx: &Cx, point: DVec2, found: &mut dyn FnMut(&WidgetRef)) {
        for (item_id, item) in self.items.iter() {
            if !self.is_parked(*item_id) {
                item.widget.find_widgets_from_point(cx, point, found);
            }
        }
    }
}

impl Widget for PortalList {
    fn handle_action(
        &mut self,
        cx: &mut Cx,
        action: &a11y_tree::ActionRequest,
        _scope: &mut Scope,
    ) -> a11y_tree::ActionResult {
        if action.action == a11y_tree::Actions::SCROLL {
            let a11y_tree::ActionArg::Scroll(x, y) = action.arg else {
                return a11y_tree::ActionResult::Unsupported;
            };
            let delta = if self.vec_index == Vec2Index::X { x } else { y } as f64;
            if !delta.is_finite() {
                return a11y_tree::ActionResult::Unsupported;
            }
            self.stop_all_scroll_motion();
            self.delta_top_scroll(cx, -delta, true, false, 0.0, false, true);
            self.redraw(cx);
            return a11y_tree::ActionResult::Handled;
        }
        if action.action != a11y_tree::Actions::SCROLL_INTO_VIEW {
            return a11y_tree::ActionResult::Unhandled;
        }
        let a11y_tree::ActionArg::Number(index) = action.arg else {
            return a11y_tree::ActionResult::Unsupported;
        };
        if !index.is_finite()
            || index.fract() != 0.0
            || index < self.range_start as f64
            || index >= self.range_end as f64
        {
            return a11y_tree::ActionResult::Unsupported;
        }
        self.set_first_id_and_scroll(index as usize, 0.0);
        self.redraw(cx);
        a11y_tree::ActionResult::Handled
    }
    fn semantics_parts(&self, cx: &Cx, out: &mut Vec<(u64, Option<u64>, a11y_tree::Node)>) {
        for (index, item) in self.items.iter() {
            if self.is_parked(*index) || !item.widget.area().is_valid(cx) {
                continue;
            }
            out.push((
                *index as u64,
                None,
                a11y_tree::Node {
                    id: a11y_tree::NodeId::widget(item.widget.widget_uid().0),
                    role: a11y_tree::Role::ListItem,
                    pos_in_set: index.saturating_sub(self.range_start).saturating_add(1) as u32,
                    set_size: u32::try_from(self.range_end.saturating_sub(self.range_start))
                        .unwrap_or(u32::MAX),
                    ..Default::default()
                },
            ));
        }
    }

    fn semantics(&self, cx: &Cx, node: &mut a11y_tree::Node) {
        let _ = cx;
        node.role = a11y_tree::Role::List;
        makepad_platform::a11y::set_string(&mut node.name, &self.text());
        node.set_size =
            u32::try_from(self.range_end.saturating_sub(self.range_start)).unwrap_or(u32::MAX);
        node.actions = a11y_tree::Actions::SCROLL_INTO_VIEW | a11y_tree::Actions::SCROLL;
    }

    fn clips_content(&self) -> bool {
        true
    }

    /// Spawns the rows it can show: its `scan:` list, else every template.
    fn scan(&mut self, cx: &mut Cx, scan: &ScanEvent, scope: &mut Scope) {
        let mut templates: Vec<(LiveId, ScriptObject)> = self.templates.iter().map(|(id, t)| (*id, t.as_object())).collect();
        templates.sort_by_key(|(id, _)| id.0);
        let source = self.source.as_object();
        self.scan_spawned.spawn(cx, scan, scope, source, &templates);
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        let uid = self.widget_uid();

        // Selection autoscroll is driven by next-frame ticks. If pointer-up happens outside
        // hit testing, selection can get "stuck" and keep scheduling frames. Clear it on
        // global release/wheel-without-button as a safety net.
        if self.is_selecting {
            let clear_selection_autoscroll = match event {
                Event::MouseUp(_) => true,
                Event::TouchUpdate(e) => e
                    .touches
                    .iter()
                    .any(|touch| matches!(touch.state, TouchState::Stop | TouchState::Cancel | TouchState::Stable)),
                Event::Scroll(_) => cx.fingers.first_mouse_button.is_none(),
                _ => false,
            };
            if clear_selection_autoscroll {
                self.is_selecting = false;
                self.select_scroll_state = None;
            }
        }

        // A mouse press that something outside us already holds (like an overlay drawn over us) is never ours to take over.
        if let Event::MouseDown(e) = event {
            if self.drag_scrolling && !e.handled.get().is_empty() {
                cx.fingers.mark_press_as_held_outside(live_id!(mouse).into(), self.area);
            }
        }

        let mut scroll_to = None;
        let bar_pos_before = self.scroll_bar.get_scroll_pos();
        self.scroll_bar
            .handle_event_with(cx, event, &mut |_cx, action| {
                if let ScrollBarAction::Scroll {
                    scroll_pos,
                    view_total,
                    view_visible,
                } = action
                {
                    scroll_to = Some((scroll_pos, scroll_pos + 0.5 >= view_total - view_visible));
                }
            });

        if let Some((scroll_to, at_end)) = scroll_to {
            // A momentum fling / programmatic scroll owns `first_scroll` directly and updates the
            // scroll bar only to reflect itself (via `set_scroll_pos_no_action`). The bar can still
            // emit a Scroll action whose height-tree position is quantized to the nearest item/offset;
            // honoring it here snaps `first_scroll` back by up to ~1px every frame, fighting the
            // animation. At the slow end of a flick — where the real per-frame motion is sub-pixel —
            // that snap-back dominates and the content shakes in place instead of gliding to a stop.
            // So ignore bar-driven scroll resets while an animation owns the position; honor them only
            // for genuine user scroll-bar drags (when no such animation is active).
            let animation_owns_scroll = matches!(
                self.scroll_state,
                ScrollState::Flick { parked: false, .. }
                    | ScrollState::Pulldown { .. }
                    | ScrollState::ScrollingTo { .. }
                    | ScrollState::Tailing { .. }
            );
            if !animation_owns_scroll {
                // Set tail_range based on whether we're at the end
                self.tail_range = at_end && self.auto_tail;

                // Use height_tree to map scroll position to item + offset
                if let Some(ref tree) = self.height_tree {
                    let (item_idx, offset) = tree.find_position(scroll_to);
                    self.first_id = self.range_start + item_idx;
                    // first_scroll is negative when scrolled into the item
                    self.first_scroll = -offset;
                } else {
                    // Fallback to old integer-based calculation
                    self.first_id = ((scroll_to / self.scroll_bar.get_scroll_view_visible())
                        * self.view_window as f64) as usize;
                    self.first_scroll = 0.0;
                }

                // Bar-driven movement doesn't pass through `delta_top_scroll`,
                // so account for it here.
                self.user_scroll_travel -= scroll_to - bar_pos_before;

                // A scroll-bar drag stops every other kind of motion, so a leftover
                // fling, bounce, or OS momentum stream can't resume from wherever
                // the drag lands.
                self.stop_all_scroll_motion();
                self.area.redraw(cx);
            }
        }

        // When selectable, we handle mouse/touch events at PortalList level for cross-item selection.
        // However, we need to pass through events to interactive items (links, buttons, etc.)
        // so they can be clicked. We check if the event point hits any interactive item.
        //
        // Hover events (FingerHoverIn/Out/Over) are ALWAYS passed through so interactive items
        // can properly show/hide their hover states.
        let mut pass_through_to_children = true;

        // Suppress all interaction events to children when:
        // - A committed drag scroll is active (finger/mouse moved past threshold), or
        // - The current gesture started as a tap-to-stop-scroll (user tapped while
        //   a flick animation was in progress).
        // Hover events are not suppressed so widgets can still update their hover state.
        //
        // For down events (MouseDown/TouchStart), we also check whether the scroll
        // is currently animating. This is needed because `suppress_child_events` is
        // set in hit processing which runs *after* child event forwarding.
        // Catch-suppression lives for exactly one gesture: it is armed by a press that
        // stops a moving list and must always end with that press, so reset it on the
        // raw mouse-up rather than relying on a FingerUp hit (which depends on capture
        // state and can be missed, leaving the flag stuck and eating the next click).
        if let Event::MouseUp(e) = event {
            if e.button.is_primary() {
                self.suppress_child_events = false;
            }
        }

        // A live trackpad coast moves the list while `scroll_state` is `Stopped`, so it
        // counts as animating too. A press during any motion — including the pulldown
        // bounce, via `motion_live` — only stops the motion, never reaching a child;
        // a press that can drag holds the bounce where it is, and its lift springs it back.
        let coasting_now = match event {
            Event::MouseDown(e) => self.motion_live(e.time) || self.press_is_catch(e.time),
            Event::MouseMove(e) => self.momentum.is_live(e.time),
            Event::TouchUpdate(e) => self.momentum.is_live(e.time)
                || (e.touches.iter().any(|t| t.state == TouchState::Start) && self.motion_live(e.time)),
            _ => false,
        };
        let is_scroll_animating = matches!(
            self.scroll_state,
            ScrollState::Flick { parked: false, .. }
                | ScrollState::ScrollingTo { .. }
                | ScrollState::Tailing { .. }
        ) || coasting_now;
        if self.suppress_child_events || is_scroll_animating {
            match event {
                // Suppress in-progress interactions so children don't react to
                // a gesture that the list is handling as part of a "scroll" action.
                Event::MouseDown(_) | Event::MouseMove(_) => {
                    pass_through_to_children = false;
                }
                // Don't suppress touch events if a touch-stop occurred (finger was released).
                // Without this, a child widget in this list that captured `FingerDown`
                // (e.g. a button that has been pressed/hovered) will never see the FingerUp,
                // meaning it'll get stuck in that old pressed/hovered state.
                Event::TouchUpdate(e) => {
                    let has_release = e
                        .touches
                        .iter()
                        .any(|t| matches!(t.state, TouchState::Stop | TouchState::Cancel));
                    if !has_release {
                        pass_through_to_children = false;
                    }
                }
                // Note: MouseUp should pass through just like "touch stop" (finger releases) above.
                _ => {}
            }
        }

        // The selectable logic can only further restrict pass-through, never override
        // the drag-scroll suppression above.
        if self.selectable && pass_through_to_children {
            match event {
                // Always pass hover events through for proper hover state management
                Event::MouseMove(_) => {
                    // MouseMove generates hover events - always pass through
                    pass_through_to_children = true;
                }
                // For click/drag events, only pass through if over an interactive item
                Event::MouseDown(e) => {
                    pass_through_to_children =
                        !self.is_selecting && self.point_hits_interactive_item(cx, e.abs);
                }
                // A release always reaches a child that holds the press,
                // wherever it lands: otherwise the child never lets go.
                Event::MouseUp(e) => {
                    pass_through_to_children = cx
                        .fingers
                        .is_digit_captured_elsewhere(live_id!(mouse).into(), self.area)
                        || (!self.is_selecting && self.point_hits_interactive_item(cx, e.abs));
                }
                Event::TouchUpdate(e) => {
                    let releases_a_child = e.touches.iter().any(|t| {
                        matches!(t.state, TouchState::Stop | TouchState::Cancel)
                            && cx.fingers.is_digit_captured_elsewhere(
                                live_id_num!(touch, t.uid).into(),
                                self.area,
                            )
                    });
                    if releases_a_child {
                        pass_through_to_children = true;
                    } else if self.is_selecting {
                        pass_through_to_children = false;
                    } else if let Some(t) = e.touches.first() {
                        pass_through_to_children = self.point_hits_interactive_item(cx, t.abs);
                    }
                }
                _ => {}
            }
        }

        // A pointer move only matters to items when the pointer is over the
        // list, or just left it (so the last hovered item still sees its
        // hover-out). One rect test here guards the entire item subtree
        // from high-rate mouse-move fan-out — but ONLY while no button is
        // held: with a button down a captured child may be mid-drag, and
        // its FingerMoves must keep flowing wherever the pointer (or a
        // scrub pin's virtual abs) goes. Gating those dropped every move
        // once a drag left the list rect — the "scrubbing goes lossy when
        // the pointer leaves the panel" bug.
        if let Event::MouseMove(e) = event {
            let inside = self.area.is_valid(cx) && self.area.clipped_rect(cx).contains(e.abs);
            if !inside
                && !self.pointer_was_inside
                && cx.fingers.first_mouse_button.is_none()
            {
                pass_through_to_children = false;
            }
            self.pointer_was_inside = inside;
        }

        // Which row a press lands in (see `pressed_rows`); a lift forgets it.
        let presses: Vec<(DVec2, DigitId)> = match event {
            Event::MouseDown(e) if e.button.is_primary() => vec![(e.abs, live_id!(mouse).into())],
            Event::TouchUpdate(e) => e
                .touches
                .iter()
                .filter(|t| t.state == TouchState::Start)
                .map(|t| (t.abs, live_id_num!(touch, t.uid).into()))
                .collect(),
            _ => Vec::new(),
        };
        match event {
            Event::MouseUp(e) if e.button.is_primary() => {
                let mouse: DigitId = live_id!(mouse).into();
                self.pressed_rows.retain(|(_, d)| *d != mouse);
            }
            Event::TouchUpdate(e) => {
                for t in e.touches.iter().filter(|t| matches!(t.state, TouchState::Stop | TouchState::Cancel)) {
                    let digit: DigitId = live_id_num!(touch, t.uid).into();
                    self.pressed_rows.retain(|(_, d)| *d != digit);
                }
            }
            Event::FingerCancel(e) => {
                self.pressed_rows.retain(|(_, d)| *d != e.digit_id);
                // Recycled rows are not in `items`: a cancel still owes them
                // their terminal hit.
                let mut templates: Vec<_> = self.reusable_items.keys().copied().collect();
                templates.sort_unstable();
                for template in templates {
                    let rows: Vec<WidgetRef> =
                        self.reusable_items[&template].iter().map(|item| item.widget.clone()).collect();
                    for widget in rows {
                        widget.handle_event(cx, event, scope);
                    }
                }
            }
            _ => {}
        }
        // A press on our own scroll bar is the bar's, not the row under it: recorded as the row's,
        // the row scrolling out of view (as the bar drag moves it) would cancel the finger's captures
        // but ours, the bar's drag included, so the drag stopped after a few rows.
        let bar_digit = cx.fingers.find_digit_for_captured_area(self.scroll_bar.area());
        for (abs, digit) in presses {
            if bar_digit == Some(digit) {
                continue;
            }
            let row = self
                .items
                .iter()
                .find(|(id, item)| !self.is_parked(**id) && item.widget.area().is_valid(cx) && item.widget.area().rect(cx).contains(abs))
                .map(|(id, _)| *id);
            if let Some(row) = row {
                self.pressed_rows.retain(|(_, d)| *d != digit);
                self.pressed_rows.push((row, digit));
            }
        }

        // An item's list that can't move a new scroll's way leaves it to this one when it can take it.
        let container_axes = match event {
            Event::Scroll(e) if matches!(event.hits(cx, self.area), Hit::FingerScroll(_)) => match self.vec_index {
                Vec2Index::X => [
                    self.takes_new_scroll(e.scroll.x),
                    self.use_vertical_finger_scroll && self.takes_new_scroll(e.scroll.y),
                ],
                Vec2Index::Y => [false, self.takes_new_scroll(e.scroll.y)],
            },
            _ => [false, false],
        };
        // Parked items left the viewport without seeing their hover-outs or finger-ups,
        // so we clear their hovers the same way closing an overlay does.
        for parked in self.parked_items.iter_mut().filter(|parked| parked.needs_clear_hover) {
            parked.needs_clear_hover = false;
            let Some(item) = self.items.get_mut(&parked.item_id) else { continue };
            let item_uid = item.widget.widget_uid();
            parked.frame_gate.deliver_event(cx, &Event::ClearHover, false, |cx| {
                cx.group_widget_actions(uid, item_uid, |cx| {
                    item.widget.handle_event(cx, &Event::ClearHover, scope);
                });
            });
        }
        cx.begin_scroll_container(container_axes);
        if pass_through_to_children {
            // Iterate in visual order (by item_id) for deterministic event handling.
            // Walk the live ids themselves rather than everything between the smallest and
            // largest one, which can be far apart with a long skipped range between them.
            let mut item_ids = std::mem::take(&mut self.event_item_ids);
            item_ids.clear();
            item_ids.extend(self.items.keys().copied());
            item_ids.sort_unstable();
            // Hidden views still get finger-ups, long presses and drops, but parked items can't,
            // since a texture-cached subtree's areas stay valid at their old spot.
            let is_pointer_event = event.requires_visibility()
                || matches!(event, Event::MouseUp(_) | Event::LongPress(_) | Event::Drag(_) | Event::Drop(_));
            let is_next_frame = matches!(event, Event::NextFrame(_));
            for &item_id in &item_ids {
                let Some(item) = self.items.get_mut(&item_id) else { continue };
                let item_uid = item.widget.widget_uid();
                let mut deliver = |cx: &mut Cx| cx.group_widget_actions(uid, item_uid, |cx| {
                    item.widget.handle_event(cx, event, scope);
                });
                match self.parked_items.binary_search_by_key(&item_id, |parked| parked.item_id) {
                    Ok(_) if is_pointer_event => {}
                    Ok(index) => {
                        let frame_gate = &mut self.parked_items[index].frame_gate;
                        frame_gate.deliver_event(cx, event, false, deliver);
                        // Off screen, an animation would just redraw the whole list every frame,
                        // so it waits until the item is drawn again, which gets it a catch-up frame.
                        if is_next_frame {
                            frame_gate.withhold_frames();
                        }
                    }
                    Err(_) => deliver(cx),
                }
            }
            self.event_item_ids = item_ids;
        }
        cx.end_scroll_container(container_axes);

        // Handle auto-scroll during selection
        if let Some(mut scroll_state) = self.select_scroll_state.take() {
            if scroll_state.next_frame.is_event(event).is_some() {
                let rect = self.area.rect(cx);
                let vi = self.vec_index;
                let scroll_margin = 20.0;

                let top_edge = rect.pos.index(vi);
                let bottom_edge = rect.pos.index(vi) + rect.size.index(vi);
                let mouse_pos = scroll_state.last_abs.index(vi);

                if self.item_press.is_none() && mouse_pos < top_edge + scroll_margin {
                    // Mouse above viewport - scroll up (only if not already at top).
                    // Selection auto-scroll clips at the edges instead of stretching
                    // the rubber band: nothing would spring a selection's stretch back.
                    if self.first_id > self.range_start || self.first_scroll < 0.0 {
                        let distance = (top_edge + scroll_margin - mouse_pos).max(1.0);
                        let scroll_speed = (5.0 + distance * 0.5).clamp(5.0, 50.0);
                        self.tail_range = false;
                        self.detect_tail_in_draw = true;
                        self.delta_top_scroll(cx, scroll_speed, true, false, 0.0, false, true);
                        self.area.redraw(cx);
                    }
                } else if self.item_press.is_none() && mouse_pos > bottom_edge - scroll_margin {
                    // Mouse below viewport - scroll down (only if not already at end)
                    if !self.at_end {
                        let distance = (mouse_pos - (bottom_edge - scroll_margin)).max(1.0);
                        let scroll_speed = -(5.0 + distance * 0.5).clamp(5.0, 50.0);
                        self.detect_tail_in_draw = true;
                        self.delta_top_scroll(cx, scroll_speed, true, false, 0.0, false, true);
                        self.area.redraw(cx);
                    }
                }
                if (mouse_pos < top_edge || mouse_pos > bottom_edge) && self.item_press.is_none() {
                    self.extend_selection_to(cx, scroll_state.last_abs);
                }
                // Always request next frame while selecting
                scroll_state.next_frame = cx.new_next_frame();
            }
            // Keep scroll state alive while is_selecting is true
            self.select_scroll_state = Some(scroll_state);
        }

        match &mut self.scroll_state {
            ScrollState::ScrollingTo {
                target_id,
                delta,
                next_frame,
                top_offset,
                to_end,
                ..
            } => {
                if next_frame.is_event(event).is_some() {
                    // Copy values out of the borrow so we can call &self methods.
                    let target_id = *target_id;
                    let delta_val = *delta;
                    let top_offset = *top_offset;
                    let to_end = *to_end;
                    // With no draw since the last step, the list is out of sight and can't measure the rows it
                    // passes. So it goes straight to where it thinks the target is, and finishes once it's drawn.
                    let out_of_sight = !self.drawn_since_scroll_step;

                    // Going to the end lines up the bottom of the list with the bottom of the viewport.
                    let (aligned_id, goal) = if to_end {
                        (self.range_end, self.viewport_size())
                    } else {
                        (target_id, top_offset.max(0.0))
                    };
                    let step = match self.item_top_from_height_tree(aligned_id) {
                        // An empty list has nowhere to scroll, so stop instead of stepping forever.
                        _ if self.range_start >= self.range_end => None,
                        // Each frame, head for the goal from whichever side the target is on,
                        // since items can turn out taller or shorter than estimated once drawn.
                        Some(aligned_top) => smooth_scroll_step(
                            aligned_top,
                            goal,
                            if out_of_sight { f64::INFINITY } else { delta_val.abs() },
                            self.first_id == self.range_start && self.first_scroll >= 0.0,
                            self.at_end,
                        ),
                        // With no heights to go by, scrolling down stops once it hits the end.
                        None if delta_val < 0.0 && self.at_end && target_id > self.first_id => None,
                        None => {
                            // If first_id has scrolled past target_id, snap it back so the
                            // item gets drawn.
                            let distance_to_target = target_id as isize - self.first_id as isize;
                            if distance_to_target.signum() == delta_val.signum() as isize {
                                self.first_id = target_id;
                            }
                            Some(delta_val)
                        }
                    };

                    if out_of_sight {
                        if let Some(step) = step {
                            self.delta_top_scroll(cx, step, true, false, 0.0, false, false);
                            self.area.redraw(cx);
                        }
                        if let ScrollState::ScrollingTo { waits_for_draw, .. } = &mut self.scroll_state {
                            *waits_for_draw = true;
                        }
                    } else if let Some(step) = step {
                        if let ScrollState::ScrollingTo { next_frame, .. } = &mut self.scroll_state
                        {
                            *next_frame = cx.new_next_frame();
                        }
                        self.drawn_since_scroll_step = false;
                        self.delta_top_scroll(cx, step, true, false, 0.0, false, false);
                        self.area.redraw(cx);
                    } else {
                        self.was_scrolling = false;
                        self.scroll_state = ScrollState::Stopped;
                        // With `auto_tail`, a list that ended up at its end follows its end again,
                        // even if the scroll was headed for an earlier item. If a scroll to the end
                        // or the last item didn't get the list there yet, the next draw checks again.
                        if self.at_end && self.auto_tail {
                            self.tail_range = true;
                        } else if to_end || target_id + 1 >= self.range_end {
                            self.detect_tail_in_draw = true;
                        }
                        cx.widget_action(uid, PortalListAction::SmoothScrollReached);
                    }
                }
            }
            ScrollState::Flick { fling, next_frame, .. } => {
                if let Some(ne) = next_frame.is_event(event) {
                    // A fling keeps moving after the finger lifts, so it keeps the display fast too.
                    cx.boost_frame_rate();
                    // The scroll animation lives in `scroll_motion::Fling`, shared with
                    // ScrollBar. Both the touch-drag flick and the trackpad deceleration tail
                    // self-decay; they differ only in decay rate and edge behavior.
                    match fling.step(ne.time) {
                        None => {
                            // First fling frame: time baseline established, no movement yet.
                            *next_frame = cx.new_next_frame();
                        }
                        Some(displacement) => {
                            let min_velocity =
                                self.flick_scroll_minimum * PER_FRAME_TO_PER_SECOND;
                            if fling.is_active(min_velocity) {
                                *next_frame = cx.new_next_frame();
                                // A touch flick may overscroll into the pulldown bounce; a trackpad
                                // tail clips at the edges like a wheel.
                                let ov = fling.allows_overscroll();
                                let fling_velocity = fling.velocity;
                                let before = (self.first_id, self.first_scroll);
                                self.delta_top_scroll(cx, displacement, !ov, ov, fling_velocity, true, false);
                                let moved = (self.first_id, self.first_scroll) != before;
                                if let ScrollState::Flick { parked, .. } =
                                    &mut self.scroll_state
                                {
                                    if displacement != 0.0 && !moved {
                                        // Pinned at a non-bouncing edge: park the fling.
                                        // It keeps decaying silently and presses are
                                        // ordinary clicks, but if content grows past the
                                        // edge (e.g. pagination prepending items), the
                                        // next step moves the list again and the flick
                                        // continues naturally.
                                        if !*parked {
                                            *parked = true;
                                            self.was_scrolling = false;
                                        }
                                    } else {
                                        if *parked && moved {
                                            *parked = false;
                                        }
                                        self.area.redraw(cx);
                                    }
                                } else {
                                    // The delta handed the motion to the pulldown bounce.
                                    self.area.redraw(cx);
                                }
                            } else {
                                self.was_scrolling = false;
                                self.momentum = MomentumStream::Idle;
                                self.scroll_state = ScrollState::Stopped;
                            }
                        }
                    }
                }
            }
            ScrollState::Pulldown { next_frame, x0, v0, clock, at_start, touch } => {
                if let Some(ne) = next_frame.is_event(event) {
                    // The rubber-band bounce, seeded with the velocity that remained
                    // when the edge was reached: iOS's spring for a finger on the
                    // screen, Chrome's macOS curve for trackpad (see `scroll_motion`).
                    // The bounce may never travel farther than the drag stretch can
                    // reach, however fast the fling that hit the edge was: the seed
                    // velocity is softened against the headroom (huge flicks compress,
                    // gentle ones keep their feel), and the clamp below is a backstop.
                    let max_overscroll =
                        self.area.rect(cx).size.index(self.vec_index) * RUBBER_BAND_TOUCH_RANGE;
                    if clock.not_started() {
                        *v0 = soften_bounce_velocity(*v0, *x0, max_overscroll, *touch);
                    }
                    let t = clock.advance(ne.time);
                    let (x, past_peak) = rubber_band_bounce(*x0, *v0, t, *touch);
                    let x = x.min(max_overscroll);
                    // The overshoot ramps up from zero first, so only settle once the
                    // spring is past its peak and back near the edge.
                    let settled = x <= 0.5 && (past_peak || (*v0 <= 0.0 && *x0 <= 0.5));
                    let at_start_edge = *at_start;
                    if settled {
                        if at_start_edge {
                            self.first_scroll = 0.0;
                        }
                        self.bounce_overshoot = 0.0;
                        self.stretching = false;
                        self.was_scrolling = false;
                        self.scroll_state = ScrollState::Stopped;
                    } else {
                        if at_start_edge {
                            self.first_scroll = x.max(0.0);
                        } else {
                            self.bounce_overshoot = x.max(0.0);
                        }
                        *next_frame = cx.new_next_frame();
                    }
                    self.area.redraw(cx);
                }
            }
            ScrollState::Tailing {
                next_frame,
                velocity,
            } => {
                if next_frame.is_event(event).is_some() {
                    if self.tail_adjustment_needed > 0.5 || velocity.abs() > 0.5 {
                        // Spring-damper animation for smooth, natural-feeling scroll
                        // This creates momentum that absorbs rapid content additions gracefully

                        // Spring constant - how strongly we're pulled toward target
                        // Higher = faster response, lower = more gradual
                        let spring_k = self.smooth_tail_speed * 0.15;

                        // Damping ratio - prevents oscillation
                        // 1.0 = critically damped (no overshoot), <1 = underdamped (bouncy)
                        let damping = 0.85;

                        // Calculate spring force toward target
                        let spring_force = self.tail_adjustment_needed * spring_k;

                        // Apply spring force to velocity, then apply damping
                        *velocity = (*velocity + spring_force) * damping;

                        // Clamp velocity to reasonable bounds
                        let max_velocity = 60.0; // pixels per frame
                        *velocity = velocity.clamp(0.0, max_velocity);

                        // Apply velocity to scroll position
                        let step = *velocity;
                        if step > 0.1 {
                            self.first_scroll -= step;
                            self.tail_adjustment_needed =
                                (self.tail_adjustment_needed - step).max(0.0);
                        }

                        // Continue animation if still moving or not at target
                        if self.tail_adjustment_needed > 0.5 || velocity.abs() > 0.5 {
                            *next_frame = cx.new_next_frame();
                        } else {
                            self.tail_adjustment_needed = 0.0;
                            *velocity = 0.0;
                            self.scroll_state = ScrollState::Stopped;
                        }
                        self.area.redraw(cx);
                    } else {
                        self.tail_adjustment_needed = 0.0;
                        self.scroll_state = ScrollState::Stopped;
                    }
                }
            }
            _ => (),
        }

        let vi = self.vec_index;
        let is_scroll = matches!(event, Event::Scroll(_));
        if self.scroll_bar.is_area_captured(cx) {
            self.scroll_state = ScrollState::Stopped;
        }

        if !self.scroll_bar.is_area_captured(cx) || is_scroll {
            let hit = event.hits_with_capture_overload(cx, self.area, self.capture_overload);
            if let Event::Scroll(e) = event {
                // A new gesture goes to the innermost scrollable under the pointer that can move its
                // way. It keeps the whole gesture, so no ancestor moves along with it.
                let is_over = matches!(hit, Hit::FingerScroll(_));
                // With nothing to scroll that way, it still takes it (to rubber-band and count travel),
                // unless a scrollable around it can.
                let is_candidate = is_over && (self.takes_new_scroll(e.scroll.index(vi)) || !cx.is_inside_scroll_container(vi));
                let is_owner = cx.is_scroll_owner(e, self.area, vi, is_candidate);
                let mut delta = if is_owner { -e.scroll.index(vi) } else { 0.0 };
                // Only a list that can scroll takes vertical scrolls sideways, like a horizontal `ScrollBar`,
                // so a horizontal list that fits leaves them to whatever's around it.
                let is_vertical_candidate = is_over
                    && self.is_scrollable()
                    && (self.takes_new_scroll(e.scroll.y) || !cx.is_inside_scroll_container(Vec2Index::Y));
                let is_vertical_owner = self.use_vertical_finger_scroll
                    && vi == Vec2Index::X
                    && cx.is_scroll_owner(e, self.area, Vec2Index::Y, is_vertical_candidate);
                if is_vertical_owner {
                    delta -= e.scroll.y;
                }
                if is_owner || is_vertical_owner || (is_over && e.phase == ScrollPhase::Touched) {
                    self.item_press = None;
                    self.handle_scroll(cx, e, delta);
                }
            }
            match hit {
                Hit::KeyDown(ke) => {
                    // Keyboard navigation instantly stops every kind of scroll
                    // motion and owns the viewport from a resting state.
                    if matches!(
                        ke.key_code,
                        KeyCode::Home
                            | KeyCode::End
                            | KeyCode::PageUp
                            | KeyCode::PageDown
                            | KeyCode::ArrowUp
                            | KeyCode::ArrowDown
                    ) {
                        self.stop_all_scroll_motion();
                    }
                    match ke.key_code {
                    KeyCode::Home => {
                        self.first_id = 0;
                        self.first_scroll = 0.0;
                        self.tail_range = false;
                        self.update_scroll_bar(cx);
                        self.area.redraw(cx);
                    }
                    KeyCode::End => {
                        self.first_id = self.range_end.max(1) - 1;
                        self.first_scroll = 0.0;
                        if self.auto_tail {
                            self.tail_range = true;
                        }
                        self.update_scroll_bar(cx);
                        self.area.redraw(cx);
                    }
                    KeyCode::PageUp => {
                        self.first_id = self.first_id.max(self.view_window) - self.view_window;
                        self.first_scroll = 0.0;
                        self.tail_range = false;
                        self.update_scroll_bar(cx);
                        self.area.redraw(cx);
                    }
                    KeyCode::PageDown => {
                        self.first_id += self.view_window;
                        self.first_scroll = 0.0;
                        if self.first_id >= self.range_end.max(1) {
                            self.first_id = self.range_end.max(1) - 1;
                        }
                        self.detect_tail_in_draw = true;
                        self.update_scroll_bar(cx);
                        self.area.redraw(cx);
                    }
                    KeyCode::ArrowDown => {
                        self.first_id = self.next_drawn_after(self.first_id);
                        if self.first_id >= self.range_end.max(1) {
                            self.first_id = self.range_end.max(1) - 1;
                        }
                        self.detect_tail_in_draw = true;
                        self.first_scroll = 0.0;
                        self.update_scroll_bar(cx);
                        self.area.redraw(cx);
                    }
                    KeyCode::ArrowUp => {
                        if self.first_id > 0 {
                            self.first_id = self.prev_drawn_before(self.first_id);
                            self.first_scroll = 0.0;
                            self.area.redraw(cx);
                            self.tail_range = false;
                            self.update_scroll_bar(cx);
                        }
                    }
                    KeyCode::KeyA => {
                        if self.selectable && ke.modifiers.is_primary() {
                            if !(self.select_all_entry_first && self.select_entry(cx)) {
                                self.select_all(cx);
                            }
                            let selection_rect = self.selection_clipboard_rect(cx);
                            cx.show_clipboard_actions(true, selection_rect, cx.keyboard_shift);
                        }
                    }
                    _ => (),
                    }
                }
                // While we hold a press, we also get every other finger that lands, wherever it lands, so we leave those be.
                Hit::FingerDown(fe) if cx.fingers.find_digit_for_captured_area(self.area).is_some_and(|digit| digit != fe.digit_id) => {}
                Hit::FingerDown(fe) => {
                    // Who owns this press? A control that is dragged
                    // continuously — a slider, a fader, a scroll bar, a
                    // resizer — takes the pointer on its press, and from then
                    // until the release the interaction is locked to it:
                    // nothing else may take a gesture, a hover or a focus from
                    // that same pointer. This list is exactly the host that
                    // would break that rule, because `capture_overload` makes
                    // it co-capture every press landing inside it, child
                    // controls included — so the answer has to be asked for
                    // rather than assumed from having been handed a hit. Its
                    // own co-capture is `mine` and does not count.
                    //
                    // Only the MOUSE locks. A touch that starts on a control
                    // may still drag-scroll the list under it, the way every
                    // native list behaves, so `is_mouse_held_outside` answers
                    // `false` for touch captures and the touch paths below are
                    // left exactly as they were.
                    // The gestures below ask with `self.area` alone: this
                    // list's own scroll bar IS an outside holder to them, for
                    // the reason spelled out on `own_press_areas`.
                    let held_elsewhere = cx.fingers.is_mouse_held_outside(&[self.area]);
                    // A press a child control holds is that control's, so this
                    // list does not pull the key focus off it on the way past.
                    // The focus asks with everything the list owns, its bar
                    // included: a press on its own bar is its own press and
                    // still brings the keyboard here.
                    let held_by_another_widget =
                        cx.fingers.is_mouse_held_outside(&self.own_press_areas());
                    // A touch waits until it's a tap, so a drag that scrolls us keeps the keyboard up.
                    if self.grab_key_focus && !fe.device.is_touch() && !held_by_another_widget {
                        cx.set_key_focus_from_user(self.area);
                    }
                    self.was_scrolling = match &self.scroll_state {
                        ScrollState::Drag { samples, .. } => samples.len() > 1,
                        // A press while anything moves the list (a coast, active finger
                        // scrolling, the bounce) or whose own touch just stopped motion
                        // is a stop, not a click.
                        _ => self.motion_live(fe.time) || self.press_is_catch(fe.time),
                    };
                    // A resting press can grow a row before the next draw. Keep following
                    // until a drag or selection scroll moves away. A press that catches
                    // motion lets the next draw re-arm tailing if it stopped at the end.
                    if self.was_scrolling {
                        self.tail_range = false;
                        self.detect_tail_in_draw = true;
                    }
                    // Stopping us is part of scrolling, so it keeps the keyboard up like our drags do.
                    if self.was_scrolling && !self.hide_keyboard_on_scroll {
                        cx.fingers.mark_press_as_keeping_key_focus(fe.digit_id);
                    }
                    // One press consumes the catch; later presses are ordinary clicks.
                    self.touch_caught_motion_at = None;
                    self.drag_claimed = false;

                    // If the list was animating (flick, pulldown, etc.) when the user
                    // tapped/clicked, suppress forwarding this entire gesture to children.
                    // The tap should only stop the scroll, not activate a child widget.
                    // If the list was NOT scrolling, clear any previous suppression.
                    self.suppress_child_events = self.was_scrolling;

                    // A press stops an active momentum fling or pulldown bounce, the "press to
                    // catch the scroll" behavior that iOS, Android, and macOS all have. It runs
                    // before the selection and drag branches below so it works even when the
                    // list is `selectable`: on a selectable list a tap on text takes the
                    // selection branch, which would otherwise leave the fling running. `Drag`
                    // below still supersedes `Stopped` for drag-scroll, and `suppress_child_events`
                    // (set above from `was_scrolling`) keeps this press from also activating a child.
                    // A press kills the momentum stream outright, so a still-live trackpad
                    // stream (e.g. a mouse click during a trackpad coast) can't restart
                    // motion. A press that can drag holds a pulldown bounce where it is,
                    // and its lift springs it back.
                    self.momentum = MomentumStream::Idle;
                    if let ScrollState::Flick { fling, parked, .. } = &self.scroll_state {
                        // Remember the caught speed briefly: a quick same-direction
                        // re-flick adds it back, so repeated flicks build up speed
                        // the way Chrome and native scrollers allow. A hold, a tap,
                        // or an opposite-direction flick discards it.
                        self.caught_fling = (!parked).then_some((fling.velocity, fe.time));
                        self.scroll_state = ScrollState::Stopped;
                    }

                    // Handle selection when selectable, but not if clicking on interactive items
                    // Interactive also when something inside took this very
                    // press (a row whose root is the control): the list waits
                    // for the drag threshold before the finger is its own.
                    let on_interactive = self.point_hits_interactive_item(cx, fe.abs)
                        || cx.fingers.is_digit_captured_elsewhere(fe.digit_id, self.area);
                    // A selection drag is a gesture of this list's, so it takes
                    // a press only on bare text: not over an interactive item
                    // (`on_interactive`), and not while a control owns the
                    // mouse — a control whose own area the item walk misses
                    // still holds the pointer, and `held_elsewhere` catches it.
                    self.item_press = None;
                    if self.emit_item_actions {
                        if fe.mouse_button().is_some_and(|b| b.is_secondary()) {
                            if let Some(item_id) = self.secondary_menu_item(cx, fe.abs) {
                                cx.widget_action(uid, PortalListAction::ItemContextMenu { item_id, abs: fe.abs });
                            }
                        } else if fe.is_primary_hit() && !on_interactive && !held_elsewhere && !self.was_scrolling {
                            self.item_press = Some((fe.digit_id, self.item_at(cx, fe.abs), fe.tap_count));
                        }
                    }
                    if self.selectable && fe.is_primary_hit() && !on_interactive && !held_elsewhere
                        && !(self.emit_item_actions && fe.is_touch()) {
                        let hit = self.hit_test_selection(cx, fe.abs);
                        if let Some((item_id, char_idx)) = hit {
                            // A mouse drag selects, so no scroller around us takes it over. A touch drag still scrolls.
                            if !fe.device.is_touch() {
                                cx.claim_finger_drag(fe.digit_id);
                            }
                            cx.set_key_focus_from_user(self.area);
                            if fe.device.is_touch() {
                                cx.hide_clipboard_actions();
                            }
                            // Shift extends the range; repeated clicks select a word, then a paragraph or entry.
                            let text = || self.items.get(&item_id).map(|i| i.widget.selection_get_full_text()).unwrap_or_default();
                            let unit = match fe.tap_count {
                                2 => {
                                    let (a, b) = word_bounds(&text(), char_idx);
                                    Some(((item_id, a), (item_id, b)))
                                }
                                n if n >= 3 && self.triple_click_paragraph => {
                                    let text = text();
                                    let (before, after) = text.split_at(text.floor_char_boundary(char_idx));
                                    let start = before.rfind('\n').map_or(0, |i| i + 1);
                                    let end = after.find('\n').map_or(text.len(), |i| before.len() + i);
                                    Some(((item_id, start), (item_id, end)))
                                }
                                n if n >= 3 => Some(((item_id, 0), (item_id, text().len()))),
                                _ => None,
                            };
                            self.select_unit = unit;
                            match unit {
                                Some((a, b)) => {
                                    self.selection_anchor = Some(a);
                                    self.selection_cursor = Some(b);
                                }
                                None if fe.modifiers.shift && self.selection_anchor.is_some() => {
                                    self.selection_cursor = Some((item_id, char_idx));
                                }
                                None => {
                                    self.selection_anchor = Some((item_id, char_idx));
                                    self.selection_cursor = Some((item_id, char_idx));
                                }
                            }
                            self.is_selecting = true;
                            self.select_scroll_state = Some(SelectScrollState {
                                next_frame: cx.new_next_frame(),
                                last_abs: fe.abs,
                            });
                            self.update_item_selections(cx);
                        }
                    } else if press_starts_drag_scroll(
                        // On a selectable list the mouse selects; only touch drags it.
                        self.drag_scrolling
                            && !(self.selectable && !fe.device.is_touch())
                            && (!fe.device.is_mouse() || cx.fingers.can_mouse_drag_scroll()),
                        fe.is_primary_hit(),
                        cx.is_scrolling_allowed_within(&self.area),
                        fe.device.is_touch(),
                        // Another drag scroller holding the press doesn't count: nested scrollers split a drag by axis.
                        // Nor does a widget inside us like a button, since we take the press from it once it's a drag.
                        self.is_mouse_held_outside_drag_scroll(cx),
                    ) {
                        // So a scroller around us can share this drag along an axis we don't take.
                        cx.hold_scroll_drag(fe.digit_id, self.area);
                        if self.is_drag_scroll_allowed(cx, fe.digit_id) {
                            // A touch enters the drag state over interactive widgets
                            // too — that is how a finger scrolls a list of buttons —
                            // and the threshold below keeps a tap from micro-scrolling;
                            // children use `was_tap()` to tell a tap from a drag on
                            // FingerUp. So does a mouse press, unless a control that
                            // claimed its drag holds it: dragging a slider's thumb must
                            // not also scroll the list the slider sits in. A nested
                            // scrollable that took the drag keeps it.
                            let initial = fe.abs.index(vi);
                            self.scroll_state = ScrollState::Drag {
                                samples: vec![ScrollSample {
                                    abs: initial,
                                    time: fe.time,
                                }],
                                initial_abs: initial,
                                // When on interactive items, require a drag threshold before
                                // committing to scroll (for both touch and mouse).
                                // For non-interactive areas, commit immediately since
                                // there's no ambiguity.
                                committed: !on_interactive,
                                has_traveled: false,
                            };
                        }
                    }
                }
                Hit::FingerLongPress(e) if self.item_press.is_some_and(|(digit, _, _)| digit == e.digit_id) => {
                    if let Some((_, Some(item_id), _)) = self.item_press.take() {
                        cx.widget_action(uid, PortalListAction::ItemContextMenu { item_id, abs: e.abs });
                    }
                }
                Hit::FingerMove(e) => {
                    if self.item_press.is_some() && e.move_distance() >= TAP_COUNT_DISTANCE {
                        self.item_press = None;
                    }
                    // The other half of the rule for the selection drag, asked
                    // again on every move for the same reason the scroll drag
                    // below asks again: the press and a control's capture can
                    // land in either order inside one event, so a control can
                    // take the pointer after this selection began. The moment
                    // it does the selection stands down, keeping what it has
                    // already selected but extending it no further.
                    if self.is_selecting
                        && selection_drag_stands_down(
                            e.device.is_touch(),
                            cx.fingers.is_mouse_held_outside(&[self.area]),
                        )
                    {
                        self.is_selecting = false;
                        self.select_scroll_state = None;
                    }
                    // Handle selection when selecting
                    if self.is_selecting {
                        cx.set_cursor(MouseCursor::Text);

                        // Update last_abs for auto-scroll
                        if let Some(state) = &mut self.select_scroll_state {
                            state.last_abs = e.abs;
                        }

                        // Update cursor position
                        self.extend_selection_to(cx, e.abs);
                    } else {
                        // Only update cursor for mouse — skip the expensive
                        // interactive-widget hit test for touch events entirely.
                        if !e.device.is_touch() && !self.point_hits_interactive_item(cx, e.abs) {
                            cx.set_cursor(MouseCursor::Default);
                        }
                        // The other half of the rule, asked again on every move:
                        // a press and a child's capture can land in either order
                        // within one event, and a control may take the pointer
                        // after this drag started. The moment something else owns
                        // the mouse this drag stands down — and gives the children
                        // back the events it was swallowing.
                        if matches!(self.scroll_state, ScrollState::Drag { .. })
                            && drag_scroll_stands_down(
                                e.device.is_touch(),
                                self.is_mouse_held_outside_drag_scroll(cx),
                            )
                        {
                            self.scroll_state = ScrollState::Stopped;
                            self.suppress_child_events = false;
                        }
                        // A list that only rubber-bands yields its drag to a scrollable around it.
                        if matches!(self.scroll_state, ScrollState::Drag { .. })
                            && !cx.is_scroll_drag_owner(e.digit_id, vi, self.area)
                        {
                            self.scroll_state = ScrollState::Stopped;
                            self.suppress_child_events = false;
                        }
                        // A drag we share with a scroller along the other axis keeps to the way it started out,
                        // so it doesn't need to be mostly along our axis below.
                        let direction = match self.scroll_state {
                            ScrollState::Drag { .. } if !self.drag_claimed => {
                                cx.lock_scroll_drag(e.digit_id, e.abs - e.abs_start)
                            }
                            _ => Some(ScrollDirection::Free),
                        };
                        if matches!(direction, Some(direction) if !direction.allows(vi)) {
                            self.scroll_state = ScrollState::Stopped;
                            self.suppress_child_events = false;
                        }
                        let is_shared = cx.fingers.is_scroll_drag_shared(e.digit_id);
                        // Scrolling takes the finger the moment it is committed
                        // and past the threshold, once: this list becomes the
                        // gesture's one owner and the presses its children
                        // took end at once, cancelled (whatever the finger's
                        // point, whatever gets recycled later). A finger
                        // another scroller already owns is not this list's —
                        // it stands down.
                        // Ownership needs intent: travel along this list's axis
                        // past the threshold and at least as far as across it —
                        // whether or not the press committed at once on bare
                        // content. Until then the drag only tracks the finger.
                        let travel = e.abs - e.abs_start;
                        let across_axis = if vi == Vec2Index::X { Vec2Index::Y } else { Vec2Index::X };
                        let (along, across) = (travel.index(vi).abs(), travel.index(across_axis).abs());
                        // A mouse drag takes the pointer on its first move over bare content, and over an
                        // interactive row once it goes past the threshold, mostly along us like a touch.
                        let intent = direction.is_some()
                            && match &self.scroll_state {
                                ScrollState::Drag { committed, .. } if !e.device.is_touch() => {
                                    *committed || (along >= self.drag_scroll_threshold && (along >= across || is_shared))
                                }
                                ScrollState::Drag { .. } => {
                                    along >= touch_drag_slop(self.drag_scroll_threshold, true)
                                        && (along >= across || is_shared)
                                }
                                _ => false,
                            };
                        let takes = intent && !self.drag_claimed;
                        let mut just_claimed = false;
                        if takes {
                            if cx.claim_finger_gesture(e.digit_id, self.area) {
                                self.drag_claimed = true;
                                just_claimed = true;
                                let cancel = Event::FingerCancel(FingerCancelEvent {
                                    window_id: e.window_id,
                                    digit_id: e.digit_id,
                                    device: e.device.clone(),
                                    abs: e.abs,
                                    time: e.time,
                                    modifiers: e.modifiers,
                                });
                                // Every entry the list holds — the live items in
                                // order, then the recycled ones (a row recycled
                                // while pressed still owes its press an end).
                                let mut ids: Vec<usize> = self.items.keys().copied().collect();
                                ids.sort_unstable();
                                let mut owed: Vec<WidgetRef> = ids
                                    .iter()
                                    .filter_map(|id| self.items.get(id).map(|item| item.widget.clone()))
                                    .collect();
                                let mut templates: Vec<_> = self.reusable_items.keys().copied().collect();
                                templates.sort_unstable();
                                for template in templates {
                                    owed.extend(self.reusable_items[&template].iter().map(|item| item.widget.clone()));
                                }
                                for widget in owed {
                                    let item_uid = widget.widget_uid();
                                    cx.group_widget_actions(uid, item_uid, |cx| {
                                        widget.handle_event(cx, &cancel, scope);
                                    });
                                }
                            } else {
                                // Another scroller owns this finger: stand down.
                                // Its terminal cancel arrives as a cancelled
                                // FingerUp below; nothing flings.
                                self.scroll_state = ScrollState::Stopped;
                                self.suppress_child_events = false;
                            }
                        }
                        if let ScrollState::Drag {
                            samples,
                            initial_abs,
                            committed,
                            has_traveled,
                        } = &mut self.scroll_state
                        {
                            let new_abs = e.abs.index(vi);
                            // It's a scroll once it goes the tap distance along our axis, in a direction we can take.
                            *has_traveled |= travel.index(vi).abs() >= TAP_COUNT_DISTANCE
                                && ScrollDirection::from_travel(travel).is_some_and(|direction| direction.allows(vi));

                            // Not the list's finger yet: track samples, don't scroll.
                            if !self.drag_claimed {
                                push_sample(samples, new_abs, e.time);
                                return;
                            }
                            *committed = true;
                            self.suppress_child_events = true;
                            if *has_traveled && !self.hide_keyboard_on_scroll {
                                cx.fingers.mark_press_as_keeping_key_focus(e.digit_id);
                            }
                            // The claiming move scrolls by the travel since the
                            // press (on Android less the touch slop, so the
                            // content doesn't jump and stays under the finger).
                            let from = if just_claimed {
                                let slop = touch_drag_slop(self.drag_scroll_threshold, e.device.is_touch());
                                drag_origin(*initial_abs, new_abs, slop, e.device.is_touch())
                            } else {
                                samples.last().unwrap().abs
                            };
                            push_sample(samples, new_abs, e.time);
                            // Android keeps sending moves for a still finger.
                            if new_abs != from {
                                // A draw before the drag got going may have found us still at the end, so moving away
                                // from it stops following it, and a later draw that finds us there follows it again.
                                if new_abs > from {
                                    self.tail_range = false;
                                }
                                self.detect_tail_in_draw = true;
                                self.delta_top_scroll(cx, new_abs - from, false, false, 0.0, true, true);
                                self.area.redraw(cx);
                            }
                        }
                    }
                }
                Hit::FingerUp(fe) if fe.is_primary_hit() => {
                    if let Some((digit, item_id, taps)) = self.item_press.take() {
                        if digit == fe.digit_id && fe.is_over && fe.was_tap() && !self.drag_claimed
                            && !(self.selectable && !fe.is_touch() && fe.modifiers.shift)
                            && !cx.fingers.is_digit_captured_elsewhere(digit, self.area)
                            && item_id == self.item_at(cx, fe.abs) && !self.point_hits_interactive_item(cx, fe.abs) {
                            cx.widget_action(uid, PortalListAction::ItemClicked { item_id, abs: fe.abs, taps, modifiers: fe.modifiers });
                        }
                    }
                    // A tap that only stopped us is part of scrolling, so it leaves the key focus be.
                    if self.grab_key_focus && fe.device.is_touch() && fe.is_over && fe.was_tap()
                        && !self.was_scrolling
                        && !cx.fingers.is_press_keeping_key_focus(fe.digit_id)
                    {
                        cx.set_key_focus_from_user(self.area);
                    }
                    if fe.cancelled && cx.fingers.press_taken_away(fe.digit_id) {
                        self.stop_all_scroll_motion();
                        self.is_selecting = false;
                        self.select_scroll_state = None;
                        self.suppress_child_events = false;
                        self.drag_claimed = false;
                        if self.first_id == self.range_start {
                            self.first_scroll = self.first_scroll.min(0.0);
                        }
                        self.area.redraw(cx);
                        return;
                    }
                    // The press's release settles the fate of any fling it caught:
                    // only a qualifying same-direction flick below adds it back.
                    // A tap or a slow lift discards it — a catch stays a stop.
                    let caught_fling = self.caught_fling.take();

                    // End selection if we were selecting
                    if self.is_selecting {
                        self.is_selecting = false;
                        self.select_scroll_state = None;
                    }

                    // A press taken away offers no clipboard actions.
                    if self.selectable && !self.emit_item_actions && fe.device.is_touch() && !fe.cancelled {
                        let has_selection = self.has_selection();
                        if has_selection {
                            let selection_rect = self.selection_clipboard_rect(cx);
                            cx.show_clipboard_actions(true, selection_rect, cx.keyboard_shift);
                        } else {
                            cx.hide_clipboard_actions();
                        }
                    }

                    // Always clear touch drag scrolling active flag on finger up.
                    self.suppress_child_events = false;
                    // The fingers are off the screen, so no stretch is being held
                    // (mirrors the trackpad ScrollPhase::Ended clear); the Pulldown
                    // seeds below own any remaining overscroll from here.
                    self.stretching = false;

                    if let ScrollState::Drag {
                        samples, committed, ..
                    } = &mut self.scroll_state
                    {
                        // A tap at rest just stops. One that stopped us lets go like a drag
                        // released at rest, so a bounce it caught springs back.
                        let is_tap = !*committed || !self.drag_claimed;
                        if is_tap && !self.was_scrolling {
                            self.scroll_state = ScrollState::Stopped;
                        } else {
                            // Estimate the release velocity (pixels/second) like a native
                            // VelocityTracker (see `scroll_motion`): oldest→newest of the last
                            // ~4 finger positions. `abs` is the finger position along the scroll
                            // axis in the same pixel units as `first_scroll`, so this is
                            // directly a scroll velocity.
                            // The lift is the path's last sample: a finger that
                            // rested (or was cancelled) before it let go ages the
                            // earlier samples out and releases at rest, as a
                            // native velocity tracker does with the up event.
                            push_sample(samples, fe.abs.index(vi), fe.time);
                            // Taken away: no fling, any overscroll settles from rest.
                            let (release_velocity, total_delta) = if fe.cancelled || is_tap {
                                (0.0, 0.0)
                            } else {
                                estimate_release_velocity(samples)
                            };
                            // Cap to a sane maximum flick speed (px/s). `flick_scroll_maximum`
                            // is a per-frame value; ×60 converts it to per-second.
                            // Minimum release speed (px/s) below which a lift is treated as a stop,
                            // not a fling. `flick_scroll_minimum` is per-frame; ×60 → per-second.
                            // On Android a touch uses the platform's own limits.
                            let (min_velocity, max_velocity) = touch_fling_limits(
                                self.flick_scroll_minimum * PER_FRAME_TO_PER_SECOND,
                                self.flick_scroll_maximum * PER_FRAME_TO_PER_SECOND,
                                fe.device.is_touch(),
                            );
                            let release_velocity =
                                release_velocity.clamp(-max_velocity, max_velocity);
                            if let Some(bounce) = self.build_release_bounce(cx, release_velocity) {
                                self.scroll_state = bounce;
                            } else if total_delta.abs() > FLING_MIN_TOTAL_DELTA
                                && release_velocity.abs() > min_velocity
                                && !self.is_pinned_to_top()
                            {
                                // Fling boost: a quick same-direction re-flick adds the
                                // speed of the fling this press caught, so repeated
                                // flicks build up speed like native scrollers allow.
                                let release_velocity = match caught_fling {
                                    Some((caught_velocity, caught_at))
                                        if caught_velocity * release_velocity > 0.0
                                            && fe.time - caught_at
                                                < FLING_BOOST_MAX_DWELL =>
                                    {
                                        (release_velocity + caught_velocity)
                                            .clamp(-max_velocity, max_velocity)
                                    }
                                    _ => release_velocity,
                                };
                                self.scroll_state = ScrollState::Flick {
                                    fling: Fling::new(release_velocity, self.fling_decel),
                                    next_frame: cx.new_next_frame(),
                                    parked: false,
                                };
                            } else {
                                self.was_scrolling = false;
                                self.scroll_state = ScrollState::Stopped;
                            }
                        }
                    } else if matches!(self.scroll_state, ScrollState::Stopped) && self.was_scrolling {
                        // A drag that stood down for something else leaves any stretch its
                        // press caught where it was, so that springs back the same way.
                        if let Some(bounce) = self.build_release_bounce(cx, 0.0) {
                            self.scroll_state = bounce;
                        }
                    }
                }
                Hit::FingerHoverIn(fhe) | Hit::FingerHoverOver(fhe) if self.selectable => {
                    // Only set Text cursor if not over an interactive item
                    // (interactive items like links will set their own cursor, e.g., Hand)
                    if !self.point_hits_interactive_item(cx, fhe.abs) {
                        cx.set_cursor(MouseCursor::Text);
                    }
                }
                Hit::KeyFocus(_) => {}
                Hit::KeyFocusLost(_) => {
                    // Clear selection when losing focus (if selectable)
                    if self.selectable && self.selection_anchor.is_some() {
                        self.clear_selection(cx);
                    }
                }
                Hit::TextCopy(tc) => {
                    // Handle copy when selectable (unless the list's owner
                    // already answered with the text of undrawn rows)
                    if self.selectable && self.has_selection() && tc.response.borrow().is_none() {
                        let text = self.get_selected_text();
                        if !text.is_empty() {
                            *tc.response.borrow_mut() = Some(text);
                        }
                    }
                }
                Hit::TextCut(tc) => {
                    // Non-editable text: treat cut as copy.
                    if self.selectable && self.has_selection() {
                        let text = self.get_selected_text();
                        if !text.is_empty() {
                            *tc.response.borrow_mut() = Some(text);
                        }
                    }
                }
                _ => (),
            }
        }
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        if self.draw_state.begin(cx, ListDrawState::Begin) {
            self.begin(cx, walk);
            return DrawStep::make_step();
        }
        if self.draw_state.get().is_some() {
            self.scan_spawned.draw(cx, scope);
            self.end(cx);
            self.draw_state.end();
        }
        DrawStep::done()
    }
}

impl PortalListRef {
    /// Part of the list is selected.
    pub fn has_selection(&self) -> bool {
        self.borrow().is_some_and(|list| list.has_selection())
    }

    /// The selected text; `undrawn` supplies entries with no widget now.
    pub fn selected_text_with(&self, undrawn: &dyn Fn(usize) -> Option<String>) -> String {
        self.borrow().map_or(String::new(), |list| list.selected_text_with(undrawn))
    }

    /// Clicks and context-menu requests from this list, in dispatch order.
    pub fn item_actions<'a>(&self, actions: &'a Actions) -> impl Iterator<Item = PortalListAction> + 'a {
        actions.filter_widget_actions_cast(self.widget_uid()).filter(|a| matches!(a,
            PortalListAction::ItemClicked { .. } | PortalListAction::ItemContextMenu { .. }))
    }

    /// The entry whose drawn row is under `abs`, if any.
    pub fn item_at(&self, cx: &Cx, abs: DVec2) -> Option<usize> {
        self.borrow()?.item_at(cx, abs)
    }

    /// The selected entry range, first and last (inclusive).
    pub fn selected_entries(&self) -> Option<(usize, usize)> {
        self.borrow().and_then(|list| list.get_selection_range().map(|(a, b)| (a.0, b.0)))
    }

    /// See [`PortalList::set_skipped_ranges()`].
    pub fn set_skipped_ranges(&self, ranges: &[Range<usize>]) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.set_skipped_ranges(ranges);
        }
    }

    /// Sets the first item to be shown and its scroll offset.
    pub fn set_first_id_and_scroll(&self, id: usize, s: f64) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.set_first_id_and_scroll(id, s);
        }
    }

    /// See [`PortalList::splice_items()`].
    pub fn splice_items(&self, cx: &mut Cx, at: usize, removed: usize, added: usize) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.splice_items(cx, at, removed, added);
        }
    }

    /// Stops any fling or smooth scroll, e.g., before jumping somewhere with `set_first_id_and_scroll()`.
    pub fn stop_scrolling(&self) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.stop_all_scroll_motion();
        }
    }

    /// See [`PortalList::set_first_id_and_scroll_in_place()`].
    pub fn set_first_id_and_scroll_in_place(&self, first_id: usize, first_scroll: f64) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.set_first_id_and_scroll_in_place(first_id, first_scroll);
        }
    }

    /// Sets the first item to be shown by this PortalList to the item with the given `id`.
    pub fn set_first_id(&self, id: usize) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.first_id = id;
            // The list was repositioned by code; announce the edges again.
            inner.forget_reached_edges();
        }
    }

    /// Returns the ID of the item currently shown as the first item in this PortalList.
    pub fn first_id(&self) -> usize {
        if let Some(inner) = self.borrow() {
            inner.first_id
        } else {
            0
        }
    }

    /// Enables whether the PortalList auto-tracks the last item in the list.
    pub fn set_tail_range(&self, tail_range: bool) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.tail_range = tail_range;
        }
    }

    /// See [`PortalList::keep_index_visible()`].
    pub fn keep_index_visible(&self, cx: &mut Cx, index: usize) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.keep_index_visible(cx, index);
        }
    }

    /// See [`PortalList::set_flow`].
    pub fn set_flow(&self, cx: &mut Cx, flow: Flow) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.set_flow(cx, flow);
        }
    }

    /// See [`PortalList::is_at_end()`].
    pub fn is_at_end(&self) -> bool {
        let Some(inner) = self.borrow() else {
            return false;
        };
        inner.is_at_end()
    }

    /// See [`PortalList::visible_items()`].
    pub fn visible_items(&self) -> usize {
        let Some(inner) = self.borrow() else { return 0 };
        inner.visible_items()
    }

    /// Returns whether this PortalList was scrolling when the most recent finger hit occurred.
    pub fn was_scrolling(&self) -> bool {
        self.borrow().is_some_and(|inner| inner.was_scrolling())
    }

    /// Returns whether the given `actions` contain an action indicating that this PortalList
    /// was scrolled. Emitted only when the list opts in via `emit_scroll_actions`.
    pub fn scrolled(&self, actions: &Actions) -> bool {
        actions
            .filter_widget_actions(self.widget_uid())
            .any(|item| matches!(item.cast(), PortalListAction::Scroll))
    }

    /// Returns whether the given `actions` say the start of this PortalList's range just
    /// came into view (see [`PortalListAction::ReachedStart`]).
    pub fn reached_start(&self, actions: &Actions) -> bool {
        actions
            .filter_widget_actions(self.widget_uid())
            .any(|item| matches!(item.cast(), PortalListAction::ReachedStart))
    }

    /// Returns whether the given `actions` say the end of this PortalList's range just
    /// came into view (see [`PortalListAction::ReachedEnd`]).
    pub fn reached_end(&self, actions: &Actions) -> bool {
        actions
            .filter_widget_actions(self.widget_uid())
            .any(|item| matches!(item.cast(), PortalListAction::ReachedEnd))
    }

    /// Returns the current scroll offset of this PortalList.
    pub fn scroll_position(&self) -> f64 {
        let Some(inner) = self.borrow() else {
            return 0.0;
        };
        inner.first_scroll
    }

    /// Returns the running total of all user-driven scrolling of this list, in pixels.
    ///
    /// This sums every scroll delta the *user* requested: wheel and trackpad
    /// deltas (including OS momentum), touch drags, scroll-bar drags, and
    /// selection auto-scroll. A positive delta moves the view towards the start
    /// of the range (revealing lower-index items), a negative one towards the
    /// end. A delta absorbed at a clamped edge still counts. Movement the list
    /// performs on its own (smooth scrolling, fling coasting, bounce-back,
    /// tail-following) is excluded.
    ///
    /// Sample it at two points in time and subtract to learn whether the user
    /// scrolled the list in between, and in which direction, even while the
    /// list is also moving programmatically. Unlike comparing [`Self::first_id()`],
    /// this is unaffected by items being inserted or removed, since it measures
    /// movement rather than position.
    pub fn user_scroll_travel(&self) -> f64 {
        let Some(inner) = self.borrow() else {
            return 0.0;
        };
        inner.user_scroll_travel
    }

    /// Returns a compact debug line with the current animated scroll state.
    pub fn debug_scroll_state_line(&self) -> String {
        let Some(inner) = self.borrow() else {
            return "state=detached".to_string();
        };

        let mut state = "Stopped";
        let mut delta = 0.0;
        let mut velocity = 0.0;
        let mut target_id: Option<usize> = None;
        let mut drag_samples = 0usize;

        match &inner.scroll_state {
            ScrollState::Stopped => {}
            ScrollState::Drag { samples, .. } => {
                state = "Drag";
                drag_samples = samples.len();
            }
            ScrollState::Flick { fling, .. } => {
                state = "Flick";
                delta = fling.velocity;
            }
            ScrollState::Pulldown { .. } => {
                state = "Pulldown";
            }
            ScrollState::ScrollingTo {
                target_id: tid,
                delta: d,
                ..
            } => {
                state = "ScrollingTo";
                target_id = Some(*tid);
                delta = *d;
            }
            ScrollState::Tailing { velocity: v, .. } => {
                state = "Tailing";
                velocity = *v;
            }
        }

        let bar_pos = inner.scroll_bar.get_scroll_pos();
        let bar_total = inner.scroll_bar.get_scroll_view_total();
        let bar_visible = inner.scroll_bar.get_scroll_view_visible();

        format!(
            "state={} first_id={} first_scroll={:.2} delta={:.2} velocity={:.2} target={:?} drag_samples={} tail_range={} tail_adjust={:.2} at_end={} not_fill={} auto_tail={} smooth_tail={} select_auto={} was_scrolling={} detect_tail={} bar={:.2}/{:.2} vis={:.2}",
            state,
            inner.first_id,
            inner.first_scroll,
            delta,
            velocity,
            target_id,
            drag_samples,
            inner.tail_range,
            inner.tail_adjustment_needed,
            inner.at_end,
            inner.not_filling_viewport,
            inner.auto_tail,
            inner.smooth_tail,
            inner.select_scroll_state.is_some(),
            inner.was_scrolling,
            inner.detect_tail_in_draw,
            bar_pos,
            bar_total,
            bar_visible
        )
    }

    /// See [`PortalList::item()`].
    pub fn item(&self, cx: &mut Cx, entry_id: usize, template: LiveId) -> WidgetRef {
        if let Some(mut inner) = self.borrow_mut() {
            inner.item(cx, entry_id, template)
        } else {
            WidgetRef::empty()
        }
    }

    /// See [`PortalList::item_with_existed()`].
    pub fn item_with_existed(
        &self,
        cx: &mut Cx,
        entry_id: usize,
        template: LiveId,
    ) -> (WidgetRef, bool) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.item_with_existed(cx, entry_id, template)
        } else {
            (WidgetRef::empty(), false)
        }
    }

    /// See [`PortalList::get_item()`].
    pub fn get_item(&self, entry_id: usize) -> Option<(LiveId, WidgetRef)> {
        let Some(inner) = self.borrow() else {
            return None;
        };
        inner.get_item(entry_id)
    }

    pub fn position_of_item(&self, cx: &Cx, entry_id: usize) -> Option<f64> {
        let Some(inner) = self.borrow() else {
            return None;
        };
        inner.position_of_item(cx, entry_id)
    }

    /// See [`PortalList::drawn_slot()`].
    pub fn drawn_slot(&self, item_id: usize) -> Option<DrawnSlot> {
        self.borrow()?.drawn_slot(item_id)
    }

    pub fn items_with_actions(&self, actions: &Actions) -> ItemsWithActions {
        let mut set = Vec::new();
        self.items_with_actions_vec(actions, &mut set);
        set
    }

    fn items_with_actions_vec(&self, actions: &Actions, set: &mut ItemsWithActions) {
        let uid = self.widget_uid();
        if let Some(inner) = self.borrow() {
            for action in actions {
                if let Some(action) = action.as_widget_action() {
                    if let Some(group) = &action.group {
                        if group.group_uid == uid {
                            for (item_id, item) in inner.items.iter() {
                                if group.item_uid == item.widget.widget_uid() {
                                    set.push((*item_id, item.widget.clone()));
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    pub fn any_items_with_actions(&self, actions: &Actions) -> bool {
        let uid = self.widget_uid();
        for action in actions {
            if let Some(action) = action.as_widget_action() {
                if let Some(group) = &action.group {
                    if group.group_uid == uid {
                        return true;
                    }
                }
            }
        }
        false
    }

    /// Initiates a smooth scrolling animation to the specified target item.
    ///
    /// See [`PortalList::smooth_scroll_to()`] for full documentation.
    pub fn smooth_scroll_to(
        &self,
        cx: &mut Cx,
        target_id: usize,
        speed: f64,
        max_items_to_show: Option<usize>,
        top_offset: f64,
    ) {
        let Some(mut inner) = self.borrow_mut() else {
            return;
        };
        inner.smooth_scroll_to(cx, target_id, speed, max_items_to_show, top_offset);
    }

    /// Returns the ID of the item that is currently being smoothly scrolled to, if any.
    pub fn is_smooth_scrolling(&self) -> Option<usize> {
        let Some(inner) = self.borrow() else {
            return None;
        };
        if let ScrollState::ScrollingTo { target_id, .. } = inner.scroll_state {
            Some(target_id)
        } else {
            None
        }
    }

    /// Returns whether the given `actions` contain an action indicating that this PortalList completed
    /// a smooth scroll, reaching the target.
    pub fn smooth_scroll_reached(&self, actions: &Actions) -> bool {
        actions
            .filter_widget_actions(self.widget_uid())
            .any(|item| matches!(item.cast(), PortalListAction::SmoothScrollReached))
    }

    /// Trigger a scrolling animation to the end of the list.
    pub fn smooth_scroll_to_end(&self, cx: &mut Cx, speed: f64, max_items_to_show: Option<usize>) {
        let Some(mut inner) = self.borrow_mut() else {
            return;
        };
        inner.smooth_scroll_to_end(cx, speed, max_items_to_show);
    }

    /// Immediately jumps to the end of the list without animation.
    pub fn scroll_to_end(&self, cx: &mut Cx) {
        let Some(mut inner) = self.borrow_mut() else {
            return;
        };
        if inner.range_end > 0 {
            inner.first_id = inner.range_end - 1;
            inner.first_scroll = 0.0;
            inner.last_viewport_size = 0.0;
            inner.area.redraw(cx);
        }
    }

    /// Returns whether this PortalList is currently filling the viewport.
    pub fn is_filling_viewport(&self) -> bool {
        let Some(inner) = self.borrow() else {
            return false;
        };
        inner.is_filling_viewport()
    }

    /// It indicates if we have items not displayed towards the end of the list (below).
    pub fn further_items_bellow_exist(&self) -> bool {
        let Some(inner) = self.borrow() else {
            return false;
        };
        !(inner.at_end || inner.not_filling_viewport)
    }
}

type ItemsWithActions = Vec<(usize, WidgetRef)>;

/// Whether a press may start this list's drag-to-scroll.
///
/// Drag-to-scroll is a gesture the list starts from a press that is not its
/// own: `capture_overload` hands it the FingerDown for every press inside it,
/// including one a child control already captured. So it has to decide, and
/// the rule it decides by is the app-wide one — a control that is dragged
/// continuously locks the pointer, and any other gesture that would start from
/// the same press stands down until the release.
///
/// `mouse_held_outside` is `PortalList::is_mouse_held_outside_drag_scroll`:
/// true means a slider, fader, scroll bar or resizer owns the mouse right now,
/// not a button inside the list, whose press the list takes over once it's a
/// drag. A mouse press it holds may not scroll the list; a TOUCH
/// still may, because a finger that lands on a control and drags is scrolling
/// the list in every native toolkit, and `is_mouse_held_outside` deliberately
/// ignores touch captures so `is_touch` is the only exemption needed here.
fn press_starts_drag_scroll(
    drag_scrolling: bool,
    is_primary_hit: bool,
    scrolling_allowed: bool,
    is_touch: bool,
    mouse_held_outside: bool,
) -> bool {
    drag_scrolling && is_primary_hit && scrolling_allowed && (is_touch || !mouse_held_outside)
}

/// Whether a drag-to-scroll already under way must stand down on this move.
///
/// The press and a child's capture can land in either order inside one event,
/// and a control can take the pointer after the drag began, so the question is
/// re-asked on every move rather than only at the press. Touch is exempt for
/// the same reason as in [`press_starts_drag_scroll`].
fn drag_scroll_stands_down(is_touch: bool, mouse_held_outside: bool) -> bool {
    !is_touch && mouse_held_outside
}

/// Whether a text-selection drag already under way must stand down on this
/// move.
///
/// A selection drag is a gesture of the list's own, started from a raw press
/// the same way drag-to-scroll is, so it answers to the same rule and for the
/// same reasons as [`drag_scroll_stands_down`]: asked again on every move
/// because the press and a control's capture can land in either order, and
/// touch exempt because a finger that lands on a control may still work the
/// list under it.
fn selection_drag_stands_down(is_touch: bool, mouse_held_outside: bool) -> bool {
    drag_scroll_stands_down(is_touch, mouse_held_outside)
}

/// Whether a list keeps a new scroll gesture whose first delta is `delta`, so no
/// scroll view around the list moves by the gesture. `delta` is positive toward
/// the list's start.
///
/// A delta the list has room for is kept, even when the room is smaller than
/// the delta. So is one a rubber band takes (`band`: a stretch is showing that
/// the gesture may unwind). A delta pointing past an edge the list already rests
/// on is not, and the scroll view around the list takes the gesture instead.
/// A `ScrollBar` at its limit follows the same rule, so nested scroll views and
/// lists hand a new scroll on the same way.
///
/// The list is judged before the delta is applied, and `at_end` comes from its
/// last draw: a delta toward the end is added to the scroll even when the last
/// row already sits on the bottom, and only the next draw pins it back, so the
/// scroll changing is no proof the list moved.
fn list_keeps_scroll_delta(delta: f64, at_start: bool, at_end: bool, band: bool) -> bool {
    if delta == 0.0 {
        false
    } else if band {
        true
    } else if delta > 0.0 {
        !at_start
    } else {
        !at_end
    }
}

/// Where a list must sit so the row at `index` is on screen, or `None` when it
/// already is and the list must not move at all.
///
/// The window is the stretch the last draw put on screen: ids `first_id` through
/// `last_visible_id`, holding `visible_items` drawn rows. Skipped items (see
/// [`PortalList::set_skipped_ranges()`]) leave gaps in those ids, so rows are
/// counted by stepping back with `prev_drawn_before`, never by subtracting ids.
/// A row that went off the start comes back `lead` rows down from the start of
/// the window, and one that went off the end comes back `lead` rows up from the
/// end of it, so the row the host cares about always has a neighbour beyond it
/// saying the list goes on. Both are clamped so the row itself stays in the
/// window, which is what a list too short for the lead, or a row too near the
/// start of the range for it, comes down to.
///
/// A window of no rows means nothing was drawn, so the row is off screen by
/// definition and comes back at the start of the window.
fn first_id_keeping_index_visible(
    index: usize,
    first_id: usize,
    visible_items: usize,
    last_visible_id: Option<usize>,
    range_start: usize,
    lead: usize,
    prev_drawn_before: impl Fn(usize) -> usize,
) -> Option<usize> {
    if visible_items > 0 && last_visible_id.is_some_and(|last| (first_id..=last).contains(&index)) {
        return None;
    }
    // How many drawn rows go above the row: the lead when it came back over the
    // start, or, off the end, enough to put it `lead` rows up from the bottom of
    // the window, never so many that the row itself goes off the top of it.
    let rows_above = if index < first_id || visible_items == 0 {
        lead
    } else {
        visible_items.saturating_sub(lead.saturating_add(1))
    };
    let mut first = index.max(range_start);
    for _ in 0..rows_above {
        if first <= range_start {
            break;
        }
        first = prev_drawn_before(first);
    }
    Some(first)
}

/// Where a short list's continuation rows go, and which way they run, from the
/// content's two edges in the viewport's own coordinates.
///
/// A list resting at its start leaves its gap after the last row and the ruling
/// runs on past it. A list resting at its end (`align_top_when_empty: false`)
/// leaves the gap at the leading edge instead, so the ruling runs the other
/// way, back before the first row. `None` when there is no gap worth ruling.
fn filler_band(
    align_top: bool,
    content_start: f64,
    content_end: f64,
    viewport: f64,
) -> Option<FillerBand> {
    let band = if align_top {
        FillerBand {
            origin: content_end,
            gap: viewport - content_end,
            step: 1,
        }
    } else {
        FillerBand {
            origin: content_start,
            gap: content_start,
            step: -1,
        }
    };
    (band.gap > FILLER_MIN_PITCH).then_some(band)
}

/// How many continuation rows of `pitch` fit in `gap`, and how tall the last of
/// them is once it is clamped to what is left.
///
/// A gap shorter than one row is one clamped row, not none: that sliver is the
/// top of the row the list would have drawn next, and leaving it blank is the
/// ragged edge the ruling exists to remove. A gap or a pitch too small to rule,
/// or one that isn't a number, draws nothing at all.
fn filler_run(gap: f64, pitch: f64, max_rows: usize) -> FillerRun {
    let none = FillerRun { rows: 0, last: 0.0 };
    if !(gap > FILLER_MIN_PITCH) || !(pitch > FILLER_MIN_PITCH) || max_rows == 0 {
        return none;
    }
    let whole = (gap / pitch).floor();
    // A float too big for a usize saturates rather than wrapping, and the cap
    // below catches it either way.
    let mut rows = whole as usize;
    let mut last = pitch;
    let rest = gap - whole * pitch;
    if rest > FILLER_MIN_PITCH {
        rows += 1;
        last = rest;
    }
    if rows > max_rows {
        rows = max_rows;
        last = pitch;
    }
    FillerRun { rows, last }
}

/// The striping of the continuation row `offset` rows past `from_index`
/// (negative for the rows before it): `0.0` on an even row index and `1.0` on
/// an odd one, the parity a ruled list's own rows stripe by, so the ruling
/// carries on in the colour the next real row would have had.
fn filler_alternate(from_index: usize, offset: isize) -> f32 {
    let index = from_index as i64 + offset as i64;
    if index.rem_euclid(2) == 0 {
        0.0
    } else {
        1.0
    }
}

impl PortalListSet {
    pub fn set_first_id(&self, id: usize) {
        for list in self.iter() {
            list.set_first_id(id);
        }
    }

    pub fn items_with_actions(&self, actions: &Actions) -> ItemsWithActions {
        let mut set = Vec::new();
        for list in self.iter() {
            list.items_with_actions_vec(actions, &mut set);
        }
        set
    }
}

// The list driven directly; the cases driven through the log list, a portal
// list of lines, are in the rich text family beside it.
#[cfg(test)]
mod tests {
    fn test_cx() -> crate::PooledCx {
        crate::checkout_test_cx()
    }
    use super::*;
    #[allow(unused_imports)]
    use crate::{
        animator::AnimatorImpl,
        event::{DigitId, FingerCancelEvent, ScrollPhase, TouchState, TAP_COUNT_DISTANCE},
        makepad_draw::*,
        widget::*,
    };
    use crate::event::ScrollEvent;
    use crate::makepad_draw::cx_draw::CxDraw;
    use std::cell::Cell;

    // Deltas are positive toward the start: a wheel rolled up.
    const UP: f64 = 60.0;
    const DOWN: f64 = -60.0;

    /// `scan:` is a list's own property: a list that names its collect-run rows loads without a
    /// script error.
    #[test]
    fn a_list_naming_its_scan_rows_loads_without_a_script_error() {
        crate::on_test_cx(|| {
        let mut cx = test_cx();
        cx.with_vm(|vm| {
            // Registering the library is every other widget's business too.
            let _ = vm.take_errors();
            vm.capture_errors();
            let _ = crate::script_eval!(vm, {
                use mod.prelude.widgets.*
                use mod.widgets.*
                View{
                    list := PortalList{
                        scan: [@Header, @Row]
                        Header := Label{text: "header"}
                        Row := Label{text: "row"}
                    }
                }
            });
            let errors = vm.take_errors();
            assert!(errors.is_empty(), "{errors:#?}");
        });
        });
    }

    /// A splice preserves surviving ids and heights, estimates new rows, and clips skipped ranges.
    #[test]
    fn a_splice_keeps_heights_and_ids_around_it() {
        for (kind, removed, added, expected) in [
            ("insert", 0, 3, [Some(1), Some(5), Some(6), Some(7)]),
            ("removal", 2, 0, [Some(1), None, None, Some(2)]),
            ("replacement", 2, 3, [Some(1), None, None, Some(5)]),
        ] {
            for (id, expected) in (1..=4).zip(expected) {
                assert_eq!(spliced_id(id, 2, removed, added), expected, "{kind}: remap id {id} before, inside or after the cut");
            }
        }

        let mut tree = HeightTree::new(6, 30.0);
        for (i, height) in [11.0, 22.0, 33.0, 44.0, 55.0, 66.0].into_iter().enumerate() {
            tree.update(i, height);
        }
        tree.splice(2, 1, 3);
        assert_eq!(tree.size, 8, "replacement size");
        let heights = [11.0, 22.0, 30.0, 30.0, 30.0, 44.0, 55.0, 66.0];
        for (i, height) in heights.into_iter().enumerate() {
            assert_eq!(tree.point_query(i), height, "replacement height at {i}: survivors keep heights and new rows use the default");
            assert_eq!(tree.measured[i], !(2..5).contains(&i), "replacement measured flag at {i}");
            assert_eq!(tree.prefix_sum(i), heights[..=i].iter().sum::<f64>(), "replacement prefix sum at {i}");
        }
        assert_eq!(tree.total(), heights.iter().sum::<f64>(), "replacement total");
        tree.splice(1, 6, 0);
        assert_eq!(tree.size, 2, "middle removal size");
        for (i, height) in [11.0, 66.0].into_iter().enumerate() {
            assert_eq!(tree.point_query(i), height, "middle removal survivor height at {i}");
            assert!(tree.measured[i], "middle removal survivor measured flag at {i}");
        }
        assert_eq!(tree.prefix_sum(0), 11.0, "middle removal first prefix");
        assert_eq!(tree.prefix_sum(1), 77.0, "middle removal last prefix");
        assert_eq!(tree.total(), 77.0, "middle removal total");

        let mut empty = HeightTree::new(0, 30.0);
        empty.splice(0, 0, 2);
        assert_eq!(empty.size, 2, "empty tree insertion size");
        for i in 0..2 {
            assert_eq!(empty.point_query(i), empty.default_height, "empty tree inserted height at {i}");
            assert!(!empty.measured[i], "empty tree inserted measured flag at {i}");
            assert_eq!(empty.prefix_sum(i), (i + 1) as f64 * empty.default_height, "empty tree inserted prefix at {i}");
        }
        assert_eq!(empty.total(), 60.0, "empty tree inserted total");

        let mut skipped = SkippedRanges(vec![1..3, 4..7, 8..9, 10..12, 14..16]);
        skipped.splice(5, 6, 2);
        assert_eq!(skipped.0[0], 1..3, "skipped range before splice stays");
        assert_eq!(skipped.0[1], 4..5, "skipped overlap clips to the cut");
        assert_eq!(skipped.0[2], 7..8, "skipped surviving suffix shifts past new rows");
        assert_eq!(skipped.0[3], 10..12, "skipped range after splice shifts");
        assert_eq!(skipped.0.len(), 4, "wholly removed skipped range disappears");
        let mut spanning = SkippedRanges(vec![1..8]);
        spanning.splice(3, 2, 2);
        assert_eq!(spanning.0, vec![1..3, 5..8], "new rows inside a skipped range remain unskipped");
    }

    /// Between its edges a list keeps every wheel, whichever way it rolls, so
    /// the page around it stays put.
    #[test]
    fn a_list_between_its_edges_keeps_the_wheel_both_ways() {
        crate::on_test_cx(|| {
        assert!(list_keeps_scroll_delta(UP, false, false, false));
        assert!(list_keeps_scroll_delta(DOWN, false, false, false));
        });
    }

    /// At the top, a wheel rolled up has nowhere to take the list and goes on
    /// to the page; rolled down it still moves the list and stays.
    #[test]
    fn at_the_top_only_the_wheel_toward_the_top_passes_on() {
        crate::on_test_cx(|| {
        assert!(!list_keeps_scroll_delta(UP, true, false, false));
        assert!(list_keeps_scroll_delta(DOWN, true, false, false));
        });
    }

    /// The same at the bottom, the other way round.
    #[test]
    fn at_the_bottom_only_the_wheel_toward_the_bottom_passes_on() {
        crate::on_test_cx(|| {
        assert!(!list_keeps_scroll_delta(DOWN, false, true, false));
        assert!(list_keeps_scroll_delta(UP, false, true, false));
        });
    }

    /// A list whose rows all fit rests on both edges and never scrolls, so
    /// it takes no wheel from the page it sits on.
    #[test]
    fn a_list_that_fits_passes_every_wheel_on() {
        crate::on_test_cx(|| {
        assert!(!list_keeps_scroll_delta(UP, true, true, false));
        assert!(!list_keeps_scroll_delta(DOWN, true, true, false));
        });
    }

    /// A rubber band past an edge is the list moving: a stretch showing keeps
    /// the delta even at that edge.
    #[test]
    fn a_rubber_band_keeps_what_it_stretches_by() {
        crate::on_test_cx(|| {
        assert!(list_keeps_scroll_delta(UP, true, true, true));
        assert!(list_keeps_scroll_delta(DOWN, true, true, true));
        });
    }

    /// No delta along the list's axis is nothing to keep: the other axis of
    /// the same event stays free for a scroll view that runs across it.
    #[test]
    fn no_delta_is_never_kept() {
        crate::on_test_cx(|| {
        assert!(!list_keeps_scroll_delta(0.0, false, false, false));
        assert!(!list_keeps_scroll_delta(0.0, false, false, true));
        });
    }

    // A list showing five rows from row 10, i.e. rows 10 to 14.
    const FIRST: usize = 10;
    const WINDOW: usize = 5;
    /// One row of daylight between a recalled row and the edge it came over.
    const LEAD: usize = 1;

    /// [`first_id_keeping_index_visible`] for a list with nothing skipped, whose
    /// window of `window` rows from `first` ends at row `first + window - 1`.
    fn keep_without_skips(index: usize, first: usize, window: usize, range_start: usize, lead: usize) -> Option<usize> {
        let last = (first + window).checked_sub(1).filter(|_| window > 0);
        first_id_keeping_index_visible(index, first, window, last, range_start, lead, |id| id - 1)
    }

    /// Skipped items leave gaps in the ids on screen: rows 10, 11, 12, 30, 31 show
    /// with 13..30 skipped. A row in the gap or after it is showing, and the lead
    /// and the window are counted in drawn rows, not ids.
    #[test]
    fn keeping_a_row_counts_drawn_rows_past_skipped_items() {
        crate::on_test_cx(|| {
        let skipped = 13..30;
        let prev = |id: usize| {
            let prev = id - 1;
            if skipped.contains(&prev) { skipped.start - 1 } else { prev }
        };
        // Showing, after the gap and inside it.
        assert_eq!(first_id_keeping_index_visible(31, FIRST, WINDOW, Some(31), 0, LEAD, prev), None);
        assert_eq!(first_id_keeping_index_visible(20, FIRST, WINDOW, Some(31), 0, LEAD, prev), None);
        // Off the end, just past the window: 32 lands one row up from the bottom, after 12, 30 and 31.
        assert_eq!(first_id_keeping_index_visible(32, FIRST, WINDOW, Some(31), 0, LEAD, prev), Some(12));
        // Off the start, from further down: the lead above 30 is row 12, not skipped row 29.
        assert_eq!(first_id_keeping_index_visible(30, 40, WINDOW, Some(44), 0, LEAD, prev), Some(12));
        });
    }

    /// Asking for a row that is already showing is not a scroll request: the
    /// list holds exactly where it is, wherever in the window the row sits.
    #[test]
    fn a_row_already_on_screen_holds_the_list_still() {
        crate::on_test_cx(|| {
        for index in FIRST..FIRST + WINDOW {
            assert_eq!(
                keep_without_skips(index, FIRST, WINDOW, 0, LEAD),
                None,
                "the list moved for row {index}, which was already showing"
            );
        }
        });
    }

    /// A row that went off the top comes back with the lead above it, so it
    /// isn't pinned to the very edge.
    #[test]
    fn a_row_off_the_top_comes_back_short_of_the_top() {
        crate::on_test_cx(|| {
        assert_eq!(
            keep_without_skips(3, FIRST, WINDOW, 0, LEAD),
            Some(2)
        );
        assert_eq!(
            keep_without_skips(9, FIRST, WINDOW, 0, 3),
            Some(6)
        );
        });
    }

    /// The same off the bottom: the row lands one row up from the end of the
    /// window rather than half off it.
    #[test]
    fn a_row_off_the_bottom_comes_back_short_of_the_bottom() {
        crate::on_test_cx(|| {
        let first = keep_without_skips(20, FIRST, WINDOW, 0, LEAD).unwrap();
        assert_eq!(first, 17);
        // 17..22 shows the row with one row after it.
        assert!(first <= 20 && 20 < first + WINDOW);
        assert_eq!(20 - first + LEAD, WINDOW - 1);
        });
    }

    /// The lead is daylight, not a promise: near the start of the range there
    /// is none to be had, and the list stops at the first row it has.
    #[test]
    fn the_lead_never_runs_past_the_start_of_the_range() {
        crate::on_test_cx(|| {
        assert_eq!(
            keep_without_skips(0, FIRST, WINDOW, 0, LEAD),
            Some(0)
        );
        assert_eq!(
            keep_without_skips(5, FIRST, WINDOW, 5, LEAD),
            Some(5)
        );
        });
    }

    /// A window with no room for the lead still shows the row itself: the row
    /// is the request, the lead is the manners.
    #[test]
    fn a_window_too_short_for_the_lead_still_shows_the_row() {
        crate::on_test_cx(|| {
        assert_eq!(
            keep_without_skips(20, FIRST, 1, 0, LEAD),
            Some(20)
        );
        assert_eq!(
            keep_without_skips(20, FIRST, 2, 0, 4),
            Some(20)
        );
        });
    }

    /// A list that drew nothing has no window to judge against, so the row is
    /// off screen by definition and comes back at the start of one.
    #[test]
    fn a_list_that_drew_nothing_brings_the_row_to_its_start() {
        crate::on_test_cx(|| {
        assert_eq!(
            keep_without_skips(FIRST, FIRST, 0, 0, LEAD),
            Some(FIRST - LEAD)
        );
        });
    }

    /// A short list resting at its start leaves its gap after the last row,
    /// and the ruling runs on past it.
    #[test]
    fn a_list_resting_at_its_start_rules_the_gap_after_its_last_row() {
        crate::on_test_cx(|| {
        assert_eq!(
            filler_band(true, 0.0, 80.0, 120.0),
            Some(FillerBand {
                origin: 80.0,
                gap: 40.0,
                step: 1
            })
        );
        });
    }

    /// A short list resting at its end leaves the gap at the other edge, so
    /// the ruling runs back before the first row instead.
    #[test]
    fn a_list_resting_at_its_end_rules_the_gap_before_its_first_row() {
        crate::on_test_cx(|| {
        assert_eq!(
            filler_band(false, 40.0, 120.0, 120.0),
            Some(FillerBand {
                origin: 40.0,
                gap: 40.0,
                step: -1
            })
        );
        });
    }

    /// Rows that reach the edge leave nothing to rule, whichever edge the list
    /// rests on — and neither does a sliver too thin to be a row.
    #[test]
    fn rows_that_fill_the_viewport_leave_nothing_to_rule() {
        crate::on_test_cx(|| {
        assert_eq!(filler_band(true, 0.0, 120.0, 120.0), None);
        assert_eq!(filler_band(false, 0.0, 120.0, 120.0), None);
        assert_eq!(filler_band(true, 0.0, 119.7, 120.0), None);
        });
    }

    /// The gap takes whole rows at the pitch of the row it continues, and the
    /// last one takes what is left over.
    #[test]
    fn whole_rows_fill_the_gap_and_the_last_one_takes_what_is_left() {
        crate::on_test_cx(|| {
        assert_eq!(
            filler_run(45.0, 20.0, MAX_FILLER_ROWS),
            FillerRun {
                rows: 3,
                last: 5.0
            }
        );
        assert_eq!(
            filler_run(40.0, 20.0, MAX_FILLER_ROWS),
            FillerRun {
                rows: 2,
                last: 20.0
            }
        );
        });
    }

    /// A gap shorter than one row is one clamped row: that sliver is the top
    /// of the row the list would have drawn next, and leaving it blank is the
    /// ragged edge the ruling is there to remove.
    #[test]
    fn a_gap_shorter_than_a_row_is_one_clamped_row() {
        crate::on_test_cx(|| {
        assert_eq!(
            filler_run(5.0, 20.0, MAX_FILLER_ROWS),
            FillerRun {
                rows: 1,
                last: 5.0
            }
        );
        });
    }

    /// Nothing is ruled without a gap and a row height to rule it by, and a
    /// number that isn't one rules nothing either.
    #[test]
    fn a_row_with_no_height_rules_nothing() {
        crate::on_test_cx(|| {
        let none = FillerRun {
            rows: 0,
            last: 0.0,
        };
        assert_eq!(filler_run(40.0, 0.0, MAX_FILLER_ROWS), none);
        assert_eq!(filler_run(0.0, 20.0, MAX_FILLER_ROWS), none);
        assert_eq!(filler_run(0.2, 20.0, MAX_FILLER_ROWS), none);
        assert_eq!(filler_run(f64::NAN, 20.0, MAX_FILLER_ROWS), none);
        assert_eq!(filler_run(40.0, f64::NAN, MAX_FILLER_ROWS), none);
        assert_eq!(filler_run(40.0, 20.0, 0), none);
        });
    }

    /// However thin the rows, one draw only ever puts so many of them down;
    /// the rest would be off the far edge anyway.
    #[test]
    fn the_run_of_rows_is_capped() {
        crate::on_test_cx(|| {
        assert_eq!(
            filler_run(1000.0, 1.0, 8),
            FillerRun {
                rows: 8,
                last: 1.0
            }
        );
        assert_eq!(filler_run(f64::INFINITY, 1.0, 8).rows, 8);
        });
    }

    /// The striping carries on from the row it continues, forwards past the
    /// last row and backwards before the first.
    #[test]
    fn the_striping_carries_on_from_the_row_it_continues() {
        crate::on_test_cx(|| {
        assert_eq!(filler_alternate(4, 1), 1.0);
        assert_eq!(filler_alternate(4, 2), 0.0);
        assert_eq!(filler_alternate(5, 1), 0.0);
        assert_eq!(filler_alternate(0, -1), 1.0);
        assert_eq!(filler_alternate(0, -2), 0.0);
        });
    }

    /// Drag-to-scroll asks one question at the press: does a control hold the
    /// mouse? A mouse press one holds is that control's — the operator's rule,
    /// and the bug it was written for: dragging a slider's thumb also drag-
    /// scrolled the rack the slider sits in.
    #[test]
    fn a_mouse_press_a_control_holds_starts_no_drag_scroll() {
        crate::on_test_cx(|| {
        assert!(!press_starts_drag_scroll(true, true, true, false, true));
        assert!(press_starts_drag_scroll(true, true, true, false, false));
        });
    }

    /// The one exemption: a TOUCH that lands on a control still scrolls the
    /// list under it, the way every native list behaves. `is_mouse_held_outside`
    /// ignores touch captures, so this is about the finger's own press.
    #[test]
    fn a_touch_scrolls_the_list_even_from_a_control() {
        crate::on_test_cx(|| {
        assert!(press_starts_drag_scroll(true, true, true, true, true));
        });
    }

    /// The list's own three conditions still each veto a drag on their own,
    /// whoever holds the mouse.
    #[test]
    fn a_drag_scroll_still_needs_the_lists_own_leave() {
        crate::on_test_cx(|| {
        assert!(!press_starts_drag_scroll(false, true, true, true, false));
        assert!(!press_starts_drag_scroll(true, false, true, true, false));
        assert!(!press_starts_drag_scroll(true, true, false, true, false));
        });
    }

    /// Asked again on every move: a control that takes the pointer after the
    /// drag began ends it, and a finger's drag is never ended this way.
    #[test]
    fn a_drag_scroll_stands_down_the_move_a_control_takes_the_mouse() {
        crate::on_test_cx(|| {
        assert!(drag_scroll_stands_down(false, true));
        assert!(!drag_scroll_stands_down(false, false));
        assert!(!drag_scroll_stands_down(true, true));
        });
    }

    const PANE: DVec2 = dvec2(300.0, 120.0);

    /// One draw of a widget over the whole pane, in a draw list of its own so
    /// it overlaps whatever else the same pass drew: two widgets whose rects
    /// both contain the press point, the way a slider sits inside a list row.
    /// A separate draw list keeps its own redraw id, so neither draw
    /// invalidates the other's area.
    fn frame_over(
        cx: &mut Cx,
        widget: &mut dyn Widget,
        pass: &DrawPass,
        draw_list: &mut DrawList2d,
    ) {
        let event = DrawEvent::default();
        let mut draw = CxDraw::new(cx, &event);
        let mut cx2d = Cx2d::new(&mut draw);
        cx2d.begin_pass(pass, None);
        draw_list.begin_always(&mut cx2d);
        cx2d.begin_root_turtle(PANE, Layout::flow_down());
        let _ = widget.draw_walk(&mut cx2d, &mut Scope::empty(), Walk::fixed(PANE.x, PANE.y));
        cx2d.end_pass_sized_turtle();
        draw_list.end(&mut cx2d);
        cx2d.end_pass(pass);
    }


    /// A real list of Button rows, drawn by the list itself, every event
    /// through the list's own dispatch (its forwarding to the rows included).
    struct ButtonRows {
        root: WidgetRef,
        pass: DrawPass,
        draw_list: DrawList2d,
        /// The platform loop's clock for the cancels a claim queues.
        clock: Cell<f64>,
    }

    impl ButtonRows {
        const ROW: f64 = 40.0;

        fn new(cx: &mut Cx) -> Self {
            let root = cx.with_vm(|vm| {
                let value = crate::script_eval!(vm, {
                    use mod.prelude.widgets.*
                    use mod.widgets.*
                    View{
                        width: Fill height: Fill flow: Down
                        list := PortalList{
                            width: Fill height: Fill flow: Down
                            drag_scrolling: true
                            capture_overload: true
                            selectable: false
                            Row := Button{width: Fill height: 40. text: "row"}
                            Nested := View{width: Fill height: 40. open := Button{width: Fill height: Fill}}
                            Field := TextInput{width: Fill height: 40.}
                        }
                    }
                });
                WidgetRef::script_from_value(vm, value)
            });
            let mut rows = ButtonRows { root, pass: DrawPass::new(cx), draw_list: DrawList2d::new(cx), clock: Cell::new(1000.0) };
            for _ in 0..3 {
                rows.draw(cx);
            }
            rows
        }

        fn draw(&mut self, cx: &mut Cx) {
            self.draw_rows(cx, |_| id!(Row));
        }

        fn draw_rows(&mut self, cx: &mut Cx, template: impl Fn(usize) -> LiveId) {
            self.pass.set_size(cx, PANE);
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(cx, &event);
            let mut cx2d = Cx2d::new(&mut draw);
            cx2d.begin_pass(&self.pass, None);
            self.draw_list.begin_always(&mut cx2d);
            cx2d.begin_root_turtle(PANE, Layout::flow_down());
            let mut scope = Scope::empty();
            while let Some(step) = self.root.draw_walk(&mut cx2d, &mut scope, Walk::fill()).step() {
                if let Some(mut list) = step.borrow_mut::<PortalList>() {
                    list.set_item_range(&mut cx2d, 0, 30);
                    while let Some(row) = list.next_visible_item(&mut cx2d) {
                        let item = list.item(&mut cx2d, row, template(row));
                        item.draw_all(&mut cx2d, &mut Scope::empty());
                    }
                }
            }
            cx2d.end_pass_sized_turtle();
            self.draw_list.end(&mut cx2d);
            cx2d.end_pass(&self.pass);
        }

        /// Dispatch through the root, the way the platform loop does: the
        /// event, its touch bookkeeping, then any cancellation a claim queued
        /// during it. True when a row clicked.
        fn send(&self, cx: &mut Cx, event: &Event) -> bool {
            self.send_with(cx, event, &mut |_, _| false)
        }

        /// `send`, with `first` handling each event (the queued cancels
        /// included) before the list does — a control over the list.
        fn send_with(&self, cx: &mut Cx, event: &Event, first: &mut dyn FnMut(&mut Cx, &Event) -> bool) -> bool {
            let mut clicked = self.dispatch(cx, event, first);
            if let Event::TouchUpdate(e) = event {
                cx.fingers.process_touch_update_end(&e.touches);
            }
            self.clock.set(self.clock.get() + 1.0);
            for cancel in cx.fingers.take_pending_cancels(self.clock.get()) {
                clicked |= self.dispatch(cx, &Event::FingerCancel(cancel), first);
            }
            clicked
        }

        fn dispatch(&self, cx: &mut Cx, event: &Event, first: &mut dyn FnMut(&mut Cx, &Event) -> bool) -> bool {
            let mut clicked = first(cx, event);
            let actions = cx.capture_actions(|cx| self.root.handle_event(cx, event, &mut Scope::empty()));
            clicked |= actions.iter().any(|a| {
                matches!(
                    a.as_widget_action().map(|w| w.cast::<crate::button::ButtonAction>()),
                    Some(crate::button::ButtonAction::Clicked(_))
                )
            });
            clicked
        }

        fn list(&self, cx: &Cx) -> PortalListRef {
            self.root.portal_list(cx, ids!(list))
        }

        /// Whether any row the list holds — drawn or recycled — shows pressed.
        fn any_pressed(&self, cx: &Cx) -> bool {
            let list = self.list(cx);
            let list = list.borrow().expect("no list");
            let rows: Vec<WidgetRef> = list
                .items
                .values()
                .map(|item| item.widget.clone())
                .chain(list.reusable_items.values().flatten().map(|item| item.widget.clone()))
                .collect();
            drop(list);
            rows.iter().any(|row| {
                row.borrow::<crate::button::Button>().is_some_and(|b| b.animator_in_state(cx, ids!(hover.down)))
            })
        }

        /// Whether the row the list drew for `row` shows pressed.
        fn pressed(&self, cx: &Cx, row: usize) -> bool {
            let list = self.root.portal_list(cx, ids!(list));
            let list = list.borrow().expect("no list");
            let item = list.items.get(&row).expect("row not drawn").widget.clone();
            let button = item.borrow::<crate::button::Button>().expect("row is not a button");
            button.animator_in_state(cx, ids!(hover.down))
        }
    }

    #[test]
    fn a_full_row_button_lets_a_right_click_raise_the_lists_context_menu() {
        use crate::button::ButtonWidgetRefExt;
        use crate::makepad_platform::studio::{RemoteMouseDown, RemoteMouseUp, StudioToApp};
        crate::on_test_cx(|| {
            let mut cx = test_cx();
            let mut rows = ButtonRows::new(&mut cx);
            let list = rows.list(&cx);
            list.borrow_mut().unwrap().emit_item_actions = true;
            rows.draw_rows(&mut cx, |row| match row { 1 => id!(Nested), 2 => id!(Field), _ => id!(Row) });
            let window_id = WindowId(1, 1);
            for (n, (row, button, outside)) in [(2, MouseButton::SECONDARY, false), (1, MouseButton::PRIMARY, false),
                (0, MouseButton::SECONDARY, false), (1, MouseButton::SECONDARY, false),
                (0, MouseButton::SECONDARY, true)].into_iter().enumerate() {
                let item = list.get_item(row).unwrap().1;
                let abs = item.area().clipped_rect(&cx).center();
                assert_eq!(list.item_at(&cx, abs), Some(row), "the press hits the intended row");
                let time = n as f64 + 1.0;
                cx.dispatch_studio_msg(StudioToApp::MouseDown(RemoteMouseDown {
                    x: abs.x, y: abs.y, time, button_raw_bits: button.bits(), ..Default::default()
                }), window_id, DVec2::default());
                if outside {
                    // Another control took the mouse before the row received the press.
                    let field = list.get_item(2).unwrap().1.area();
                    let press = Event::MouseDown(MouseDownEvent { abs: field.clipped_rect(&cx).center(),
                        button, window_id, time, modifiers: Default::default(), handled: Default::default() });
                    assert!(matches!(press.hits(&mut cx, field), Hit::FingerDown(_)));
                }
                let down = cx.capture_actions(|cx| rows.root.handle_event(cx, &Event::MouseDown(MouseDownEvent {
                    abs, button, window_id, time, modifiers: Default::default(), handled: Default::default(),
                }), &mut Scope::empty()));
                let time = time + 0.05;
                let up = cx.capture_actions(|cx| rows.root.handle_event(cx, &Event::MouseUp(MouseUpEvent {
                    abs, button, window_id, time, modifiers: Default::default(),
                }), &mut Scope::empty()));
                cx.dispatch_studio_msg(StudioToApp::MouseUp(RemoteMouseUp {
                    x: abs.x, y: abs.y, time, button_raw_bits: button.bits(), ..Default::default()
                }), window_id, DVec2::default());
                let emitted: Vec<_> = list.item_actions(&down).collect();
                if button.is_secondary() && row != 2 && !outside {
                    assert!(matches!(&emitted[..], [PortalListAction::ItemContextMenu { item_id, abs: at }]
                        if *item_id == row && *at == abs), "expected one context menu for button row {row}, got {emitted:?}");
                } else {
                    assert!(emitted.is_empty(), "the control owns this press");
                }
                assert!(list.item_actions(&up).next().is_none(), "release must not activate the list item");
                if button.is_primary() {
                    assert!(item.button(&cx, ids!(open)).clicked(&up), "the primary click activates the row button");
                }
            }
        });
    }

    fn finger(state: TouchState, at: DVec2, time: f64) -> Event {
        Event::TouchUpdate(crate::event::TouchUpdateEvent {
            time,
            window_id: WindowId(1, 1),
            modifiers: KeyModifiers::default(),
            touches: vec![crate::event::TouchPoint {
                state,
                abs: at,
                time,
                uid: 1,
                rotation_angle: 0.0,
                force: 1.0,
                radius: dvec2(1.0, 1.0),
                handled: Cell::new(Area::Empty),
                sweep_lock: Cell::new(Area::Empty),
            }],
        })
    }

    /// A finger on a row that then scrolls the list: the list takes the
    /// finger and the row lets go AT ONCE, through the list's own dispatch —
    /// not pressed any more before the finger lifts, no capture of it left,
    /// and the lift clicks nothing. The same press lifted in place clicks.
    #[test]
    fn a_row_the_list_scrolls_from_under_the_finger_lets_go_at_once() {
        crate::on_test_cx(|| {
        let mut cx = test_cx();
        let rows = ButtonRows::new(&mut cx);
        let at = dvec2(100.0, ButtonRows::ROW * 1.5);
        // A tap on row 1 clicks it.
        assert!(!rows.send(&mut cx, &finger(TouchState::Start, at, 0.0)));
        assert!(rows.pressed(&cx, 1), "the row did not take the finger");
        assert!(rows.send(&mut cx, &finger(TouchState::Stop, at, 0.05)), "a tap on the row no longer clicks");
        assert!(!rows.pressed(&cx, 1));
        // The same press, then the finger scrolls the list.
        rows.send(&mut cx, &finger(TouchState::Start, at, 1.0));
        assert!(rows.pressed(&cx, 1));
        let mut clicked = false;
        for step in 1..=4 {
            clicked |= rows.send(&mut cx, &finger(TouchState::Move, at + dvec2(0.0, -8.0 * step as f64), 1.0 + 0.016 * step as f64));
        }
        assert!(!rows.pressed(&cx, 1), "the row still looks pressed while the list scrolls");
        clicked |= rows.send(&mut cx, &finger(TouchState::Stop, at + dvec2(0.0, -32.0), 1.1));
        assert!(!clicked, "the row the finger scrolled clicked");
        assert!(!cx.fingers.any_areas_captured(), "the lift left a capture behind");
        });
    }

    fn two_fingers(a: (TouchState, DVec2), b: (TouchState, DVec2), time: f64) -> Event {
        let point = |uid: u64, (state, abs): (TouchState, DVec2)| crate::event::TouchPoint {
            state,
            abs,
            time,
            uid,
            rotation_angle: 0.0,
            force: 1.0,
            radius: dvec2(1.0, 1.0),
            handled: Cell::new(Area::Empty),
            sweep_lock: Cell::new(Area::Empty),
        };
        Event::TouchUpdate(crate::event::TouchUpdateEvent {
            time,
            window_id: WindowId(1, 1),
            modifiers: KeyModifiers::default(),
            touches: vec![point(1, a), point(2, b)],
        })
    }

    /// C: a control that handled the claiming move BEFORE the list (drawn
    /// over it, dispatched first) is not the list's child, so the list's own
    /// cancel walk never reaches it. The claim queues a cancellation the loop
    /// delivers right after that event: the control lets go before any
    /// further input, and nothing clicks.
    #[test]
    fn a_control_handled_before_the_claim_lets_go_before_the_next_input() {
        crate::on_test_cx(|| {
        let mut cx = test_cx();
        let mut rows = ButtonRows::new(&mut cx);
        let mut control = cx.with_vm(crate::button::Button::script_new_with_default);
        let mut control_list = DrawList2d::new(&mut cx);
        rows.draw(&mut cx);
        frame_over(&mut cx, &mut control, &rows.pass, &mut control_list);
        let at = dvec2(100.0, ButtonRows::ROW * 1.5);
        let control = std::cell::RefCell::new(control);
        let mut first = |cx: &mut Cx, event: &Event| {
            let actions = cx.capture_actions(|cx| control.borrow_mut().handle_event(cx, event, &mut Scope::empty()));
            actions.iter().any(|a| {
                matches!(
                    a.as_widget_action().map(|w| w.cast::<crate::button::ButtonAction>()),
                    Some(crate::button::ButtonAction::Clicked(_))
                )
            })
        };
        let pressed = |cx: &Cx| control.borrow().animator_in_state(cx, ids!(hover.down));
        let mut clicked = rows.send_with(&mut cx, &finger(TouchState::Start, at, 0.0), &mut first);
        assert!(pressed(&cx), "the control did not take the finger");
        // ONE move, past the list's threshold: the control handles it first,
        // then the list takes the finger. No further input follows before
        // the check.
        clicked |= rows.send_with(&mut cx, &finger(TouchState::Move, at + dvec2(0.0, -8.0), 0.016), &mut first);
        assert!(!pressed(&cx), "the control still looks pressed after the list took the finger");
        clicked |= rows.send_with(&mut cx, &finger(TouchState::Stop, at + dvec2(0.0, -32.0), 0.1), &mut first);
        assert!(!clicked, "the control clicked");
        assert!(!cx.fingers.any_areas_captured());
        });
    }

    /// D: a finger whose press was taken away counts as no capture and hides
    /// no other finger: still down, in one batch with a second finger's press
    /// on the very same row, the second press is an ordinary press.
    #[test]
    fn a_cancelled_finger_blocks_no_other_finger_in_the_same_batch() {
        crate::on_test_cx(|| {
        let mut cx = test_cx();
        let rows = ButtonRows::new(&mut cx);
        let at = dvec2(100.0, ButtonRows::ROW * 1.5);
        rows.send(&mut cx, &finger(TouchState::Start, at, 0.0));
        assert!(rows.pressed(&cx, 1));
        let row_area = {
            let list = rows.list(&cx);
            let list = list.borrow().unwrap();
            list.items.get(&1).unwrap().widget.area()
        };
        // The host takes finger 1 away; it stays down.
        let one: crate::event::DigitId = live_id_num!(touch, 1).into();
        cx.fingers.cancel_digit(one);
        rows.send(&mut cx, &Event::FingerCancel(FingerCancelEvent {
            window_id: WindowId(1, 1),
            digit_id: one,
            device: crate::event::DigitDevice::Touch { uid: 1 },
            abs: at,
            time: 0.05,
            modifiers: KeyModifiers::default(),
        }));
        assert!(!rows.pressed(&cx, 1));
        assert!(!cx.fingers.is_area_captured(row_area), "the cancelled capture still counts as a live one");
        // Finger 1 moves a little while finger 2 lands on the same row.
        rows.send(&mut cx, &two_fingers((TouchState::Move, at + dvec2(1.0, 0.0)), (TouchState::Start, at + dvec2(10.0, 0.0)), 0.1));
        assert!(rows.pressed(&cx, 1), "finger 2's press was hidden by finger 1's cancelled capture");
        assert!(cx.fingers.is_area_captured(row_area), "finger 2's press is not a live capture");
        });
    }

    pub(super) fn finger_of(uid: u64, state: TouchState, at: DVec2, time: f64) -> Event {
        Event::TouchUpdate(crate::event::TouchUpdateEvent {
            time,
            window_id: WindowId(1, 1),
            modifiers: KeyModifiers::default(),
            touches: vec![crate::event::TouchPoint {
                state,
                abs: at,
                time,
                uid,
                rotation_angle: 0.0,
                force: 1.0,
                radius: dvec2(1.0, 1.0),
                handled: Cell::new(Area::Empty),
                sweep_lock: Cell::new(Area::Empty),
            }],
        })
    }

    /// A cancelled finger stays that row's cancelled finger through a redraw
    /// (its record follows the row's new area), and a touch's moves and lift
    /// resolve by its own finger: finger A — cancelled, still down — moving
    /// and lifting after the redraw never releases finger B's press of the
    /// same row. Only B's own lift clicks.
    #[test]
    fn a_cancelled_finger_never_releases_another_fingers_press_after_a_redraw() {
        crate::on_test_cx(|| {
        let mut cx = test_cx();
        let mut rows = ButtonRows::new(&mut cx);
        let at = dvec2(100.0, ButtonRows::ROW * 1.5);
        let mut clicked = rows.send(&mut cx, &finger_of(1, TouchState::Start, at, 0.0));
        let one: crate::event::DigitId = live_id_num!(touch, 1).into();
        cx.fingers.cancel_digit(one);
        clicked |= rows.send(&mut cx, &Event::FingerCancel(FingerCancelEvent {
            window_id: WindowId(1, 1),
            digit_id: one,
            device: crate::event::DigitDevice::Touch { uid: 1 },
            abs: at,
            time: 0.05,
            modifiers: KeyModifiers::default(),
        }));
        assert!(!rows.pressed(&cx, 1));
        // The row is redrawn: its area changes.
        let before = rows.list(&cx).borrow().unwrap().items.get(&1).unwrap().widget.area();
        rows.draw(&mut cx);
        let after = rows.list(&cx).borrow().unwrap().items.get(&1).unwrap().widget.area();
        assert_ne!(before, after, "the redraw did not move the row's area; the test proves nothing");
        // Finger B presses the same row.
        clicked |= rows.send(&mut cx, &finger_of(2, TouchState::Start, at + dvec2(10.0, 0.0), 0.1));
        assert!(rows.pressed(&cx, 1), "finger B did not press the row");
        // Finger A moves a little and lifts, over the row, while B holds it.
        clicked |= rows.send(&mut cx, &finger_of(1, TouchState::Move, at + dvec2(1.0, 0.0), 0.15));
        clicked |= rows.send(&mut cx, &finger_of(1, TouchState::Stop, at + dvec2(1.0, 0.0), 0.2));
        assert!(!clicked, "finger A's lift released finger B's press");
        assert!(rows.pressed(&cx, 1), "finger A's lift ended finger B's press");
        // B's own lift clicks.
        assert!(rows.send(&mut cx, &finger_of(2, TouchState::Stop, at + dvec2(10.0, 0.0), 0.25)), "finger B's tap did not click");
        assert!(!cx.fingers.any_areas_captured());
        });
    }

    /// E: a pressed row that scrolls out of view (a wheel under a resting
    /// finger — no claim) is recycled only after its press is cancelled; the
    /// cancel reaches it in the recycled pool, and the lift clicks nothing.
    #[test]
    fn a_pressed_row_recycled_out_of_view_lets_go_and_never_clicks() {
        crate::on_test_cx(|| {
        let mut cx = test_cx();
        let mut rows = ButtonRows::new(&mut cx);
        rows.list(&cx).borrow_mut().unwrap().reuse_items = true;
        rows.draw(&mut cx);
        let at = dvec2(100.0, ButtonRows::ROW * 0.5);
        rows.send(&mut cx, &finger(TouchState::Start, at, 0.0));
        assert!(rows.any_pressed(&cx));
        let pressed_row = {
            let list = rows.list(&cx);
            let list = list.borrow().unwrap();
            list.items.get(&0).expect("row 0 not drawn").widget.clone()
        };
        // The wheel takes the list far down; the rows are redrawn and row 0 leaves.
        let wheel = Event::Scroll(ScrollEvent {
            window_id: WindowId(1, 1),
            scroll: dvec2(0.0, 600.0),
            abs: dvec2(100.0, 60.0),
            modifiers: KeyModifiers::default(),
            handled_x: Cell::new(false),
            handled_y: Cell::new(false),
            is_mouse: true,
            time: 0.1,
            phase: ScrollPhase::None,
        });
        rows.send(&mut cx, &wheel);
        rows.draw(&mut cx);
        {
            let list = rows.list(&cx);
            let list = list.borrow().unwrap();
            assert!(!list.items.contains_key(&0), "row 0 is still in view; the test proves nothing");
        }
        // The loop delivers what the draw queued.
        rows.clock.set(rows.clock.get() + 1.0);
        for cancel in cx.fingers.take_pending_cancels(rows.clock.get()) {
            rows.send(&mut cx, &Event::FingerCancel(cancel));
        }
        let still_pressed = pressed_row
            .borrow::<crate::button::Button>()
            .is_some_and(|b| b.animator_in_state(&cx, ids!(hover.down)));
        assert!(!still_pressed, "the recycled row still looks pressed");
        let clicked = rows.send(&mut cx, &finger(TouchState::Stop, at, 0.3));
        assert!(!clicked, "the recycled row clicked on the lift");
        assert!(!rows.any_pressed(&cx));
        });
    }

    /// The host takes the finger away (the phone rotated): one FingerCancel
    /// through the list ends the row's press there, and nothing clicks.
    #[test]
    fn a_host_cancel_through_the_list_ends_the_rows_press() {
        crate::on_test_cx(|| {
        let mut cx = test_cx();
        let rows = ButtonRows::new(&mut cx);
        let at = dvec2(100.0, ButtonRows::ROW * 1.5);
        rows.send(&mut cx, &finger(TouchState::Start, at, 0.0));
        assert!(rows.pressed(&cx, 1));
        let digit: crate::event::DigitId = live_id_num!(touch, 1).into();
        cx.fingers.cancel_digit(digit);
        let mut clicked = rows.send(&mut cx, &Event::FingerCancel(FingerCancelEvent {
            window_id: WindowId(1, 1),
            digit_id: digit,
            device: crate::event::DigitDevice::Touch { uid: 1 },
            abs: at,
            time: 0.02,
            modifiers: KeyModifiers::default(),
        }));
        assert!(!rows.pressed(&cx, 1), "the row still looks pressed after the cancel");
        clicked |= rows.send(&mut cx, &finger(TouchState::Stop, at, 0.03));
        assert!(!clicked, "a cancelled press clicked");
        assert!(!cx.fingers.any_areas_captured());
        });
    }

    /// A selectable list of three kinds of row: a bare label, a row of two
    /// labels, a column of two. A mouse drag from the first row into the
    /// third selects across all of them (and never scrolls), and a copy
    /// gives their text, rows on their own lines, a row's labels joined by a
    /// space and a column's by a newline. Cmd+A then takes every row.
    #[test]
    fn a_mouse_drag_selects_across_rows_of_labels_and_copies_their_text() {
        let mut cx = test_cx();
        let cx: &mut Cx = &mut cx;
        let root = cx.with_vm(|vm| {
            let value = crate::script_eval!(vm, {
                use mod.prelude.widgets.*
                use mod.widgets.*
                View{
                    width: Fill height: Fill flow: Down
                    list := PortalList{
                        width: Fill height: Fill flow: Down
                        selectable: true
                        Plain := Label{width: Fill text: "first row"}
                        Pair := View{width: Fill height: Fit flow: Right
                            a := Label{text: "left"}
                            b := Label{text: "right"}
                        }
                        Column := View{width: Fill height: Fit flow: Down
                            a := Label{text: "top"}
                            b := Label{text: "bottom"}
                        }
                    }
                }
            });
            WidgetRef::script_from_value(vm, value)
        });
        let pass = DrawPass::new(cx);
        let mut draw_list = DrawList2d::new(cx);
        let mut draw = |cx: &mut Cx| {
            pass.set_size(cx, PANE);
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(cx, &event);
            let mut cx2d = Cx2d::new(&mut draw);
            cx2d.begin_pass(&pass, None);
            draw_list.begin_always(&mut cx2d);
            cx2d.begin_root_turtle(PANE, Layout::flow_down());
            let mut scope = Scope::empty();
            while let Some(step) = root.draw_walk(&mut cx2d, &mut scope, Walk::fill()).step() {
                if let Some(mut list) = step.borrow_mut::<PortalList>() {
                    list.set_item_range(&mut cx2d, 0, 3);
                    while let Some(row) = list.next_visible_item(&mut cx2d) {
                        let Some(&template) = [id!(Plain), id!(Pair), id!(Column)].get(row) else { continue };
                        let item = list.item(&mut cx2d, row, template);
                        item.draw_all(&mut cx2d, &mut Scope::empty());
                    }
                }
            }
            cx2d.end_pass_sized_turtle();
            draw_list.end(&mut cx2d);
            cx2d.end_pass(&pass);
        };
        for _ in 0..3 {
            draw(cx);
        }
        let list = root.portal_list(cx, ids!(list));
        let row_rect = |cx: &Cx, row: usize| list.borrow().unwrap().items.get(&row).expect("row drawn").widget.area().rect(cx);
        let first = row_rect(cx, 0);
        let last = row_rect(cx, 2);
        assert!(first.size.y > 0.0 && last.size.y > 0.0, "rows not laid out");
        let start = first.pos + dvec2(1.0, first.size.y * 0.5);
        let end = last.pos + last.size - dvec2(1.0, 1.0);
        let win = WindowId(1, 1);
        let send = |cx: &mut Cx, e: Event| {
            root.handle_event(cx, &e, &mut Scope::empty());
        };
        // The platform marks the button held for the drag, as its loop does.
        cx.fingers.first_mouse_button = Some((MouseButton::PRIMARY, win));
        send(cx, Event::MouseDown(MouseDownEvent { abs: start, button: MouseButton::PRIMARY, window_id: win, modifiers: KeyModifiers::default(), handled: Cell::new(Area::Empty), time: 1.0 }));
        for k in 1..=8 {
            let at = start + (end - start) * (k as f64 / 8.0);
            send(cx, Event::MouseMove(MouseMoveEvent { abs: at, lock_delta: Vec2d::default(), window_id: win, modifiers: KeyModifiers::default(), time: 1.0 + k as f64 * 0.02, handled: Cell::new(Area::Empty) }));
        }
        cx.fingers.first_mouse_button = None;
        send(cx, Event::MouseUp(MouseUpEvent { abs: end, button: MouseButton::PRIMARY, window_id: win, modifiers: KeyModifiers::default(), time: 1.3 }));
        draw(cx);
        assert!(list.has_selection(), "the drag selected nothing");
        // What Cmd+C puts on the clipboard (the TextCopy answer).
        assert_eq!(list.borrow().unwrap().get_selected_text(), "first row\nleft right\ntop\nbottom");
        assert_eq!(row_rect(cx, 0).pos, first.pos, "a mouse drag must not scroll a selectable list");
        // Cmd+A: every row; rows the list never drew come from the owner.
        list.borrow_mut().unwrap().select_all(cx);
        assert_eq!(list.borrow().unwrap().get_selected_text(), "first row\nleft right\ntop\nbottom");
    }

    struct SpliceRows {
        root: WidgetRef,
        pass: DrawPass,
        draw_list: DrawList2d,
        rows: Vec<String>,
    }

    impl SpliceRows {
        fn new(cx: &mut Cx, rows: &[&str]) -> Self {
            let root = cx.with_vm(|vm| {
                let value = crate::script_eval!(vm, {
                    use mod.prelude.widgets.*
                    use mod.widgets.*
                    View{
                        width: Fill height: Fill flow: Down
                        list := PortalList{
                            width: Fill height: Fill flow: Down
                            selectable: true
                            emit_item_actions: true
                            Row := Label{width: Fill text: ""}
                        }
                    }
                });
                WidgetRef::script_from_value(vm, value)
            });
            let mut fixture = Self {
                root,
                pass: DrawPass::new(cx),
                draw_list: DrawList2d::new(cx),
                rows: rows.iter().map(|&text| text.to_owned()).collect(),
            };
            for _ in 0..3 {
                fixture.draw(cx);
            }
            fixture
        }

        fn draw(&mut self, cx: &mut Cx) {
            self.pass.set_size(cx, PANE);
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(cx, &event);
            let mut cx2d = Cx2d::new(&mut draw);
            cx2d.begin_pass(&self.pass, None);
            self.draw_list.begin_always(&mut cx2d);
            cx2d.begin_root_turtle(PANE, Layout::flow_down());
            let mut scope = Scope::empty();
            while let Some(step) = self.root.draw_walk(&mut cx2d, &mut scope, Walk::fill()).step() {
                let Some(mut list) = step.borrow_mut::<PortalList>() else { continue };
                list.set_item_range(&mut cx2d, 0, self.rows.len());
                while let Some(id) = list.next_visible_item(&mut cx2d) {
                    if let Some(text) = self.rows.get(id) {
                        let item = list.item(&mut cx2d, id, id!(Row));
                        item.set_text(&mut cx2d, text);
                        item.draw_all(&mut cx2d, &mut scope);
                    }
                }
            }
            cx2d.end_pass_sized_turtle();
            self.draw_list.end(&mut cx2d);
            cx2d.end_pass(&self.pass);
        }

        fn splice(&mut self, cx: &mut Cx, at: usize, removed: usize) {
            self.rows.drain(at..at + removed);
            self.list(cx).splice_items(cx, at, removed, 0);
        }

        fn send(&self, cx: &mut Cx, event: &Event) -> ActionsBuf {
            let actions = cx.capture_actions(|cx| self.root.handle_event(cx, event, &mut Scope::empty()));
            if let Event::TouchUpdate(e) = event {
                cx.fingers.process_touch_update_end(&e.touches);
            }
            actions
        }

        fn list(&self, cx: &Cx) -> PortalListRef {
            self.root.portal_list(cx, ids!(list))
        }

        fn row_rect(&self, cx: &Cx, id: usize) -> Rect {
            self.list(cx).borrow().unwrap().items.get(&id).expect("row drawn").widget.area().rect(cx)
        }

        fn row_selection(&self, cx: &Cx, id: usize) -> (u32, u32) {
            let list = self.list(cx);
            let item = list.borrow().unwrap().items.get(&id).expect("row drawn").widget.clone();
            let mut node = a11y_tree::Node::default();
            item.borrow::<crate::label::Label>().unwrap().semantics(cx, &mut node);
            node.text.unwrap().selection
        }

        fn select_between(&self, cx: &mut Cx, start_row: usize, end_row: usize, time: f64, release: bool) {
            let endpoint = |row, offset| {
                let label = self.list(cx).get_item(row).expect("row drawn").1;
                let rect = label.area().rect(cx);
                (0..(rect.size.x * 2.0) as usize)
                    .map(|x| dvec2(rect.pos.x + x as f64 * 0.5, rect.center().y))
                    .find(|&point| label.selection_point_to_char_index(cx, point) == Some(offset))
                    .expect("the endpoint must hit the intended label and byte offset")
            };
            let start = endpoint(start_row, 0);
            let end = endpoint(end_row, self.rows[end_row].len());
            let window_id = WindowId(1, 1);
            let button = MouseButton::PRIMARY;
            cx.fingers.first_mouse_button = Some((button, window_id));
            self.send(cx, &Event::MouseDown(MouseDownEvent {
                abs: start, button, window_id, time, modifiers: Default::default(), handled: Cell::new(Area::Empty),
            }));
            self.send(cx, &Event::MouseMove(MouseMoveEvent {
                abs: end, lock_delta: Default::default(), window_id, time: time + 0.1,
                modifiers: Default::default(), handled: Cell::new(Area::Empty),
            }));
            if release {
                cx.fingers.first_mouse_button = None;
                self.send(cx, &Event::MouseUp(MouseUpEvent {
                    abs: end, button, window_id, time: time + 0.2, modifiers: Default::default(),
                }));
            }
        }
    }

    #[test]
    fn splice_items_remaps_or_clears_pending_item_press() {
        crate::on_test_cx(|| {
            let mut cx = test_cx();
            let long_press = |uid, abs, time| Event::LongPress(crate::event::LongPressEvent {
                window_id: WindowId(1, 1), abs, uid, time,
            });
            let mut rows = SpliceRows::new(&mut cx, &["row 0", "row 1", "row 2"]);
            let list = rows.list(&cx);
            let at = rows.row_rect(&cx, 1).center();
            rows.send(&mut cx, &finger_of(1, TouchState::Start, at, 1.0));
            rows.splice(&mut cx, 0, 1);
            let actions = rows.send(&mut cx, &long_press(1, at, 1.6));
            assert!(matches!(list.item_actions(&actions).collect::<Vec<_>>().as_slice(),
                [PortalListAction::ItemContextMenu { item_id: 0, .. }]));
            rows.send(&mut cx, &finger_of(1, TouchState::Stop, at, 1.7));

            let mut rows = SpliceRows::new(&mut cx, &["row 0", "row 1", "row 2"]);
            let list = rows.list(&cx);
            let at = rows.row_rect(&cx, 1).center();
            rows.send(&mut cx, &finger_of(2, TouchState::Start, at, 2.0));
            rows.splice(&mut cx, 0, 1);
            let actions = rows.send(&mut cx, &finger_of(2, TouchState::Stop, at, 2.1));
            assert!(matches!(list.item_actions(&actions).collect::<Vec<_>>().as_slice(),
                [PortalListAction::ItemClicked { item_id: Some(0), .. }]));

            // Redraw so the replacement row is under the finger. Test a tap
            // with its own press: a long press already suppresses a later click.
            for uid in [3, 4] {
                let time = uid as f64;
                let mut rows = SpliceRows::new(&mut cx, &["row 0", "row 1", "row 2"]);
                let list = rows.list(&cx);
                let at = rows.row_rect(&cx, 1).center();
                rows.send(&mut cx, &finger_of(uid, TouchState::Start, at, time));
                assert!(matches!(list.borrow().unwrap().item_press, Some((_, Some(1), _))));
                rows.splice(&mut cx, 1, 1);
                rows.draw(&mut cx);
                assert_eq!(list.borrow().unwrap().item_at(&cx, at), Some(1));
                if uid == 3 {
                    let actions = rows.send(&mut cx, &long_press(uid, at, time + 0.6));
                    assert!(list.item_actions(&actions).next().is_none());
                    rows.send(&mut cx, &finger_of(uid, TouchState::Stop, at, time + 0.7));
                } else {
                    let actions = rows.send(&mut cx, &finger_of(uid, TouchState::Stop, at, time + 0.1));
                    assert!(list.item_actions(&actions).next().is_none());
                }
            }
        });
    }

    #[test]
    fn splice_items_shifts_or_clears_selection() {
        crate::on_test_cx(|| {
            {
                let mut cx = test_cx();
                let mut rows = SpliceRows::new(&mut cx, &["zero", "one", "two", "three"]);
                let list = rows.list(&cx);
                rows.select_between(&mut cx, 2, 2, 1.0, true);
                assert_eq!(list.selected_entries(), Some((2, 2)));
                assert_eq!(list.borrow().unwrap().get_selected_text(), "two");
                assert_eq!(rows.row_selection(&cx, 2), (0, 3));
                rows.splice(&mut cx, 1, 1);
                assert_eq!(list.selected_entries(), Some((1, 1)));
                assert!(list.has_selection());
                assert_eq!(list.borrow().unwrap().get_selected_text(), "two");
                assert_eq!(rows.row_selection(&cx, 1), (0, 3));
                assert_eq!(rows.row_selection(&cx, 0), (0, 0));
                assert_eq!(rows.row_selection(&cx, 2), (0, 0));
            }
            {
                let mut cx = test_cx();
                let mut rows = SpliceRows::new(&mut cx, &["zero", "one", "two", "three"]);
                let list = rows.list(&cx);
                rows.select_between(&mut cx, 1, 1, 2.0, false);
                let mut inner = list.borrow_mut().unwrap();
                inner.select_unit = inner.get_selection_range();
                assert!(inner.is_selecting && inner.has_selection());
                drop(inner);
                rows.splice(&mut cx, 1, 1);
                cx.fingers.first_mouse_button = None;
                let inner = list.borrow().unwrap();
                assert!(inner.get_selection_range().is_none() && !inner.has_selection());
                assert!(!inner.is_selecting && inner.select_scroll_state.is_none() && inner.select_unit.is_none());
                assert_eq!(rows.row_selection(&cx, 0), (0, 0));
                assert_eq!(rows.row_selection(&cx, 1), (0, 0));
            }
            for start_row in [2, 1] {
                let mut cx = test_cx();
                let mut rows = SpliceRows::new(&mut cx, &["zero", "one", "two"]);
                let list = rows.list(&cx);
                rows.select_between(&mut cx, start_row, 2, 3.0, true);
                assert_eq!(list.selected_entries(), Some((start_row, 2)));
                rows.splice(&mut cx, 2, 1);
                if start_row == 2 {
                    assert!(list.borrow().unwrap().get_selection_range().is_none() && !list.has_selection());
                    assert_eq!(list.selected_entries(), None);
                    assert_eq!(rows.row_selection(&cx, 1), (0, 0));
                } else {
                    assert_eq!(list.selected_entries(), Some((1, 1)));
                    assert_eq!(list.borrow().unwrap().get_selected_text(), "one");
                    assert_eq!(rows.row_selection(&cx, 1), (0, 3));
                    assert_eq!(rows.row_selection(&cx, 0), (0, 0));
                }
            }
        });
    }

}

#[cfg(test)]
mod height_tree_tests {
    use super::{ranges_minus, SkippedRanges, HeightTree};

    /// Checks every prefix sum against a plain vector of the same heights.
    fn assert_matches(tree: &HeightTree, heights: &[f64]) {
        let mut sum = 0.0;
        for (i, h) in heights.iter().enumerate() {
            sum += h;
            assert!((tree.prefix_sum(i) - sum).abs() < 1e-6, "prefix_sum({i}) = {} != {sum}", tree.prefix_sum(i));
            assert!((tree.point_query(i) - h).abs() < 1e-6, "point_query({i})");
        }
        assert!((tree.total() - sum).abs() < 1e-6, "total {} != {sum}", tree.total());
    }

    #[test]
    fn forgetting_a_height_goes_back_to_the_default() {
        let mut tree = HeightTree::new(4, 20.0);
        tree.update(1, 50.0);
        tree.forget(1);
        assert_matches(&tree, &[20.0; 4]);
        // ...and from then on, item 1 changes along with the default height.
        tree.update_default_height(30.0);
        assert_matches(&tree, &[30.0; 4]);
    }

    #[test]
    fn drawing_jumps_over_whole_skipped_ranges() {
        // Ranges can touch, and empty ones don't count.
        let skipped = SkippedRanges(vec![2..4, 4..6, 8..8, 9..12]);
        assert_eq!([0, 1, 6, 7, 8, 12].map(|id| skipped.next_unskipped_after(id)), [1, 6, 7, 8, 12, 13]);
        assert_eq!([1, 2, 6, 9, 12, 13].map(|id| skipped.prev_unskipped_before(id)), [0, 1, 1, 8, 8, 12]);
        // If every item above is skipped, going up stops at the very first item.
        let skipped = SkippedRanges(vec![0..3, 5..6]);
        assert_eq!([3, 6].map(|id| skipped.prev_unskipped_before(id)), [0, 4]);
    }

    #[test]
    fn skipped_items_take_up_no_space() {
        let mut tree = HeightTree::new(8, 20.0);
        tree.update(2, 50.0);
        tree.update(5, 40.0);
        let mut skipped = SkippedRanges::default();
        skipped.set(&[1..3, 5..7], 0, Some(&mut tree));
        assert_matches(&tree, &[20.0, 0.0, 0.0, 20.0, 20.0, 0.0, 0.0, 20.0]);
        // When item 2 stops being skipped, it goes back to the default height, not its old 50...
        skipped.set(&[1..2, 4..7], 0, Some(&mut tree));
        assert_matches(&tree, &[20.0, 0.0, 20.0, 20.0, 0.0, 0.0, 0.0, 20.0]);
        // ...and then changes along with the default height, while skipped items stay at zero.
        tree.update_default_height(30.0);
        assert_matches(&tree, &[30.0, 0.0, 30.0, 30.0, 0.0, 0.0, 0.0, 30.0]);
        // The tree's first item can be a later one in the list.
        let mut tree = HeightTree::new(4, 20.0);
        SkippedRanges::default().set(&[1..3, 5..9], 2, Some(&mut tree));
        assert_matches(&tree, &[0.0, 20.0, 20.0, 0.0]);
    }

    #[test]
    fn skipped_items_stay_skipped_as_the_tree_grows_or_shrinks() {
        // Ranges can be set before the tree has their items.
        // Those items take up no space once the tree grows to include them.
        let mut skipped = SkippedRanges::default();
        skipped.set(&[1..2, 3..6], 0, None);
        let mut tree = HeightTree::new(0, 20.0);
        skipped.resize_tree(&mut tree, 0, 4);
        assert_matches(&tree, &[20.0, 0.0, 20.0, 0.0]);
        skipped.resize_tree(&mut tree, 0, 8);
        assert_matches(&tree, &[20.0, 0.0, 20.0, 0.0, 0.0, 0.0, 20.0, 20.0]);
        // Shrinking starts the tree over, but what's skipped stays skipped...
        tree.update(2, 50.0);
        skipped.resize_tree(&mut tree, 0, 5);
        assert_matches(&tree, &[20.0, 0.0, 20.0, 0.0, 0.0]);
        // ...and those items still go back to the default height when they stop being skipped.
        skipped.set(&[0..1, 4..5], 0, Some(&mut tree));
        assert_matches(&tree, &[0.0, 20.0, 20.0, 20.0, 0.0]);
    }

    #[test]
    fn editing_heights_in_place_gives_each_one_and_sums_them_back_up() {
        let heights: Vec<f64> = (0..37).map(|i| (i * 7 % 13) as f64 * 10.0).collect();
        let mut tree = HeightTree::new(heights.len(), 20.0);
        for (i, &height) in heights.iter().enumerate() {
            tree.update(i, height);
        }
        tree.edit_heights(|seen, _| assert!(seen.iter().zip(&heights).all(|(a, b)| (a - b).abs() < 1e-6)));
        assert_matches(&tree, &heights);
        // Starting over puts every item at the default height before `edit` changes any.
        tree.reset(5, |seen, measured| {
            assert!(seen.iter().all(|&height| height == 20.0) && !measured.contains(&true));
            seen[1] = 0.0;
            measured[1] = true;
        });
        assert_matches(&tree, &[20.0, 0.0, 20.0, 20.0, 20.0]);
        HeightTree::new(0, 20.0).edit_heights(|seen, measured| assert!(seen.is_empty() && measured.is_empty()));
    }

    #[test]
    fn moving_lots_of_skipped_ranges_rebuilds_the_tree_the_same() {
        // Like items getting added before every skipped range, which moves them all.
        let mut heights = vec![20.0; 64];
        let mut tree = HeightTree::new(64, 20.0);
        for i in (0..64).step_by(5) {
            heights[i] = 30.0 + i as f64;
            tree.update(i, heights[i]);
        }
        let old_ranges: Vec<_> = (0..60).step_by(10).map(|start| start + 1..start + 4).collect();
        let mut skipped = SkippedRanges::default();
        skipped.set(&old_ranges, 0, Some(&mut tree));
        for range in &old_ranges {
            heights[range.clone()].fill(0.0);
        }
        assert_matches(&tree, &heights);
        let new_ranges: Vec<_> = old_ranges.iter().map(|range| range.start + 3..range.end + 3).collect();
        skipped.set(&new_ranges, 0, Some(&mut tree));
        // Items that aren't skipped anymore go back to the default height, like when they change one at a time.
        for range in ranges_minus(&old_ranges, &new_ranges) {
            heights[range].fill(20.0);
        }
        for range in &new_ranges {
            heights[range.clone()].fill(0.0);
        }
        assert_matches(&tree, &heights);
        tree.update_default_height(40.0);
        let unmeasured = |i: usize| !i.is_multiple_of(5) && !new_ranges.iter().any(|range| range.contains(&i));
        for (_, height) in heights.iter_mut().enumerate().filter(|&(i, _)| unmeasured(i)) {
            *height = 40.0;
        }
        assert_matches(&tree, &heights);
        // A small change updates just those items, the same way.
        skipped.set(&new_ranges[..new_ranges.len() - 1], 0, Some(&mut tree));
        heights[new_ranges[new_ranges.len() - 1].clone()].fill(40.0);
        assert_matches(&tree, &heights);
    }

    #[test]
    fn ranges_minus_cuts_out_overlaps() {
        assert_eq!(ranges_minus(&[0..10, 12..14], &[2..4, 6..7, 13..20]), vec![0..2, 4..6, 7..10, 12..13]);
        assert_eq!(ranges_minus(&[0..3, 5..8, 10..12], &[2..6, 11..20]), vec![0..2, 6..8, 10..11]);
        assert!(ranges_minus(&[3..5, 6..7], &[0..10, 11..12]).is_empty());
        assert_eq!(ranges_minus(&[3..5, 6..7], &[]), vec![3..5, 6..7]);
    }

    /// Growing the tree must keep every height measured before the growth.
    #[test]
    fn resize_keeps_measured_heights() {
        for (old_size, new_size) in [(50, 100), (20, 70), (100, 150), (127, 128), (5, 8), (5, 6), (9, 10), (1, 2), (3, 1000)] {
            let mut tree = HeightTree::new(old_size, 80.0);
            let mut heights = vec![80.0; old_size];
            for i in (0..old_size).step_by(3) {
                heights[i] = 20.0 + i as f64;
                assert!(tree.update(i, heights[i]));
            }
            tree.resize(new_size);
            heights.resize(new_size, 80.0);
            assert_matches(&tree, &heights);

            // Measuring after the growth still lands on the right item.
            let i = new_size - 1;
            heights[i] = 200.0;
            tree.update(i, 200.0);
            assert_matches(&tree, &heights);
            assert_eq!(tree.find_position(heights[..i].iter().sum::<f64>() + 1.0).0, i);
        }
    }

    #[test]
    fn resize_shrink_rebuilds_with_the_default() {
        let mut tree = HeightTree::new(10, 30.0);
        tree.update(2, 100.0);
        tree.resize(4);
        assert_matches(&tree, &[30.0; 4]);
    }
}

#[cfg(test)]
mod smooth_scroll_tests {
    use super::{smooth_scroll_step, SMOOTH_SCROLL_TOLERANCE};

    /// Returns the target's top at the start and after each frame of a smooth scroll from `top` to `goal`.
    fn tops(mut top: f64, goal: f64, speed: f64) -> Vec<f64> {
        let mut tops = vec![top];
        while let Some(step) = smooth_scroll_step(top, goal, speed, false, false) {
            assert!(step.abs() <= speed);
            top += step;
            tops.push(top);
            assert!(tops.len() < 1000, "never got from {} to {goal}", tops[0]);
        }
        tops
    }

    #[test]
    fn a_smooth_scroll_lands_right_on_its_goal() {
        // Targets start below their goal (scrolling down the list) or above it (scrolling up).
        for (start, goal, speed) in [
            (1234.5, 10.0, 50.0),
            (60.25, 10.0, 50.0),
            (-987.3, 10.0, 50.0),
            (-3.0, 0.0, 90.0),
            (77.7, 33.3, 13.0),
        ] {
            let tops = tops(start, goal, speed);
            let last = *tops.last().unwrap();
            assert!((last - goal).abs() < 1e-9, "{start} -> {goal} stopped at {last}");
            // It never goes past the goal, so it never has to come back.
            assert!(
                tops.iter().all(|&top| (top - goal) * (start - goal) >= -1e-9),
                "{start} -> {goal} went past it: {tops:?}"
            );
            assert_eq!(tops.len() - 1, ((start - goal).abs() / speed).ceil() as usize);
        }
    }

    #[test]
    fn a_target_already_there_needs_no_scrolling() {
        assert_eq!(smooth_scroll_step(10.0, 10.0, 50.0, false, false), None);
        let close = 10.0 - SMOOTH_SCROLL_TOLERANCE / 2.0;
        assert_eq!(smooth_scroll_step(close, 10.0, 50.0, false, false), None);
        // A top that's only off by float drift (from adding up heights) counts as there too.
        assert_eq!(smooth_scroll_step(9.999999999999986, 10.0, 50.0, false, false), None);
    }

    #[test]
    fn a_target_past_its_goal_comes_back() {
        // E.g., the items scrolled over turned out shorter or taller than estimated.
        assert_eq!(smooth_scroll_step(-20.0, 10.0, 50.0, false, false), Some(30.0));
        assert_eq!(smooth_scroll_step(45.5, 10.0, 50.0, false, false), Some(-35.5));
    }

    #[test]
    fn the_ends_of_the_list_stop_it_short() {
        // At the end, a target near the bottom of the list can't come up any further...
        assert_eq!(smooth_scroll_step(300.0, 10.0, 50.0, false, true), None);
        // ...but the list can still move away from the end.
        assert_eq!(smooth_scroll_step(-300.0, 10.0, 50.0, false, true), Some(50.0));
        // Same at the start, for a target near the top of the list.
        assert_eq!(smooth_scroll_step(4.0, 10.0, 50.0, true, false), None);
        assert_eq!(smooth_scroll_step(300.0, 10.0, 50.0, true, false), Some(-50.0));
    }
}

#[cfg(test)]
mod skipped_ranges_draw_tests {
    use super::*;
    use crate::makepad_draw::cx_draw::CxDraw;
    use std::ops::Range;

    const PANE: DVec2 = dvec2(300.0, 120.0);

    /// A real list of 20px rows, which draws any skipped row it's asked for at zero size,
    /// like [`PortalList::set_skipped_ranges()`] says to.
    struct Rows {
        root: WidgetRef,
        pass: DrawPass,
        draw_list: DrawList2d,
        len: usize,
        skipped: Vec<Range<usize>>,
        undrawn: Option<usize>,
        /// The rows the host drew on the last pass, in order.
        drawn: Vec<usize>,
    }

    impl Rows {
        fn new(cx: &mut Cx, len: usize, skipped: Vec<Range<usize>>) -> Self {
            let root = cx.with_vm(|vm| {
                let value = crate::script_eval!(vm, {
                    use mod.prelude.widgets.*
                    use mod.widgets.*
                    View{
                        width: Fill height: Fill flow: Down
                        list := PortalList{
                            width: Fill height: Fill flow: Down
                            selectable: false
                            Row := View{width: Fill height: 20. show_bg: true}
                            Skipped := View{width: Fill height: 0.}
                        }
                    }
                });
                WidgetRef::script_from_value(vm, value)
            });
            let mut rows = Rows {
                root, pass: DrawPass::new(cx), draw_list: DrawList2d::new(cx),
                len, skipped, undrawn: None, drawn: Vec::new(),
            };
            for _ in 0..3 {
                rows.draw(cx);
            }
            rows
        }

        fn draw(&mut self, cx: &mut Cx) {
            self.pass.set_size(cx, PANE);
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(cx, &event);
            let mut cx2d = Cx2d::new(&mut draw);
            cx2d.begin_pass(&self.pass, None);
            self.draw_list.begin_always(&mut cx2d);
            cx2d.begin_root_turtle(PANE, Layout::flow_down());
            let mut scope = Scope::empty();
            self.drawn.clear();
            while let Some(step) = self.root.draw_walk(&mut cx2d, &mut scope, Walk::fill()).step() {
                if let Some(mut list) = step.borrow_mut::<PortalList>() {
                    list.set_item_range(&mut cx2d, 0, self.len);
                    list.set_skipped_ranges(&self.skipped);
                    while let Some(id) = list.next_visible_item(&mut cx2d) {
                        if id >= self.len || self.undrawn == Some(id) {
                            continue;
                        }
                        let template = if self.skipped.iter().any(|range| range.contains(&id)) { id!(Skipped) } else { id!(Row) };
                        list.item(&mut cx2d, id, template).draw_all(&mut cx2d, &mut Scope::empty());
                        self.drawn.push(id);
                    }
                }
            }
            cx2d.end_pass_sized_turtle();
            self.draw_list.end(&mut cx2d);
            cx2d.end_pass(&self.pass);
        }

        fn list(&self, cx: &Cx) -> PortalListRef {
            self.root.portal_list(cx, ids!(list))
        }

        /// Returns the list's first item and scroll offset.
        fn place(&self, cx: &Cx) -> (usize, f64) {
            let list = self.list(cx);
            let list = list.borrow().unwrap();
            (list.first_id(), list.first_scroll())
        }

        fn show_filler_rows(&self, cx: &Cx) {
            self.list(cx).borrow_mut().unwrap().filler_rows = true;
        }

        /// Returns whether the last draw put down any filler rows.
        fn drew_filler(&self, cx: &Cx) -> bool {
            self.list(cx).borrow().unwrap().filler.draw_super.draw_vars.area.is_valid(cx)
        }
    }

    /// Asking to keep a row that's already showing holds the list still, even past skipped items,
    /// and so does asking for a skipped item whose range starts right after a row that's showing.
    #[test]
    fn keeping_a_row_on_screen_past_skipped_items_holds_the_list_still() {
        crate::on_test_cx(|| {
            let mut cx = crate::checkout_test_cx();
            let mut rows = Rows::new(&mut cx, 40, vec![3..20]);
            assert_eq!(rows.drawn, [0, 1, 2, 20, 21, 22, 23]);
            let before = rows.place(&cx);
            for index in [21, 10] {
                rows.list(&cx).keep_index_visible(&mut cx, index);
                rows.draw(&mut cx);
                rows.draw(&mut cx);
                assert_eq!(rows.place(&cx), before, "keeping row {index} moved the list");
            }
        });
    }

    /// A row brought back on screen gets its lead in drawn rows, skipping over skipped items.
    #[test]
    fn keeping_a_row_off_screen_counts_drawn_rows_past_skipped_items() {
        crate::on_test_cx(|| {
            let mut cx = crate::checkout_test_cx();
            // Over the top: the row above row 20 is row 2, since 3..20 are skipped.
            let mut rows = Rows::new(&mut cx, 60, vec![3..20]);
            rows.list(&cx).set_first_id_and_scroll(40, 0.0);
            rows.draw(&mut cx);
            rows.draw(&mut cx);
            rows.list(&cx).keep_index_visible(&mut cx, 20);
            rows.draw(&mut cx);
            rows.draw(&mut cx);
            assert_eq!(rows.place(&cx).0, 2);
            // Over the bottom: row 50 lands near the bottom, same as it would without anything skipped.
            let mut rows = Rows::new(&mut cx, 80, vec![30..50]);
            rows.list(&cx).keep_index_visible(&mut cx, 50);
            rows.draw(&mut cx);
            rows.draw(&mut cx);
            assert_eq!(rows.list(&cx).drawn_slot(50), Some(DrawnSlot { start: 100.0, size: 20.0 }));
        });
    }

    /// A short list whose last item is skipped (so drawn at zero size) still gets its filler rows,
    /// including on the draw where a group at its end collapses under its first item.
    #[test]
    fn filler_rows_show_under_a_skipped_last_row() {
        crate::on_test_cx(|| {
            let mut cx = crate::checkout_test_cx();
            let mut rows = Rows::new(&mut cx, 4, vec![]);
            rows.show_filler_rows(&cx);
            rows.draw(&mut cx);
            assert!(rows.drew_filler(&cx), "no filler without anything skipped");

            let mut rows = Rows::new(&mut cx, 10, vec![4..10]);
            rows.show_filler_rows(&cx);
            rows.draw(&mut cx);
            assert!(rows.drew_filler(&cx), "no filler under a skipped last row");

            let mut rows = Rows::new(&mut cx, 10, vec![]);
            rows.show_filler_rows(&cx);
            rows.list(&cx).set_first_id_and_scroll(5, 0.0);
            for _ in 0..3 {
                rows.draw(&mut cx);
            }
            rows.skipped = vec![4..10];
            rows.draw(&mut cx);
            assert!(rows.drew_filler(&cx), "no filler on the draw where the group collapsed");
        });
    }

    /// Each drawn row's slot is where the draw put it, and passing its start back to
    /// `set_first_id_and_scroll()` keeps the row right there.
    #[test]
    fn drawn_slots_are_where_rows_got_drawn() {
        crate::on_test_cx(|| {
            let mut cx = crate::checkout_test_cx();
            let mut rows = Rows::new(&mut cx, 40, vec![3..20]);
            let list = rows.list(&cx);
            assert_eq!(list.drawn_slot(2), Some(DrawnSlot { start: 40.0, size: 20.0 }));
            assert_eq!(list.drawn_slot(10), None, "a skipped item in the middle doesn't get drawn");
            assert_eq!(list.drawn_slot(20), Some(DrawnSlot { start: 60.0, size: 20.0 }));
            assert_eq!(list.drawn_slot(30), None, "nothing below the viewport gets drawn");

            list.set_first_id_and_scroll(21, -5.0);
            rows.draw(&mut cx);
            let slot = list.drawn_slot(22).unwrap();
            assert_eq!(slot, DrawnSlot { start: 15.0, size: 20.0 });
            list.set_first_id_and_scroll(22, slot.start);
            rows.draw(&mut cx);
            assert_eq!(list.drawn_slot(22), Some(slot));
            assert_eq!(list.drawn_slot(21), Some(DrawnSlot { start: -5.0, size: 20.0 }));

            // A skipped item the list still asks for (here, the last one) takes up no room.
            let rows = Rows::new(&mut cx, 10, vec![4..10]);
            assert_eq!(rows.list(&cx).drawn_slot(9), Some(DrawnSlot { start: 80.0, size: 0.0 }));

            let mut rows = Rows::new(&mut cx, 2, vec![]);
            let list = rows.list(&cx);
            assert_eq!(list.drawn_slot(0), Some(DrawnSlot { start: 0.0, size: 20.0 }));
            assert_eq!(list.drawn_slot(1), Some(DrawnSlot { start: 20.0, size: 20.0 }));
            assert_eq!(list.drawn_slot(2), None, "the probe past the end drew nothing");
            rows.len = 3;
            list.borrow_mut().unwrap().set_item_range(&mut cx, 0, rows.len);
            assert_eq!(list.drawn_slot(2), None, "an appended row has no slot until drawn");
            rows.draw(&mut cx);
            assert_eq!(list.drawn_slot(2), Some(DrawnSlot { start: 40.0, size: 20.0 }));

            rows.undrawn = Some(2);
            list.set_first_id_and_scroll(2, 0.0);
            rows.draw(&mut cx);
            assert_eq!(list.drawn_slot(2), None, "the host skipped the anchor");
            assert_eq!(list.drawn_slot(0), Some(DrawnSlot { start: 0.0, size: 20.0 }));
            assert_eq!(list.drawn_slot(1), Some(DrawnSlot { start: 20.0, size: 20.0 }));
            assert!(!list.is_at_end(), "the last row drew nothing");

            let rows = Rows::new(&mut cx, 0, vec![]);
            let list = rows.list(&cx);
            assert_eq!(list.drawn_slot(0), None);
            assert!(!list.is_at_end());
            assert!(!list.is_filling_viewport());
        });
    }
}

#[cfg(test)]
mod tail_scroll_action_tests {
    use super::*;
    use crate::makepad_draw::cx_draw::CxDraw;
    use crate::makepad_platform::studio::{RemoteMouseDown, RemoteMouseUp, StudioToApp};

    const PANE: DVec2 = dvec2(300.0, 120.0);

    struct TailRows {
        root: WidgetRef,
        pass: DrawPass,
        draw_list: DrawList2d,
        heights: Vec<f64>,
        pane_h: f64,
    }

    impl TailRows {
        fn new(cx: &mut Cx, heights: Vec<f64>, auto_tail: bool, emit_scroll_actions: bool, keep_end_on_resize: bool) -> Self {
            let root = cx.with_vm(|vm| {
                let value = crate::script_eval!(vm, {
                    use mod.prelude.widgets.*
                    use mod.widgets.*
                    View{
                        width: Fill height: Fill flow: Down
                        list := PortalList{
                            width: Fill height: Fill flow: Down
                            selectable: false
                            auto_tail: #(auto_tail)
                            emit_scroll_actions: #(emit_scroll_actions)
                            keep_end_on_resize: #(keep_end_on_resize)
                            Row := View{width: Fill height: 40. show_bg: true}
                        }
                    }
                });
                WidgetRef::script_from_value(vm, value)
            });
            Self { root, pass: DrawPass::new(cx), draw_list: DrawList2d::new(cx), heights, pane_h: PANE.y }
        }

        fn draw(&mut self, cx: &mut Cx) -> ActionsBuf {
            let pane = dvec2(PANE.x, self.pane_h);
            self.pass.set_size(cx, pane);
            cx.capture_actions(|cx| {
                let event = DrawEvent::default();
                let mut draw = CxDraw::new(cx, &event);
                let mut cx2d = Cx2d::new(&mut draw);
                cx2d.begin_pass(&self.pass, None);
                self.draw_list.begin_always(&mut cx2d);
                cx2d.begin_root_turtle(pane, Layout::flow_down());
                let mut scope = Scope::empty();
                while let Some(step) = self.root.draw_walk(&mut cx2d, &mut scope, Walk::fill()).step() {
                    let Some(mut list) = step.borrow_mut::<PortalList>() else { continue };
                    list.set_item_range(&mut cx2d, 0, self.heights.len());
                    while let Some(id) = list.next_visible_item(&mut cx2d) {
                        if let Some(&height) = self.heights.get(id) {
                            let item = list.item(&mut cx2d, id, id!(Row));
                            let walk = Walk::new(Size::fill(), Size::Fixed(height));
                            while item.draw_walk(&mut cx2d, &mut scope, walk).is_step() {}
                        }
                    }
                }
                cx2d.end_pass_sized_turtle();
                self.draw_list.end(&mut cx2d);
                cx2d.end_pass(&self.pass);
            })
        }

        fn wheel(&self, cx: &mut Cx, dy: f64) {
            let event = Event::Scroll(ScrollEvent {
                window_id: WindowId(1, 1),
                scroll: dvec2(0.0, dy),
                abs: PANE * 0.5,
                modifiers: KeyModifiers::default(),
                handled_x: Default::default(),
                handled_y: Default::default(),
                is_mouse: true,
                time: 0.1,
                phase: ScrollPhase::None,
            });
            self.root.handle_event(cx, &event, &mut Scope::empty());
        }

        fn click(&self, cx: &mut Cx, abs: DVec2, time: f64) {
            let window_id = WindowId(1, 1);
            let button = MouseButton::PRIMARY;
            cx.dispatch_studio_msg(StudioToApp::MouseDown(RemoteMouseDown {
                x: abs.x, y: abs.y, time, button_raw_bits: button.bits(), ..Default::default()
            }), window_id, DVec2::default());
            self.root.handle_event(cx, &Event::MouseDown(MouseDownEvent {
                abs, button, window_id, time, modifiers: Default::default(), handled: Default::default(),
            }), &mut Scope::empty());
            let time = time + 0.05;
            self.root.handle_event(cx, &Event::MouseUp(MouseUpEvent {
                abs, button, window_id, time, modifiers: Default::default(),
            }), &mut Scope::empty());
            cx.dispatch_studio_msg(StudioToApp::MouseUp(RemoteMouseUp {
                x: abs.x, y: abs.y, time, button_raw_bits: button.bits(), ..Default::default()
            }), window_id, DVec2::default());
        }

        fn touch(&self, cx: &mut Cx, uid: u64, state: TouchState, abs: DVec2, time: f64) {
            let event = super::tests::finger_of(uid, state, abs, time);
            self.root.handle_event(cx, &event, &mut Scope::empty());
            if let Event::TouchUpdate(e) = event {
                cx.fingers.process_touch_update_end(&e.touches);
            }
        }
    }

    #[test]
    fn same_frame_click_keeps_tail_follow_until_drag_moves_off_end() {
        crate::on_test_cx(|| {
            let mut cx = crate::checkout_test_cx();
            let settled_tail = |cx: &mut Cx| {
                let mut rows = TailRows::new(cx, vec![40.0; 10], true, true, false);
                for _ in 0..3 {
                    rows.draw(cx);
                }
                let list = rows.root.portal_list(cx, ids!(list));
                assert!(list.is_at_end() && list.borrow().unwrap().tail_range);
                (rows, list)
            };
            let (mut rows, list) = settled_tail(&mut cx);
            let at = PANE * 0.5;
            // Mouse release and touch lift can each expand the row before any draw.
            let check_growth = |rows: &mut TailRows, cx: &mut Cx, height| {
                rows.heights[9] = height;
                let jump = rows.draw(cx);
                assert!(!list.scrolled(&jump) && !list.reached_end(&jump), "jump after press at {height}");
                let settled = rows.draw(cx);
                assert!(list.scrolled(&settled) && list.is_at_end() && !list.reached_end(&settled));
                let idle = rows.draw(cx);
                assert!(!list.scrolled(&idle) && !list.reached_end(&idle) && list.is_at_end());
            };
            rows.click(&mut cx, at, 1.0);
            check_growth(&mut rows, &mut cx, 70.0);
            rows.touch(&mut cx, 1, TouchState::Start, at, 2.0);
            rows.touch(&mut cx, 1, TouchState::Stop, at, 2.05);
            check_growth(&mut rows, &mut cx, 100.0);

            let moved = at + dvec2(0.0, 24.0);
            rows.touch(&mut cx, 2, TouchState::Start, at, 3.0);
            rows.touch(&mut cx, 2, TouchState::Move, moved, 3.05);
            rows.touch(&mut cx, 2, TouchState::Stop, moved, 3.5);
            assert!(!list.borrow().unwrap().tail_range);
            assert!(matches!(list.borrow().unwrap().scroll_state, ScrollState::Stopped));
            let away = rows.draw(&mut cx);
            assert!(list.scrolled(&away) && !list.is_at_end());
            rows.heights[9] = 130.0;
            rows.draw(&mut cx);
            assert!(!list.is_at_end(), "growth after a drag moved the reader back to the end");

            let (mut rows, list) = settled_tail(&mut cx);
            let next_frame = cx.new_next_frame();
            list.borrow_mut().unwrap().select_scroll_state = Some(SelectScrollState {
                next_frame, last_abs: dvec2(150.0, 5.0),
            });
            let event = Event::NextFrame(NextFrameEvent {
                frame: 1, time: 4.0, set: std::collections::HashSet::from([next_frame]),
            });
            rows.root.handle_event(&mut cx, &event, &mut Scope::empty());
            list.borrow_mut().unwrap().select_scroll_state = None;
            assert!(!list.borrow().unwrap().tail_range, "selection scrolled away");
            let away = rows.draw(&mut cx);
            assert!(list.scrolled(&away) && !list.is_at_end());

            let (mut rows, list) = settled_tail(&mut cx);
            list.set_tail_range(false);
            rows.click(&mut cx, at, 5.0);
            rows.heights[9] = 70.0;
            let detached = rows.draw(&mut cx);
            assert!(list.scrolled(&detached) && !list.is_at_end() && !list.borrow().unwrap().tail_range);
            list.set_tail_range(true);
            rows.draw(&mut cx);
            rows.draw(&mut cx);
            list.borrow_mut().unwrap().scroll_state = ScrollState::Tailing {
                next_frame: cx.new_next_frame(), velocity: 10.0,
            };
            rows.touch(&mut cx, 3, TouchState::Start, at, 6.0);
            assert!(!list.borrow().unwrap().tail_range && list.borrow().unwrap().detect_tail_in_draw);
            rows.touch(&mut cx, 3, TouchState::Stop, at, 6.05);
        });
    }

    #[test]
    fn tail_row_growth_notifies_settled_at_end_without_spurious_reached_end() {
        crate::on_test_cx(|| {
            let mut cx = crate::checkout_test_cx();
            let mut rows = TailRows::new(&mut cx, vec![40.0; 10], true, true, false);
            let list = rows.root.portal_list(&cx, ids!(list));
            rows.draw(&mut cx);
            rows.draw(&mut cx);
            let idle = rows.draw(&mut cx);
            assert_eq!((list.first_id(), list.scroll_position()), (7, 0.0));
            assert!(list.is_at_end() && !list.scrolled(&idle) && !list.reached_end(&idle));

            // A small change within a row and a change larger than the viewport.
            for height in [70.0, 200.0] {
                rows.heights[9] = height;
                let jump = rows.draw(&mut cx);
                assert!(!list.scrolled(&jump) && !list.reached_end(&jump), "tail jump at {height}");
                let settled = rows.draw(&mut cx);
                assert!(list.scrolled(&settled) && list.is_at_end(), "settled tail at {height}");
                assert!(!list.reached_end(&settled), "tail stayed in view at {height}");
                let idle = rows.draw(&mut cx);
                assert!(list.is_at_end() && !list.scrolled(&idle) && !list.reached_end(&idle));
            }

            rows.heights.push(200.0);
            let jump = rows.draw(&mut cx);
            assert!(!list.scrolled(&jump) && !list.reached_end(&jump), "append jump");
            let settled = rows.draw(&mut cx);
            assert!(list.scrolled(&settled) && list.is_at_end() && !list.reached_end(&settled));

            rows.wheel(&mut cx, -60.0);
            let away = rows.draw(&mut cx);
            assert!(list.scrolled(&away) && !list.is_at_end() && !list.reached_end(&away));
            rows.wheel(&mut cx, -300.0);
            let offscreen = rows.draw(&mut cx);
            assert!(!list.is_at_end() && !list.reached_end(&offscreen));
            rows.wheel(&mut cx, 500.0);
            let back = rows.draw(&mut cx);
            assert!(list.scrolled(&back) && list.is_at_end() && list.reached_end(&back));
            let idle = rows.draw(&mut cx);
            assert!(!list.scrolled(&idle) && !list.reached_end(&idle));

            // Growing the penultimate row pushes a short footer out of view. The
            // footer re-enters on the second jump, one frame before the settled Scroll.
            let mut rows = TailRows::new(&mut cx, vec![40.0, 40.0, 40.0, 40.0, 40.0, 20.0], true, true, false);
            let list = rows.root.portal_list(&cx, ids!(list));
            for _ in 0..3 {
                rows.draw(&mut cx);
            }
            assert!(list.is_at_end());
            rows.heights[4] = 90.0;
            let reply_jump = rows.draw(&mut cx);
            assert!(!list.scrolled(&reply_jump) && !list.reached_end(&reply_jump));
            let footer_jump = rows.draw(&mut cx);
            assert!(!list.scrolled(&footer_jump) && list.reached_end(&footer_jump));
            let settled = rows.draw(&mut cx);
            assert!(list.scrolled(&settled) && list.is_at_end() && !list.reached_end(&settled));
            let idle = rows.draw(&mut cx);
            assert!(!list.scrolled(&idle) && !list.reached_end(&idle) && list.is_at_end());
        });
    }

    #[test]
    fn keep_end_on_resize_stays_at_end_on_shrink_and_resets_on_scroll_to_end() {
        crate::on_test_cx(|| {
            let mut cx = crate::checkout_test_cx();
            let mut rows = TailRows::new(&mut cx, vec![40.0; 10], true, true, true);
            let list = rows.root.portal_list(&cx, ids!(list));
            for _ in 0..3 {
                rows.draw(&mut cx);
            }
            assert_eq!(list.first_id(), 7);
            assert!(list.is_at_end());

            let assert_tail = |id, pane_h: f64| {
                let slot = list.drawn_slot(id).expect("the tail row should be drawn");
                let bottom = slot.start + slot.size;
                assert!((bottom - pane_h).abs() < 0.01, "row {id} ends at {bottom}, expected {pane_h}");
                assert!(list.is_at_end(), "row {id} should be at the end on this draw");
            };
            rows.pane_h = 85.6;
            let actions = rows.draw(&mut cx);
            assert_tail(9, rows.pane_h);
            assert!(list.scrolled(&actions), "shrinking the viewport moved the anchor");
            let idle = rows.draw(&mut cx);
            assert!(!list.scrolled(&idle), "the settled anchor should stay quiet");

            rows.pane_h = 200.0;
            rows.heights[9] = 150.0;
            list.scroll_to_end(&mut cx);
            rows.draw(&mut cx);
            assert_tail(9, rows.pane_h);

            rows.pane_h = 85.6;
            rows.draw(&mut cx);
            assert_tail(9, rows.pane_h);
            rows.pane_h = 200.0;
            rows.heights.push(150.0);
            rows.draw(&mut cx);
            assert_tail(10, rows.pane_h);
        });
    }

    #[test]
    fn at_end_transition_without_pos_change_still_notifies_scroll() {
        crate::on_test_cx(|| {
            let mut cx = crate::checkout_test_cx();
            let mut rows = TailRows::new(&mut cx, vec![40.0; 10], true, true, false);
            let list = rows.root.portal_list(&cx, ids!(list));
            for _ in 0..3 {
                rows.draw(&mut cx);
            }
            assert_eq!((list.first_id(), list.scroll_position()), (7, 0.0));
            assert!(list.is_at_end());
            rows.heights[9] = 70.0;
            let jump = rows.draw(&mut cx);
            assert!(!list.scrolled(&jump));
            rows.wheel(&mut cx, -30.0);
            let interrupted = rows.draw(&mut cx);
            assert_eq!((list.first_id(), list.scroll_position()), (7, 0.0));
            assert!(list.scrolled(&interrupted) && !list.is_at_end());

            let mut rows = TailRows::new(&mut cx, vec![35.0; 4], false, true, false);
            let list = rows.root.portal_list(&cx, ids!(list));
            rows.draw(&mut cx);
            rows.draw(&mut cx);
            assert_eq!((list.first_id(), list.scroll_position()), (0, 0.0));
            assert!(!list.is_at_end());
            for (height, at_end) in [(15.0, true), (35.0, false)] {
                rows.heights[3] = height;
                let actions = rows.draw(&mut cx);
                assert_eq!((list.first_id(), list.scroll_position()), (0, 0.0));
                assert_eq!(list.is_at_end(), at_end);
                assert!(list.scrolled(&actions) && !list.reached_end(&actions));
            }

            let mut rows = TailRows::new(&mut cx, vec![40.0; 10], true, false, false);
            let list = rows.root.portal_list(&cx, ids!(list));
            for _ in 0..2 {
                assert!(!list.scrolled(&rows.draw(&mut cx)));
            }
            rows.heights[9] = 70.0;
            for _ in 0..2 {
                assert!(!list.scrolled(&rows.draw(&mut cx)));
            }
            assert!(list.is_at_end());
            rows.wheel(&mut cx, -60.0);
            assert!(!list.scrolled(&rows.draw(&mut cx)) && !list.is_at_end());
        });
    }
}

#[cfg(test)]
mod bar_drag_tests {
    use super::*;
    use crate::makepad_draw::cx_draw::CxDraw;

    const PANE: DVec2 = dvec2(360.0, 590.0);

    /// A chat-like list: rows of mixed real heights, drawn at Fixed height over a 40px template.
    struct Chat {
        root: WidgetRef,
        pass: DrawPass,
        draw_list: DrawList2d,
        heights: Vec<f64>,
    }

    impl Chat {
        fn new(cx: &mut Cx, heights: Vec<f64>) -> Self {
            let root = cx.with_vm(|vm| {
                let value = crate::script_eval!(vm, {
                    use mod.prelude.widgets.*
                    use mod.widgets.*
                    View{
                        width: Fill height: Fill flow: Down
                        list := PortalList{
                            width: Fill height: Fill flow: Down
                            selectable: false
                            auto_tail: true
                            keep_end_on_resize: true
                            keep_nearby_items: true
                            reuse_items: true
                            drag_scrolling: true
                            bounce_at_start: true
                            bounce_at_end: true
                            Row := View{width: Fill height: 40. show_bg: true}
                        }
                    }
                });
                WidgetRef::script_from_value(vm, value)
            });
            Self { root, pass: DrawPass::new(cx), draw_list: DrawList2d::new(cx), heights }
        }

        fn draw(&mut self, cx: &mut Cx) {
            self.pass.set_size(cx, PANE);
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(cx, &event);
            let mut cx2d = Cx2d::new(&mut draw);
            cx2d.begin_pass(&self.pass, None);
            self.draw_list.begin_always(&mut cx2d);
            cx2d.begin_root_turtle(PANE, Layout::flow_down());
            let mut scope = Scope::empty();
            while let Some(step) = self.root.draw_walk(&mut cx2d, &mut scope, Walk::fill()).step() {
                let Some(mut list) = step.borrow_mut::<PortalList>() else { continue };
                list.set_item_range(&mut cx2d, 0, self.heights.len());
                while let Some(id) = list.next_visible_item(&mut cx2d) {
                    if let Some(&height) = self.heights.get(id) {
                        let item = list.item(&mut cx2d, id, id!(Row));
                        let walk = Walk::new(Size::fill(), Size::Fixed(height));
                        while item.draw_walk(&mut cx2d, &mut scope, walk).is_step() {}
                    }
                }
            }
            cx2d.end_pass_sized_turtle();
            self.draw_list.end(&mut cx2d);
            cx2d.end_pass(&self.pass);
        }

        fn touch(&self, cx: &mut Cx, state: TouchState, abs: DVec2, time: f64) {
            let event = super::tests::finger_of(7, state, abs, time);
            self.root.handle_event(cx, &event, &mut Scope::empty());
            if let Event::TouchUpdate(e) = event {
                cx.fingers.process_touch_update_end(&e.touches);
            }
        }
    }

    fn chat_heights(n: usize) -> Vec<f64> {
        // Mixed bubble heights, 60..460px, from a fixed LCG so runs repeat.
        let mut s: u64 = 12345;
        (0..n).map(|_| {
            s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            60.0 + ((s >> 33) % 400) as f64
        }).collect()
    }

    /// The middle of the bar's handle, where a finger grabs it.
    fn handle_center(cx: &Cx, list: &PortalListRef) -> DVec2 {
        let list = list.borrow().unwrap();
        let bar = list.scroll_bar.area().rect(cx);
        let (norm_scroll, norm_handle) = list.scroll_bar.get_normalized_scroll_pos();
        dvec2(bar.pos.x + bar.size.x * 0.5, bar.pos.y + (norm_scroll + norm_handle * 0.5) * bar.size.y)
    }

    /// Drags the handle by `dy` in 10px moves, a frame drawn after each, and returns where
    /// the list's top was (first row, offset into it) after each move.
    fn drag_handle(cx: &mut Cx, chat: &mut Chat, list: &PortalListRef, dy: f64, time: &mut f64) -> Vec<(usize, f64)> {
        let start = handle_center(cx, list);
        chat.touch(cx, TouchState::Start, start, *time);
        let mut tops = Vec::new();
        let steps = (dy.abs() / 10.0).ceil() as usize;
        for step in 1..=steps {
            *time += 1.0 / 60.0;
            chat.touch(cx, TouchState::Move, start + dvec2(0.0, dy * step as f64 / steps as f64), *time);
            chat.draw(cx);
            let l = list.borrow().unwrap();
            tops.push((l.first_id, -l.first_scroll));
        }
        *time += 0.05;
        chat.touch(cx, TouchState::Stop, start + dvec2(0.0, dy), *time);
        chat.draw(cx);
        tops
    }

    /// A finger on the bar's handle drags the list all the way, either way, in rows of mixed
    /// heights that get measured as they come into view. The press also lands on the row
    /// under the bar; that row scrolling away used to cancel the bar's drag after a few rows.
    #[test]
    fn a_bar_drag_goes_all_the_way_both_ways() {
        crate::on_test_cx(|| {
            let mut cx = crate::checkout_test_cx();
            let mut chat = Chat::new(&mut cx, chat_heights(81));
            for _ in 0..4 {
                chat.draw(&mut cx);
            }
            let list = chat.root.portal_list(&cx, ids!(list));
            assert!(list.is_at_end());
            let mut time = 1.0;

            let up = drag_handle(&mut cx, &mut chat, &list, -PANE.y, &mut time);
            assert!(up.windows(2).all(|w| w[1] <= w[0]), "the drag up went back down: {up:?}");
            assert_eq!(list.borrow().unwrap().first_id, 0, "the drag up stopped short: {up:?}");

            let down = drag_handle(&mut cx, &mut chat, &list, PANE.y, &mut time);
            assert!(down.windows(2).all(|w| w[1] >= w[0]), "the drag down went back up: {down:?}");
            assert!(list.is_at_end(), "the drag down stopped short: {down:?}");
        });
    }
}
