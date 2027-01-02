#![forbid(unsafe_code)]
//! What a site publishes for the compositor to draw: immutable paint blocks in paint order, the
//! property tree they sit in, and the commits that replace or patch them.
//!
//! Four identities stay apart. A [`DomNodeKey`] names a document node and a [`LayoutBoxId`] one
//! layout box. A [`PropertyNodeKey`] names a property node across commits; the `*NodeId`
//! indices name it within one tree only. A [`ScrollKey`] and an [`ExternalSurfaceId`] name
//! what the host addresses from outside the document.
//!
//! A block owns its items, its text and its font table: a text run's span and font id index
//! the block itself, so a kept block means the same in every scene that holds it. What spans
//! blocks (transforms, clips, effects, scrolling) lives in the property tree, never in an
//! open `Push` item.
//!
//! A commit names the revision it builds on. [`SceneCommit::validate`] checks what a commit
//! says about itself, [`SceneHead::admits`] checks it against what is installed, and
//! [`Scene::apply`] builds the next scene. A commit that fails any of the three is dropped
//! whole, and the site is asked for a `Full` one.
//!
//! Cost: validation is one pass over what a commit carries. Applying a patch also rebuilds the
//! block list and rechecks its references, O(blocks).

use crate::display_list::{CompositorAnimTrack, CompositorValue, TimelineBinding};
use crate::{
    BlendMode, BorderRadii, CanvasHandle, Color, DisplayItem, FilterOp, FontTableId, ImageHandle, PictureRef, Point,
    Rect, Size, SurfaceId, SvgHandle, TextSpan, VideoHandle,
};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::Arc;

// ---- identities ----

/// A document node, opaque to style and layout: the runtime projects it from its DOM.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DomNodeKey(pub u32);

/// One layout box. A slot is given out again only with a higher `gen`, so a late message for
/// a removed box never reaches the slot's next occupant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LayoutBoxId {
    pub slot: u32,
    pub gen: u32,
}

/// A property node across the commits of one document. Unique among the nodes of its kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PropertyNodeKey(pub u32);

/// Index into [`PropertyTree::transforms`] of one tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TransformNodeId(pub u32);

/// Index into [`PropertyTree::clips`] of one tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ClipNodeId(pub u32);

/// Index into [`PropertyTree::effects`] of one tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EffectNodeId(pub u32);

/// Index into [`PropertyTree::scrolls`] of one tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ScrollNodeId(pub u32);

/// A scroll container of one placement. `scroll_node` zero is the document's own scrollport.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ScrollKey {
    pub placement_id: u64,
    pub scroll_node: u32,
}

/// A surface the host owns and a scene only names. The host issues the handle inside.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ExternalSurfaceId {
    Video(VideoHandle),
    Canvas(CanvasHandle),
    Embedded(SurfaceId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PaintBlockId(pub u64);

/// A font of one catalog generation: host and site resolve it to the same face.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct InternedFontId {
    pub catalog_gen: u64,
    pub index: u32,
}

// ---- limits and errors ----

/// Bounds on one scene, shared by whoever emits it and whoever installs it. An emitter stays
/// inside them: property nesting past the depth is painted into a block's own items instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SceneLimits {
    pub max_blocks: usize,
    /// Nodes per table of a property tree.
    pub max_property_nodes: usize,
    /// Nodes on the path from a property node to its root.
    pub max_property_depth: u32,
    /// Open `Push` items at one point of a block.
    pub max_item_nesting: usize,
    /// Entries of a wheel-region, placement, coverage, animation or update list.
    pub max_list_entries: usize,
    /// Bytes of the blocks' own tables and text.
    pub max_table_bytes: usize,
}

impl SceneLimits {
    /// Four property nodes and eight open items per level of the deepest tree the parser
    /// builds (512 levels), and tables past what a 64 MiB frame can carry.
    pub const DEFAULT: Self = Self {
        max_blocks: 1 << 20,
        max_property_nodes: 1 << 20,
        max_property_depth: 2048,
        max_item_nesting: 4096,
        max_list_entries: 1 << 20,
        max_table_bytes: 256 << 20,
    };
}

impl Default for SceneLimits {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Why a commit or a scene was refused. The `&'static str` names the field or list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SceneError {
    /// More of something than [`SceneLimits`] allows.
    Limit(&'static str),
    /// A coordinate, matrix or range that is not finite.
    NonFinite(&'static str),
    /// A value outside what its field can mean.
    Value(&'static str),
    /// A parent at or after its child: a cycle, or a node that is not there.
    PropertyCycle { table: &'static str, node: u32 },
    /// A node deeper than `max_property_depth`.
    PropertyDepth { table: &'static str, node: u32 },
    /// A key or index that names no node.
    Dangling(&'static str),
    /// Two entries under one key.
    Duplicate(&'static str),
    /// A text run's span leaves its block's text or splits a UTF-8 sequence.
    TextSpan { block: PaintBlockId, start: u32, len: u32 },
    /// A text run names a font past its block's table.
    FontId { block: PaintBlockId, font: u32 },
    /// A block closes what it did not open, or leaves something open.
    Nesting(PaintBlockId),
    /// A block draws a resource it does not list, or lists a generation the commit lacks.
    Resource(PaintBlockId),
    /// Splice ranges out of order, out of the base, or a kept block that is not being moved.
    Splice(&'static str),
    /// Revisions that contradict the kind of delta.
    Revision(&'static str),
}

impl fmt::Display for SceneError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Limit(what) => write!(f, "scene has too many {what}"),
            Self::NonFinite(what) => write!(f, "scene {what} is not finite"),
            Self::Value(what) => write!(f, "scene {what} is out of range"),
            Self::PropertyCycle { table, node } => write!(f, "{table} node {node} does not follow its parent"),
            Self::PropertyDepth { table, node } => write!(f, "{table} node {node} is nested too deep"),
            Self::Dangling(what) => write!(f, "scene {what} names nothing"),
            Self::Duplicate(what) => write!(f, "scene {what} appears twice"),
            Self::TextSpan { block, start, len } => {
                write!(f, "text span {start}+{len} is not a whole UTF-8 slice of block {}", block.0)
            }
            Self::FontId { block, font } => write!(f, "font {font} is not in the table of block {}", block.0),
            Self::Nesting(block) => write!(f, "block {} is not balanced", block.0),
            Self::Resource(block) => write!(f, "block {} misstates its resources", block.0),
            Self::Splice(what) => write!(f, "block splice: {what}"),
            Self::Revision(what) => write!(f, "scene revision: {what}"),
        }
    }
}

impl std::error::Error for SceneError {}

fn finite(what: &'static str, values: &[f32]) -> Result<(), SceneError> {
    if values.iter().all(|v| v.is_finite()) { Ok(()) } else { Err(SceneError::NonFinite(what)) }
}

/// A finite rectangle that is not inside out.
fn rect(what: &'static str, r: Rect) -> Result<(), SceneError> {
    finite(what, &[r.x, r.y, r.width, r.height])?;
    if r.width < 0.0 || r.height < 0.0 { return Err(SceneError::Value(what)); }
    Ok(())
}

fn radii(what: &'static str, r: BorderRadii) -> Result<(), SceneError> {
    finite(what, &[r.tl, r.tr, r.br, r.bl])?;
    if [r.tl, r.tr, r.br, r.bl].into_iter().any(|v| v < 0.0) { return Err(SceneError::Value(what)); }
    Ok(())
}

fn at_most(what: &'static str, len: usize, max: usize) -> Result<(), SceneError> {
    if len > max { Err(SceneError::Limit(what)) } else { Ok(()) }
}

fn filters(what: &'static str, ops: &[FilterOp]) -> Result<(), SceneError> {
    for op in ops {
        match op {
            FilterOp::Blur(sigma) => {
                finite(what, &[*sigma])?;
                if *sigma < 0.0 { return Err(SceneError::Value(what)); }
            }
            FilterOp::ColorMatrix(m) => finite(what, m)?,
            FilterOp::DropShadow { offset, blur, .. } => {
                finite(what, &[offset.x, offset.y, *blur])?;
                if *blur < 0.0 { return Err(SceneError::Value(what)); }
            }
        }
    }
    Ok(())
}

// ---- property tree ----

/// The property nodes painted content sits under; `None` is the placement's root.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct PropertyRef {
    pub transform: Option<PropertyNodeKey>,
    pub clip: Option<PropertyNodeKey>,
    pub effect: Option<PropertyNodeKey>,
}

/// A column-major 4×4 from a node's space to its parent's, in CSS px.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TransformValue {
    pub matrix: [f32; 16],
}

impl TransformValue {
    pub const IDENTITY: Self = Self { matrix: [1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1.] };
}

/// Where a sticky box may come to rest on each side; `None` leaves the side free.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct StickyInsets {
    pub top: Option<f32>,
    pub right: Option<f32>,
    pub bottom: Option<f32>,
    pub left: Option<f32>,
    /// With both insets of an axis in force, the end side wins (right-to-left, bottom-up).
    pub end_wins_x: bool,
    pub end_wins_y: bool,
}

/// Everything a sticky box's displacement depends on besides its scrollports' offsets.
/// Rectangles are in the space of the node's parent, so a sticky ancestor's displacement is
/// already in them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StickyConstraint {
    /// The nearest scrollport of each axis (x, y); `None` leaves the axis unshifted.
    pub scrollports: [Option<ScrollNodeId>; 2],
    /// The border box at its natural position.
    pub natural_rect: Rect,
    /// The rectangle the box stays inside: its containing block less its margins.
    pub containing_rect: Rect,
    pub insets: StickyInsets,
}

/// What a transform node does to its content.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TransformOp {
    /// A CSS transform or perspective. A fixed-position box hangs under the node of its
    /// actual containing block: the viewport's, or a transformed ancestor's.
    Matrix(TransformValue),
    /// Translates by the negated offset of a scroll node.
    Scroll(ScrollNodeId),
    /// A sticky displacement the compositor clamps itself as the scrollports move.
    Sticky(StickyConstraint),
    /// A sticky displacement too entangled to clamp here: `offset` holds until the site's
    /// next commit, and a scroll of these scrollports is the site's to resolve.
    StickyHeld { offset: Point, scrollports: [Option<ScrollNodeId>; 2] },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TransformNode {
    pub key: PropertyNodeKey,
    pub parent: Option<TransformNodeId>,
    pub op: TransformOp,
    /// The content is flattened into this node's plane instead of sharing its parent's 3D
    /// rendering context.
    pub flattens: bool,
    pub backface_hidden: bool,
}

/// A rounded rectangle in the space of the clip node's transform.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClipValue {
    pub rect: Rect,
    pub radii: BorderRadii,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClipNode {
    pub key: PropertyNodeKey,
    pub parent: Option<ClipNodeId>,
    /// The space of `value`.
    pub transform: Option<TransformNodeId>,
    pub value: ClipValue,
}

/// How a group of content goes onto what is under it.
#[derive(Clone, Debug, PartialEq)]
pub struct EffectValue {
    pub opacity: f32,
    pub blend: BlendMode,
    pub isolate: bool,
    /// Applied to the group in order.
    pub filters: Vec<FilterOp>,
    /// Applied in order to what is already painted under the group.
    pub backdrop_filters: Vec<FilterOp>,
}

impl Default for EffectValue {
    fn default() -> Self {
        Self { opacity: 1.0, blend: BlendMode::Normal, isolate: false, filters: Vec::new(), backdrop_filters: Vec::new() }
    }
}

impl EffectValue {
    fn validate(&self) -> Result<(), SceneError> {
        if !(0.0..=1.0).contains(&self.opacity) { return Err(SceneError::Value("effect opacity")); }
        filters("effect filter", &self.filters)?;
        filters("effect backdrop filter", &self.backdrop_filters)
    }

    /// Whether `other` differs only in amounts: the same blend, isolation and filter kinds
    /// in the same order, so a group's place in the paint order and its layers stand.
    fn same_shape(&self, other: &Self) -> bool {
        let kinds = |a: &[FilterOp], b: &[FilterOp]| {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| std::mem::discriminant(a) == std::mem::discriminant(b))
        };
        self.blend == other.blend && self.isolate == other.isolate
            && kinds(&self.filters, &other.filters) && kinds(&self.backdrop_filters, &other.backdrop_filters)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct EffectNode {
    pub key: PropertyNodeKey,
    pub parent: Option<EffectNodeId>,
    /// The space the group is composited in.
    pub transform: Option<TransformNodeId>,
    /// Clips the finished group.
    pub clip: Option<ClipNodeId>,
    pub value: EffectValue,
}

/// A scroll container's legal offsets and where it is. `min` is negative on an axis whose
/// overflow grows to the left or up (right-to-left, `vertical-rl`, reversed flex). The range
/// is the document's own: what a scene has ink for is its [`ScrollportCoverage`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScrollRangeAndOffset {
    pub min: Point,
    pub max: Point,
    pub offset: Point,
}

impl ScrollRangeAndOffset {
    pub fn for_wheel(mut self, axes: [WheelAxis; 2]) -> Self {
        if !axes[0].scrolls() { (self.min.x, self.max.x) = (self.offset.x, self.offset.x); }
        if !axes[1].scrolls() { (self.min.y, self.max.y) = (self.offset.y, self.offset.y); }
        self
    }

    fn validate(&self) -> Result<(), SceneError> {
        finite("scroll range", &[self.min.x, self.min.y, self.max.x, self.max.y, self.offset.x, self.offset.y])?;
        let inside = |min: f32, at: f32, max: f32| min <= at && at <= max;
        if !inside(self.min.x, self.offset.x, self.max.x) || !inside(self.min.y, self.offset.y, self.max.y) {
            return Err(SceneError::Value("scroll range"));
        }
        Ok(())
    }
}

/// Wheel input and chaining are independent. In particular a hidden
/// overflow axis is still scrollable by script and can contain overscroll.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WheelAxis {
    Scroll,
    Contain,
    PassThrough,
    Block,
}

impl WheelAxis {
    pub fn new(scrolls: bool, chains: bool) -> Self {
        match (scrolls, chains) {
            (true, true) => Self::Scroll,
            (true, false) => Self::Contain,
            (false, true) => Self::PassThrough,
            (false, false) => Self::Block,
        }
    }

    pub fn scrolls(self) -> bool { matches!(self, Self::Scroll | Self::Contain) }
    pub fn chains(self) -> bool { matches!(self, Self::Scroll | Self::PassThrough) }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScrollNode {
    pub key: ScrollKey,
    /// Where a delta goes on at an edge.
    pub parent: Option<ScrollNodeId>,
    /// The space of `container`.
    pub transform: Option<TransformNodeId>,
    /// The scrollport.
    pub container: Rect,
    pub state: ScrollRangeAndOffset,
    /// Wheel handling on each axis (x, y), independent of the CSSOM range.
    pub wheel: [WheelAxis; 2],
}

impl ScrollNode {
    pub fn wheel_range(&self) -> ScrollRangeAndOffset { self.state.for_wheel(self.wheel) }
}

/// The transforms, clips, effects and scroll containers of one scene. In each table a node
/// follows its parent, and a transform node follows the space of the scroll nodes it reads,
/// so one pass in index order evaluates the tree and no cycle can be written down.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PropertyTree {
    pub transforms: Vec<TransformNode>,
    pub clips: Vec<ClipNode>,
    pub effects: Vec<EffectNode>,
    pub scrolls: Vec<ScrollNode>,
}

/// Checks one table's parent links and depths in a single pass.
fn check_parents(
    table: &'static str, parents: impl Iterator<Item = Option<u32>>, limits: &SceneLimits,
) -> Result<(), SceneError> {
    let mut depths: Vec<u32> = Vec::new();
    for (node, parent) in parents.enumerate() {
        let node = node as u32;
        let depth = match parent {
            None => 1,
            Some(parent) if parent < node => depths[parent as usize] + 1,
            Some(_) => return Err(SceneError::PropertyCycle { table, node }),
        };
        if depth > limits.max_property_depth { return Err(SceneError::PropertyDepth { table, node }); }
        depths.push(depth);
    }
    Ok(())
}

fn in_table(what: &'static str, index: Option<u32>, len: usize) -> Result<(), SceneError> {
    if index.is_some_and(|i| i as usize >= len) { Err(SceneError::Dangling(what)) } else { Ok(()) }
}

impl PropertyTree {
    /// Checks every table: sizes, parent order and depth, references between tables, unique
    /// keys and finite values. `placement_id` is the placement the scroll nodes must belong to.
    pub fn validate(&self, placement_id: u64, limits: &SceneLimits) -> Result<(), SceneError> {
        for len in [self.transforms.len(), self.clips.len(), self.effects.len(), self.scrolls.len()] {
            at_most("property nodes", len, limits.max_property_nodes)?;
        }
        check_parents("transform", self.transforms.iter().map(|n| n.parent.map(|p| p.0)), limits)?;
        check_parents("clip", self.clips.iter().map(|n| n.parent.map(|p| p.0)), limits)?;
        check_parents("effect", self.effects.iter().map(|n| n.parent.map(|p| p.0)), limits)?;
        check_parents("scroll", self.scrolls.iter().map(|n| n.parent.map(|p| p.0)), limits)?;

        let mut keys = HashSet::with_capacity(self.transforms.len());
        for (at, node) in self.transforms.iter().enumerate() {
            if !keys.insert(node.key) { return Err(SceneError::Duplicate("transform key")); }
            // A scroll node's own space must already be evaluated when a transform reads it.
            let reads = |scroll: Option<ScrollNodeId>| -> Result<(), SceneError> {
                let Some(scroll) = scroll else { return Ok(()) };
                let node = self.scrolls.get(scroll.0 as usize).ok_or(SceneError::Dangling("transform scroll node"))?;
                if node.transform.is_some_and(|space| space.0 as usize >= at) {
                    return Err(SceneError::PropertyCycle { table: "transform", node: at as u32 });
                }
                Ok(())
            };
            match &node.op {
                TransformOp::Matrix(value) => finite("transform", &value.matrix)?,
                TransformOp::Scroll(scroll) => reads(Some(*scroll))?,
                TransformOp::Sticky(sticky) => {
                    rect("sticky rectangle", sticky.natural_rect)?;
                    rect("sticky rectangle", sticky.containing_rect)?;
                    let i = sticky.insets;
                    for inset in [i.top, i.right, i.bottom, i.left].into_iter().flatten() {
                        finite("sticky inset", &[inset])?;
                    }
                    for port in sticky.scrollports { reads(port)?; }
                }
                TransformOp::StickyHeld { offset, scrollports } => {
                    finite("sticky offset", &[offset.x, offset.y])?;
                    for port in *scrollports { reads(port)?; }
                }
            }
        }
        keys.clear();
        for node in &self.clips {
            if !keys.insert(node.key) { return Err(SceneError::Duplicate("clip key")); }
            in_table("clip transform", node.transform.map(|t| t.0), self.transforms.len())?;
            rect("clip", node.value.rect)?;
            radii("clip radii", node.value.radii)?;
        }
        keys.clear();
        for node in &self.effects {
            if !keys.insert(node.key) { return Err(SceneError::Duplicate("effect key")); }
            in_table("effect transform", node.transform.map(|t| t.0), self.transforms.len())?;
            in_table("effect clip", node.clip.map(|c| c.0), self.clips.len())?;
            node.value.validate()?;
        }
        let mut scroll_keys = HashSet::with_capacity(self.scrolls.len());
        for node in &self.scrolls {
            if node.key.placement_id != placement_id { return Err(SceneError::Dangling("scroll placement")); }
            if !scroll_keys.insert(node.key.scroll_node) { return Err(SceneError::Duplicate("scroll key")); }
            in_table("scroll transform", node.transform.map(|t| t.0), self.transforms.len())?;
            rect("scrollport", node.container)?;
            node.state.validate()?;
        }
        Ok(())
    }
}

/// Where each key sits in one tree. Derived when a scene is installed, never sent.
#[derive(Clone, Debug, Default)]
pub struct PropertyIndex {
    transforms: HashMap<PropertyNodeKey, u32>,
    clips: HashMap<PropertyNodeKey, u32>,
    effects: HashMap<PropertyNodeKey, u32>,
    scrolls: HashMap<ScrollKey, u32>,
}

impl PropertyIndex {
    pub fn new(tree: &PropertyTree) -> Self {
        Self {
            transforms: tree.transforms.iter().map(|n| n.key).zip(0u32..).collect(),
            clips: tree.clips.iter().map(|n| n.key).zip(0u32..).collect(),
            effects: tree.effects.iter().map(|n| n.key).zip(0u32..).collect(),
            scrolls: tree.scrolls.iter().map(|n| n.key).zip(0u32..).collect(),
        }
    }

    pub fn transform(&self, key: PropertyNodeKey) -> Option<TransformNodeId> {
        self.transforms.get(&key).copied().map(TransformNodeId)
    }

    pub fn clip(&self, key: PropertyNodeKey) -> Option<ClipNodeId> {
        self.clips.get(&key).copied().map(ClipNodeId)
    }

    pub fn effect(&self, key: PropertyNodeKey) -> Option<EffectNodeId> {
        self.effects.get(&key).copied().map(EffectNodeId)
    }

    pub fn scroll(&self, key: ScrollKey) -> Option<ScrollNodeId> {
        self.scrolls.get(&key).copied().map(ScrollNodeId)
    }

    /// Whether every node `property` names is in the tree.
    pub fn resolves(&self, property: &PropertyRef) -> bool {
        property.transform.is_none_or(|key| self.transforms.contains_key(&key))
            && property.clip.is_none_or(|key| self.clips.contains_key(&key))
            && property.effect.is_none_or(|key| self.effects.contains_key(&key))
    }
}

// ---- paint blocks ----

/// One paint step of a block. A text run's span is bytes of [`PaintBlock::text`] and its font
/// id an index into [`PaintBlock::fonts`]. A block holds no `PushScroll`: an offset written
/// into kept ink goes stale, so scrolling is a [`TransformOp::Scroll`] node.
pub type PaintItem = DisplayItem;

/// Something a block draws that is stored outside it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SceneResource {
    Image(ImageHandle),
    Svg(SvgHandle),
    Surface(ExternalSurfaceId),
}

/// A resource a block draws, at the resource revision that last put it: an image's or a
/// picture's content, a host surface's incarnation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ResourceGenRef {
    pub resource: SceneResource,
    pub gen: u64,
}

/// One plane of a block's 3D rendering context.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Plane3d {
    /// Column-major: the plane's local space (z = 0) to the context's, perspective included.
    pub matrix: [f32; 16],
    pub bounds: Rect,
    pub backface_hidden: bool,
    /// The block's items `items.0..items.1` drawn in this plane.
    pub items: (u32, u32),
}

/// The planes of a block's 3D rendering context in paint order, as painting and hit-testing
/// both split and sort them.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PaintPlan3d {
    /// The context's clip in the block's space.
    pub clip: Option<Rect>,
    pub planes: Vec<Plane3d>,
}

/// A run of paint that is replaced or kept whole.
#[derive(Clone, Debug, PartialEq)]
pub struct PaintBlock {
    pub block_id: PaintBlockId,
    /// The box whose stacking context this paint belongs to.
    pub stacking_owner: LayoutBoxId,
    pub property: PropertyRef,
    /// Conservative bounds of the items, in the block's own space.
    pub local_bounds: Rect,
    pub items: Vec<PaintItem>,
    /// The characters of the block's text runs, back to back.
    pub text: String,
    /// The fonts of the block's text runs, each once.
    pub fonts: Vec<InternedFontId>,
    /// Every image, picture and host surface the items draw, each once.
    pub resource_gens: Vec<ResourceGenRef>,
    pub subplan_3d: Option<Box<PaintPlan3d>>,
}

/// What closes an open item.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Open {
    Clip,
    Filter,
    Opacity,
    Mask { sourced: bool },
    Group,
    Transform,
    Transform3D,
    Scene3D,
    Plane3D,
}

impl PaintBlock {
    /// The text of `span`; empty when the span is out of the block's text or splits a character.
    pub fn text(&self, span: TextSpan) -> &str {
        let Some(end) = span.start.checked_add(span.len) else { return "" };
        self.text.get(span.start as usize..end as usize).unwrap_or("")
    }

    pub fn font(&self, id: FontTableId) -> Option<InternedFontId> {
        self.fonts.get(id.0 as usize).copied()
    }

    /// Bytes of the block's own tables and text. Boxed item payloads are not counted.
    pub fn table_bytes(&self) -> usize {
        use std::mem::size_of;
        self.items.len().saturating_mul(size_of::<PaintItem>())
            .saturating_add(self.text.len())
            .saturating_add(self.fonts.len().saturating_mul(size_of::<InternedFontId>()))
            .saturating_add(self.resource_gens.len().saturating_mul(size_of::<ResourceGenRef>()))
            .saturating_add(self.subplan_3d.as_ref().map_or(0, |plan| plan.planes.len().saturating_mul(size_of::<Plane3d>())))
    }

    /// Checks the block against itself: balanced items, text spans and fonts inside its own
    /// tables, finite transforms, every drawn resource listed, a 3D plan inside its items.
    pub fn validate(&self, limits: &SceneLimits) -> Result<(), SceneError> {
        let id = self.block_id;
        rect("block bounds", self.local_bounds)?;
        let mut listed = HashSet::with_capacity(self.resource_gens.len());
        for entry in &self.resource_gens {
            if entry.gen == 0 || !listed.insert(entry.resource) { return Err(SceneError::Resource(id)); }
        }
        let draws = |resource: SceneResource| {
            if listed.contains(&resource) { Ok(()) } else { Err(SceneError::Resource(id)) }
        };
        let mut open: Vec<Open> = Vec::new();
        for item in &self.items {
            let (opens, closes) = match item {
                DisplayItem::PushClip { .. } | DisplayItem::PushClipShape(_) => (Some(Open::Clip), None),
                DisplayItem::PushSvgClipPath(clip) => {
                    draws(SceneResource::Svg(clip.svg))?;
                    (Some(Open::Clip), None)
                }
                DisplayItem::PopClip => (None, Some(Open::Clip)),
                DisplayItem::PushFilter(_) => (Some(Open::Filter), None),
                DisplayItem::PushSvgFilter(filter) => {
                    draws(SceneResource::Svg(filter.svg))?;
                    (Some(Open::Filter), None)
                }
                DisplayItem::PopFilter => (None, Some(Open::Filter)),
                DisplayItem::PushOpacity(_) => (Some(Open::Opacity), None),
                DisplayItem::PopOpacity => (None, Some(Open::Opacity)),
                DisplayItem::PushMask { .. } => (Some(Open::Mask { sourced: false }), None),
                DisplayItem::PushSvgMask(mask) => {
                    draws(SceneResource::Svg(mask.svg))?;
                    (Some(Open::Mask { sourced: true }), None)
                }
                DisplayItem::MaskSource { .. } => {
                    match open.last_mut() {
                        Some(Open::Mask { sourced }) if !*sourced => *sourced = true,
                        _ => return Err(SceneError::Nesting(id)),
                    }
                    (None, None)
                }
                DisplayItem::PopMask => {
                    if !matches!(open.pop(), Some(Open::Mask { .. })) { return Err(SceneError::Nesting(id)); }
                    (None, None)
                }
                DisplayItem::PushGroup { .. } => (Some(Open::Group), None),
                DisplayItem::PopGroup => (None, Some(Open::Group)),
                DisplayItem::PushTransform(m) => {
                    finite("item transform", m)?;
                    (Some(Open::Transform), None)
                }
                DisplayItem::PopTransform => (None, Some(Open::Transform)),
                DisplayItem::PushTransform3D(t) => {
                    finite("item transform", &t.matrix)?;
                    (Some(Open::Transform3D), None)
                }
                DisplayItem::PopTransform3D => (None, Some(Open::Transform3D)),
                DisplayItem::PushScene3D => (Some(Open::Scene3D), None),
                DisplayItem::PopScene3D => (None, Some(Open::Scene3D)),
                DisplayItem::BeginPlane3D(plane) => {
                    finite("item transform", &plane.matrix)?;
                    rect("plane bounds", plane.bounds)?;
                    (Some(Open::Plane3D), None)
                }
                DisplayItem::EndPlane3D => (None, Some(Open::Plane3D)),
                DisplayItem::PushScroll { .. } | DisplayItem::PopScroll => return Err(SceneError::Value("block scroll item")),
                DisplayItem::TextRun { span, font_id, .. } => {
                    let whole = span.start.checked_add(span.len)
                        .is_some_and(|end| self.text.get(span.start as usize..end as usize).is_some());
                    if !whole { return Err(SceneError::TextSpan { block: id, start: span.start, len: span.len }); }
                    if font_id.0 as usize >= self.fonts.len() { return Err(SceneError::FontId { block: id, font: font_id.0 }); }
                    (None, None)
                }
                DisplayItem::DrawImage { image, .. } => {
                    draws(SceneResource::Image(*image))?;
                    (None, None)
                }
                DisplayItem::FillImage(fill) => {
                    draws(match fill.picture {
                        PictureRef::Image(image) => SceneResource::Image(image),
                        PictureRef::Svg(svg) => SceneResource::Svg(svg),
                    })?;
                    (None, None)
                }
                DisplayItem::DrawSvg { svg, .. } => {
                    draws(SceneResource::Svg(*svg))?;
                    (None, None)
                }
                DisplayItem::DrawCanvas { canvas, .. } => {
                    draws(SceneResource::Surface(ExternalSurfaceId::Canvas(*canvas)))?;
                    (None, None)
                }
                DisplayItem::DrawVideo { video, .. } => {
                    draws(SceneResource::Surface(ExternalSurfaceId::Video(*video)))?;
                    (None, None)
                }
                DisplayItem::EmbedSurface { surface_id, .. } => {
                    draws(SceneResource::Surface(ExternalSurfaceId::Embedded(*surface_id)))?;
                    (None, None)
                }
                DisplayItem::BackdropFilter(_) | DisplayItem::SetImageRendering { .. } | DisplayItem::FillRect { .. }
                | DisplayItem::FillGradient(_) | DisplayItem::BoxShadow(_) | DisplayItem::Border(_)
                | DisplayItem::SurfaceHitRegion { .. } | DisplayItem::FormControl(_) => (None, None),
            };
            if let Some(closes) = closes {
                if open.pop() != Some(closes) { return Err(SceneError::Nesting(id)); }
            }
            if let Some(opens) = opens {
                if open.len() >= limits.max_item_nesting { return Err(SceneError::Limit("open items")); }
                open.push(opens);
            }
        }
        if !open.is_empty() { return Err(SceneError::Nesting(id)); }
        if let Some(plan) = &self.subplan_3d {
            if let Some(clip) = plan.clip { rect("3D clip", clip)?; }
            for plane in &plan.planes {
                finite("plane transform", &plane.matrix)?;
                rect("plane bounds", plane.bounds)?;
                if plane.items.0 > plane.items.1 || plane.items.1 as usize > self.items.len() {
                    return Err(SceneError::Dangling("plane items"));
                }
            }
        }
        Ok(())
    }
}

// ---- scene ----

/// Whether the site hears of a wheel over a region before the compositor scrolls.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WheelHandling {
    /// A listener may cancel it: the compositor sends the wheel and scrolls by what the site
    /// leaves over.
    Cancelable,
    /// A listener only observes: the compositor scrolls at once and still sends the wheel.
    Observed,
    /// The site owns a scrollport whose axes and limits are absent from this scene.
    SiteScroll,
}

/// Where a wheel is the site's business. Outside every region the compositor scrolls alone.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WheelRegion {
    /// In the space of `property`, so it follows that node's scrolling and animation.
    pub rect: Rect,
    pub property: PropertyRef,
    pub handling: WheelHandling,
}

/// A child document's surface in a scene. Its geometry is local: where it lands on screen
/// follows `property` as the compositor scrolls and animates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EmbeddedSurfacePlacement {
    pub surface_id: SurfaceId,
    /// The child document in the parent's frame tree.
    pub frame_id: u64,
    /// The content box, in the space of `property`.
    pub content_rect: Rect,
    pub clip_radii: BorderRadii,
    pub property: PropertyRef,
    /// The block that draws it, which gives its place in the paint order.
    pub block: PaintBlockId,
    pub hit_test_exempt: bool,
}

/// The part of one scroll container's content a scene has ink for. Scrolling past it stays
/// legal inside the container's range; it asks the site for more.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScrollportCoverage {
    pub key: ScrollKey,
    /// In the container's scrolled content space.
    pub covered: Rect,
}

/// Everything the compositor draws for one placement at one revision. A track's `node` is
/// the [`PropertyNodeKey`] of the node its values drive, and a timeline's `scroller_node`
/// the `scroll_node` of a [`ScrollKey`].
#[derive(Clone, Debug, PartialEq)]
pub struct Scene {
    pub viewport: Size,
    pub dpi: f32,
    pub background: Color,
    /// The viewport's scrollbars. No block paints them.
    pub scrollbars: crate::Scrollbars,
    /// In paint order.
    pub blocks: Arc<[Arc<PaintBlock>]>,
    pub property_tree: Arc<PropertyTree>,
    pub wheel_regions: Arc<[WheelRegion]>,
    pub embedded_surfaces: Arc<[EmbeddedSurfacePlacement]>,
    pub anim_tracks: Arc<[CompositorAnimTrack]>,
    pub paint_coverage: Arc<[ScrollportCoverage]>,
}

impl Default for Scene {
    fn default() -> Self {
        Self {
            viewport: Size::ZERO, dpi: 1.0, background: Color::TRANSPARENT, scrollbars: Default::default(), blocks: Arc::from([]),
            property_tree: Arc::default(), wheel_regions: Arc::from([]), embedded_surfaces: Arc::from([]),
            anim_tracks: Arc::from([]), paint_coverage: Arc::from([]),
        }
    }
}

/// A cubic Bezier easing with its x control points inside the unit interval.
fn curve(c: [f32; 4]) -> bool {
    (0.0..=1.0).contains(&c[0]) && (0.0..=1.0).contains(&c[2]) && c[1].is_finite() && c[3].is_finite()
}

/// A track against the tree it drives: sound timing and keyframes, a target of the kind its
/// values need, a scroller that exists.
fn check_track(track: &CompositorAnimTrack, placement_id: u64, tree: &PropertyTree, index: &PropertyIndex) -> Result<(), SceneError> {
    const WHAT: &str = "animation track";
    let scroller = |node: u32, start: f32, end: f32| {
        if !(end - start).is_finite() || start == end { return Err(SceneError::Value(WHAT)); }
        index.scroll(ScrollKey { placement_id, scroll_node: node }).map(drop).ok_or(SceneError::Dangling("animation scroller"))
    };
    match track.timeline {
        TimelineBinding::DocumentTime => {}
        TimelineBinding::ScrollTimeline { scroller_node, start_px, end_px, .. }
        | TimelineBinding::ViewTimeline { scroller_node, start_px, end_px, .. } => scroller(scroller_node, start_px, end_px)?,
    }
    if !track.elapsed_ms.is_finite() || !track.duration_ms.is_finite() || !track.playback_rate.is_finite()
        || track.iterations.is_some_and(|n| !n.is_finite()) {
        return Err(SceneError::NonFinite(WHAT));
    }
    if track.duration_ms <= 0.0 || track.iterations.is_some_and(|n| n <= 0.0) || !curve(track.easing)
        || track.keyframes.len() < 2 {
        return Err(SceneError::Value(WHAT));
    }
    let key = PropertyNodeKey(track.node);
    let mut last: Option<&crate::display_list::CompositorKeyframe> = None;
    for frame in &track.keyframes {
        let ordered = last.is_none_or(|prev| prev.offset <= frame.offset
            && std::mem::discriminant(&prev.value) == std::mem::discriminant(&frame.value));
        if !(0.0..=1.0).contains(&frame.offset) || !curve(frame.easing) || !ordered { return Err(SceneError::Value(WHAT)); }
        let driven = match frame.value {
            CompositorValue::Transform(m) => {
                finite(WHAT, &m)?;
                index.transform(key).is_some_and(|at| matches!(tree.transforms[at.0 as usize].op, TransformOp::Matrix(_)))
            }
            CompositorValue::Opacity(a) => {
                if !(0.0..=1.0).contains(&a) { return Err(SceneError::Value(WHAT)); }
                index.effect(key).is_some()
            }
            CompositorValue::ClipPath(r, c) => {
                finite(WHAT, &[r.x, r.y, r.width, r.height, c.tl, c.tr, c.br, c.bl])?;
                index.clip(key).is_some()
            }
            CompositorValue::Filter(op) => {
                filters(WHAT, &[op])?;
                index.effect(key).is_some()
            }
        };
        if !driven { return Err(SceneError::Dangling("animation target")); }
        last = Some(frame);
    }
    Ok(())
}

impl Scene {
    /// Checks the whole scene: its tree, every block, and every reference between them.
    pub fn validate(&self, placement_id: u64, limits: &SceneLimits) -> Result<(), SceneError> {
        finite("viewport", &[self.viewport.width, self.viewport.height, self.dpi])?;
        if self.viewport.width < 0.0 || self.viewport.height < 0.0 || self.dpi <= 0.0 {
            return Err(SceneError::Value("viewport"));
        }
        if !self.scrollbars.is_valid() { return Err(SceneError::Value("scrollbars")); }
        self.property_tree.validate(placement_id, limits)?;
        check_blocks(self.blocks.iter(), limits)?;
        self.check_links(placement_id, limits)
    }

    /// Checks what the scene's parts say of each other, without reading any block's items:
    /// unique block ids, property references that resolve, placements, coverage and tracks.
    fn check_links(&self, placement_id: u64, limits: &SceneLimits) -> Result<(), SceneError> {
        at_most("blocks", self.blocks.len(), limits.max_blocks)?;
        let index = PropertyIndex::new(&self.property_tree);
        let mut ids = HashSet::with_capacity(self.blocks.len());
        for block in self.blocks.iter() {
            if !ids.insert(block.block_id) { return Err(SceneError::Duplicate("block id")); }
            if !index.resolves(&block.property) { return Err(SceneError::Dangling("block property")); }
        }
        check_tables(&self.wheel_regions, &self.embedded_surfaces, &self.paint_coverage, limits)?;
        if self.wheel_regions.iter().any(|region| !index.resolves(&region.property)) {
            return Err(SceneError::Dangling("wheel region property"));
        }
        for placed in self.embedded_surfaces.iter() {
            if !index.resolves(&placed.property) { return Err(SceneError::Dangling("embedded surface property")); }
            if !ids.contains(&placed.block) { return Err(SceneError::Dangling("embedded surface block")); }
        }
        if self.paint_coverage.iter().any(|c| index.scroll(c.key).is_none()) {
            return Err(SceneError::Dangling("coverage scroll node"));
        }
        at_most("animation tracks", self.anim_tracks.len(), limits.max_list_entries)?;
        for track in self.anim_tracks.iter() {
            check_track(track, placement_id, &self.property_tree, &index)?;
        }
        Ok(())
    }

    /// Apply a property delta after [`SceneCommit::validate`]. A compositor
    /// can reuse its index while the property tree keeps its shape. Check
    /// every reference before writing so that refusal leaves even a uniquely
    /// owned tree intact. Other readers keep their immutable snapshot.
    pub fn update_properties(&mut self, placement_id: u64, delta: &SceneDelta, limits: &SceneLimits,
        index: Option<&PropertyIndex>) -> Result<(), SceneError> {
        let SceneDelta::PropertiesOnly { transform_updates, clip_updates, effect_updates, scroll_updates, anim_tracks } = delta
            else { return Err(SceneError::Value("property delta")) };
        let tree = &self.property_tree;
        // Tracks can reference nodes outside this update. Bind new ones
        // against the scene itself, independent of the supplied index.
        let fresh;
        let index = if let Some(index) = index.filter(|_| anim_tracks.as_ref().is_none_or(|t| t.is_empty())) {
            index
        } else {
            fresh = PropertyIndex::new(tree);
            &fresh
        };
        for (key, _) in transform_updates {
            let node = index.transform(*key).and_then(|at| tree.transforms.get(at.0 as usize))
                .filter(|n| n.key == *key).ok_or(SceneError::Dangling("transform update"))?;
            if !matches!(node.op, TransformOp::Matrix(_)) { return Err(SceneError::Value("transform update")); }
        }
        for (key, _) in clip_updates {
            index.clip(*key).and_then(|at| tree.clips.get(at.0 as usize))
                .filter(|n| n.key == *key).ok_or(SceneError::Dangling("clip update"))?;
        }
        for (key, value) in effect_updates {
            let node = index.effect(*key).and_then(|at| tree.effects.get(at.0 as usize))
                .filter(|n| n.key == *key).ok_or(SceneError::Dangling("effect update"))?;
            if !node.value.same_shape(value) { return Err(SceneError::Value("effect update")); }
        }
        for (key, _) in scroll_updates {
            index.scroll(*key).and_then(|at| tree.scrolls.get(at.0 as usize))
                .filter(|n| n.key == *key).ok_or(SceneError::Dangling("scroll update"))?;
        }
        if let Some(tracks) = anim_tracks {
            at_most("animation tracks", tracks.len(), limits.max_list_entries)?;
            for track in tracks.iter() { check_track(track, placement_id, tree, index)?; }
            self.anim_tracks = tracks.clone();
        }
        if transform_updates.is_empty() && clip_updates.is_empty() && effect_updates.is_empty() && scroll_updates.is_empty() {
            return Ok(());
        }
        let tree = Arc::make_mut(&mut self.property_tree);
        for (key, value) in transform_updates { tree.transforms[index.transforms[key] as usize].op = TransformOp::Matrix(*value); }
        for (key, value) in clip_updates { tree.clips[index.clips[key] as usize].value = *value; }
        for (key, value) in effect_updates { tree.effects[index.effects[key] as usize].value.clone_from(value); }
        for (key, state) in scroll_updates { tree.scrolls[index.scrolls[key] as usize].state = *state; }
        Ok(())
    }

    /// The scene `delta` describes on top of this one. The base is left as it was: a refused
    /// delta installs nothing.
    pub fn apply(&self, placement_id: u64, delta: &SceneDelta, limits: &SceneLimits) -> Result<Scene, SceneError> {
        match delta {
            SceneDelta::Full(scene) => Ok(Scene::clone(scene)),
            SceneDelta::PropertiesOnly { .. } => {
                let mut next = self.clone();
                next.update_properties(placement_id, delta, limits, None)?;
                Ok(next)
            }
            SceneDelta::PatchBlocks { property_tree, ops, wheel_regions, embedded_surfaces, anim_tracks, paint_coverage } => {
                let base = &self.blocks;
                // Only a block some range takes out may be put back elsewhere.
                let mut taken: HashMap<PaintBlockId, &Arc<PaintBlock>> = HashMap::new();
                for op in ops {
                    if let BlockSpliceOp::ReplaceRange { start, end, .. } = op {
                        let range = base.get(*start as usize..*end as usize).ok_or(SceneError::Splice("range leaves the base"))?;
                        taken.extend(range.iter().map(|block| (block.block_id, block)));
                    }
                }
                let mut blocks: Vec<Arc<PaintBlock>> = Vec::with_capacity(base.len());
                let mut cursor = 0usize;
                for op in ops {
                    match op {
                        BlockSpliceOp::ReplaceRange { start, end, blocks: new } => {
                            let (start, end) = (*start as usize, *end as usize);
                            if start < cursor || end < start { return Err(SceneError::Splice("ranges out of order")); }
                            blocks.extend_from_slice(&base[cursor..start]);
                            blocks.extend(new.iter().cloned());
                            cursor = end;
                        }
                        BlockSpliceOp::KeepBlock(id) => {
                            let block = taken.remove(id).ok_or(SceneError::Splice("kept block is not being moved"))?;
                            blocks.push(block.clone());
                        }
                    }
                }
                blocks.extend_from_slice(&base[cursor..]);
                let next = Scene {
                    blocks: blocks.into(), property_tree: property_tree.clone(), wheel_regions: wheel_regions.clone(),
                    embedded_surfaces: embedded_surfaces.clone(), anim_tracks: anim_tracks.clone(),
                    paint_coverage: paint_coverage.clone(), ..self.clone()
                };
                next.check_links(placement_id, limits)?;
                Ok(next)
            }
        }
    }
}

/// Checks each block against itself, and the blocks' tables against the byte limit.
fn check_blocks<'a>(blocks: impl Iterator<Item = &'a Arc<PaintBlock>>, limits: &SceneLimits) -> Result<(), SceneError> {
    let mut bytes = 0usize;
    for block in blocks {
        block.validate(limits)?;
        bytes = bytes.saturating_add(block.table_bytes());
        at_most("block bytes", bytes, limits.max_table_bytes)?;
    }
    Ok(())
}

/// A block cannot draw a generation later than the resources its commit stands on.
fn check_resource_gens<'a>(mut blocks: impl Iterator<Item = &'a Arc<PaintBlock>>, resource_rev: u64) -> Result<(), SceneError> {
    match blocks.find(|block| block.resource_gens.iter().any(|entry| entry.gen > resource_rev)) {
        Some(block) => Err(SceneError::Resource(block.block_id)),
        None => Ok(()),
    }
}

/// The geometry of a scene's side tables, and one entry per surface and per scroll container.
fn check_tables(
    wheel_regions: &[WheelRegion], embedded_surfaces: &[EmbeddedSurfacePlacement], paint_coverage: &[ScrollportCoverage],
    limits: &SceneLimits,
) -> Result<(), SceneError> {
    at_most("wheel regions", wheel_regions.len(), limits.max_list_entries)?;
    at_most("embedded surfaces", embedded_surfaces.len(), limits.max_list_entries)?;
    at_most("coverage entries", paint_coverage.len(), limits.max_list_entries)?;
    for region in wheel_regions { rect("wheel region", region.rect)?; }
    let mut surfaces = HashSet::with_capacity(embedded_surfaces.len());
    for placed in embedded_surfaces {
        if placed.surface_id == SurfaceId::LOCAL { return Err(SceneError::Value("embedded surface")); }
        if !surfaces.insert(placed.surface_id) { return Err(SceneError::Duplicate("embedded surface")); }
        rect("embedded surface", placed.content_rect)?;
        radii("embedded surface radii", placed.clip_radii)?;
    }
    let mut covered = HashSet::with_capacity(paint_coverage.len());
    for coverage in paint_coverage {
        if !covered.insert(coverage.key) { return Err(SceneError::Duplicate("coverage entry")); }
        rect("coverage", coverage.covered)?;
    }
    Ok(())
}

// ---- commits ----

/// One step of the edit that turns the base block list into the new one. The steps are read
/// in order while a cursor walks the base list; base blocks no step touches stay in place.
#[derive(Clone, Debug, PartialEq)]
pub enum BlockSpliceOp {
    /// Puts back, at this point of the new list, a base block that a `ReplaceRange` of this
    /// delta takes out: a move that sends no ink. It lands before the base blocks from the
    /// cursor on; an empty range at `start` carries the cursor there first.
    KeepBlock(PaintBlockId),
    /// Copies base blocks from the cursor up to `start`, puts `blocks` in place of base
    /// blocks `start..end`, and leaves the cursor at `end`. Ranges ascend and do not overlap.
    ReplaceRange { start: u32, end: u32, blocks: Vec<Arc<PaintBlock>> },
}

/// How a commit changes the installed scene.
#[derive(Clone, Debug, PartialEq)]
pub enum SceneDelta {
    /// A whole scene, built on nothing.
    Full(Arc<Scene>),
    /// New values for nodes of the installed tree. Only for a change that leaves the tree's
    /// shape, the paint order, hit-testing and the effects' layers as they are.
    PropertiesOnly {
        transform_updates: Vec<(PropertyNodeKey, TransformValue)>,
        clip_updates: Vec<(PropertyNodeKey, ClipValue)>,
        effect_updates: Vec<(PropertyNodeKey, EffectValue)>,
        scroll_updates: Vec<(ScrollKey, ScrollRangeAndOffset)>,
        /// The scene's tracks from now on; `None` keeps the installed ones.
        anim_tracks: Option<Arc<[CompositorAnimTrack]>>,
    },
    /// A new tree and side tables, and an edit of the block list.
    PatchBlocks {
        property_tree: Arc<PropertyTree>,
        ops: Vec<BlockSpliceOp>,
        wheel_regions: Arc<[WheelRegion]>,
        embedded_surfaces: Arc<[EmbeddedSurfacePlacement]>,
        anim_tracks: Arc<[CompositorAnimTrack]>,
        paint_coverage: Arc<[ScrollportCoverage]>,
    },
}

/// One transaction from a site to the compositor: installed whole or not at all.
#[derive(Clone, Debug, PartialEq)]
pub struct SceneCommit {
    pub placement_id: u64,
    pub doc_incarnation: u64,
    pub nav_epoch: u64,
    pub surface_id: SurfaceId,
    /// The revision this delta builds on; zero for `Full`.
    pub base_scene_rev: u64,
    pub new_scene_rev: u64,
    /// The resource revision the scene draws from; the receiver has applied exactly it.
    pub resource_rev: u64,
    pub render_cycle: u64,
    /// The latest compositor scroll this scene takes in.
    pub ack_scroll_seq: u64,
    /// The latest wheel left to the site that this scene takes in.
    pub ack_wheel_seq: u64,
    /// The document's count of scrolls it made itself (`scrollTo`, anchoring, a fragment):
    /// a [`SyncScrolls`] from an earlier count predates one of them.
    pub scroll_epoch: u64,
    pub delta: SceneDelta,
}

fn unique<K: std::hash::Hash + Eq>(what: &'static str, keys: impl ExactSizeIterator<Item = K>) -> Result<(), SceneError> {
    if keys.len() < 2 { return Ok(()); }
    let mut seen = HashSet::with_capacity(keys.len());
    for key in keys {
        if !seen.insert(key) { return Err(SceneError::Duplicate(what)); }
    }
    Ok(())
}

impl SceneCommit {
    /// Checks everything the commit says about itself. What it says about the installed
    /// scene is checked by [`SceneHead::admits`] and [`Scene::apply`].
    pub fn validate(&self, limits: &SceneLimits) -> Result<(), SceneError> {
        if self.new_scene_rev == 0 { return Err(SceneError::Revision("a scene revision is never zero")); }
        let based = match self.delta {
            SceneDelta::Full(_) => self.base_scene_rev == 0,
            _ => self.base_scene_rev != 0 && self.base_scene_rev < self.new_scene_rev,
        };
        if !based { return Err(SceneError::Revision("base does not fit the delta")); }
        match &self.delta {
            SceneDelta::Full(scene) => {
                scene.validate(self.placement_id, limits)?;
                check_resource_gens(scene.blocks.iter(), self.resource_rev)
            }
            SceneDelta::PropertiesOnly { transform_updates, clip_updates, effect_updates, scroll_updates, anim_tracks } => {
                for len in [transform_updates.len(), clip_updates.len(), effect_updates.len(), scroll_updates.len(),
                    anim_tracks.as_ref().map_or(0, |tracks| tracks.len())] {
                    at_most("property updates", len, limits.max_list_entries)?;
                }
                unique("transform update", transform_updates.iter().map(|(key, _)| *key))?;
                unique("clip update", clip_updates.iter().map(|(key, _)| *key))?;
                unique("effect update", effect_updates.iter().map(|(key, _)| *key))?;
                unique("scroll update", scroll_updates.iter().map(|(key, _)| *key))?;
                for (_, value) in transform_updates { finite("transform", &value.matrix)?; }
                for (_, value) in clip_updates {
                    rect("clip", value.rect)?;
                    radii("clip radii", value.radii)?;
                }
                for (_, value) in effect_updates { value.validate()?; }
                for (key, state) in scroll_updates {
                    if key.placement_id != self.placement_id { return Err(SceneError::Dangling("scroll placement")); }
                    state.validate()?;
                }
                Ok(())
            }
            SceneDelta::PatchBlocks { property_tree, ops, wheel_regions, embedded_surfaces, anim_tracks, paint_coverage } => {
                property_tree.validate(self.placement_id, limits)?;
                check_tables(wheel_regions, embedded_surfaces, paint_coverage, limits)?;
                at_most("animation tracks", anim_tracks.len(), limits.max_list_entries)?;
                at_most("splice ops", ops.len(), limits.max_blocks)?;
                let index = PropertyIndex::new(property_tree);
                let mut ids = HashSet::new();
                let mut cursor = 0u32;
                let mut count = 0usize;
                for op in ops {
                    match op {
                        BlockSpliceOp::KeepBlock(id) => {
                            if !ids.insert(*id) { return Err(SceneError::Duplicate("block id")); }
                            count += 1;
                        }
                        BlockSpliceOp::ReplaceRange { start, end, blocks } => {
                            if *start < cursor || end < start { return Err(SceneError::Splice("ranges out of order")); }
                            cursor = *end;
                            count = count.saturating_add(blocks.len());
                            for block in blocks {
                                if !ids.insert(block.block_id) { return Err(SceneError::Duplicate("block id")); }
                                if !index.resolves(&block.property) { return Err(SceneError::Dangling("block property")); }
                            }
                        }
                    }
                    at_most("blocks", count, limits.max_blocks)?;
                }
                let new = || ops.iter().flat_map(|op| match op {
                    BlockSpliceOp::ReplaceRange { blocks, .. } => blocks.as_slice(),
                    BlockSpliceOp::KeepBlock(_) => &[],
                });
                check_blocks(new(), limits)?;
                check_resource_gens(new(), self.resource_rev)
            }
        }
    }
}

/// What a placement has installed, and so what the next commit must fit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SceneHead {
    pub placement_id: u64,
    pub doc_incarnation: u64,
    pub nav_epoch: u64,
    pub surface_id: SurfaceId,
    /// Zero until a first scene is installed.
    pub scene_rev: u64,
    /// The last resource revision applied.
    pub resource_rev: u64,
}

/// Why an otherwise sound commit does not fit what is installed. Each asks for a `Full` one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SceneRejection {
    /// Meant for another placement, document, navigation or surface.
    Foreign,
    /// A whole scene no newer than the installed one.
    Stale { installed: u64, new: u64 },
    /// A delta on a revision that is not installed: one before it was lost.
    MissingBase { installed: u64, base: u64 },
    /// The scene's resources are not the ones applied.
    Resources { applied: u64, required: u64 },
}

impl SceneHead {
    pub fn admits(&self, commit: &SceneCommit) -> Result<(), SceneRejection> {
        if (commit.placement_id, commit.doc_incarnation, commit.nav_epoch, commit.surface_id)
            != (self.placement_id, self.doc_incarnation, self.nav_epoch, self.surface_id) {
            return Err(SceneRejection::Foreign);
        }
        match commit.delta {
            SceneDelta::Full(_) if commit.new_scene_rev <= self.scene_rev => {
                return Err(SceneRejection::Stale { installed: self.scene_rev, new: commit.new_scene_rev });
            }
            SceneDelta::Full(_) => {}
            _ if commit.base_scene_rev != self.scene_rev => {
                return Err(SceneRejection::MissingBase { installed: self.scene_rev, base: commit.base_scene_rev });
            }
            _ => {}
        }
        if commit.resource_rev != self.resource_rev {
            return Err(SceneRejection::Resources { applied: self.resource_rev, required: commit.resource_rev });
        }
        Ok(())
    }
}

// ---- scroll synchronisation ----

/// Where the compositor has one scroll container, and the count of its moves of it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScrollSync {
    pub key: ScrollKey,
    pub offset: Point,
    pub seq: u64,
}

/// The compositor's scroll offsets for a site, one entry per container that moved. The site
/// drops the whole message when `scroll_epoch` is behind its own: the document has scrolled
/// itself since the scene these offsets started from.
#[derive(Clone, Debug, PartialEq)]
pub struct SyncScrolls {
    pub placement_id: u64,
    pub doc_incarnation: u64,
    pub nav_epoch: u64,
    /// The `scroll_epoch` of the commit these offsets were predicted on.
    pub scroll_epoch: u64,
    pub scroll_seq: u64,
    pub updates: Vec<ScrollSync>,
}

impl SyncScrolls {
    pub fn validate(&self, limits: &SceneLimits) -> Result<(), SceneError> {
        at_most("scroll updates", self.updates.len(), limits.max_list_entries)?;
        unique("scroll update", self.updates.iter().map(|update| update.key))?;
        for update in &self.updates {
            if update.key.placement_id != self.placement_id { return Err(SceneError::Dangling("scroll placement")); }
            finite("scroll offset", &[update.offset.x, update.offset.y])?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display_list::CompositorKeyframe;

    const PLACEMENT: u64 = 7;
    const LIMITS: SceneLimits = SceneLimits::DEFAULT;

    fn transform(key: u32, parent: Option<u32>, op: TransformOp) -> TransformNode {
        TransformNode { key: PropertyNodeKey(key), parent: parent.map(TransformNodeId), op, flattens: true, backface_hidden: false }
    }

    fn scroll_state(min: f32, at: f32, max: f32) -> ScrollRangeAndOffset {
        ScrollRangeAndOffset { min: Point::new(min, 0.0), max: Point::new(max, 900.0), offset: Point::new(at, 10.0) }
    }

    /// A root scroller, a nested scroller with a sticky header, and an opacity group clipped
    /// to the nested scrollport.
    fn tree() -> PropertyTree {
        let scroll = |node: u32, parent: Option<u32>, space: Option<u32>| ScrollNode {
            key: ScrollKey { placement_id: PLACEMENT, scroll_node: node }, parent: parent.map(ScrollNodeId),
            transform: space.map(TransformNodeId), container: Rect::new(0.0, 0.0, 300.0, 200.0),
            state: scroll_state(-400.0, -120.0, 0.0), wheel: [WheelAxis::Scroll; 2],
        };
        PropertyTree {
            transforms: vec![
                transform(1, None, TransformOp::Scroll(ScrollNodeId(0))),
                transform(2, Some(0), TransformOp::Matrix(TransformValue::IDENTITY)),
                transform(3, Some(1), TransformOp::Scroll(ScrollNodeId(1))),
                transform(4, Some(2), TransformOp::Sticky(StickyConstraint {
                    scrollports: [None, Some(ScrollNodeId(1))], natural_rect: Rect::new(0.0, 40.0, 300.0, 20.0),
                    containing_rect: Rect::new(0.0, 0.0, 300.0, 1100.0),
                    insets: StickyInsets { top: Some(0.0), ..Default::default() },
                })),
            ],
            clips: vec![ClipNode {
                key: PropertyNodeKey(1), parent: None, transform: Some(TransformNodeId(1)),
                value: ClipValue { rect: Rect::new(0.0, 0.0, 300.0, 200.0), radii: BorderRadii::ZERO },
            }],
            effects: vec![EffectNode {
                key: PropertyNodeKey(1), parent: None, transform: Some(TransformNodeId(1)), clip: Some(ClipNodeId(0)),
                value: EffectValue { opacity: 0.5, filters: vec![FilterOp::Blur(2.0)], ..Default::default() },
            }],
            scrolls: vec![scroll(0, None, None), scroll(9, Some(0), Some(1))],
        }
    }

    fn property(transform: u32) -> PropertyRef {
        PropertyRef { transform: Some(PropertyNodeKey(transform)), clip: Some(PropertyNodeKey(1)), effect: Some(PropertyNodeKey(1)) }
    }

    /// A block of one clipped text run and one image, all of it its own.
    fn block(id: u64, word: &str) -> Arc<PaintBlock> {
        let text = format!("héllo {word}");
        let span = TextSpan { start: 7, len: word.len() as u32 };
        Arc::new(PaintBlock {
            block_id: PaintBlockId(id), stacking_owner: LayoutBoxId { slot: id as u32, gen: 1 }, property: property(3),
            local_bounds: Rect::new(0.0, 0.0, 300.0, 40.0),
            items: vec![
                DisplayItem::PushClip { rect: Rect::new(0.0, 0.0, 300.0, 40.0), radii: BorderRadii::ZERO },
                DisplayItem::TextRun { pos: Point::ZERO, max_width: 0.0, span, font_id: FontTableId(0), color: Color::BLACK, decoration: None },
                DisplayItem::DrawImage { rect: Rect::new(0.0, 20.0, 20.0, 20.0), image: ImageHandle(id) },
                DisplayItem::PopClip,
            ],
            text, fonts: vec![InternedFontId { catalog_gen: 3, index: 0 }],
            resource_gens: vec![ResourceGenRef { resource: SceneResource::Image(ImageHandle(id)), gen: 4 }],
            subplan_3d: None,
        })
    }

    fn scene(ids: &[u64]) -> Scene {
        Scene {
            viewport: Size::new(300.0, 200.0), dpi: 2.0, background: Color::WHITE, scrollbars: Default::default(),
            blocks: ids.iter().map(|&id| block(id, "block")).collect(), property_tree: Arc::new(tree()),
            wheel_regions: Arc::from([WheelRegion { rect: Rect::new(0.0, 0.0, 300.0, 50.0), property: property(3), handling: WheelHandling::Cancelable }]),
            embedded_surfaces: Arc::from([]),
            anim_tracks: Arc::from([CompositorAnimTrack {
                id: 1, node: 2, timeline: TimelineBinding::ScrollTimeline { scroller_node: 9, horizontal: false, start_px: 0.0, end_px: 900.0 },
                elapsed_ms: 0.0, duration_ms: 100.0, playback_rate: 1.0, iterations: None, reverse: false, alternate: false,
                easing: [0.0, 0.0, 1.0, 1.0],
                keyframes: [0.0, 1.0].map(|offset| CompositorKeyframe {
                    offset, value: CompositorValue::Transform([1.0, 0.0, 0.0, 1.0, offset * 40.0, 0.0]), easing: [0.0, 0.0, 1.0, 1.0],
                }).to_vec(),
            }]),
            paint_coverage: Arc::from([ScrollportCoverage {
                key: ScrollKey { placement_id: PLACEMENT, scroll_node: 9 }, covered: Rect::new(-400.0, 0.0, 700.0, 600.0),
            }]),
        }
    }

    fn commit(base: u64, new: u64, delta: SceneDelta) -> SceneCommit {
        SceneCommit {
            placement_id: PLACEMENT, doc_incarnation: 2, nav_epoch: 3, surface_id: SurfaceId(11), base_scene_rev: base,
            new_scene_rev: new, resource_rev: 4, render_cycle: 20, ack_scroll_seq: 5, ack_wheel_seq: 6, scroll_epoch: 1, delta,
        }
    }

    fn patch(ops: Vec<BlockSpliceOp>) -> SceneDelta {
        let base = scene(&[]);
        SceneDelta::PatchBlocks {
            property_tree: base.property_tree, ops, wheel_regions: base.wheel_regions, embedded_surfaces: base.embedded_surfaces,
            anim_tracks: base.anim_tracks, paint_coverage: base.paint_coverage,
        }
    }

    fn ids(scene: &Scene) -> Vec<u64> {
        scene.blocks.iter().map(|block| block.block_id.0).collect()
    }

    #[test]
    fn a_layout_box_slot_reused_with_a_new_gen_is_another_box_and_surface_kinds_never_alias() {
        let old = LayoutBoxId { slot: 4, gen: 1 };
        let reused = LayoutBoxId { slot: 4, gen: 2 };
        assert_ne!(old, reused);
        assert!(old < reused, "a slot's later occupant sorts after its earlier one");
        let surfaces: HashSet<_> = [ExternalSurfaceId::Video(VideoHandle(5)), ExternalSurfaceId::Canvas(CanvasHandle(5)),
            ExternalSurfaceId::Embedded(SurfaceId(5))].into_iter().collect();
        assert_eq!(surfaces.len(), 3, "one number under three kinds is three surfaces");
        let scrolls = [ScrollKey { placement_id: 1, scroll_node: 0 }, ScrollKey { placement_id: 2, scroll_node: 0 }];
        assert_ne!(scrolls[0], scrolls[1], "the root scrollers of two placements stay apart");
    }

    #[test]
    fn a_block_reads_only_its_own_text_fonts_and_resources() {
        let good = block(1, "wörld");
        assert_eq!(good.validate(&LIMITS), Ok(()));
        let DisplayItem::TextRun { span, font_id, .. } = good.items[1] else { panic!() };
        assert_eq!((good.text(span), good.font(font_id)), ("wörld", Some(InternedFontId { catalog_gen: 3, index: 0 })));
        // The same span means another word in another block: nothing is shared between them.
        assert_eq!(block(2, "others").text(span), "others");
        assert_eq!(good.text(TextSpan { start: 1, len: 1 }), "", "inside the two bytes of é");

        let with = |edit: &dyn Fn(&mut PaintBlock)| {
            let mut block = PaintBlock::clone(&good);
            edit(&mut block);
            block.validate(&LIMITS)
        };
        let id = PaintBlockId(1);
        assert_eq!(with(&|b| b.items[1] = DisplayItem::TextRun {
            pos: Point::ZERO, max_width: 0.0, span: TextSpan { start: 2, len: 2 }, font_id: FontTableId(0), color: Color::BLACK, decoration: None,
        }), Err(SceneError::TextSpan { block: id, start: 2, len: 2 }), "a span that starts inside é");
        assert_eq!(with(&|b| b.text.truncate(8)), Err(SceneError::TextSpan { block: id, start: 7, len: 6 }));
        assert_eq!(with(&|b| b.fonts.clear()), Err(SceneError::FontId { block: id, font: 0 }));
        assert_eq!(with(&|b| b.resource_gens.clear()), Err(SceneError::Resource(id)), "an image it does not list");
        assert_eq!(with(&|b| b.resource_gens[0].gen = 0), Err(SceneError::Resource(id)));
        assert_eq!(with(&|b| { b.items.pop(); }), Err(SceneError::Nesting(id)), "a clip left open would reach the next block");
        assert_eq!(with(&|b| b.items.insert(0, DisplayItem::PopOpacity)), Err(SceneError::Nesting(id)));
        assert_eq!(with(&|b| b.items[3] = DisplayItem::PopGroup), Err(SceneError::Nesting(id)));
        assert_eq!(with(&|b| b.items.push(DisplayItem::MaskSource { luminance: true })), Err(SceneError::Nesting(id)));
        assert_eq!(with(&|b| b.items.push(DisplayItem::PushTransform([1.0, 0.0, 0.0, f32::NAN, 0.0, 0.0]))),
            Err(SceneError::NonFinite("item transform")));
        assert_eq!(with(&|b| b.items.push(DisplayItem::PushScroll { id: crate::ScrollId(1), offset: Point::ZERO })),
            Err(SceneError::Value("block scroll item")), "an offset baked into kept ink would go stale");
        assert_eq!(with(&|b| b.local_bounds.width = f32::INFINITY), Err(SceneError::NonFinite("block bounds")));
        assert_eq!(with(&|b| b.subplan_3d = Some(Box::new(PaintPlan3d { clip: None, planes: vec![Plane3d {
            matrix: TransformValue::IDENTITY.matrix, bounds: Rect::ZERO, backface_hidden: true, items: (1, 5),
        }] }))), Err(SceneError::Dangling("plane items")));
        let deep = SceneLimits { max_item_nesting: 1, ..LIMITS };
        let mut nested = PaintBlock::clone(&good);
        nested.items.insert(1, DisplayItem::PopOpacity);
        nested.items.insert(1, DisplayItem::PushOpacity(0.5));
        assert_eq!((nested.validate(&LIMITS), nested.validate(&deep)), (Ok(()), Err(SceneError::Limit("open items"))));
    }

    #[test]
    fn a_property_tree_is_acyclic_shallow_finite_and_keeps_negative_scroll_minima() {
        let good = tree();
        assert_eq!(good.validate(PLACEMENT, &LIMITS), Ok(()));
        assert_eq!(good.scrolls[0].state.min.x, -400.0, "a right-to-left scroller's range starts below zero");
        let with = |edit: &dyn Fn(&mut PropertyTree)| {
            let mut tree = good.clone();
            edit(&mut tree);
            tree.validate(PLACEMENT, &LIMITS)
        };
        assert_eq!(with(&|t| t.transforms[1].parent = Some(TransformNodeId(1))),
            Err(SceneError::PropertyCycle { table: "transform", node: 1 }), "its own parent");
        assert_eq!(with(&|t| t.transforms[0].parent = Some(TransformNodeId(3))),
            Err(SceneError::PropertyCycle { table: "transform", node: 0 }), "a parent after it closes a loop");
        assert_eq!(with(&|t| t.clips[0].parent = Some(ClipNodeId(40))), Err(SceneError::PropertyCycle { table: "clip", node: 0 }));
        assert_eq!(with(&|t| t.scrolls[1].transform = Some(TransformNodeId(3))),
            Err(SceneError::PropertyCycle { table: "transform", node: 2 }), "a scroll translation inside its own scrollport's space");
        assert_eq!(with(&|t| t.transforms[1].op = TransformOp::Matrix(TransformValue { matrix: [f32::NAN; 16] })),
            Err(SceneError::NonFinite("transform")));
        assert_eq!(with(&|t| t.transforms[2].op = TransformOp::Scroll(ScrollNodeId(2))), Err(SceneError::Dangling("transform scroll node")));
        assert_eq!(with(&|t| t.transforms[3].key = PropertyNodeKey(1)), Err(SceneError::Duplicate("transform key")));
        assert_eq!(with(&|t| t.effects[0].value.opacity = 1.5), Err(SceneError::Value("effect opacity")));
        assert_eq!(with(&|t| t.effects[0].clip = Some(ClipNodeId(1))), Err(SceneError::Dangling("effect clip")));
        assert_eq!(with(&|t| t.clips[0].value.rect.x = f32::NEG_INFINITY), Err(SceneError::NonFinite("clip")));
        assert_eq!(with(&|t| t.scrolls[0].state.offset.x = 1.0), Err(SceneError::Value("scroll range")), "past the range's end");
        assert_eq!(with(&|t| t.scrolls[0].state.max.y = f32::INFINITY), Err(SceneError::NonFinite("scroll range")));
        assert_eq!(with(&|t| t.scrolls[1].key.placement_id = 8), Err(SceneError::Dangling("scroll placement")));
        assert_eq!(with(&|t| t.scrolls[1].key.scroll_node = 0), Err(SceneError::Duplicate("scroll key")));

        let chain = PropertyTree {
            transforms: (0..40).map(|i| transform(i, i.checked_sub(1), TransformOp::Matrix(TransformValue::IDENTITY))).collect(),
            ..Default::default()
        };
        assert_eq!(chain.validate(PLACEMENT, &LIMITS), Ok(()));
        assert_eq!(chain.validate(PLACEMENT, &SceneLimits { max_property_depth: 39, ..LIMITS }),
            Err(SceneError::PropertyDepth { table: "transform", node: 39 }));
        assert_eq!(chain.validate(PLACEMENT, &SceneLimits { max_property_nodes: 39, ..LIMITS }), Err(SceneError::Limit("property nodes")));
    }

    #[test]
    fn a_scene_checks_every_reference_between_its_parts() {
        let good = scene(&[1, 2, 3]);
        assert_eq!(good.validate(PLACEMENT, &LIMITS), Ok(()));
        let with = |edit: &dyn Fn(&mut Scene)| {
            let mut scene = good.clone();
            edit(&mut scene);
            scene.validate(PLACEMENT, &LIMITS)
        };
        let placed = EmbeddedSurfacePlacement {
            surface_id: SurfaceId(4), frame_id: 1, content_rect: Rect::new(0.0, 0.0, 10.0, 10.0), clip_radii: BorderRadii::ZERO,
            property: property(3), block: PaintBlockId(2), hit_test_exempt: false,
        };
        assert_eq!(with(&|s| s.embedded_surfaces = Arc::from([placed])), Ok(()));
        assert_eq!(with(&|s| s.embedded_surfaces = Arc::from([EmbeddedSurfacePlacement { block: PaintBlockId(9), ..placed }])),
            Err(SceneError::Dangling("embedded surface block")));
        assert_eq!(with(&|s| s.embedded_surfaces = Arc::from([EmbeddedSurfacePlacement { surface_id: SurfaceId::LOCAL, ..placed }])),
            Err(SceneError::Value("embedded surface")));
        assert_eq!(with(&|s| s.embedded_surfaces = Arc::from([placed, placed])), Err(SceneError::Duplicate("embedded surface")));
        assert_eq!(with(&|s| s.blocks = [block(1, "a"), block(1, "b")].into()), Err(SceneError::Duplicate("block id")));
        assert_eq!(with(&|s| {
            let mut stray = PaintBlock::clone(&s.blocks[0]);
            stray.property.transform = Some(PropertyNodeKey(99));
            s.blocks = [Arc::new(stray)].into();
        }), Err(SceneError::Dangling("block property")));
        assert_eq!(with(&|s| s.wheel_regions = Arc::from([WheelRegion { property: property(99), ..s.wheel_regions[0] }])),
            Err(SceneError::Dangling("wheel region property")));
        assert_eq!(with(&|s| s.paint_coverage = Arc::from([ScrollportCoverage { key: ScrollKey { placement_id: PLACEMENT, scroll_node: 5 }, ..s.paint_coverage[0] }])),
            Err(SceneError::Dangling("coverage scroll node")));
        let track = |edit: &dyn Fn(&mut CompositorAnimTrack)| with(&|s| {
            let mut track = s.anim_tracks[0].clone();
            edit(&mut track);
            s.anim_tracks = Arc::from([track]);
        });
        assert_eq!(track(&|t| t.node = 1), Err(SceneError::Dangling("animation target")), "a scroll translation is not a value to animate");
        assert_eq!(track(&|t| t.timeline = TimelineBinding::ViewTimeline { scroller_node: 4, horizontal: true, start_px: 0.0, end_px: 1.0 }),
            Err(SceneError::Dangling("animation scroller")));
        assert_eq!(track(&|t| t.duration_ms = f64::NAN), Err(SceneError::NonFinite("animation track")));
        assert_eq!(track(&|t| t.keyframes.truncate(1)), Err(SceneError::Value("animation track")));
        assert_eq!(track(&|t| t.keyframes[1].value = CompositorValue::Opacity(0.5)), Err(SceneError::Value("animation track")));
        assert_eq!(with(&|s| s.dpi = 0.0), Err(SceneError::Value("viewport")));
        assert_eq!(good.validate(PLACEMENT, &SceneLimits { max_blocks: 2, ..LIMITS }), Err(SceneError::Limit("blocks")));
        assert_eq!(good.validate(PLACEMENT, &SceneLimits { max_table_bytes: good.blocks[0].table_bytes() * 2, ..LIMITS }),
            Err(SceneError::Limit("block bytes")));
    }

    #[test]
    fn a_commit_states_a_base_that_fits_its_delta_and_resources_it_stands_on() {
        let full = commit(0, 5, SceneDelta::Full(Arc::new(scene(&[1, 2]))));
        assert_eq!(full.validate(&LIMITS), Ok(()));
        assert_eq!(SceneCommit { base_scene_rev: 4, ..full.clone() }.validate(&LIMITS), Err(SceneError::Revision("base does not fit the delta")));
        assert_eq!(SceneCommit { new_scene_rev: 0, ..full.clone() }.validate(&LIMITS), Err(SceneError::Revision("a scene revision is never zero")));
        assert_eq!(SceneCommit { resource_rev: 3, ..full.clone() }.validate(&LIMITS), Err(SceneError::Resource(PaintBlockId(1))),
            "a block draws image generation 4");
        assert_eq!(SceneCommit { placement_id: 8, ..full.clone() }.validate(&LIMITS), Err(SceneError::Dangling("scroll placement")));

        let moved = |x: f32| SceneDelta::PropertiesOnly {
            transform_updates: vec![(PropertyNodeKey(2), TransformValue { matrix: [x; 16] })], clip_updates: Vec::new(),
            effect_updates: Vec::new(), scroll_updates: Vec::new(), anim_tracks: None,
        };
        assert_eq!(commit(5, 6, moved(2.0)).validate(&LIMITS), Ok(()));
        for (base, new) in [(0, 6), (6, 6), (7, 6)] {
            assert_eq!(commit(base, new, moved(2.0)).validate(&LIMITS), Err(SceneError::Revision("base does not fit the delta")));
        }
        assert_eq!(commit(5, 6, moved(f32::INFINITY)).validate(&LIMITS), Err(SceneError::NonFinite("transform")));
        let twice = SceneDelta::PropertiesOnly {
            transform_updates: Vec::new(), clip_updates: Vec::new(), effect_updates: Vec::new(), anim_tracks: None,
            scroll_updates: vec![(ScrollKey { placement_id: PLACEMENT, scroll_node: 9 }, scroll_state(-9.0, -3.0, 0.0)); 2],
        };
        assert_eq!(commit(5, 6, twice).validate(&LIMITS), Err(SceneError::Duplicate("scroll update")));

        let replace = |start, end, blocks: &[u64]| BlockSpliceOp::ReplaceRange {
            start, end, blocks: blocks.iter().map(|&id| block(id, "new")).collect(),
        };
        assert_eq!(commit(5, 6, patch(vec![replace(0, 1, &[7]), replace(1, 3, &[8])])).validate(&LIMITS), Ok(()));
        assert_eq!(commit(5, 6, patch(vec![replace(2, 3, &[7]), replace(1, 2, &[8])])).validate(&LIMITS),
            Err(SceneError::Splice("ranges out of order")));
        assert_eq!(commit(5, 6, patch(vec![replace(0, 2, &[7]), replace(1, 3, &[8])])).validate(&LIMITS),
            Err(SceneError::Splice("ranges out of order")), "overlapping ranges");
        assert_eq!(commit(5, 6, patch(vec![replace(3, 2, &[])])).validate(&LIMITS), Err(SceneError::Splice("ranges out of order")));
        assert_eq!(commit(5, 6, patch(vec![replace(0, 1, &[7, 7])])).validate(&LIMITS), Err(SceneError::Duplicate("block id")));
        assert_eq!(commit(5, 6, patch(vec![replace(0, 1, &[7]), BlockSpliceOp::KeepBlock(PaintBlockId(7))])).validate(&LIMITS),
            Err(SceneError::Duplicate("block id")));
        let mut open = PaintBlock::clone(&block(7, "new"));
        open.items.pop();
        let unbalanced = BlockSpliceOp::ReplaceRange { start: 0, end: 0, blocks: vec![Arc::new(open)] };
        assert_eq!(commit(5, 6, patch(vec![unbalanced])).validate(&LIMITS), Err(SceneError::Nesting(PaintBlockId(7))));
    }

    #[test]
    fn applying_deltas_matches_the_full_scene_and_a_refused_delta_installs_nothing() {
        let base = scene(&[1, 2, 3, 4, 5]);
        let replace = |start, end, blocks: &[u64]| BlockSpliceOp::ReplaceRange {
            start, end, blocks: blocks.iter().map(|&id| block(id, "new")).collect(),
        };
        let apply = |ops| base.apply(PLACEMENT, &patch(ops), &LIMITS);

        let next = apply(vec![replace(1, 2, &[7, 8]), replace(4, 5, &[])]).unwrap();
        assert_eq!(ids(&next), [1, 7, 8, 3, 4]);
        assert!(Arc::ptr_eq(&next.blocks[3], &base.blocks[2]), "a kept block is the same allocation, not a copy");
        assert_eq!(next.validate(PLACEMENT, &LIMITS), Ok(()), "what a patch builds is a whole valid scene");

        // Block 5 moves to the front and block 2 to the end without sending their ink again.
        let next = apply(vec![BlockSpliceOp::KeepBlock(PaintBlockId(5)), replace(1, 2, &[]), replace(4, 5, &[9]),
            BlockSpliceOp::KeepBlock(PaintBlockId(2))]).unwrap();
        assert_eq!(ids(&next), [5, 1, 3, 4, 9, 2]);
        assert!(Arc::ptr_eq(&next.blocks[0], &base.blocks[4]));
        // An empty range carries the cursor to where a kept block goes.
        let next = apply(vec![replace(3, 3, &[]), BlockSpliceOp::KeepBlock(PaintBlockId(5)), replace(4, 5, &[])]).unwrap();
        assert_eq!(ids(&next), [1, 2, 3, 5, 4]);
        assert_eq!(ids(&apply(Vec::new()).unwrap()), [1, 2, 3, 4, 5]);

        assert_eq!(apply(vec![replace(4, 6, &[])]), Err(SceneError::Splice("range leaves the base")));
        assert_eq!(apply(vec![BlockSpliceOp::KeepBlock(PaintBlockId(3))]), Err(SceneError::Splice("kept block is not being moved")),
            "a block still in place would be drawn twice");
        assert_eq!(apply(vec![replace(0, 1, &[]), BlockSpliceOp::KeepBlock(PaintBlockId(1)), BlockSpliceOp::KeepBlock(PaintBlockId(1))]),
            Err(SceneError::Splice("kept block is not being moved")));
        assert_eq!(apply(vec![replace(0, 1, &[3])]), Err(SceneError::Duplicate("block id")), "a new block under a kept block's id");
        let mut smaller = tree();
        smaller.transforms.truncate(2);
        let shrunk = SceneDelta::PatchBlocks {
            property_tree: Arc::new(smaller), ops: Vec::new(), wheel_regions: Arc::from([]), embedded_surfaces: Arc::from([]),
            anim_tracks: Arc::from([]), paint_coverage: Arc::from([]),
        };
        assert_eq!(base.apply(PLACEMENT, &shrunk, &LIMITS), Err(SceneError::Dangling("block property")),
            "a kept block whose transform node the new tree dropped");
        assert_eq!(ids(&base), [1, 2, 3, 4, 5]);

        let update = |transform: u32, effect: EffectValue| SceneDelta::PropertiesOnly {
            transform_updates: vec![(PropertyNodeKey(transform), TransformValue { matrix: [2.0; 16] })],
            clip_updates: vec![(PropertyNodeKey(1), ClipValue { rect: Rect::new(1.0, 2.0, 3.0, 4.0), radii: BorderRadii::ZERO })],
            effect_updates: vec![(PropertyNodeKey(1), effect)],
            scroll_updates: vec![(ScrollKey { placement_id: PLACEMENT, scroll_node: 9 }, scroll_state(-900.0, -880.0, 0.0))],
            anim_tracks: Some(Arc::from([])),
        };
        let fade = |opacity, filters| EffectValue { opacity, filters, ..Default::default() };
        let next = base.apply(PLACEMENT, &update(2, fade(0.25, vec![FilterOp::Blur(6.0)])), &LIMITS).unwrap();
        assert!(Arc::ptr_eq(&next.blocks, &base.blocks), "a property update shares the whole block list");
        let after = &next.property_tree;
        assert_eq!(after.transforms[1].op, TransformOp::Matrix(TransformValue { matrix: [2.0; 16] }));
        assert_eq!((after.clips[0].value.rect.x, after.effects[0].value.opacity, after.scrolls[1].state.offset.x), (1.0, 0.25, -880.0));
        assert_eq!((next.anim_tracks.len(), base.anim_tracks.len()), (0, 1));
        assert_eq!(base.property_tree.effects[0].value.opacity, 0.5, "the base scene is untouched");
        assert_eq!(base.apply(PLACEMENT, &update(1, fade(0.25, vec![FilterOp::Blur(6.0)])), &LIMITS),
            Err(SceneError::Value("transform update")), "a scroll translation follows its scroll node");
        assert_eq!(base.apply(PLACEMENT, &update(77, fade(0.25, vec![FilterOp::Blur(6.0)])), &LIMITS), Err(SceneError::Dangling("transform update")));
        assert_eq!(base.apply(PLACEMENT, &update(2, fade(0.25, Vec::new())), &LIMITS), Err(SceneError::Value("effect update")),
            "dropping a filter changes the group's layers: a patch, not a property update");
        let mut current = base.clone();
        Arc::make_mut(&mut current.property_tree);
        let table = Arc::as_ptr(&current.property_tree);
        let index = PropertyIndex::new(&current.property_tree);
        let broken = update(2, fade(0.25, Vec::new()));
        assert_eq!(current.update_properties(PLACEMENT, &broken, &LIMITS, Some(&index)), Err(SceneError::Value("effect update")));
        assert_eq!(current, base, "a late refusal cannot partially install earlier valid updates");
        let mut other = tree();
        other.transforms.swap(0, 1);
        let valid = update(2, fade(0.25, vec![FilterOp::Blur(6.)]));
        assert_eq!(current.update_properties(PLACEMENT, &valid, &LIMITS, Some(&PropertyIndex::new(&other))),
            Err(SceneError::Dangling("transform update")));
        assert_eq!(current, base, "a foreign index cannot write through a reused slot");
        current.update_properties(PLACEMENT, &valid, &LIMITS, Some(&index)).unwrap();
        assert_eq!(current, next);
        assert_eq!(Arc::as_ptr(&current.property_tree), table, "a private table updates in place");

        let full = SceneDelta::Full(Arc::new(scene(&[8])));
        assert_eq!(ids(&base.apply(PLACEMENT, &full, &LIMITS).unwrap()), [8]);
    }

    #[test]
    fn a_head_admits_only_the_next_commit_of_its_own_placement() {
        let head = SceneHead { placement_id: PLACEMENT, doc_incarnation: 2, nav_epoch: 3, surface_id: SurfaceId(11), scene_rev: 5, resource_rev: 4 };
        let delta = || patch(Vec::new());
        assert_eq!(head.admits(&commit(5, 6, delta())), Ok(()));
        assert_eq!(head.admits(&commit(4, 6, delta())), Err(SceneRejection::MissingBase { installed: 5, base: 4 }), "revision 5 never arrived there");
        assert_eq!(head.admits(&commit(6, 7, delta())), Err(SceneRejection::MissingBase { installed: 5, base: 6 }), "a dropped delta");
        let full = |rev| commit(0, rev, SceneDelta::Full(Arc::new(scene(&[1]))));
        assert_eq!(head.admits(&full(9)), Ok(()), "a whole scene needs no base");
        assert_eq!(head.admits(&full(5)), Err(SceneRejection::Stale { installed: 5, new: 5 }), "a replayed scene");
        assert_eq!(head.admits(&SceneCommit { resource_rev: 5, ..full(9) }), Err(SceneRejection::Resources { applied: 4, required: 5 }));
        for foreign in [
            SceneCommit { placement_id: 8, ..full(9) }, SceneCommit { doc_incarnation: 1, ..full(9) },
            SceneCommit { nav_epoch: 4, ..full(9) }, SceneCommit { surface_id: SurfaceId(12), ..full(9) },
        ] {
            assert_eq!(head.admits(&foreign), Err(SceneRejection::Foreign));
        }
    }

    #[test]
    fn scroll_sync_names_each_container_once_with_finite_offsets_below_zero_too() {
        let key = |node| ScrollKey { placement_id: PLACEMENT, scroll_node: node };
        let sync = |updates| SyncScrolls { placement_id: PLACEMENT, doc_incarnation: 2, nav_epoch: 3, scroll_epoch: 4, scroll_seq: 9, updates };
        let at = |node, x: f32| ScrollSync { key: key(node), offset: Point::new(x, 0.0), seq: 2 };
        assert_eq!(sync(vec![at(0, -350.5), at(9, 12.0)]).validate(&LIMITS), Ok(()), "an offset below zero is not clamped away");
        assert_eq!(sync(vec![at(9, 1.0), at(9, 2.0)]).validate(&LIMITS), Err(SceneError::Duplicate("scroll update")));
        assert_eq!(sync(vec![at(9, f32::NAN)]).validate(&LIMITS), Err(SceneError::NonFinite("scroll offset")));
        assert_eq!(sync(vec![ScrollSync { key: ScrollKey { placement_id: 1, scroll_node: 9 }, ..at(9, 1.0) }]).validate(&LIMITS),
            Err(SceneError::Dangling("scroll placement")));
        assert_eq!(sync(vec![at(0, 1.0), at(9, 2.0)]).validate(&SceneLimits { max_list_entries: 1, ..LIMITS }), Err(SceneError::Limit("scroll updates")));
    }
}
