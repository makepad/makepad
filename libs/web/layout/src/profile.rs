#![forbid(unsafe_code)]

//! Per-formatting-context layout timing, on only inside `compute_layout_profiled(.., Some(..))`.
//!
//! The pass being profiled is thread-local state rather than a field of the layout context:
//! every box funnels through `bfc::layout_box_in_bfc`, which reads one thread-local flag and,
//! when it is clear, does nothing else. No clock is read and nothing is written unless a
//! profiled pass is running on this thread.
//!
//! While it runs, each box pushes a frame (its context kind and start time). On exit the box's
//! own time (its total minus its children's totals) goes to its context's bucket, so the five
//! buckets add up to the time spent in box layout without counting any of it twice. A box that
//! a flex or grid container lays out more than once is timed and counted each time.
use crate::LayoutNodeId;
use std::cell::{Cell, RefCell};
use std::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayoutContextKind { Block, Flex, Grid, Inline, Table, Replaced }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlowLayoutElement {
    pub layout_id: LayoutNodeId,
    pub kind: LayoutContextKind,
    pub total_us: u32,
    pub self_us: u32,
}

#[derive(Clone, Debug, Default)]
pub struct LayoutProfile {
    pub box_tree_us: u32,
    pub flatten_us: u32,
    pub bfc_us: u32,
    pub flex_us: u32,
    pub grid_us: u32,
    pub ifc_us: u32,
    pub table_us: u32,
    pub bfc_boxes: u32,
    pub flex_boxes: u32,
    pub grid_boxes: u32,
    pub ifc_boxes: u32,
    pub table_boxes: u32,
    /// Fixed-cap top-16 slowest elements sorted descending by `total_us`.
    pub slowest: Vec<SlowLayoutElement>,
}

/// The most elements `LayoutProfile::slowest` keeps.
pub const MAX_SLOWEST: usize = 16;

struct Frame {
    kind: LayoutContextKind,
    id: Option<LayoutNodeId>,
    start: Instant,
    /// The totals of the boxes laid out inside this one so far.
    child_us: u32,
}

#[derive(Default)]
struct Pass {
    profile: LayoutProfile,
    stack: Vec<Frame>,
}

thread_local! {
    static ACTIVE: Cell<bool> = const { Cell::new(false) };
    static PASS: RefCell<Pass> = RefCell::new(Pass::default());
}

pub(crate) fn micros(start: Instant) -> u32 {
    start.elapsed().as_micros().min(u32::MAX as u128) as u32
}

/// True while a profiled layout pass runs on this thread.
#[inline]
pub(crate) fn active() -> bool {
    ACTIVE.with(Cell::get)
}

/// A profiled pass on this thread, from `begin` until it is finished or dropped (a panic in
/// layout included, so the flag never stays set).
pub(crate) struct ProfiledPass {
    outer: Option<Pass>,
}

impl ProfiledPass {
    pub(crate) fn begin() -> Self {
        // A profiled pass inside another (not something layout does today) keeps the outer one.
        let outer = ACTIVE.with(|a| a.replace(true)).then(|| PASS.with(|p| std::mem::take(&mut *p.borrow_mut())));
        PASS.with(|p| {
            let mut pass = p.borrow_mut();
            pass.profile = LayoutProfile { slowest: Vec::with_capacity(MAX_SLOWEST), ..LayoutProfile::default() };
            pass.stack.clear();
        });
        Self { outer }
    }

    pub(crate) fn finish(self) -> LayoutProfile {
        PASS.with(|p| std::mem::take(&mut p.borrow_mut().profile))
    }
}

impl Drop for ProfiledPass {
    fn drop(&mut self) {
        match self.outer.take() {
            Some(outer) => PASS.with(|p| *p.borrow_mut() = outer),
            None => ACTIVE.with(|a| a.set(false)),
        }
    }
}

/// Starts timing one box. Called only while `active()`.
pub(crate) fn enter(kind: LayoutContextKind, id: Option<LayoutNodeId>) {
    PASS.with(|p| p.borrow_mut().stack.push(Frame { kind, id, start: Instant::now(), child_us: 0 }));
}

/// Ends the box `enter` started: O(1) plus an O(16) insertion into `slowest`.
pub(crate) fn exit() {
    PASS.with(|p| {
        let mut pass = p.borrow_mut();
        let Some(frame) = pass.stack.pop() else { return };
        let total_us = micros(frame.start);
        let self_us = total_us.saturating_sub(frame.child_us);
        if let Some(parent) = pass.stack.last_mut() {
            parent.child_us = parent.child_us.saturating_add(total_us);
        }
        let profile = &mut pass.profile;
        let (time, boxes) = match frame.kind {
            LayoutContextKind::Block => (&mut profile.bfc_us, Some(&mut profile.bfc_boxes)),
            LayoutContextKind::Flex => (&mut profile.flex_us, Some(&mut profile.flex_boxes)),
            LayoutContextKind::Grid => (&mut profile.grid_us, Some(&mut profile.grid_boxes)),
            LayoutContextKind::Inline => (&mut profile.ifc_us, Some(&mut profile.ifc_boxes)),
            LayoutContextKind::Table => (&mut profile.table_us, Some(&mut profile.table_boxes)),
            // A replaced box is sized by the block rules of its container; it is no box of a context.
            LayoutContextKind::Replaced => (&mut profile.bfc_us, None),
        };
        *time = time.saturating_add(self_us);
        if let Some(boxes) = boxes {
            *boxes += 1;
        }
        if let Some(layout_id) = frame.id {
            note_slow(&mut profile.slowest, SlowLayoutElement { layout_id, kind: frame.kind, total_us, self_us });
        }
    });
}

/// Keeps `slowest` the `MAX_SLOWEST` slowest elements, descending by `total_us`, each element
/// once (its slowest layout of the pass). Never grows past its capacity.
fn note_slow(slowest: &mut Vec<SlowLayoutElement>, el: SlowLayoutElement) {
    if let Some(at) = slowest.iter().position(|s| s.layout_id == el.layout_id) {
        if slowest[at].total_us >= el.total_us {
            return;
        }
        slowest.remove(at);
    } else if slowest.len() == MAX_SLOWEST {
        if slowest[MAX_SLOWEST - 1].total_us >= el.total_us {
            return;
        }
        slowest.pop();
    }
    let at = slowest.partition_point(|s| s.total_us >= el.total_us);
    slowest.insert(at, el);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{compute_layout, compute_layout_profiled, LayoutInputNode};
    use makepad_web_css::{ComputedStyle, Display, LengthOrAuto};
    use makepad_web_types::{FixedTextMeasurer, Size};

    #[test]
    fn layout_profile_counts_bfc_flex_grid_ifc_table_and_slowest() {
        let el = |id: u32, display: Display, children: Vec<LayoutInputNode>| {
            let mut style = ComputedStyle::default();
            style.box_style.display = display;
            LayoutInputNode::element(id, "div", style, children)
        };
        let para = |id: u32| el(id, Display::Block, vec![LayoutInputNode::text(id + 100, "one two three four five six seven")]);
        let mut image_style = ComputedStyle::default();
        image_style.box_style.width = LengthOrAuto::px(40.0);
        image_style.box_style.height = LengthOrAuto::px(30.0);
        let image = LayoutInputNode::element(9, "img", image_style, Vec::new());
        let flex = el(2, Display::Flex, vec![para(3), para(4)]);
        let grid = el(5, Display::Grid, vec![para(6), para(7)]);
        let row = el(11, Display::TableRow, vec![el(12, Display::TableCell, vec![para(13)]), el(14, Display::TableCell, vec![para(15)])]);
        let table = el(10, Display::Table, vec![row]);
        let mut blocks: Vec<LayoutInputNode> = (20..44).map(para).collect();
        blocks.extend([flex, grid, table, image]);
        let root = el(1, Display::Block, blocks);
        let viewport = Size::new(320.0, 240.0);

        let plain = compute_layout(&root, viewport, &mut FixedTextMeasurer);
        assert!(!active(), "an unprofiled layout never arms the profiler");
        let mut profile = LayoutProfile { bfc_boxes: 999, ..LayoutProfile::default() };
        let profiled = compute_layout_profiled(&root, viewport, &mut FixedTextMeasurer, Some(&mut profile));
        assert!(!active(), "the profiler is disarmed when the pass ends");
        assert_eq!(profiled, plain, "profiling does not change the layout");
        assert_eq!(compute_layout_profiled(&root, viewport, &mut FixedTextMeasurer, None), plain);

        let boxes = [profile.bfc_boxes, profile.flex_boxes, profile.grid_boxes, profile.ifc_boxes, profile.table_boxes];
        assert!(boxes.iter().all(|&n| n > 0), "every formatting context laid out boxes: {profile:?}");
        assert!(profile.bfc_boxes < 999, "the profile is reset per pass");
        assert!(profile.ifc_boxes >= 30, "one inline context per paragraph: {}", profile.ifc_boxes);
        assert_eq!((profile.flex_boxes, profile.grid_boxes, profile.table_boxes), (1, 1, 1));

        // More than 16 elements were laid out: only the slowest 16 stay, slowest first, each once.
        assert_eq!(profile.slowest.len(), MAX_SLOWEST);
        assert!(profile.slowest.windows(2).all(|w| w[0].total_us >= w[1].total_us), "descending: {:?}", profile.slowest);
        assert!(profile.slowest.iter().all(|s| s.self_us <= s.total_us));
        let mut ids: Vec<u32> = profile.slowest.iter().map(|s| s.layout_id.0).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), MAX_SLOWEST, "no element twice");
        assert_eq!(profile.slowest[0].layout_id.0, 1, "the root contains everything, so nothing took longer");
        // Own times are exclusive: together they cannot exceed the root's total.
        let own = profile.bfc_us + profile.flex_us + profile.grid_us + profile.ifc_us + profile.table_us;
        assert!(own <= profile.slowest[0].total_us + boxes.iter().sum::<u32>(), "own {own} vs root {:?}", profile.slowest[0]);

        let mut top = Vec::new();
        for (id, total_us) in [(1, 5), (2, 9), (1, 7), (3, 9), (1, 2)] {
            note_slow(&mut top, SlowLayoutElement { layout_id: LayoutNodeId(id), kind: LayoutContextKind::Block, total_us, self_us: 0 });
        }
        let order: Vec<(u32, u32)> = top.iter().map(|s| (s.layout_id.0, s.total_us)).collect();
        assert_eq!(order, [(2, 9), (3, 9), (1, 7)], "an element keeps its slowest layout; ties keep arrival order");
    }
}
