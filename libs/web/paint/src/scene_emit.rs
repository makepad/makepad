#![forbid(unsafe_code)]
//! Cuts the paint-order items of a laid-out tree into the blocks and the property tree of a
//! [`Scene`], and says how the scene differs from the one emitted before.
//!
//! The items are the full painter's, so a scene flattened back (`scene_raster`) draws what
//! [`build_display_list`](crate::build_display_list) draws. A `Push` whose value a compositor
//! can hold becomes a property node: scrolls, 2D transforms, rectangular clips, opacity,
//! groups and CSS filters. Any other `Push` stays an item, and what it encloses stays in one
//! block. A block ends where the stacking context or the property state changes; its length
//! is otherwise only a matter of storage.
//!
//! Every sticky box paints under a node of its own, at rest too, so a scroll between two
//! commits moves it. A scroller written into items, or a child document that scrolls, gets a
//! wheel region: a wheel over it is the site's.
//!
//! A scroll, lifted fade or affine motion changes property values. A color change replays
//! just the affected runs. A child-list splice restacks the page but skips
//! painting independent runs that are still consecutive. Simple moved
//! primitives take their new positions directly from layout.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::sync::Arc;

use makepad_web_css::{FastMap, FastSet, PropId};
use makepad_web_layout::{LayoutNodeId, LineItem, PaintNode, PaintableTree, StickyScrollDep};
use makepad_web_types::display_list::{CompositorAnimTrack, CompositorValue, TimelineBinding};
use makepad_web_types::scene::EmbeddedSurfacePlacement;
use makepad_web_types::{
    BlockSpliceOp, ClipNode, ClipNodeId, ClipValue, DisplayItem, DisplayList, EffectNode, EffectNodeId,
    EffectValue, ExternalSurfaceId, FilterOp, FontTableId, LayoutBoxId, PaintBlock, PaintBlockId, PaintPlan3d,
    PictureRef, Plane3d, Point, PropertyNodeKey, PropertyRef, PropertyTree, Rect, ResourceGenRef, Scene, SceneDelta,
    SceneLimits, SceneResource, ScrollKey, ScrollNode, ScrollNodeId, ScrollRangeAndOffset, ScrollportCoverage, Size,
    StickyConstraint, StickyInsets, SurfaceId, TextSpan, TransformNode, TransformNodeId, TransformOp, TransformValue,
    WheelAxis, WheelHandling, WheelRegion,
};

use crate::shaper_catalog::ShaperCatalog;
use crate::spatial::PaintIndex;
use crate::stacking_order::Op;
use crate::windowed_shift::{frame_wheel_range, root_wheel_policy, wheel_policy, wheel_scrolls};

/// Items a block holds before a change of box may end it, and the most it holds.
const BLOCK_MIN_ITEMS: usize = 64;
const BLOCK_MAX_ITEMS: usize = 1024;
const NONE: u32 = u32::MAX;

/// The bounds of a block whose ink no rectangle of the tree bounds: it is never culled.
pub const UNBOUNDED_INK: Rect = Rect::new(-1.0e9, -1.0e9, 2.0e9, 2.0e9);

/// What changed in the tree since the emitter's last scene.
#[derive(Clone, Copy, Debug)]
pub enum PaintDamage<'a> {
    /// Anything may have.
    All,
    /// These boxes changed in style, geometry, content or tree position (removed ones too).
    /// The stacking contexts they paint in, before and now, are rebuilt; so is every context
    /// whose place in its parent's paint order moved.
    Nodes(&'a [LayoutNodeId]),
    /// No box changed. The viewport may have scrolled, inner scrolls did not.
    Viewport,
    /// Only the opacity of these boxes changed, without opening or closing
    /// a scope, changing stacking or scrolling any inner port.
    Opacities(&'a [LayoutNodeId]),
    /// Only 2D transform values changed inside established scopes. The
    /// caller checked layout, stacking, overflow and inner scrolls.
    Transforms(&'a [LayoutNodeId]),
    /// Empty absolute boxes moved within their unchanged containing
    /// block. Existing 2D transforms can also have changed in place.
    Positions { leaves: &'a [LayoutNodeId], transforms: &'a [LayoutNodeId] },
    /// Only paint colors changed. The caller has checked that stacking,
    /// item sources, inner scrolls, geometry and text layout are unchanged.
    Colors(&'a [LayoutNodeId]),
    /// One child-list edit. Slots below `tail` are unchanged except for
    /// `parent` and its ancestors, and the positions of `moved` subtrees.
    Splice { parent: usize, tail: usize, moved: &'a [usize] },
}

impl PaintDamage<'_> {
    /// The emitter puts the root port first. A viewport move or a change
    /// confined to paint values leaves every inner port where it was.
    pub fn scrolls_to_check(self, scene: &Scene) -> &[ScrollNode] {
        let ports = &scene.property_tree.scrolls;
        if matches!(self, Self::Viewport | Self::Opacities(_) | Self::Transforms(_) | Self::Positions { .. } | Self::Colors(_))
            && ports.first().is_some_and(|p| p.key.scroll_node == 0) {
            &ports[..1]
        } else {
            ports
        }
    }
}

/// A child document behind an `EmbedSurface` item.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EmbeddedFrame {
    pub surface_id: SurfaceId,
    pub frame_id: u64,
    pub hit_test_exempt: bool,
}

/// What an emission reads besides the tree.
pub struct SceneInputs<'a> {
    pub placement_id: u64,
    pub dpi: f32,
    /// Interns the fonts of text runs: the catalog the host resolves them in.
    pub fonts: &'a ShaperCatalog,
    /// The tree's index, for the ink bounds of its boxes.
    pub index: &'a PaintIndex,
    /// The revision that last put a resource. Zero reads as one.
    pub resource_gen: &'a dyn Fn(SceneResource) -> u64,
    /// Moves whenever some resource's revision does.
    pub resource_rev: u64,
    /// Boxes with a wheel listener.
    pub wheel_listeners: &'a [(LayoutNodeId, WheelHandling)],
    pub embedded_frames: &'a [EmbeddedFrame],
    /// Tracks whose `node` is a [`LayoutNodeId`]; the emitter rewrites it to the key of the
    /// property node the values drive.
    pub anim_tracks: &'a [CompositorAnimTrack],
    pub damage: PaintDamage<'a>,
}

/// How an emission came by its blocks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EmitStats {
    /// Operations considered in a new stacking walk, including retained runs.
    pub stacking_ops: usize,
    /// Of those operations, how many came from intact flow ranges.
    pub replayed: usize,
    /// Operations executed by the painter.
    pub paint_ops: usize,
    /// Full painter item count, including property scopes lifted out of the blocks.
    pub display_items: usize,
    pub blocks: usize,
    /// Kept without rebuilding: an undamaged stacking context with the same paint-order run.
    pub kept_clean: usize,
    /// Rebuilt and found equal to a block of the last scene.
    pub kept_equal: usize,
    pub rebuilt: usize,
    /// Of the rebuilt blocks, those placed from the previous block's ink
    /// and the new layout without running the painter again.
    pub repositioned: usize,
    /// Kept blocks a rebuild disagreed with (counted only under [`SceneEmitter::set_verify`]).
    pub stale: usize,
}

pub struct SceneEmission {
    pub scene: Arc<Scene>,
    /// What turns the last emitted scene into `scene`; `None` when they are equal.
    pub delta: Option<SceneDelta>,
    /// Ids of tracks with no property node to drive: the site animates them itself.
    pub unresolved_tracks: Vec<u64>,
    pub stats: EmitStats,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Push {
    RootScroll,
    Fixed,
    Sticky,
    Transform,
    Scene3D,
    Clip,
    LineClamp,
    Scroll,
    Opacity,
    Filter,
    Blend,
    Isolate,
    BackdropHost,
    /// A clip path or a mask: always an item.
    Shape,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum MarkKind {
    Push(Push),
    /// Widens the mask before it; paints nothing of its own.
    Extend,
    Pop,
    Leaf,
    /// The viewport's scrollbars, after everything.
    Tail,
}

/// One paint op and where its items start.
#[derive(Clone, Copy)]
struct Mark {
    at: usize,
    kind: MarkKind,
    /// The box the op belongs to (an index of the tree), or `NONE`.
    node: u32,
    /// The box whose bounds hold the op's ink when `node`'s do not: a line's block.
    ink: u32,
    /// Scrollbars: their thumbs are painted at the scroll offset.
    bars: bool,
}

/// Sources of independently paintable ops. Scopes have already become
/// property nodes. A baked scope, a shared text shadow or an outline that
/// needs its original rectangle requires the normal stacking walk.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Leaf {
    Decor(u32),
    Content(u32),
    Marker(u32),
    TableEdges(u32),
    Line(u32, u32, u32),
    Other,
}

// One byte per source. Repositioning needs a precise correspondence between
// the original leaf and its output. Multiple items can include clips, masks
// or instructions whose positions are relative to one another.
#[derive(Clone, Copy, PartialEq)]
enum Output { Empty, Single, Complex }

struct KeptRun {
    marks: Range<usize>,
    block: usize,
    placed: Option<Arc<PaintBlock>>,
}

impl Leaf {
    fn new(op: Option<Op>) -> Self {
        let index = |i| u32::try_from(i).ok();
        match op {
            Some(Op::Decor(i)) => index(i).map(Self::Decor),
            Some(Op::Content(i)) => index(i).map(Self::Content),
            Some(Op::Marker(i)) => index(i).map(Self::Marker),
            Some(Op::TableEdges(i)) => index(i).map(Self::TableEdges),
            Some(Op::Text { block, line, item } | Op::InlineDecor { block, line, item }) =>
                index(block).zip(index(line)).zip(index(item)).map(|((b, l), i)| Self::Line(b, l, i)),
            _ => None,
        }.unwrap_or(Self::Other)
    }

    fn op(self, tree: &PaintableTree) -> Option<Op> {
        Some(match self {
            Self::Decor(i) => Op::Decor(i as usize),
            Self::Content(i) => Op::Content(i as usize),
            Self::Marker(i) => Op::Marker(i as usize),
            Self::TableEdges(i) => Op::TableEdges(i as usize),
            Self::Line(b, l, i) => {
                let (block, line, item) = (b as usize, l as usize, i as usize);
                match tree.nodes.get(block)?.lines.get(line)?.items.get(item)? {
                    LineItem::InlineBox { .. } => Op::InlineDecor { block, line, item },
                    LineItem::Text(t) if tree.nodes[t.owner].style.inherited.text_shadow.is_empty()
                        && !crate::text_paint::in_ligature_group(t) =>
                        Op::Text { block, line, item },
                    _ => return None,
                }
            }
            Self::Other => return None,
        })
    }
}

/// A box's own decoration and its line content may be in different blocks.
/// A chain through one compact array names them without a Vec per box.
struct Owner {
    context: u32,
    link: u32,
}

struct BlockLink {
    block: u32,
    prev: u32,
}

/// Occurrences of each signature in paint order. Keep duplicates in one
/// array so a page with many independent blocks needs no per-key lists.
struct Occurrences {
    head: FastMap<u64, usize>,
    next: Vec<usize>,
}

impl Occurrences {
    fn new(keys: &[u64]) -> Self {
        let mut head = FastMap::with_capacity_and_hasher(keys.len(), Default::default());
        let mut next = vec![keys.len(); keys.len()];
        for (i, &key) in keys.iter().enumerate().rev() {
            if let Some(after) = head.insert(key, i) { next[i] = after; }
        }
        Self { head, next }
    }

    fn take(&mut self, key: u64, mut matches: impl FnMut(usize) -> bool) -> Option<usize> {
        let first = self.head.get_mut(&key)?;
        let mut at = *first;
        let mut prior = None;
        while let Some(&next) = self.next.get(at) {
            if matches(at) {
                if let Some(prev) = prior { self.next[prev] = next; } else { *first = next; }
                return Some(at);
            }
            prior = Some(at);
            at = next;
        }
        None
    }
}

fn mark_of(tree: &PaintableTree, op: Option<Op>, at: usize) -> Mark {
    let line_node = |block: usize, line: usize, item: usize| match tree.nodes[block].lines[line].items[item] {
        LineItem::Text(ref t) => t.owner,
        LineItem::InlineBox { node, .. } | LineItem::Atomic { node } => node,
    };
    let (kind, node, ink) = match op {
        None => (MarkKind::Tail, Some(0), None),
        Some(op) => match op {
            Op::PushRootScroll => (MarkKind::Push(Push::RootScroll), None, None),
            Op::PushFixed => (MarkKind::Push(Push::Fixed), None, None),
            Op::PushSticky(i) => (MarkKind::Push(Push::Sticky), Some(i), None),
            Op::PushTransform(i) => (MarkKind::Push(Push::Transform), Some(i), None),
            Op::PushScene3D => (MarkKind::Push(Push::Scene3D), None, None),
            Op::PushClip(i) => (MarkKind::Push(Push::Clip), Some(i), None),
            Op::PushLineClampFloatClip(i) => (MarkKind::Push(Push::LineClamp), Some(i), None),
            Op::PushScroll(i) => (MarkKind::Push(Push::Scroll), Some(i), None),
            Op::PushOpacity(i) => (MarkKind::Push(Push::Opacity), Some(i), None),
            Op::PushFilter(i) | Op::PushInlineFilter { node: i, .. } => (MarkKind::Push(Push::Filter), Some(i), None),
            Op::PushClipPath(i) | Op::PushMask(i) | Op::PushInlineClipPath { node: i, .. }
            | Op::PushInlineMask { node: i, .. } => (MarkKind::Push(Push::Shape), Some(i), None),
            Op::ExtendInlineMask { .. } => (MarkKind::Extend, None, None),
            Op::PushBlend(i) => (MarkKind::Push(Push::Blend), Some(i), None),
            Op::PushIsolate => (MarkKind::Push(Push::Isolate), None, None),
            Op::PushBackdropHost => (MarkKind::Push(Push::BackdropHost), None, None),
            Op::Pop => (MarkKind::Pop, None, None),
            Op::Decor(i) | Op::TableEdges(i) | Op::Scrollbars(i) | Op::Marker(i) | Op::Content(i)
            | Op::Outline { node: i, .. } => (MarkKind::Leaf, Some(i), None),
            Op::InlineDecor { block, line, item } | Op::Text { block, line, item } => {
                (MarkKind::Leaf, Some(line_node(block, line, item)), Some(block))
            }
        },
    };
    let index = |i: Option<usize>| i.map_or(NONE, |i| i as u32);
    Mark { at, kind, node: index(node), ink: index(ink), bars: matches!(op, None | Some(Op::Scrollbars(_))) }
}

/// The property nodes open at a point of the walk, as indices of the tables being built.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct State {
    transform: Option<u32>,
    clip: Option<u32>,
    effect: Option<u32>,
    /// The innermost scroll node.
    scroll: Option<u32>,
    /// Lifted pushes open: no table's nesting is deeper.
    depth: u32,
}

enum Frame {
    Lifted { saved: State, runs_before: usize, owner: usize },
    Baked { scene: bool },
}

/// A stretch of items that becomes one block.
struct Run {
    /// The box whose stacking context paints it (an index of the tree).
    owner: usize,
    state: State,
    items: Range<usize>,
    marks: Range<usize>,
    unbounded: bool,
    last_node: u32,
    /// Whole unchanged block omitted from this turn's item stream.
    retained: Option<usize>,
}

/// What names a property node across commits: the box, the kind of push, and which of the
/// box's pushes of that kind it is (a fragmented box pushes more than once).
type Seed = (u32, u8, u32);

/// The table a compositor animation drives.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Table {
    Transform,
    Effect,
}

/// One lifted scope of a box. A fragmented or baked target has no single
/// property the compositor could drive, so stays on the painting thread.
#[derive(Clone, Copy)]
struct Target {
    key: PropertyNodeKey,
    slot: u32,
}

type Targets = FastMap<(u32, Table), Option<Target>>;

fn bind_tracks(tracks: &[CompositorAnimTrack], targets: &Targets, has_scroll: impl Fn(u32) -> bool)
    -> (Vec<CompositorAnimTrack>, Vec<u64>) {
    let (mut bound, mut unresolved) = (Vec::new(), Vec::new());
    for track in tracks {
        let table = track.keyframes.first().and_then(|frame| match frame.value {
            CompositorValue::Transform(_) => Some(Table::Transform),
            CompositorValue::Opacity(_) => Some(Table::Effect),
            // A clip path is baked into the block, distinct from any
            // overflow clip. The scene compositor does not sample filters.
            CompositorValue::ClipPath(..) | CompositorValue::Filter(_) => None,
        });
        let ready = match track.timeline {
            TimelineBinding::DocumentTime => true,
            TimelineBinding::ScrollTimeline { scroller_node, .. } | TimelineBinding::ViewTimeline { scroller_node, .. } =>
                has_scroll(scroller_node),
        };
        match table.and_then(|table| *targets.get(&(track.node, table))?).filter(|_| ready) {
            Some(target) => bound.push(CompositorAnimTrack { node: target.key.0, ..track.clone() }),
            None => unresolved.push(track.id),
        }
    }
    (bound, unresolved)
}

/// A stacking context's place in the paint order of the one around it.
#[derive(Clone, Copy, PartialEq)]
struct Edge {
    parent: u32,
    z: i32,
    property: PropertyRef,
}

struct Walk<'a> {
    tree: &'a PaintableTree,
    viewport: Size,
    placement_id: u64,
    limits: SceneLimits,
    marks: &'a [Mark],
    previous_keys: &'a FastMap<Seed, PropertyNodeKey>,
    keys: FastMap<Seed, PropertyNodeKey>,
    next_key: u32,
    ordinals: FastMap<(u32, u8), u32>,
    /// The id of each box, or of its nearest ancestor with one.
    ids: Vec<u32>,
    owners: Vec<u32>,
    listeners: FastSet<u32>,
    props: PropertyTree,
    cur: State,
    stack: Vec<Frame>,
    baked: u32,
    run: Option<Run>,
    runs: Vec<Run>,
    /// The root scroll's transform and scroll node.
    root: Option<(u32, u32)>,
    /// The scroll node of each scroll key.
    scroll_keys: FastMap<u32, u32>,
    /// Keys of scrolls written into items: ink holds their offset.
    held_scrolls: FastSet<u32>,
    /// Per scroll node: some ink holds its offset, so only what shows now is covered.
    shows_only: Vec<bool>,
    /// Ink holds an offset of every scroll above it.
    all_show_only: bool,
    /// Some scroll offset is written into items.
    scroll_ink: bool,
    /// Where each listening box paints, and whether no item transform is open there.
    listener_at: FastMap<u32, (usize, State, bool)>,
    /// Where a wheel is the site's to scroll with: over a scroller written into items and
    /// over a child document that scrolls.
    site_wheels: Vec<(Rect, State)>,
    targets: Targets,
    owner_ids: FastMap<u32, Owner>,
    links: Vec<BlockLink>,
    edges: FastMap<u32, Edge>,
}

fn finite(values: &[f32]) -> bool {
    values.iter().all(|v| v.is_finite())
}

fn filters_ok(ops: &[FilterOp]) -> bool {
    ops.iter().all(|op| match op {
        FilterOp::Blur(sigma) => sigma.is_finite() && *sigma >= 0.0,
        FilterOp::ColorMatrix(m) => finite(m),
        FilterOp::DropShadow { offset, blur, .. } => finite(&[offset.x, offset.y, *blur]) && *blur >= 0.0,
    })
}

fn has_attachment(n: &PaintNode, word: &str) -> bool {
    let bs = &n.style.box_style;
    bs.has_background_image()
        && bs.ext.as_deref().and_then(|e| e.extra(PropId::BackgroundAttachment)).is_some_and(|raw| raw.contains(word))
}

/// Column-major 4×4 of the affine `x' = a x + c y + e`, `y' = b x + d y + f`.
fn affine_value(m: [f32; 6]) -> TransformValue {
    TransformValue { matrix: [m[0], m[1], 0., 0., m[2], m[3], 0., 0., 0., 0., 1., 0., m[4], m[5], 0., 1.] }
}

fn mix(v: u32) -> u32 {
    let v = (v ^ (v >> 16)).wrapping_mul(0x7feb_352d);
    let v = (v ^ (v >> 15)).wrapping_mul(0x846c_a68b);
    v ^ (v >> 16)
}

impl<'a> Walk<'a> {
    fn property(&self, state: State) -> PropertyRef {
        PropertyRef {
            transform: state.transform.map(|i| self.props.transforms[i as usize].key),
            clip: state.clip.map(|i| self.props.clips[i as usize].key),
            effect: state.effect.map(|i| self.props.effects[i as usize].key),
        }
    }

    fn id(&self, node: u32) -> u32 {
        self.ids.get(node as usize).copied().unwrap_or(NONE)
    }

    /// The box whose stacking context paints box `i`.
    fn owner(&mut self, i: usize) -> usize {
        if i >= self.owners.len() { return i; }
        let mut cur = i;
        for _ in 0..self.tree.nodes.len() {
            if self.owners[cur] != NONE || crate::stacking_order::is_context(self.tree, cur) { break; }
            let n = &self.tree.nodes[cur];
            let Some(up) = n.stacking_parent().or(n.parent) else { break };
            cur = up;
        }
        let found = if self.owners[cur] != NONE { self.owners[cur] } else { cur as u32 };
        self.owners[cur] = found;
        self.owners[i] = found;
        found as usize
    }

    /// The box a push without one belongs to: the first box painted after it.
    fn anchor(&self, k: usize) -> u32 {
        self.marks[k..].iter().map(|m| m.node).find(|&node| node != NONE).unwrap_or(NONE)
    }

    fn key(&mut self, anchor: u32, kind: Push) -> PropertyNodeKey {
        let id = self.id(anchor);
        let ordinal = self.ordinals.entry((id, kind as u8)).or_insert(0);
        let seed = (id, kind as u8, *ordinal);
        *ordinal += 1;
        let key = self.previous_keys.get(&seed).copied().unwrap_or_else(|| {
            self.next_key += 1;
            PropertyNodeKey(self.next_key)
        });
        self.keys.insert(seed, key);
        key
    }

    fn transform(&mut self, anchor: u32, kind: Push, parent: Option<u32>, op: TransformOp, backface_hidden: bool) -> u32 {
        let key = self.key(anchor, kind);
        self.props.transforms.push(TransformNode { key, parent: parent.map(TransformNodeId), op, flattens: false, backface_hidden });
        self.props.transforms.len() as u32 - 1
    }

    fn scroll(&mut self, key: u32, container: Rect, (min, max): (Point, Point), offset: Point, wheel: [WheelAxis; 2]) -> Option<u32> {
        let sound = finite(&[container.x, container.y, container.width, container.height, min.x, min.y, max.x, max.y, offset.x, offset.y])
            && container.width >= 0.0 && container.height >= 0.0;
        if !sound { return None; }
        // A scroller painted in several places of the order (its hoisted boxes) is one node.
        if let Some(&at) = self.scroll_keys.get(&key) {
            return (self.props.scrolls[at as usize].state.offset == offset).then_some(at);
        }
        self.scroll_keys.insert(key, self.props.scrolls.len() as u32);
        // The range holds the offset the items were painted at.
        let state = ScrollRangeAndOffset {
            min: Point::new(min.x.min(offset.x), min.y.min(offset.y)),
            max: Point::new(max.x.max(offset.x), max.y.max(offset.y)),
            offset,
        };
        self.props.scrolls.push(ScrollNode {
            key: ScrollKey { placement_id: self.placement_id, scroll_node: key },
            parent: self.cur.scroll.map(ScrollNodeId),
            transform: self.cur.transform.map(TransformNodeId),
            container, state, wheel,
        });
        self.shows_only.push(false);
        Some(self.props.scrolls.len() as u32 - 1)
    }

    fn effect(&mut self, anchor: u32, kind: Push, value: EffectValue) -> u32 {
        let key = self.key(anchor, kind);
        self.props.effects.push(EffectNode {
            key, parent: self.cur.effect.map(EffectNodeId), transform: self.cur.transform.map(TransformNodeId),
            clip: self.cur.clip.map(ClipNodeId), value,
        });
        self.props.effects.len() as u32 - 1
    }

    /// Turns the push `item` into property nodes and returns the state under them, or `None`
    /// (nothing added) when it must stay an item.
    fn lift(&mut self, push: Push, item: &DisplayItem, anchor: u32) -> Option<State> {
        let p = &self.props;
        let nodes = p.transforms.len().max(p.clips.len()).max(p.effects.len()).max(p.scrolls.len());
        if self.cur.depth + 2 > self.limits.max_property_depth || nodes + 2 > self.limits.max_property_nodes {
            return None;
        }
        let tree = self.tree;
        let node = tree.nodes.get(anchor as usize);
        let mut state = State { depth: self.cur.depth + 1, ..self.cur };
        match (push, item) {
            (Push::RootScroll, &DisplayItem::PushScroll { offset, .. }) => {
                let container = Rect::new(0.0, 0.0, self.viewport.width, self.viewport.height);
                let scroll = self.scroll(0, container, crate::root_scroll_bounds(tree), offset, root_wheel_policy(tree))?;
                self.shows_only[scroll as usize] = tree.nodes.first().is_some_and(crate::painter_box::styled_scrollbar);
                let transform = self.transform(NONE, push, self.cur.transform, TransformOp::Scroll(ScrollNodeId(scroll)), false);
                self.root = Some((transform, scroll));
                (state.transform, state.scroll) = (Some(transform), Some(scroll));
            }
            (Push::Scroll, &DisplayItem::PushScroll { id, offset }) => {
                let n = node.filter(|n| n.id.is_some())?;
                let range = crate::scroll_bounds(&n.style, n.max_scroll());
                let scroll = self.scroll(u32::try_from(id.0).ok()?, n.padding_box, range, offset, wheel_policy(n, None))?;
                // A `local` background is painted outside the scroll at the offset it had, and
                // so is the thumb of a styled scrollbar.
                if has_attachment(n, "local") {
                    self.shows_only[scroll as usize] = true;
                    self.scroll_ink = true;
                }
                if crate::painter_box::styled_scrollbar(n) { self.shows_only[scroll as usize] = true; }
                let transform = self.transform(anchor, push, self.cur.transform, TransformOp::Scroll(ScrollNodeId(scroll)), false);
                (state.transform, state.scroll) = (Some(transform), Some(scroll));
            }
            (Push::Fixed, &DisplayItem::PushTransform(m)) => {
                let (root_transform, root_scroll) = self.root?;
                if !finite(&m) { return None; }
                // Straight under the root scroll the box hangs off the viewport; under anything
                // else its displacement holds until the site resolves the next scroll.
                let (parent, op) = if self.cur.transform == Some(root_transform) {
                    (None, TransformOp::Matrix(TransformValue::IDENTITY))
                } else {
                    let held = TransformOp::StickyHeld { offset: Point::new(m[4], m[5]), scrollports: [Some(ScrollNodeId(root_scroll)); 2] };
                    (self.cur.transform, held)
                };
                state.transform = Some(self.transform(anchor, push, parent, op, false));
            }
            (Push::Sticky, &DisplayItem::PushTransform(m)) => {
                let n = node?;
                if !finite(&m) { return None; }
                let offset = Point::new(m[4], m[5]);
                let sticky = n.style.box_style.position == makepad_web_css::Position::Sticky;
                let innermost = [self.cur.scroll.map(ScrollNodeId); 2];
                // The layout clamp is evaluated before the ancestor's CSS
                // transform. A transform alone does not change scrollports.
                let under_root = self.root.filter(|&(_, scroll)| self.cur.scroll == Some(scroll));
                let op = match (crate::effects::sticky_scroll_dep(tree, anchor as usize), under_root) {
                    (StickyScrollDep::RootAxis { clamp, const_offset }, Some((_, scroll)))
                        if sticky && const_offset == Point::ZERO && clamp.port_size == self.viewport
                            && clamp.offset_at(tree.viewport_scroll) == offset =>
                    {
                        let i = clamp.insets;
                        TransformOp::Sticky(StickyConstraint {
                            scrollports: [Some(ScrollNodeId(scroll)); 2],
                            natural_rect: Rect::new(clamp.natural_pos.x, clamp.natural_pos.y, clamp.box_size.width, clamp.box_size.height),
                            containing_rect: clamp.cb_rect,
                            insets: StickyInsets {
                                top: i.top, right: i.right, bottom: i.bottom, left: i.left,
                                end_wins_x: i.end_wins_x, end_wins_y: i.end_wins_y,
                            },
                        })
                    }
                    // The root scroll does not move it and nothing else scrolls above it.
                    (StickyScrollDep::Constant(_), Some(_)) if sticky => TransformOp::Matrix(affine_value(m)),
                    _ => {
                        // An anchored box follows scrolls the tree does not name here.
                        if !sticky { self.all_show_only = true; }
                        TransformOp::StickyHeld { offset, scrollports: innermost }
                    }
                };
                state.transform = Some(self.transform(anchor, push, self.cur.transform, op, false));
            }
            (Push::Transform, &DisplayItem::PushTransform(m)) => {
                let n = node?;
                if !finite(&m) { return None; }
                let backface_hidden = n.style.box_style.fx.backface_hidden;
                state.transform = Some(self.transform(anchor, push, self.cur.transform, TransformOp::Matrix(affine_value(m)), backface_hidden));
            }
            (Push::Clip | Push::LineClamp, &DisplayItem::PushClip { rect, radii }) => {
                let sound = finite(&[rect.x, rect.y, rect.width, rect.height, radii.tl, radii.tr, radii.br, radii.bl])
                    && rect.width >= 0.0 && rect.height >= 0.0 && [radii.tl, radii.tr, radii.br, radii.bl].iter().all(|r| *r >= 0.0);
                if !sound { return None; }
                let key = self.key(anchor, push);
                self.props.clips.push(ClipNode {
                    key, parent: self.cur.clip.map(ClipNodeId), transform: self.cur.transform.map(TransformNodeId),
                    value: ClipValue { rect, radii },
                });
                state.clip = Some(self.props.clips.len() as u32 - 1);
            }
            (Push::Opacity, &DisplayItem::PushOpacity(opacity)) if (0.0..1.0).contains(&opacity) => {
                state.effect = Some(self.effect(anchor, push, EffectValue { opacity, isolate: true, ..EffectValue::default() }));
            }
            (Push::Filter, DisplayItem::PushFilter(data)) if !data.ops.is_empty() && filters_ok(&data.ops) => {
                let value = EffectValue { isolate: true, filters: data.ops.clone(), ..EffectValue::default() };
                state.effect = Some(self.effect(anchor, push, value));
            }
            (Push::Blend | Push::Isolate | Push::BackdropHost, &DisplayItem::PushGroup { blend, isolate }) => {
                state.effect = Some(self.effect(anchor, push, EffectValue { blend, isolate, ..EffectValue::default() }));
            }
            _ => return None,
        }
        Some(state)
    }

    fn close(&mut self) {
        self.runs.extend(self.run.take());
    }

    /// A wheel over `rect`, painted here, scrolls something no scroll node moves.
    fn site_wheel(&mut self, rect: Rect) {
        let exact = self.baked == 0 && finite(&[rect.x, rect.y, rect.width, rect.height]);
        self.site_wheels.push((if exact { rect } else { UNBOUNDED_INK }, self.cur));
    }

    /// Adds mark `k`'s items to the open run, ending it first where a block may end.
    fn extend(&mut self, k: usize, items: Range<usize>, owner: usize, node: u32, unbounded: bool) {
        let cut = self.baked == 0 && self.run.as_ref().is_some_and(|run| {
            let len = run.items.len();
            run.owner != owner
                || (run.last_node != node && (len >= BLOCK_MAX_ITEMS || (len >= BLOCK_MIN_ITEMS && mix(self.id(node)) % 8 == 0)))
        });
        if cut { self.close(); }
        let state = self.cur;
        let run = self.run.get_or_insert_with(|| Run {
            owner, state, items: items.start..items.start, marks: k..k, unbounded: false, last_node: node, retained: None,
        });
        run.items.end = items.end;
        run.marks.end = k + 1;
        run.unbounded |= unbounded;
        run.last_node = node;
    }

    /// Records where box `node` paints: its stacking context, that context's place, and the
    /// property state a listener's region sits under.
    fn note(&mut self, node: u32, owner: usize) {
        let (id, owner_id) = (self.id(node), self.id(owner as u32));
        let block = self.runs.len() as u32;
        let painted = self.owner_ids.entry(id).or_insert(Owner { context: owner_id, link: NONE });
        if self.links.get(painted.link as usize).is_some_and(|link| link.block == block) {
            // Text, background and content can all belong to the same
            // source in the same context. Its first occurrence recorded it.
            if painted.context == owner_id { return; }
        } else {
            self.links.push(BlockLink { block, prev: painted.link });
            painted.link = self.links.len() as u32 - 1;
        }
        if self.listeners.contains(&id) {
            let exact = self.baked == 0;
            self.listener_at.entry(id).or_insert((node as usize, self.cur, exact));
        }
        let tree = self.tree;
        if let Some(n) = tree.nodes.get(owner).filter(|_| !self.edges.contains_key(&owner_id)) {
            let parent = n.stacking_parent().or(n.parent).map_or(NONE, |up| {
                let above = self.owner(up);
                self.id(above as u32)
            });
            let edge = Edge { parent, z: crate::stacking_order::z_of(tree, owner), property: self.property(self.cur) };
            self.edges.insert(owner_id, edge);
        }
    }

    fn walk(&mut self, items: &[DisplayItem], kept: &[KeptRun], old: &[Arc<PaintBlock>]) -> bool {
        let mut next_kept = 0;
        for k in 0..self.marks.len() {
            let Mark { at, kind, node, .. } = self.marks[k];
            if let Some(skip) = kept.get(next_kept).filter(|skip| skip.marks.contains(&k)) {
                let owner = self.owner(node as usize);
                let source = &old[skip.block];
                if self.baked != 0 || self.id(owner as u32) != source.stacking_owner.slot
                    || self.property(self.cur) != source.property { return false; }
                if k == skip.marks.start {
                    self.close();
                    self.run = Some(Run { owner, state: self.cur, marks: skip.marks.clone(), items: at..at,
                        unbounded: false, last_node: node, retained: Some(next_kept) });
                }
                self.note(node, owner);
                if k + 1 == skip.marks.end {
                    self.close();
                    next_kept += 1;
                }
                continue;
            }
            let next = self.marks.get(k + 1).map_or(items.len(), |m| m.at);
            match kind {
                MarkKind::Push(push) => {
                    let anchor = if node != NONE { node } else { self.anchor(k) };
                    let owner = if anchor == NONE { 0 } else { self.owner(anchor as usize) };
                    let saved = self.cur;
                    let lifted = if self.baked == 0 && at < next { self.lift(push, &items[at], anchor) } else { None };
                    if matches!(push, Push::Opacity | Push::Transform) {
                        let (table, target) = match push {
                            Push::Opacity => (Table::Effect, lifted.and_then(|s| s.effect)
                                .map(|slot| Target { slot, key: self.props.effects[slot as usize].key })),
                            _ => (Table::Transform, lifted.and_then(|s| s.transform)
                                .map(|slot| Target { slot, key: self.props.transforms[slot as usize].key })),
                        };
                        let box_id = self.id(anchor);
                        self.targets.entry((box_id, table)).and_modify(|one| *one = None).or_insert(target);
                    }
                    if let Some(state) = lifted {
                        self.close();
                        self.cur = state;
                        self.stack.push(Frame::Lifted { saved, runs_before: self.runs.len(), owner });
                        // The canvas background, painted with the root scroll.
                        if at + 1 < next { self.extend(k, at + 1..next, 0, 0, true); }
                    } else {
                        let scene = push == Push::Scene3D && self.baked == 0;
                        if scene { self.close(); }
                        match push {
                            Push::Fixed | Push::Sticky => (self.all_show_only, self.scroll_ink) = (true, true),
                            Push::Scroll | Push::RootScroll => {
                                self.scroll_ink = true;
                                if let Some(&DisplayItem::PushScroll { id, .. }) = items.get(at) {
                                    self.held_scrolls.extend(u32::try_from(id.0));
                                }
                                let tree = self.tree;
                                if let Some(n) = tree.nodes.get(anchor as usize).filter(|n| push == Push::Scroll && wheel_scrolls(n)) {
                                    self.site_wheel(n.padding_box);
                                }
                            }
                            _ => {}
                        }
                        let unbounded = !matches!(push, Push::Shape | Push::Clip | Push::LineClamp);
                        self.extend(k, at..next, owner, anchor, unbounded);
                        self.baked += 1;
                        self.stack.push(Frame::Baked { scene });
                    }
                }
                MarkKind::Extend => {}
                MarkKind::Pop => match self.stack.pop() {
                    Some(Frame::Baked { scene }) => {
                        let (owner, node) = self.run.as_ref().map_or((0, NONE), |run| (run.owner, run.last_node));
                        self.extend(k, at..next, owner, node, false);
                        self.baked -= 1;
                        if scene { self.close(); }
                    }
                    Some(Frame::Lifted { saved, runs_before, owner }) => {
                        self.close();
                        // A node nothing paints under still stands in the paint order.
                        if self.runs.len() == runs_before {
                            self.runs.push(Run { owner, state: self.cur, items: at..at, marks: k..k, unbounded: false, last_node: NONE, retained: None });
                        }
                        self.cur = saved;
                    }
                    None => {}
                },
                MarkKind::Leaf | MarkKind::Tail => {
                    let owner = self.owner(node as usize);
                    self.extend(k, at..next, owner, node, false);
                    self.note(node, owner);
                    let tree = self.tree;
                    if let Some(n) = tree.nodes.get(node as usize).filter(|_| kind == MarkKind::Leaf && !tree.subframes.is_empty()) {
                        let scrolls = n.id.and_then(|id| tree.subframes.get(&id)).is_some_and(|sub| frame_wheel_range(sub).is_some());
                        if scrolls { self.site_wheel(n.content_rect()); }
                    }
                }
            }
        }
        self.close();
        next_kept == kept.len()
    }
}

/// A nested scroller can hold baked ink without preventing a viewport
/// scroll. The viewport's own styled tracks form an independent last run.
#[derive(Clone, Copy)]
enum RootRefresh {
    Held(Point),
    Property,
    Scrollbars(usize),
}

fn coverage(node: &ScrollNode, shows_only: bool) -> ScrollportCoverage {
    let (c, s) = (node.container, node.state);
    let (lo, hi) = if shows_only { (s.offset, s.offset) } else { (s.min, s.max) };
    ScrollportCoverage { key: node.key, covered: Rect::new(c.x + lo.x, c.y + lo.y, c.width + hi.x - lo.x, c.height + hi.y - lo.y) }
}

/// What the emitter keeps of its last scene.
struct Retained {
    scene: Arc<Scene>,
    display_items: usize,
    /// Per block: the signature of the run it was built from, and a hash of its content.
    sigs: Vec<u64>,
    prints: Vec<u64>,
    owner_of: FastMap<u32, Owner>,
    links: Vec<BlockLink>,
    leaves: Box<[Leaf]>,
    /// Flex and grid items painted atomically, indexed into `leaves`.
    flows: Box<[(u32, Range<u32>)]>,
    outputs: Box<[Output]>,
    runs: Box<[Range<usize>]>,
    nodes: usize,
    content_size: Size,
    edges: FastMap<u32, Edge>,
    font_gen: u64,
    resource_rev: u64,
    scroll_sig: Option<u64>,
    /// All scroll-dependent ink is represented by property nodes.
    scrollable: bool,
    root_refresh: RootRefresh,
    placement_id: u64,
    targets: Targets,
    listeners: Box<[(LayoutNodeId, WheelHandling)]>,
    embedded: Box<[EmbeddedFrame]>,
}

impl Retained {
    /// A child-list edit preserves every subtree with its root between
    /// parent and tail. The parent precedes its descendants. Hoisted
    /// children remain the responsibility of the stacking context above.
    fn flow_sources(&self, parent: usize, tail: usize) -> FastMap<usize, &[Leaf]> {
        let mut sources = FastMap::with_capacity_and_hasher(self.flows.len(), Default::default());
        for &(node, ref range) in &self.flows {
            let i = node as usize;
            if parent < i && i < tail {
                sources.insert(i, &self.leaves[range.start as usize..range.end as usize]);
            }
        }
        sources
    }

    /// Replay the placements of simple ink in a rigidly moved subtree.
    /// Layout has already replayed the local f32 additions. Using a common
    /// delta here instead can drift by a pixel in a long list.
    fn place_run(&self, tree: &PaintableTree, at: usize) -> Option<Arc<PaintBlock>> {
        let range = self.runs[at].clone();
        let output = &self.outputs[range.clone()];
        if output.contains(&Output::Complex) { return None; }
        let mut block = (*self.scene.blocks[at]).clone();
        let mut items = block.items.iter_mut();
        for (&leaf, &count) in self.leaves[range].iter().zip(output) {
            let ink = if count == Output::Single { Some(items.next()?) } else { None };
            let (node, border) = match leaf.op(tree)? {
                Op::Decor(i) => {
                    use makepad_web_css::Display;
                    let n = &tree.nodes[i];
                    if n.fragment_count > 1 || n.fieldset_legend().is_some() || !n.column_rules().is_empty()
                        || (!n.lines.is_empty() && crate::painter::first_line_styles(tree, i).is_some())
                        || !matches!(n.style.box_style.display, Display::Block | Display::FlowRoot | Display::Inline
                            | Display::InlineBlock | Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid)
                    { return None; }
                    (n, n.border_box)
                }
                Op::InlineDecor { block, line, item } => {
                    let LineItem::InlineBox { node, rect } = tree.nodes[block].lines[line].items[item] else { return None };
                    (&tree.nodes[node], rect)
                }
                Op::Text { block: b, line, item } => {
                    let LineItem::Text(t) = &tree.nodes[b].lines[line].items[item] else { return None };
                    let DisplayItem::TextRun { pos, max_width, decoration: None, span, .. } = ink? else { return None };
                    let end = span.start.checked_add(span.len)?;
                    if block.text.get(span.start as usize..end as usize)? != crate::text_orient::shaped(t) { return None; }
                    let place = crate::text_orient::placement(tree, t, Point::ZERO);
                    if place.transform.is_some() { return None; }
                    (*pos, *max_width) = (place.pos, place.max_width);
                    continue;
                }
                Op::Content(i) => {
                    let n = &tree.nodes[i];
                    if !matches!(n.content.form(), Some(makepad_web_types::FormControlKind::Button { .. })) { return None; }
                    match ink {
                        Some(DisplayItem::FormControl(control)) => control.rect = n.border_box,
                        None => {}
                        _ => return None,
                    }
                    continue;
                }
                _ => return None,
            };
            let style = &node.style.box_style;
            if style.has_background_image() || !style.paint.box_shadow.is_empty() || !style.fx.backdrop_filter.is_empty()
                || node.style.border_image().is_some() || crate::background_clip::has_special_bg_clip(style)
                || crate::background::attachment_at(style, 0) != crate::background::BgAttachment::Scroll
            { return None; }
            match ink {
                Some(DisplayItem::FillRect { rect, color, .. })
                    if *color == style.paint.background_color && style.background_clip() == makepad_web_css::BackgroundClip::BorderBox
                        && rect.width == border.width && rect.height == border.height => *rect = border,
                None => {}
                _ => return None,
            }
        }
        if items.next().is_some() { return None; }
        Some(Arc::new(block))
    }

    fn can_splice(&self, tree: &PaintableTree, inputs: &SceneInputs<'_>, parent: usize, tail: usize, moved: &[usize]) -> bool {
        if parent >= tail || tail > self.nodes || tail > tree.nodes.len() || !self.scrollable
            || self.placement_id != inputs.placement_id || self.resource_rev != inputs.resource_rev
            || self.font_gen != inputs.fonts.face_generation() || self.scene.dpi != inputs.dpi
            || !self.embedded.is_empty() || !tree.embedded_surfaces.is_empty() || !tree.subframes.is_empty()
            || inputs.index.has_any_fixed_bg || self.scene.background != crate::painter::list_background(tree) {
            return false;
        }
        moved.iter().all(|&root| root < tail && tree.nodes[root].parent == Some(parent))
    }

    /// Find whole independent runs whose sources are still consecutive in
    /// the new stacking order. The property walk checks the owner and all
    /// surrounding scopes before any of these blocks can be published.
    fn splice_runs(&self, tree: &PaintableTree, parent: usize, tail: usize, moved: &[usize], leaves: &[Leaf]) -> Vec<KeptRun> {
        #[derive(Clone, Copy, PartialEq)]
        enum Change { Same, Place, Paint }
        let mut changed = vec![Change::Same; tail];
        for &root in moved { changed[root] = Change::Place; }
        if !moved.is_empty() {
            for i in parent + 1..tail {
                if tree.nodes[i].parent.is_some_and(|p| changed[p] == Change::Place) { changed[i] = Change::Place; }
            }
        }
        for i in std::iter::successors(Some(parent), |&i| tree.nodes[i].parent) { changed[i] = Change::Paint; }
        let mut starts = FastMap::with_capacity_and_hasher(self.runs.len(), Default::default());
        for (i, range) in self.runs.iter().enumerate() {
            let source = &self.leaves[range.clone()];
            if source.is_empty() || self.scene.blocks[i].items.is_empty() { continue; }
            let mut place = false;
            if source.iter().all(|&leaf| {
                let i = match leaf {
                    Leaf::Decor(i) | Leaf::Content(i) | Leaf::Marker(i) | Leaf::TableEdges(i) => i,
                    Leaf::Line(block, ..) if leaf.op(tree).is_some() => block,
                    _ => return false,
                };
                match changed.get(i as usize) {
                    Some(Change::Same) => true,
                    Some(Change::Place) => { place = true; true }
                    _ => false,
                }
            }) {
                starts.insert(source[0], (i, source, place));
            }
        }
        let mut kept = Vec::new();
        let mut at = 0;
        while at < leaves.len() && !starts.is_empty() {
            if let Some(&(i, source, place)) = starts.get(&leaves[at]) {
                if leaves[at..].starts_with(source) {
                    starts.remove(&leaves[at]);
                    let placed = if place { self.place_run(tree, i) } else { None };
                    if !place || placed.is_some() {
                        kept.push(KeptRun { marks: at..at + source.len(), block: i, placed });
                    }
                    at += source.len();
                    continue;
                }
            }
            at += 1;
        }
        kept
    }
}

/// Emits the scenes of one document, each as a delta against the one before.
pub struct SceneEmitter {
    limits: SceneLimits,
    verify: bool,
    keys: FastMap<Seed, PropertyNodeKey>,
    next_key: u32,
    next_block: u64,
    prev: Option<Retained>,
}

fn key_bits(property: PropertyRef) -> [u32; 3] {
    [property.transform, property.clip, property.effect].map(|key| key.map_or(0, |k| k.0))
}

/// A hash that equal blocks share whatever their ids.
fn fingerprint(block: &PaintBlock) -> u64 {
    let mut h = DefaultHasher::new();
    (block.stacking_owner, key_bits(block.property), block.items.len(), &block.text, block.fonts.len()).hash(&mut h);
    for item in &block.items {
        std::mem::discriminant(item).hash(&mut h);
        match item {
            DisplayItem::FillRect { rect, color, .. } => {
                [rect.x, rect.y, rect.width, rect.height].map(f32::to_bits).hash(&mut h);
                (color.r, color.g, color.b, color.a).hash(&mut h);
            }
            DisplayItem::TextRun { pos, span, .. } => ([pos.x, pos.y].map(f32::to_bits), span).hash(&mut h),
            DisplayItem::PushTransform(m) => m.map(f32::to_bits).hash(&mut h),
            _ => {}
        }
    }
    h.finish()
}

/// Whether two blocks are the same but for their ids.
fn same_content(a: &PaintBlock, b: &PaintBlock) -> bool {
    a.stacking_owner == b.stacking_owner && a.property == b.property && a.local_bounds == b.local_bounds
        && a.items == b.items && a.text == b.text && a.fonts == b.fonts && a.resource_gens == b.resource_gens
        && a.subplan_3d == b.subplan_3d
}

/// The items of `range`, dropping what lies between it and the range taken before.
fn take(iter: &mut std::vec::IntoIter<DisplayItem>, pos: &mut usize, range: Range<usize>) -> Vec<DisplayItem> {
    if range.start > *pos { iter.nth(range.start - *pos - 1); }
    *pos = range.end;
    iter.by_ref().take(range.len()).collect()
}

/// The longest run of kept blocks that stand in the same order in both lists, as
/// `(new index, old index)` pairs. `old_at` is each new block's place in the old list.
fn in_place(old_at: &[Option<usize>]) -> Vec<(usize, usize)> {
    // Patience sorting: `tails[n]` is the new index ending the best chain of length n + 1.
    let (mut tails, mut before): (Vec<usize>, Vec<Option<usize>>) = (Vec::new(), vec![None; old_at.len()]);
    for (i, at) in old_at.iter().enumerate() {
        let Some(at) = *at else { continue };
        let n = tails.partition_point(|&t| old_at[t].is_some_and(|other| other < at));
        before[i] = n.checked_sub(1).map(|n| tails[n]);
        if n == tails.len() { tails.push(i) } else { tails[n] = i }
    }
    let mut chain = Vec::with_capacity(tails.len());
    let mut cur = tails.last().copied();
    while let Some(i) = cur {
        chain.extend(old_at[i].map(|at| (i, at)));
        cur = before[i];
    }
    chain.reverse();
    chain
}

/// The edit that turns block list `old` into `new`: blocks that keep their order stay put,
/// the others move with `KeepBlock`, and only blocks `old` lacks are sent.
fn splice(old: &[Arc<PaintBlock>], new: &[Arc<PaintBlock>]) -> Vec<BlockSpliceOp> {
    let places: FastMap<PaintBlockId, usize> = old.iter().enumerate().map(|(at, block)| (block.block_id, at)).collect();
    let old_at: Vec<Option<usize>> = new.iter()
        .map(|block| places.get(&block.block_id).copied().filter(|&at| Arc::ptr_eq(&old[at], block)))
        .collect();
    let mut ops = Vec::new();
    let (mut ni, mut oi) = (0, 0);
    for (na, oa) in in_place(&old_at).into_iter().chain([(new.len(), old.len())]) {
        if ni < na || oi < oa {
            // The first step takes out the old blocks of the gap; the rest add at its end.
            let mut range = (oi as u32, oa as u32);
            let mut step = |ops: &mut Vec<BlockSpliceOp>, blocks: Vec<Arc<PaintBlock>>| {
                ops.push(BlockSpliceOp::ReplaceRange { start: range.0, end: range.1, blocks });
                range.0 = range.1;
            };
            let mut i = ni;
            while i < na {
                if old_at[i].is_some() {
                    if i == ni { step(&mut ops, Vec::new()); }
                    ops.push(BlockSpliceOp::KeepBlock(new[i].block_id));
                    i += 1;
                } else {
                    let end = (i..na).find(|&j| old_at[j].is_some()).unwrap_or(na);
                    step(&mut ops, new[i..end].to_vec());
                    i = end;
                }
            }
            if ni == na { step(&mut ops, Vec::new()); }
        }
        (ni, oi) = (na + 1, oa + 1);
    }
    ops
}

/// A 2D matrix node that maps the plane onto a line or a point.
fn singular(value: &TransformValue) -> bool {
    let m = &value.matrix;
    let det = m[0] * m[5] - m[1] * m[4];
    !det.is_finite() || det.abs() <= 1e-12
}

type Updates = (
    Vec<(PropertyNodeKey, TransformValue)>, Vec<(PropertyNodeKey, ClipValue)>, Vec<(PropertyNodeKey, EffectValue)>,
    Vec<(ScrollKey, ScrollRangeAndOffset)>,
);

/// The value updates that turn tree `old` into `new`, when nothing else differs: the same
/// nodes under the same parents, no transform gaining or losing its inverse, no group
/// gaining or losing its layer, and every filter (so every effect's bounds) as it was.
fn property_updates(old: &PropertyTree, new: &PropertyTree) -> Option<Updates> {
    let same_len = old.transforms.len() == new.transforms.len() && old.clips.len() == new.clips.len()
        && old.effects.len() == new.effects.len() && old.scrolls.len() == new.scrolls.len();
    if !same_len { return None; }
    let mut updates = Updates::default();
    for (a, b) in old.transforms.iter().zip(&new.transforms) {
        if a == b { continue; }
        let (TransformOp::Matrix(from), TransformOp::Matrix(to)) = (&a.op, &b.op) else { return None };
        let moved_only = TransformNode { op: a.op, ..*b } == *a && singular(from) == singular(to);
        if !moved_only { return None; }
        updates.0.push((b.key, *to));
    }
    for (a, b) in old.clips.iter().zip(&new.clips) {
        if a == b { continue; }
        if (ClipNode { value: a.value, ..*b }) != *a { return None; }
        updates.1.push((b.key, b.value));
    }
    for (a, b) in old.effects.iter().zip(&new.effects) {
        if a == b { continue; }
        let (from, to) = (&a.value, &b.value);
        let amount_only = (a.key, a.parent, a.transform, a.clip) == (b.key, b.parent, b.transform, b.clip)
            && (from.blend, from.isolate) == (to.blend, to.isolate) && (from.opacity < 1.0) == (to.opacity < 1.0)
            && from.filters == to.filters && from.backdrop_filters == to.backdrop_filters;
        if !amount_only { return None; }
        updates.2.push((b.key, to.clone()));
    }
    for (a, b) in old.scrolls.iter().zip(&new.scrolls) {
        if a == b { continue; }
        if (ScrollNode { state: a.state, ..*b }) != *a { return None; }
        updates.3.push((b.key, b.state));
    }
    Some(updates)
}

/// Where the axis-aligned affine items of a block put `rect`, or `None` under a rotation, a
/// skew or a plane.
fn through(open: &[Option<[f32; 6]>], rect: Rect) -> Option<Rect> {
    open.iter().rev().try_fold(rect, |r, m| {
        let m = m.filter(|m| m[1] == 0.0 && m[2] == 0.0 && m[0] > 0.0 && m[3] > 0.0)?;
        Some(Rect::new(m[0] * r.x + m[4], m[3] * r.y + m[5], m[0] * r.width, m[3] * r.height))
    })
}

/// The first occurrence of each child surface in paint order, in the space
/// of the block that draws it.
fn embedded_placements(blocks: &[Arc<PaintBlock>], frames: &[EmbeddedFrame]) -> Arc<[EmbeddedSurfacePlacement]> {
    let frames: FastMap<_, _> = frames.iter().rev().map(|frame| (frame.surface_id, frame)).collect();
    let mut seen = FastSet::default();
    let mut out = Vec::new();
    for block in blocks { embedded_in(block, &frames, &mut seen, &mut out); }
    out.into()
}

fn embedded_in(block: &PaintBlock, frames: &FastMap<SurfaceId, &EmbeddedFrame>, seen: &mut FastSet<SurfaceId>,
    out: &mut Vec<EmbeddedSurfacePlacement>) {
    let embeds = |entry: &ResourceGenRef| matches!(entry.resource, SceneResource::Surface(ExternalSurfaceId::Embedded(_)));
    if !block.resource_gens.iter().any(embeds) { return; }
    // The item transforms open around an item; `None` is one a rectangle does not survive.
    let mut open: Vec<Option<[f32; 6]>> = Vec::new();
    for item in &block.items {
        match item {
            DisplayItem::PushTransform(m) => open.push(Some(*m)),
            DisplayItem::PushTransform3D(_) | DisplayItem::BeginPlane3D(_) => open.push(None),
            DisplayItem::PopTransform | DisplayItem::PopTransform3D | DisplayItem::EndPlane3D => { open.pop(); }
            &DisplayItem::EmbedSurface { surface_id, rect, clip_radii } => {
                if surface_id == SurfaceId::LOCAL || !seen.insert(surface_id) { continue; }
                let frame = frames.get(&surface_id);
                out.push(EmbeddedSurfacePlacement {
                    surface_id,
                    frame_id: frame.map_or(0, |frame| frame.frame_id),
                    content_rect: through(&open, rect).unwrap_or(rect),
                    clip_radii,
                    property: block.property,
                    block: block.block_id,
                    hit_test_exempt: frame.is_some_and(|frame| frame.hit_test_exempt),
                });
            }
            _ => {}
        }
    }
}

impl SceneEmitter {
    pub fn new(limits: SceneLimits) -> Self {
        Self { limits, verify: false, keys: FastMap::default(), next_key: 0, next_block: 0, prev: None }
    }

    /// Rebuilds every kept block as well and counts the ones that differ in
    /// [`EmitStats::stale`], sending the rebuilt one: a differential check of the damage.
    pub fn set_verify(&mut self, verify: bool) {
        self.verify = verify;
    }

    /// The last emitted scene.
    pub fn scene(&self) -> Option<&Arc<Scene>> {
        self.prev.as_ref().map(|prev| &prev.scene)
    }

    /// Forgets the last scene, so the next emission is whole: after a refused commit.
    pub fn reset(&mut self) {
        self.prev = None;
        self.keys = FastMap::default();
    }

    /// Replay just the blocks containing changed sources, provided
    /// each run is independent and still emits the same item structure.
    fn repaint_runs(retained: &Retained, tree: &PaintableTree, inputs: &SceneInputs<'_>, ids: &[LayoutNodeId],
        paint_ops: &mut usize) -> Option<Vec<(usize, PaintBlock)>> {
        if retained.resource_rev != inputs.resource_rev || !tree.subframes.is_empty() {
            return None;
        }
        let mut affected = Vec::new();
        for id in ids {
            let mut at = retained.owner_of.get(&id.0)?.link;
            while at != NONE {
                let link = retained.links.get(at as usize)?;
                affected.push(link.block as usize);
                at = link.prev;
            }
        }
        affected.sort_unstable();
        affected.dedup();
        let mut changes = Vec::new();
        let mut ops = Vec::new();
        for at in affected {
            let old = retained.scene.blocks.get(at)?;
            let range = retained.runs.get(at)?.clone();
            ops.clear();
            for leaf in retained.leaves.get(range)? { ops.push(leaf.op(tree)?); }
            let viewport = retained.scene.viewport;
            let mut texts = DisplayList::new(viewport, tree.content_size, retained.scene.background);
            let mut isolate = Vec::new();
            let items = crate::painter::paint_ops(tree, viewport, 0, &mut isolate, &mut texts, &ops, &mut |_, _| true);
            *paint_ops += ops.len();
            if !isolate.is_empty() || items.len() != old.items.len() { return None; }
            let bounds = if matches!(inputs.damage, PaintDamage::Positions { .. }) {
                if old.local_bounds == UNBOUNDED_INK || inputs.index.own_bounds.len() != tree.nodes.len() { return None; }
                let marks = ops.iter().map(|&op| mark_of(tree, Some(op), 0));
                Self::span_bounds(viewport, marks, 0, &items, inputs)
            } else { old.local_bounds };
            let block = Self::finish(old.stacking_owner, old.property, bounds, items, &texts, inputs);
            if block.text != old.text || block.fonts != old.fonts || block.resource_gens != old.resource_gens
                || block.subplan_3d.is_some() || !block.items.iter().zip(&old.items).all(|(a, b)|
                    std::mem::discriminant(a) == std::mem::discriminant(b)) { return None; }
            if !same_content(old, &block) { changes.push((at, block)); }
        }
        Some(changes)
    }

    /// Layout proved containment both before and after the move. A clip,
    /// scroll, filter or listener attached to the leaf has geometry of
    /// its own and requires the general scene walk.
    fn position_transforms(tree: &PaintableTree, inputs: &SceneInputs<'_>, leaves: &[LayoutNodeId],
        transforms: &[LayoutNodeId]) -> Option<Vec<LayoutNodeId>> {
        use makepad_web_css::{Display, Position};
        let mut matrices = transforms.to_vec();
        for &id in leaves {
            let n = tree.find(id)?;
            let b = &n.style.box_style;
            if n.content != makepad_web_layout::PaintContent::Box || n.fragment_count > 1 || n.parent.is_none()
                || !n.children.is_empty() || !n.lines.is_empty() || n.stacking_parent().is_some() || n.anchor_scroll().is_some()
                || b.position != Position::Absolute || b.display != Display::Block || b.is_scroll_container()
                || b.clip_axes() != (false, false) || crate::software::svg_defs_bridge::has_clip(b) || b.mask().is_some()
                || crate::software::svg_defs_bridge::has_filter(b) || crate::software::svg_defs_bridge::has_backdrop_filter(b)
                || b.has_perspective() || b.transform_style_preserve_3d() || b.motion_path().is_some()
                || b.transform_list().iter().any(|op| op.is_3d()) || tree.embedded_surfaces.contains_key(&id)
                || inputs.wheel_listeners.iter().any(|&(node, _)| node == id)
                || std::iter::successors(n.parent, |&i| tree.nodes[i].parent).any(|i| {
                    let p = &tree.nodes[i];
                    p.style.box_style.position == Position::Sticky || p.anchor_scroll().is_some()
                        || p.style.box_style.transform_style_preserve_3d() || p.style.box_style.has_perspective()
                })
            { return None; }
            // Even the same CSS transform now has a different origin.
            if b.has_transform() { matrices.push(id); }
        }
        matrices.sort_unstable_by_key(|id| id.0);
        matrices.dedup();
        Some(matrices)
    }

    /// Only changed offsets require movable ink. A fade or resource refresh
    /// can leave even a baked transform or background in place.
    fn refresh(&mut self, tree: &PaintableTree, viewport: Size, inputs: &SceneInputs<'_>, paint_ops: &mut usize) -> Option<SceneEmission> {
        let retained = self.prev.as_mut()?;
        if (!retained.scrollable && matches!(inputs.damage, PaintDamage::Nodes(_)))
            || matches!(retained.root_refresh, RootRefresh::Held(at) if at != tree.viewport_scroll)
            || retained.placement_id != inputs.placement_id
            || (retained.scene.viewport, retained.scene.dpi) != (viewport, inputs.dpi)
            || retained.nodes != tree.nodes.len() || retained.content_size != tree.content_size
            || retained.scene.background != crate::painter::list_background(tree)
            || retained.font_gen != inputs.fonts.face_generation()
            || inputs.wheel_listeners != &*retained.listeners || inputs.embedded_frames != &*retained.embedded {
            return None;
        }
        let mut scrolls = Vec::new();
        let matrices;
        let (mut changes, matrix_nodes) = match inputs.damage {
            PaintDamage::Colors(ids) => (Self::repaint_runs(retained, tree, inputs, ids, paint_ops)?, &[][..]),
            PaintDamage::Positions { leaves, transforms } => {
                matrices = Self::position_transforms(tree, inputs, leaves, transforms)?;
                (Self::repaint_runs(retained, tree, inputs, leaves, paint_ops)?, matrices.as_slice())
            }
            PaintDamage::Transforms(ids) => (Vec::new(), ids),
            _ => (Vec::new(), &[][..]),
        };
        let mut root_coverage = None;
        for (i, node) in inputs.damage.scrolls_to_check(&retained.scene).iter().enumerate() {
            let offset = match node.key.scroll_node.checked_sub(1) {
                None => tree.viewport_scroll,
                Some(id) => tree.find(LayoutNodeId(id))?.effective_scroll_offset(),
            };
            let s = node.state;
            if offset == s.offset { continue; }
            if !retained.scrollable && node.key.scroll_node != 0 { return None; }
            if !(s.min.x <= offset.x && offset.x <= s.max.x && s.min.y <= offset.y && offset.y <= s.max.y) {
                return None;
            }
            if let RootRefresh::Scrollbars(at) = retained.root_refresh {
                let old = &retained.scene.blocks[at];
                let mut block = (**old).clone();
                block.items.clear();
                crate::painter_box::scrollbars(tree, 0, viewport, &mut block.items);
                *paint_ops += 1;
                if block.items.len() != old.items.len() { return None; }
                if block.items != old.items {
                    block.local_bounds = Self::span_bounds(viewport, [mark_of(tree, None, 0)], 0, &block.items, inputs);
                    changes.push((at, block));
                }
                root_coverage = Some(i);
            }
            let state = ScrollRangeAndOffset { offset, ..s };
            scrolls.push((i, node.key, state));
        }
        let mut transforms = Vec::new();
        for id in matrix_nodes {
            let target = retained.targets.get(&(id.0, Table::Transform))?.as_ref()?;
            let node = tree.find(*id)?;
            let m = crate::effects::node_paint_transform(node)?;
            if !finite(&m) || crate::effects::is_singular_3d_transform(node) { return None; }
            let TransformOp::Matrix(from) = retained.scene.property_tree.transforms[target.slot as usize].op else {
                return None;
            };
            let to = affine_value(m);
            if to == from { continue; }
            if singular(&from) || singular(&to) { return None; }
            transforms.push((target.slot as usize, target.key, to));
        }
        let mut effects = Vec::new();
        if let PaintDamage::Opacities(nodes) = inputs.damage {
            for id in nodes {
                let target = retained.targets.get(&(id.0, Table::Effect))?.as_ref()?;
                let opacity = tree.find(*id)?.style.box_style.fx.opacity;
                let from = &retained.scene.property_tree.effects[target.slot as usize].value;
                if opacity == from.opacity { continue; }
                if !(0.0..1.0).contains(&opacity) || !(0.0..1.0).contains(&from.opacity) { return None; }
                effects.push((target.slot as usize, target.key, EffectValue { opacity, ..from.clone() }));
            }
        }
        let (tracks, unresolved_tracks) = bind_tracks(inputs.anim_tracks, &retained.targets,
            |id| retained.scene.property_tree.scrolls.iter().any(|s| s.key.scroll_node == id));
        let anim_tracks = (tracks[..] != retained.scene.anim_tracks[..]).then(|| {
            Arc::make_mut(&mut retained.scene).anim_tracks = tracks.into();
            retained.scene.anim_tracks.clone()
        });
        // Validate every move and target before modifying the retained
        // scene. Published snapshots keep their original property values.
        let changed = !scrolls.is_empty() || !effects.is_empty() || !transforms.is_empty();
        let mut delta = (changed || anim_tracks.is_some()).then(|| {
            let (scroll_updates, effect_updates, transform_updates) = if changed {
                let props = Arc::make_mut(&mut Arc::make_mut(&mut retained.scene).property_tree);
                let scrolls = scrolls.into_iter().map(|(i, key, state)| {
                    props.scrolls[i].state = state;
                    (key, state)
                }).collect();
                let effects = effects.into_iter().map(|(i, key, value)| {
                    props.effects[i].value.opacity = value.opacity;
                    (key, value)
                }).collect();
                let transforms = transforms.into_iter().map(|(i, key, value)| {
                    props.transforms[i].op = TransformOp::Matrix(value);
                    (key, value)
                }).collect();
                (scrolls, effects, transforms)
            } else { (Vec::new(), Vec::new(), Vec::new()) };
            SceneDelta::PropertiesOnly {
                transform_updates, clip_updates: Vec::new(), effect_updates, scroll_updates, anim_tracks,
            }
        });
        let blocks = retained.scene.blocks.len();
        let mut stats = EmitStats { blocks, kept_clean: blocks, display_items: retained.display_items, paint_ops: *paint_ops, ..Default::default() };
        let mut ops = Vec::new();
        // Emit replacements in base order. When resources change the only
        // simultaneous repaint here can be the root scrollbar at the end.
        if retained.resource_rev != inputs.resource_rev {
            let revision = |r: &ResourceGenRef| (inputs.resource_gen)(r.resource).max(1);
            for i in 0..blocks {
                if retained.scene.blocks[i].resource_gens.iter().all(|r| r.gen == revision(r)) { continue; }
                let scene = Arc::make_mut(&mut retained.scene);
                let block = &mut Arc::make_mut(&mut scene.blocks)[i];
                let changed = Arc::make_mut(block);
                for r in &mut changed.resource_gens { r.gen = revision(r); }
                self.next_block += 1;
                changed.block_id = PaintBlockId(self.next_block);
                ops.push(BlockSpliceOp::ReplaceRange { start: i as u32, end: i as u32 + 1, blocks: vec![block.clone()] });
            }
            retained.resource_rev = inputs.resource_rev;
        }
        for (i, mut block) in changes {
            self.next_block += 1;
            block.block_id = PaintBlockId(self.next_block);
            retained.prints[i] = fingerprint(&block);
            // A color change can transfer a fill to a different source.
            retained.outputs[retained.runs[i].clone()].fill(Output::Complex);
            let scene = Arc::make_mut(&mut retained.scene);
            let block = Arc::new(block);
            Arc::make_mut(&mut scene.blocks)[i] = block.clone();
            ops.push(BlockSpliceOp::ReplaceRange { start: i as u32, end: i as u32 + 1, blocks: vec![block] });
        }
        if !ops.is_empty() || root_coverage.is_some() {
            stats.kept_clean -= ops.len();
            stats.rebuilt = ops.len();
            let scene = Arc::make_mut(&mut retained.scene);
            if let Some(i) = root_coverage {
                Arc::make_mut(&mut scene.paint_coverage)[i] = coverage(&scene.property_tree.scrolls[i], true);
            }
            if !scene.embedded_surfaces.is_empty() {
                scene.embedded_surfaces = embedded_placements(&scene.blocks, inputs.embedded_frames);
            }
            delta = Some(SceneDelta::PatchBlocks {
                property_tree: scene.property_tree.clone(), ops, wheel_regions: scene.wheel_regions.clone(),
                embedded_surfaces: scene.embedded_surfaces.clone(), anim_tracks: scene.anim_tracks.clone(),
                paint_coverage: scene.paint_coverage.clone(),
            });
        }
        Some(SceneEmission { scene: retained.scene.clone(), delta, unresolved_tracks, stats })
    }

    /// The stacking contexts to rebuild, by box id; `None` is all of them.
    fn dirty(&self, walk: &Walk<'_>, inputs: &SceneInputs<'_>, scroll_sig: Option<u64>) -> Option<FastSet<u32>> {
        let prev = self.prev.as_ref()?;
        let nodes = match inputs.damage {
            PaintDamage::Viewport => &[][..],
            PaintDamage::Nodes(nodes) | PaintDamage::Opacities(nodes) | PaintDamage::Colors(nodes) | PaintDamage::Transforms(nodes) => nodes,
            PaintDamage::All | PaintDamage::Positions { .. } | PaintDamage::Splice { .. } => return None,
        };
        // A change of global paint coordinates can affect a run without
        // changing its source ids. A font generation restamps every run.
        if prev.placement_id != inputs.placement_id || prev.scene.viewport != walk.viewport
            || prev.scene.dpi != inputs.dpi || prev.content_size != walk.tree.content_size
            || prev.font_gen != inputs.fonts.face_generation() || prev.scroll_sig != scroll_sig {
            return None;
        }
        let mut dirty = FastSet::default();
        for node in nodes {
            dirty.insert(node.0);
            dirty.extend([&prev.owner_of, &walk.owner_ids].into_iter().filter_map(|owners| owners.get(&node.0).map(|p| p.context)));
        }
        // A context whose place in its parent's order moved takes its old and new parents
        // with it. Every context is compared, so one pass reaches the fixed point.
        for (owner, edge) in &walk.edges {
            let old = prev.edges.get(owner);
            if old != Some(edge) {
                dirty.extend([Some(*owner), Some(edge.parent), old.map(|old| old.parent)].into_iter().flatten());
            }
        }
        for (owner, old) in &prev.edges {
            if !walk.edges.contains_key(owner) { dirty.extend([*owner, old.parent]); }
        }
        Some(dirty)
    }

    /// The block of `run`, with a placeholder id.
    fn build(
        walk: &Walk<'_>, run: &Run, mut items: Vec<DisplayItem>, texts: &DisplayList, isolate: &[Range<usize>],
        inputs: &SceneInputs<'_>,
    ) -> PaintBlock {
        let inside: Vec<Range<usize>> = isolate.iter()
            .filter(|r| r.start >= run.items.start && r.end <= run.items.end)
            .map(|r| r.start - run.items.start..r.end - run.items.start)
            .collect();
        if !inside.is_empty() { items = crate::frame_isolation::isolate_cross_origin(items, &inside); }

        let local_bounds = Self::local_bounds(walk, run, &items, inputs);
        Self::finish(LayoutBoxId { slot: walk.id(run.owner as u32), gen: 0 }, walk.property(run.state),
            local_bounds, items, texts, inputs)
    }

    fn local_bounds(walk: &Walk<'_>, run: &Run, items: &[DisplayItem], inputs: &SceneInputs<'_>) -> Rect {
        if run.unbounded || inputs.index.own_bounds.len() != walk.tree.nodes.len() {
            UNBOUNDED_INK
        } else {
            Self::span_bounds(walk.viewport, walk.marks[run.marks.clone()].iter().copied(), run.items.start, items, inputs)
        }
    }

    fn span_bounds(viewport: Size, marks: impl IntoIterator<Item = Mark>, start: usize, items: &[DisplayItem], inputs: &SceneInputs<'_>) -> Rect {
        let own = &inputs.index.own_bounds;
        let (mut x0, mut y0, mut x1, mut y1) = (f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
        let mut join = |b: [f32; 4]| (x0, y0, x1, y1) = (x0.min(b[0]), y0.min(b[1]), x1.max(b[2]), y1.max(b[3]));
        for mark in marks {
            match mark.kind {
                MarkKind::Leaf => for node in [mark.node, mark.ink] {
                    if let Some(b) = own.get(node as usize) { join([b.x0, b.y0, b.x1, b.y1]); }
                },
                // The viewport's scrollbars are plain fills along its edges.
                MarkKind::Tail => for item in items.get(mark.at.saturating_sub(start)..).unwrap_or(&[]) {
                    match item {
                        DisplayItem::FillRect { rect, .. } => join([rect.x, rect.y, rect.right(), rect.bottom()]),
                        _ => join([0.0, 0.0, viewport.width, viewport.height]),
                    }
                },
                _ => {}
            }
        }
        if x1 < x0 || y1 < y0 {
            Rect::ZERO
        } else if finite(&[x0, y0, x1, y1]) {
            Rect::new(x0, y0, x1 - x0, y1 - y0)
        } else {
            UNBOUNDED_INK
        }
    }

    fn finish(stacking_owner: LayoutBoxId, property: PropertyRef, local_bounds: Rect, mut items: Vec<DisplayItem>,
        texts: &DisplayList, inputs: &SceneInputs<'_>) -> PaintBlock {
        let mut text = String::new();
        let mut spans: FastMap<TextSpan, TextSpan> = FastMap::default();
        let (mut fonts, mut font_at): (Vec<_>, FastMap<u32, u32>) = (Vec::new(), FastMap::default());
        let (mut resource_gens, mut listed): (Vec<ResourceGenRef>, FastSet<SceneResource>) = (Vec::new(), FastSet::default());
        let (mut planes, mut open_planes): (Vec<Plane3d>, Vec<usize>) = (Vec::new(), Vec::new());
        for (at, item) in items.iter_mut().enumerate() {
            let resource = match item {
                // An offset written into kept ink: the block is repainted when it moves.
                DisplayItem::PushScroll { offset, .. } => {
                    *item = DisplayItem::PushTransform([1.0, 0.0, 0.0, 1.0, -offset.x, -offset.y]);
                    None
                }
                DisplayItem::PopScroll => {
                    *item = DisplayItem::PopTransform;
                    None
                }
                DisplayItem::PushTransform(m) => {
                    if !finite(m) { *m = [0.0; 6]; }
                    None
                }
                DisplayItem::PushTransform3D(t) => {
                    if !finite(&t.matrix) { t.matrix = [0.0; 16]; }
                    None
                }
                DisplayItem::TextRun { span, font_id, .. } => {
                    *span = *spans.entry(*span).or_insert_with(|| {
                        let run_text = texts.text(*span);
                        let start = text.len() as u32;
                        text.push_str(run_text);
                        TextSpan { start, len: run_text.len() as u32 }
                    });
                    *font_id = FontTableId(*font_at.entry(font_id.0).or_insert_with(|| {
                        fonts.push(inputs.fonts.intern_font(texts.font_or_default(*font_id)));
                        fonts.len() as u32 - 1
                    }));
                    None
                }
                DisplayItem::BeginPlane3D(plane) => {
                    let sound = finite(&plane.matrix) && finite(&[plane.bounds.x, plane.bounds.y, plane.bounds.width, plane.bounds.height])
                        && plane.bounds.width >= 0.0 && plane.bounds.height >= 0.0;
                    if !sound { (plane.matrix, plane.bounds) = ([0.0; 16], Rect::ZERO); }
                    open_planes.push(planes.len());
                    let inner = at as u32 + 1;
                    planes.push(Plane3d { matrix: plane.matrix, bounds: plane.bounds, backface_hidden: plane.backface_hidden, items: (inner, inner) });
                    None
                }
                DisplayItem::EndPlane3D => {
                    if let Some(plane) = open_planes.pop() { planes[plane].items.1 = at as u32; }
                    None
                }
                DisplayItem::PushSvgClipPath(clip) => Some(SceneResource::Svg(clip.svg)),
                DisplayItem::PushSvgFilter(filter) => Some(SceneResource::Svg(filter.svg)),
                DisplayItem::PushSvgMask(mask) => Some(SceneResource::Svg(mask.svg)),
                DisplayItem::DrawImage { image, .. } => Some(SceneResource::Image(*image)),
                DisplayItem::FillImage(fill) => Some(match fill.picture {
                    PictureRef::Image(image) => SceneResource::Image(image),
                    PictureRef::Svg(svg) => SceneResource::Svg(svg),
                }),
                DisplayItem::DrawSvg { svg, .. } => Some(SceneResource::Svg(*svg)),
                DisplayItem::DrawCanvas { canvas, .. } => Some(SceneResource::Surface(ExternalSurfaceId::Canvas(*canvas))),
                DisplayItem::DrawVideo { video, .. } => Some(SceneResource::Surface(ExternalSurfaceId::Video(*video))),
                DisplayItem::EmbedSurface { surface_id, .. } => Some(SceneResource::Surface(ExternalSurfaceId::Embedded(*surface_id))),
                _ => None,
            };
            if let Some(resource) = resource.filter(|resource| listed.insert(*resource)) {
                resource_gens.push(ResourceGenRef { resource, gen: (inputs.resource_gen)(resource).max(1) });
            }
        }

        PaintBlock {
            block_id: PaintBlockId(0),
            stacking_owner, property,
            local_bounds, items, text, fonts, resource_gens,
            subplan_3d: (!planes.is_empty()).then(|| Box::new(PaintPlan3d { clip: None, planes })),
        }
    }

    /// Paints `tree` and returns its scene with the delta from the last emitted one.
    pub fn emit(&mut self, tree: &PaintableTree, viewport: Size, inputs: &SceneInputs<'_>) -> SceneEmission {
        let mut paint_ops = 0;
        if !self.verify && matches!(inputs.damage, PaintDamage::Viewport | PaintDamage::Nodes([]) | PaintDamage::Opacities(_)
            | PaintDamage::Colors(_) | PaintDamage::Transforms(_) | PaintDamage::Positions { .. }) {
            if let Some(emission) = self.refresh(tree, viewport, inputs, &mut paint_ops) { return emission; }
        }
        let mut texts = DisplayList::new(viewport, tree.content_size, crate::painter::list_background(tree));
        let prev = self.prev.as_ref();
        let splice_base = prev.and_then(|prev| {
            let PaintDamage::Splice { parent, tail, moved } = inputs.damage else { return None };
            (!self.verify && prev.scene.viewport == viewport && prev.can_splice(tree, inputs, parent, tail, moved))
                .then_some((prev, parent, tail, moved))
        });
        let sources = splice_base.map_or_else(FastMap::default, |(p, parent, tail, _)| p.flow_sources(parent, tail));
        let mut replayed = 0;
        let mut flows = crate::stacking::SceneFlows {
            ranges: Vec::new(),
            replay: &mut |i, ops| {
                let Some(&source) = sources.get(&i) else { return false };
                let start = ops.len();
                for &leaf in source {
                    let Some(op) = leaf.op(tree) else {
                        ops.truncate(start);
                        return false;
                    };
                    ops.push(op);
                }
                replayed += source.len();
                true
            },
        };
        let (ops, anchors) = crate::stacking::build_scene_ops(tree, inputs.index, Some(&mut flows));
        let mut flows = flows.ranges;
        drop(sources);
        #[cfg(test)]
        if replayed != 0 {
            assert_eq!(ops, crate::stacking::build_ops_with(tree, crate::stacking_order::StickyOps::All));
        }
        let (mut isolate, mut marks) = (Vec::new(), Vec::with_capacity(ops.len() + 1));
        let leaves: Box<[_]> = ops.iter().copied().map(Some).chain([None]).map(Leaf::new).collect();
        // Ranges close in stacking order, including nested groups.
        // Exclude scopes, outlines and any other non-replayable sources
        // without scanning a nested group twice.
        let (mut cursor, mut barrier) = (0, 0);
        flows.retain(|(_, range)| {
            let (start, end) = (range.start as usize, range.end as usize);
            if let Some(at) = leaves[cursor..end].iter().rposition(|l| *l == Leaf::Other) {
                barrier = cursor + at + 1;
            }
            cursor = end;
            barrier <= start
        });
        let old_blocks: &[Arc<PaintBlock>] = prev.map_or(&[], |prev| &prev.scene.blocks[..]);
        let mut kept = splice_base.filter(|_| !anchors).map_or_else(Vec::new,
            |(p, parent, tail, moved)| p.splice_runs(tree, parent, tail, moved, &leaves));
        let mut pending = &kept[..];
        let items = crate::painter::build_items_observed(tree, viewport, 0, &mut isolate, &mut texts, &ops,
            &mut |op, at| {
                let k = marks.len();
                marks.push(mark_of(tree, op, at));
                if let Some(skip) = pending.first().filter(|skip| skip.marks.contains(&k)) {
                    if k + 1 == skip.marks.end { pending = &pending[1..]; }
                    return false;
                }
                true
            });
        drop(ops);
        let stacking_ops = marks.len();
        paint_ops += stacking_ops - kept.iter().map(|skip| skip.marks.len()).sum::<usize>();

        let mut ids: Vec<u32> = Vec::with_capacity(tree.nodes.len());
        let mut named = 0;
        for n in &tree.nodes {
            let inherited = n.parent.and_then(|p| ids.get(p).copied()).unwrap_or(NONE);
            named += usize::from(n.id.is_some());
            ids.push(n.id.map_or(inherited, |id| id.0));
        }
        // These maps are addressed only by internal indices. Size them
        // from the previous walk, bounded by the current operation count.
        let sources = prev.map_or(named, |p| p.owner_of.len()).min(named).min(marks.len());
        let runs = old_blocks.len().min(marks.len());
        let scopes = self.keys.len().min(marks.len());
        let held = anchors || inputs.index.has_any_fixed_bg;
        let mut walk = Walk {
            tree, viewport, placement_id: inputs.placement_id, limits: self.limits, marks: &marks,
            previous_keys: &self.keys, next_key: self.next_key, ids,
            keys: FastMap::with_capacity_and_hasher(scopes, Default::default()),
            ordinals: FastMap::with_capacity_and_hasher(scopes, Default::default()),
            owners: vec![NONE; tree.nodes.len()], listeners: inputs.wheel_listeners.iter().map(|(id, _)| id.0).collect(),
            props: PropertyTree::default(), cur: State::default(), stack: Vec::new(), baked: 0, run: None, runs: Vec::with_capacity(runs),
            root: None, scroll_keys: FastMap::default(), held_scrolls: FastSet::default(), shows_only: Vec::new(), all_show_only: held,
            scroll_ink: held, listener_at: FastMap::default(), site_wheels: Vec::new(), targets: FastMap::default(),
            owner_ids: FastMap::with_capacity_and_hasher(sources, Default::default()),
            links: Vec::with_capacity(prev.map_or(sources, |p| p.links.len()).min(marks.len())),
            edges: FastMap::with_capacity_and_hasher(prev.map_or(0, |p| p.edges.len()).min(marks.len()), Default::default()),
        };
        if !walk.walk(&items, &kept, old_blocks) {
            // A new baked scope crossed a retained run. Paint the entire
            // scope together, exactly as for any other structural change.
            drop(walk);
            drop((kept, items, texts, leaves, marks, isolate));
            let mut whole = self.emit(tree, viewport, &SceneInputs { damage: PaintDamage::All, ..*inputs });
            whole.stats.stacking_ops += stacking_ops;
            whole.stats.replayed += replayed;
            whole.stats.paint_ops += paint_ops;
            return whole;
        }
        let scroll_sig = walk.scroll_ink.then(|| {
            let mut h = DefaultHasher::new();
            for item in &items {
                if let DisplayItem::PushScroll { id, offset } = item { (id.0, offset.x.to_bits(), offset.y.to_bits()).hash(&mut h); }
            }
            h.finish()
        });
        let dirty = if anchors { None } else { self.dirty(&walk, inputs, scroll_sig) };

        // Blocks, each kept from the last scene where it can be.
        let old_prints: &[u64] = prev.map_or(&[], |prev| &prev.prints[..]);
        let mut by_sig = prev.filter(|_| dirty.is_some()).map(|p| Occurrences::new(&p.sigs));
        let mut by_print = None;
        let resources_moved = prev.is_some_and(|prev| prev.resource_rev != inputs.resource_rev);
        let mut used = vec![false; old_blocks.len()];
        let mut stats = EmitStats { stacking_ops, replayed, paint_ops, display_items: items.len(), ..Default::default() };
        let mut outputs: Box<[_]> = marks.iter().enumerate().map(|(i, m)| {
            match marks.get(i + 1).map_or(items.len(), |next| next.at) - m.at {
                0 => Output::Empty,
                1 => Output::Single,
                _ => Output::Complex,
            }
        }).collect();
        for skip in &kept {
            let prev = prev.unwrap();
            used[skip.block] = true;
            stats.display_items += old_blocks[skip.block].items.len();
            outputs[skip.marks.clone()].copy_from_slice(&prev.outputs[prev.runs[skip.block].clone()]);
        }
        let count = walk.runs.len();
        let (mut blocks, mut sigs, mut prints) = (Vec::with_capacity(count), Vec::with_capacity(count), Vec::with_capacity(count));
        let (mut item_iter, mut pos) = (items.into_iter(), 0);
        for run in &walk.runs {
            if let Some(slot) = run.retained {
                let old = kept[slot].block;
                if let Some(mut placed) = kept[slot].placed.take() {
                    self.next_block += 1;
                    let block = Arc::make_mut(&mut placed);
                    block.block_id = PaintBlockId(self.next_block);
                    block.local_bounds = Self::local_bounds(&walk, run, &block.items, inputs);
                    prints.push(fingerprint(block));
                    blocks.push(placed);
                    stats.rebuilt += 1;
                    stats.repositioned += 1;
                } else {
                    blocks.push(old_blocks[old].clone());
                    prints.push(old_prints[old]);
                    stats.kept_clean += 1;
                }
                sigs.push(prev.unwrap().sigs[old]);
                continue;
            }
            let owner_id = walk.id(run.owner as u32);
            let mut clean = dirty.as_ref().is_some_and(|dirty| !dirty.contains(&owner_id));
            let sig = {
                let mut h = DefaultHasher::new();
                (owner_id, key_bits(walk.property(run.state)), run.items.len()).hash(&mut h);
                for mark in &marks[run.marks.clone()] {
                    let id = walk.id(mark.node);
                    (mark.kind, id).hash(&mut h);
                    // A mask or a 3D plane can bake several contexts into a
                    // run that belongs to only one of them.
                    if clean && dirty.as_ref().is_some_and(|d| d.contains(&id)
                        || (mark.ink != NONE && d.contains(&walk.id(mark.ink)))) { clean = false; }
                    if mark.bars {
                        // The viewport thumb can move independently of this
                        // run's last stacking signature. Compare its fills.
                        if mark.kind == MarkKind::Tail && prev.is_some_and(|p| matches!(p.root_refresh, RootRefresh::Scrollbars(_))) {
                            clean = false;
                        }
                        let at = tree.nodes.get(mark.node as usize).filter(|_| mark.kind != MarkKind::Tail)
                            .map_or(tree.viewport_scroll, |n| n.effective_scroll_offset());
                        (at.x.to_bits(), at.y.to_bits()).hash(&mut h);
                    }
                }
                h.finish()
            };
            let kept = by_sig.as_mut().and_then(|prior| prior.take(sig, |_| true))
                .filter(|&at| clean && !used[at] && !(resources_moved && !old_blocks[at].resource_gens.is_empty()));
            let (block, print) = match kept {
                Some(at) if !self.verify => {
                    used[at] = true;
                    stats.kept_clean += 1;
                    (old_blocks[at].clone(), old_prints[at])
                }
                _ => {
                    let built = Self::build(&walk, run, take(&mut item_iter, &mut pos, run.items.clone()), &texts, &isolate, inputs);
                    let print = fingerprint(&built);
                    let equal = |at: &usize| !used[*at] && same_content(&old_blocks[*at], &built);
                    let clean = kept.filter(equal);
                    stats.stale += usize::from(kept.is_some() && clean.is_none());
                    let found = clean.or_else(|| {
                        if old_prints.is_empty() { return None; }
                        by_print.get_or_insert_with(|| Occurrences::new(old_prints)).take(print, |at| equal(&at))
                    });
                    let block = match found {
                        Some(at) => {
                            used[at] = true;
                            if clean.is_some() { stats.kept_clean += 1 } else { stats.kept_equal += 1 }
                            old_blocks[at].clone()
                        }
                        None => {
                            self.next_block += 1;
                            stats.rebuilt += 1;
                            Arc::new(PaintBlock { block_id: PaintBlockId(self.next_block), ..built })
                        }
                    };
                    (block, print)
                }
            };
            prints.push(print);
            sigs.push(sig);
            blocks.push(block);
        }
        stats.blocks = blocks.len();

        // Side tables.
        let coverage: Vec<ScrollportCoverage> = walk.props.scrolls.iter().enumerate().map(|(at, node)| {
            let shows_only = walk.all_show_only || walk.shows_only[at] || walk.held_scrolls.contains(&node.key.scroll_node);
            coverage(node, shows_only)
        }).collect();
        let root_id = walk.id(0);
        let mut wheel_regions: Vec<WheelRegion> = inputs.wheel_listeners.iter().filter_map(|&(id, handling)| {
            if id.0 == root_id {
                let rect = Rect::new(0.0, 0.0, viewport.width, viewport.height);
                return Some(WheelRegion { rect, property: PropertyRef::default(), handling });
            }
            let &(node, state, exact) = walk.listener_at.get(&id.0)?;
            let n = &tree.nodes[node];
            // A lifted scroll container clips its content at the padding
            // box. Require it to contain positioned descendants too. The
            // site supplies separate regions for viewport-fixed boxes.
            let clipped = (n.style.is_positioned() || n.style.box_style.establishes_abs_cb())
                && id.0.checked_add(1).is_some_and(|key| walk.scroll_keys.contains_key(&key));
            let (a, b) = (n.border_box, if clipped { n.border_box } else { n.overflow_rect });
            let (x, y) = (a.x.min(b.x), a.y.min(b.y));
            let both = Rect::new(x, y, a.right().max(b.right()) - x, a.bottom().max(b.bottom()) - y);
            let rect = if exact && finite(&[both.x, both.y, both.width, both.height]) { both } else { UNBOUNDED_INK };
            Some(WheelRegion { rect, property: walk.property(state), handling })
        }).collect();
        wheel_regions.extend(walk.site_wheels.iter()
            .map(|&(rect, state)| WheelRegion { rect, property: walk.property(state), handling: WheelHandling::SiteScroll }));
        if anchors {
            // Only the site can evaluate position-visibility while scrolling.
            wheel_regions.push(WheelRegion { rect: Rect::new(0., 0., viewport.width, viewport.height),
                property: PropertyRef::default(), handling: WheelHandling::Cancelable });
        }
        let embedded = embedded_placements(&blocks, inputs.embedded_frames);
        let targets = std::mem::take(&mut walk.targets);
        let (tracks, unresolved_tracks) = bind_tracks(inputs.anim_tracks, &targets, |id| walk.scroll_keys.contains_key(&id));

        let mut held = walk.all_show_only;
        let mut root_held = held || walk.held_scrolls.contains(&0);
        let root_port = walk.root.map(|(_, scroll)| ScrollNodeId(scroll));
        for transform in &walk.props.transforms {
            if let TransformOp::StickyHeld { scrollports, .. } = transform.op {
                held = true;
                // A sticky displacement inside an unchanged inner port
                // does not require repainting a viewport-only scroll.
                if scrollports.contains(&root_port) { root_held = true; break; }
            }
        }
        let scrollable = !held && !walk.scroll_ink && !walk.shows_only.contains(&true);
        let root_refresh = match walk.root {
            Some((_, root)) if !root_held => {
                if !walk.shows_only[root as usize] {
                    RootRefresh::Property
                } else if walk.runs.last().is_some_and(|run| run.marks == (marks.len() - 1..marks.len())) {
                    RootRefresh::Scrollbars(walk.runs.len() - 1)
                } else {
                    RootRefresh::Held(tree.viewport_scroll)
                }
            }
            _ => RootRefresh::Held(tree.viewport_scroll),
        };
        let scene = Arc::new(Scene {
            viewport, dpi: inputs.dpi, background: texts.background, blocks: blocks.into(),
            property_tree: Arc::new(std::mem::take(&mut walk.props)), wheel_regions: wheel_regions.into(),
            embedded_surfaces: embedded, anim_tracks: tracks.into(), paint_coverage: coverage.into(),
        });
        let delta = match prev.filter(|prev| prev.placement_id == inputs.placement_id).map(|prev| &*prev.scene) {
            Some(old) if (old.viewport, old.dpi, old.background) == (scene.viewport, scene.dpi, scene.background) => {
                let same_blocks = old.blocks.len() == scene.blocks.len()
                    && old.blocks.iter().zip(scene.blocks.iter()).all(|(a, b)| Arc::ptr_eq(a, b));
                let same_tables = old.wheel_regions == scene.wheel_regions && old.embedded_surfaces == scene.embedded_surfaces
                    && old.paint_coverage == scene.paint_coverage;
                let same_tracks = old.anim_tracks == scene.anim_tracks;
                let patch = |ops| SceneDelta::PatchBlocks {
                    property_tree: scene.property_tree.clone(), ops, wheel_regions: scene.wheel_regions.clone(),
                    embedded_surfaces: scene.embedded_surfaces.clone(), anim_tracks: scene.anim_tracks.clone(),
                    paint_coverage: scene.paint_coverage.clone(),
                };
                if !(same_blocks && same_tables) {
                    Some(patch(splice(&old.blocks, &scene.blocks)))
                } else if same_tracks && old.property_tree == scene.property_tree {
                    None
                } else if let Some((transform_updates, clip_updates, effect_updates, scroll_updates)) =
                    property_updates(&old.property_tree, &scene.property_tree)
                {
                    let anim_tracks = (!same_tracks).then(|| scene.anim_tracks.clone());
                    Some(SceneDelta::PropertiesOnly { transform_updates, clip_updates, effect_updates, scroll_updates, anim_tracks })
                } else {
                    Some(patch(Vec::new()))
                }
            }
            _ => Some(SceneDelta::Full(scene.clone())),
        };

        let (owner_of, edges) = (std::mem::take(&mut walk.owner_ids), std::mem::take(&mut walk.edges));
        let links = std::mem::take(&mut walk.links);
        let runs = walk.runs.iter().map(|run| run.marks.clone()).collect();
        let keys = std::mem::take(&mut walk.keys);
        let next_key = walk.next_key;
        drop(walk);
        (self.keys, self.next_key) = (keys, next_key);
        self.prev = Some(Retained {
            scene: scene.clone(), display_items: stats.display_items, sigs, prints, owner_of, edges, font_gen: inputs.fonts.face_generation(),
            resource_rev: inputs.resource_rev, scroll_sig, scrollable, root_refresh, placement_id: inputs.placement_id,
            targets, links, runs, leaves, flows: flows.into(), outputs, nodes: tree.nodes.len(), content_size: tree.content_size,
            listeners: inputs.wheel_listeners.into(), embedded: inputs.embedded_frames.into(),
        });
        SceneEmission { scene, delta, unresolved_tracks, stats }
    }
}

#[cfg(test)]
#[path = "scene_tests.rs"]
mod tests;
