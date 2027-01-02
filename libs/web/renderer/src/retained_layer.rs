#![forbid(unsafe_code)]
//! A cache entry owns a complete pass tree. A mask's content and source are independent
//! trees. Only the producer sampled by the composite needs a new parent on a cache hit.
use super::*;
use crate::{DepHasher, EffectCache, EffectCacheStats, EffectKey, PaintPlanScratch, PaintStats,
    PlanOp, WebResourceStore};
use crate::painter::{BackgroundInset, OpacityCall, SurfaceCall};
use crate::svg_tier::SvgRenderTier;

use std::rc::Rc;
use std::sync::Arc;

/// One entry per visible block, including empty blocks. The list also holds property openers and closers
/// between these runs. Only a block's own item range has a block-local index.
pub(crate) struct SceneInk {
    pub head: wt::SceneHead,
    pub selection: (crate::compositor::SceneVisibility, wt::Rect),
    pub blocks: Arc<[Arc<wt::PaintBlock>]>,
    pub ranges: Vec<(usize, usize)>,
}

impl SceneInk {
    fn for_item(&self, item: usize) -> Option<(&Arc<wt::PaintBlock>, usize)> {
        let i = self.ranges.partition_point(|&(start, _)| start <= item);
        let &(start, index) = self.ranges.get(i.checked_sub(1)?)?;
        let block = self.blocks.get(index)?;
        (item - start < block.items.len()).then_some((block, item - start))
    }
}

/// WebSurface owns an immutable site frame and a zoomed, root-shifted view.
/// A retained op indexes the same ink in the immutable frame, without keeping
/// the view shared (which would force a full copy on the next root shift).
#[derive(Clone)]
pub(crate) enum SharedList {
    Frame(Arc<wt::DisplayList>, usize),
    View(Rc<wt::DisplayList>),
    Scene(Rc<SceneInk>),
}

impl SharedList {
    fn item(&self, index: usize) -> Option<(&wt::DisplayList, &wt::DisplayItem)> {
        let (list, i) = match self {
            Self::Frame(list, offset) => (list.as_ref(), index.checked_sub(*offset)?),
            Self::View(list) => (list.as_ref(), index),
            Self::Scene(_) => return None,
        };
        Some((list, list.items.get(i)?))
    }

    fn same_ink(&self, index: usize, list: &wt::DisplayList, item: &wt::DisplayItem) -> bool {
        let Some((old, before)) = self.item(index) else { return false };
        match before {
            wt::DisplayItem::TextRun { .. } => old.text_run_of(before) == list.text_run_of(item),
            _ => before == item,
        }
    }
}

pub(crate) struct Subtree<'a> {
    pub id: u32,
    pub tile: Option<&'a crate::paint_plan::ScrollTile>,
    pub source: bool,
    pub start: usize,
    pub ops: &'a [PlanOp],
    pub plan: &'a PaintPlanScratch,
    pub list: &'a wt::DisplayList,
    pub shared: Option<&'a SharedList>,
    pub layers: Option<&'a crate::CompositorLayers>,
    pub resources: &'a WebResourceStore,
    pub fonts: (u64, u64),
}

impl Subtree<'_> {
    fn spec(&self) -> &LayerSpec {
        self.tile.map_or_else(|| &self.plan.layers[self.id as usize], |tile| &tile.layer)
    }

    fn generation(&self, index: usize, background: &mut Option<BackgroundInset>) -> Option<Generation> {
        use wt::DisplayItem::*;
        let item = &self.list.items[index];
        let res = self.resources;
        let inset = BackgroundInset::at(background, &self.list.items, index) > 0.;
        let svg = |id, tiled| {
            let doc = res.svg(id)?;
            Some(Generation::Svg { revision: doc.generation, raster: tiled || doc.tier == SvgRenderTier::RasterCached, inset })
        };
        Some(match item {
            DrawVideo { .. } | EmbedSurface { .. } => return None,
            DrawCanvas { canvas, .. } if res.canvas_lease(*canvas).is_some() => return None,
            DrawCanvas { canvas, .. } => Generation::Picture { revision: res.canvas(*canvas)?.generation, inset: false },
            DrawImage { image, .. } => Generation::Picture { revision: res.image(*image)?.generation, inset: false },
            DrawSvg { svg: id, .. } => return svg(*id, false),
            FillImage(f) => match f.picture {
                wt::PictureRef::Image(image) => Generation::Picture { revision: res.image(image)?.generation, inset },
                wt::PictureRef::Svg(id) => return svg(id, f.pitch.width > 0. || f.pitch.height > 0.),
            },
            TextRun { .. } | FormControl(_) => Generation::Fonts(self.fonts),
            _ => Generation::Ink { inset },
        })
    }
}

#[derive(PartialEq, Hash)]
enum Generation {
    Ink { inset: bool },
    Picture { revision: u64, inset: bool },
    Svg { revision: u64, raster: bool, inset: bool },
    Fonts((u64, u64)),
}

struct Descriptor {
    spec: LayerSpec,
    generation: Option<u64>,
}

fn shape_generation(item: &wt::DisplayItem, res: &WebResourceStore) -> Option<u64> {
    let svg = match item {
        wt::DisplayItem::PushSvgClipPath(clip) => clip.svg,
        wt::DisplayItem::PushSvgMask(mask) => mask.svg,
        _ => return None,
    };
    res.svg(svg).map(|source| source.generation)
}

impl Descriptor {
    fn new(spec: &LayerSpec, list: &wt::DisplayList, res: &WebResourceStore) -> Self {
        let generation = spec.shape.as_ref().and_then(|s| shape_generation(s.item(list), res));
        Self { spec: spec.clone(), generation }
    }

    fn matches(&self, spec: &LayerSpec, tree: &Subtree, key: &LayerKey, root: bool) -> bool {
        let a = &self.spec;
        // The root's opacity and outer clip are applied to the result quad on every paint.
        let same = a.kind == spec.kind && a.stages == spec.stages && a.luminance == spec.luminance
            && a.content_splits == spec.content_splits && a.backdrops == spec.backdrops
            && if root {
                a.extent.width == spec.extent.width && a.extent.height == spec.extent.height
            } else {
                a.extent == spec.extent && a.opacity == spec.opacity && a.outer_clip == spec.outer_clip
                    && a.layered == spec.layered
                    && a.parent.map(|p| p.wrapping_sub(key.id)) == spec.parent.map(|p| p.wrapping_sub(tree.id))
            };
        same && match (&a.shape, &spec.shape) {
            (Some(old), Some(shape)) => {
                let now = shape.item(tree.list);
                old.transform == shape.transform && old.resolved == shape.resolved && key.list.same_ink(old.index, tree.list, now)
                    && self.generation == shape_generation(now, tree.resources)
            }
            (None, None) => true,
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
enum Owner {
    Node(crate::LayoutNodeId),
    ScrollTile((i32, i32)),
    /// A legacy or anonymous layer has no DOM identity. Its placement is
    /// just a lookup hint. Every hit still verifies the complete subtree.
    Anonymous(u32, u32),
}

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
struct Location {
    owner: Owner,
    source: bool,
    kind: LayerKind,
    px: (u32, u32),
}

impl Subtree<'_> {
    fn location(&self, px: (u32, u32)) -> Location {
        let spec = self.spec();
        if let Some(tile) = self.tile {
            return Location { owner: Owner::ScrollTile(tile.cell), source: false, kind: spec.kind, px };
        }
        let node = self.layers.and_then(|layers| {
            let item = self.plan.layer_ranges[self.id as usize].item.checked_sub(layers.overrides.zoom_slot)?;
            layers.owners.get(&item).copied()
        });
        let owner = node.map(Owner::Node).unwrap_or_else(||
            Owner::Anonymous(spec.extent.x.to_bits(), spec.extent.y.to_bits()));
        Location { owner, source: self.source, kind: spec.kind, px }
    }
}

/// Blocks are immutable. Keep a weak reference per run and its first op index
/// to verify a hit without pinning a prior page's ink.
pub(super) struct EffectPasses {
    blocks: Vec<(usize, std::sync::Weak<wt::PaintBlock>)>,
    slots: Vec<usize>,
    result: usize,
    recorded: u64,
    bytes: u64,
    pins_bitmap: bool,
    surfaces: Vec<(wt::ExternalSurfaceId, Option<SurfaceCall>)>,
}

impl Subtree<'_> {
    /// A self-contained effect can key directly on scene ink. The compositor
    /// applies its outer opacity, position and clip to the resulting texture.
    /// A mask source and an isolated group can contain further self-contained passes.
    fn effect_key(&self, ink: &SceneInk, mut inner: wt::Point, px: (u32, u32), dpi: f64,
        origins: &mut Vec<(u32, wt::Point)>) -> Option<(EffectKey, bool)> {
        let spec = self.spec();
        let nested = spec.kind == LayerKind::Isolate || (self.source && spec.kind == LayerKind::Mask);
        if !matches!(spec.kind,
            LayerKind::Opacity | LayerKind::Filter | LayerKind::Isolate |
            LayerKind::ClipShape | LayerKind::TurnedClip | LayerKind::Mask)
        { return None; }
        // A mask's source and content finish in separate targets. Clip shapes
        // and mask luminance apply on the composite draw, also on a cache hit.
        let mut params = DepHasher::new().value(spec.kind).value(self.source)
            .value(self.tile.map(|tile| (tile.cell, tile.ground))).value(spec.stages.len());
        for stage in &spec.stages {
            params = match stage {
                FxStage::Svg(_) => return None,
                FxStage::Blur { sigma } => params.word(0).floats(&[sigma.width, sigma.height]),
                FxStage::DropShadow { offset, sigma, color } =>
                    params.word(1).floats(&[offset.x, offset.y, sigma.width, sigma.height]).value(color),
                FxStage::Matrix(matrix) => params.word(2).floats(&matrix.0),
            };
        }
        let clipped = |hash: DepHasher, clip: Option<RoundedClip>, origin| match clip {
            Some(clip) => {
                let r = clip.radii;
                hash.word(1).rect(shift(clip.rect, origin)).floats(&[r.tl, r.tr, r.br, r.bl])
            }
            None => hash.word(0),
        };
        let target = |hash: DepHasher, rect: Rect, size: (u32, u32)| {
            hash.word(rect.pos.x.to_bits()).word(rect.pos.y.to_bits()).value(size)
        };
        // Only a copy within the isolated layer is self-contained. A
        // backdrop filter or a host crop can read an outside surface.
        let crops = |mut hash: DepHasher, layer: &LayerSpec, origin| {
            if layer.kind != LayerKind::Isolate && !layer.backdrops.is_empty() { return None; }
            hash = hash.value(layer.backdrops.len());
            for crop in &layer.backdrops {
                if !crop.stages.is_empty() || crop.host_region.is_some() || crop.rect != crop.extent
                    || crop.transform != Affine::IDENTITY || crop.radii != wt::BorderRadii::ZERO || crop.rounded_clip.is_some()
                { return None; }
                let (rect, size) = layer_rect(crop.extent, origin, f64::from(dpi as f32), (1., 1.));
                hash = target(hash, rect, size).value(crop.open_clips.len());
                for &clip in &crop.open_clips { hash = hash.rect(shift(clip, origin)); }
            }
            Some(hash)
        };
        params = crops(params, spec, inner)?;
        origins.clear();
        let mut current = self.id;
        // A tile is no layer of the plan: the groups in it count from its first.
        let base = if self.tile.is_none() { self.id } else {
            self.ops.iter().find_map(|op| if let PlanOp::BeginLayer(id) = op { Some(*id) } else { None }).unwrap_or(0)
        };
        let mut deps = DepHasher::new().word(ink.head.doc_incarnation).word(ink.head.nav_epoch)
            .value(ink.head.surface_id).word(dpi.to_bits()).rect(shift(spec.extent, inner));
        let mut resources = DepHasher::new();
        let mut pins_bitmap = false;
        let mut background = None;
        let (mut first, mut previous) = (None, None);
        for op in self.ops {
            let draw = match op {
                PlanOp::PushClip(rect) => { deps = deps.word(1).rect(shift(*rect, inner)); continue; }
                PlanOp::PopClip => { deps = deps.word(2); continue; }
                PlanOp::Backdrop { layer, index } if nested && *layer == current => {
                    deps = deps.word(5).value(*index);
                    continue;
                }
                PlanOp::BeginLayer(id) if nested => {
                    let child = &self.plan.layers[*id as usize];
                    let outer = self.tile.is_some() && origins.is_empty();
                    if !outer && child.parent != Some(current) || !child.stages.is_empty() || child.shape.is_some()
                        || !matches!(child.kind, LayerKind::Blend(_) | LayerKind::Mask | LayerKind::Opacity | LayerKind::Isolate)
                    { return None; }
                    // Snap in the very same parent grid as begin_layer. The child's
                    // translated origin can round differently from its parent's.
                    let (pass, origin) = DisplayListPainter::prepare_layer(child, inner, dpi);
                    deps = deps.word(6).value(id.checked_sub(base)?).value(child.kind)
                        .value(child.luminance).floats(&[child.opacity]);
                    deps = clipped(target(deps, pass.rect, pass.px), child.outer_clip, inner);
                    deps = crops(deps, child, origin)?;
                    origins.push((current, inner));
                    (current, inner) = (*id, origin);
                    continue;
                }
                PlanOp::EndLayer(id) if nested && *id == current => {
                    deps = deps.word(7).value(id.checked_sub(base)?);
                    (current, inner) = origins.pop()?;
                    continue;
                }
                PlanOp::MaskSource(id) if nested && *id == current => {
                    deps = deps.word(8).value(id.checked_sub(base)?);
                    continue;
                }
                PlanOp::Draw(draw) => draw,
                _ => return None,
            };
            let (block, local) = ink.for_item(draw.item)?;
            if previous != Some(block.block_id) {
                first.get_or_insert(block.block_id);
                previous = Some(block.block_id);
                deps = deps.word(3).value(block.block_id);
                // One block may contain siblings outside this effect, including
                // video. Resolve mutable backings only for the draws below.
                resources = resources.value(&block.resource_gens).value(&block.fonts);
            }
            let item = &self.list.items[draw.item];
            let generation = match item {
                wt::DisplayItem::DrawCanvas { canvas, .. } => Generation::Picture { revision: self.resources.canvas(*canvas)?.generation, inset: false },
                _ => self.generation(draw.item, &mut background)?,
            };
            let xf = Affine::translation(inner.x, inner.y).then_inner(&draw.transform);
            if matches!(generation, Generation::Svg { raster: true, .. }) {
                // The size of a raster follows the budget, unless every budget has room for it.
                let wt::DisplayItem::DrawSvg { rect, .. } = item else { return None };
                let side = |v: f32| f64::from(v) * f64::from(xf.raster_scale()) * dpi;
                let (w, h) = (side(rect.width), side(rect.height));
                if !(w <= 4096. && h <= 4096.) { return None; }
            }
            pins_bitmap |= matches!(generation, Generation::Picture { .. } | Generation::Svg { raster: true, .. });
            resources = resources.value(generation);
            deps = deps.word(4).value(local).floats(&[xf.a, xf.b, xf.c, xf.d, xf.tx, xf.ty, draw.opacity])
                .value((draw.on_grid, draw.pixelated));
            deps = match &draw.matrix {
                Some(matrix) => deps.word(1).floats(&matrix.0),
                None => deps.word(0),
            };
            deps = clipped(deps, draw.rounded_clip, inner);
        }
        if !origins.is_empty() { return None; }
        Some((EffectKey {
            placement_id: ink.head.placement_id, block_id: first?, effect_params_hash: params.finish(),
            resource_gen: resources.finish(), backing_dep_hash: deps.finish(), target_size_px: px, dpi_bits: (dpi as f32).to_bits(),
        }, pins_bitmap))
    }

    fn effect_blocks(&self, ink: &SceneInk) -> Vec<(usize, std::sync::Weak<wt::PaintBlock>)> {
        let mut blocks = Vec::new();
        let mut previous = None;
        for (index, op) in self.ops.iter().enumerate() {
            let PlanOp::Draw(draw) = op else { continue };
            let (block, _) = ink.for_item(draw.item).unwrap();
            if previous != Some(block.block_id) {
                previous = Some(block.block_id);
                blocks.push((index, Arc::downgrade(block)));
            }
        }
        blocks
    }

    /// Even a full replacement that restarts its block numbering must prove
    /// that every run still names the very same immutable ink.
    fn same_blocks(&self, ink: &SceneInk, effect: &EffectPasses) -> bool {
        effect.blocks.iter().all(|(index, weak)| {
            let Some(PlanOp::Draw(draw)) = self.ops.get(*index) else { return false };
            let Some((block, _)) = ink.for_item(draw.item) else { return false };
            weak.upgrade().is_some_and(|before| Arc::ptr_eq(&before, block))
        })
    }
}

struct LayerKey {
    list: SharedList,
    /// Base for comparing child references relative to the retained subtree.
    id: u32,
    root: Descriptor,
    inner: wt::Point,
    dpi: f64,
    ground: Option<wt::Color>,
    ops: Vec<PlanOp>,
    children: HashMap<u32, Descriptor>,
    planes: Vec<crate::paint_plan::PlanePlan>,
    ink: Vec<Generation>,
    /// SVG tile resolution and subsequent draws can depend on the remaining budget.
    budget: Option<(u64, u64)>,
}

impl LayerKey {
    fn new(tree: &Subtree, inner: wt::Point, dpi: f64, stats: &PaintStats) -> Option<Self> {
        // A caller of the legacy borrowed paint API can change the list as
        // soon as paint returns. Only that API needs a snapshot of the ink in
        // this pass. Never copy unrelated items or an entire page's text arena.
        let mut snapshot = wt::DisplayList::default();
        let mut retain = |index: &mut usize| {
            let item = &tree.list.items[*index];
            if let Some(list) = tree.shared { return list.same_ink(*index, tree.list, item); }
            *index = snapshot.items.len();
            if let Some(run) = tree.list.text_run_of(item) {
                snapshot.push_text_run(run.pos, run.max_width, run.text, run.font, run.color, run.decoration);
            } else {
                snapshot.items.push(item.clone());
            }
            true
        };
        let mut root = Descriptor::new(tree.spec(), tree.list, tree.resources);
        let mut ops = tree.ops.to_vec();
        let (mut children, mut planes, mut ink, mut budget) = (HashMap::new(), Vec::new(), Vec::new(), None);
        let mut background = None;
        for op in &mut ops {
            match op {
                PlanOp::BeginLayer(i) => {
                    children.insert(*i, Descriptor::new(&tree.plan.layers[*i as usize], tree.list, tree.resources));
                }
                PlanOp::BeginPlane(i) => planes.push(tree.plan.planes[*i as usize]),
                PlanOp::Draw(draw) => {
                    let generation = tree.generation(draw.item, &mut background)?;
                    // Inside a projected plane even a direct SVG uses the raster path.
                    if matches!(generation, Generation::Svg { raster, .. } if raster || !planes.is_empty()) {
                        budget = Some((stats.texels_left, stats.passes_left));
                    }
                    if !retain(&mut draw.item) { return None; }
                    ink.push(generation);
                }
                _ => {}
            }
        }
        for desc in std::iter::once(&mut root).chain(children.values_mut()) {
            if let Some(shape) = &mut desc.spec.shape {
                if !retain(&mut shape.index) { return None; }
            }
        }
        let list = tree.shared.cloned().unwrap_or_else(|| SharedList::View(Rc::new(snapshot)));
        let ground = tree.tile.and_then(|tile| tile.ground);
        Some(Self { list, id: tree.id, root, inner, dpi, ground, ops, children, planes, ink, budget })
    }

    fn matches(&self, tree: &Subtree, inner: wt::Point, dpi: f64, stats: &PaintStats) -> bool {
        let spec = tree.spec();
        if self.dpi != dpi || self.ground != tree.tile.and_then(|tile| tile.ground) || self.ops.len() != tree.ops.len() || !self.root.matches(spec, tree, self, true)
            || self.budget.is_some_and(|b| b != (stats.texels_left, stats.passes_left))
        { return false; }
        // Compare in target space, including the fractional device-pixel phase. Nested
        // grids and crops snap independently in viewport space, so keep their grid fixed.
        let translated = self.inner != inner || spec.extent != self.root.spec.extent;
        if translated && (!self.children.is_empty() || !self.planes.is_empty() || !spec.backdrops.is_empty()
            || spec.shape.is_some() || shift(self.root.spec.extent, self.inner) != shift(spec.extent, inner))
        { return false; }
        let mut planes = self.planes.iter();
        let mut ink = self.ink.iter();
        let mut background = None;
        let same_layer = |a: u32, b: u32| a.wrapping_sub(self.id) == b.wrapping_sub(tree.id);
        self.ops.iter().zip(tree.ops).all(|(old, new)| match (old, new) {
            (PlanOp::Draw(a), PlanOp::Draw(b)) => {
                let Some(stored) = ink.next() else { return false };
                let item = &tree.list.items[b.item];
                let relative = |draw: &DrawItem<usize>, by: wt::Point| {
                    let xf = Affine::translation(by.x, by.y).then_inner(&draw.transform);
                    let clip = draw.rounded_clip.map(|c| RoundedClip { rect: shift(c.rect, by), ..c });
                    (xf, clip)
                };
                let placed = if translated { relative(a, self.inner) == relative(b, inner) }
                    else { a.transform == b.transform && a.rounded_clip == b.rounded_clip };
                placed && a.opacity == b.opacity && a.matrix == b.matrix
                    && (a.on_grid, a.pixelated) == (b.on_grid, b.pixelated)
                    && self.list.same_ink(a.item, tree.list, item) && tree.generation(b.item, &mut background).as_ref() == Some(stored)
            }
            (PlanOp::PushClip(a), PlanOp::PushClip(b)) if translated => shift(*a, self.inner) == shift(*b, inner),
            (PlanOp::BeginLayer(a), PlanOp::BeginLayer(b)) => same_layer(*a, *b) && self.children.get(a).is_some_and(|child|
                child.matches(&tree.plan.layers[*b as usize], tree, self, false)),
            (PlanOp::EndLayer(a), PlanOp::EndLayer(b)) | (PlanOp::MaskSource(a), PlanOp::MaskSource(b)) => same_layer(*a, *b),
            (PlanOp::Backdrop { layer: a, index: i }, PlanOp::Backdrop { layer: b, index: j }) => i == j && same_layer(*a, *b),
            (PlanOp::BeginPlane(_), PlanOp::BeginPlane(i)) => planes.next() == Some(&tree.plan.planes[*i as usize]),
            _ => old == new,
        })
    }
}

struct Entry {
    key: LayerKey,
    /// Once the tile goes offscreen its recording must not keep an evictable bitmap alive.
    bitmap_tile: bool,
    /// Calls are relative to the retained op slice. An identical subtree can move in the plan.
    start: usize,
    calls: Vec<(usize, OpacityCall)>,
    surfaces: Vec<(wt::ExternalSurfaceId, Option<SurfaceCall>)>,
    slots: Vec<usize>,
    result: usize,
    recorded: u64,
    bytes: u64,
    debit: (u64, u64),
}

enum Recording {
    Legacy(Location, Entry),
    Effect(EffectKey, EffectPasses),
}

#[derive(Default)]
pub(super) struct Retention {
    entries: HashMap<Location, Entry>,
    effects: Option<Box<EffectCache<Rc<EffectPasses>>>>,
    recording: Option<Recording>,
    /// Scratch for tracing the target coordinate system through a nested effect.
    origins: Vec<(u32, wt::Point)>,
    /// Current plan op to instance and, for offscreen ink, the key that owns it.
    calls: HashMap<usize, (OpacityCall, Option<Location>)>,
    /// All draws of each live picture in the installed recording. A missing call
    /// distinguishes a visible hole awaiting its first picture from offscreen ink.
    surfaces: HashMap<wt::ExternalSurfaceId, Vec<Option<SurfaceCall>>>,
}

pub(super) enum Reuse {
    Paint,
    Record,
    Kept(usize),
}

impl LayerPool {
    pub(crate) fn effect_stats(&self) -> (EffectCacheStats, u64) {
        self.retention.effects.as_ref().map_or_else(Default::default, |cache| (cache.stats(), cache.bytes()))
    }

    /// Also visit offscreen entries before the draw event expires. A detached list
    /// can be marked for recording even when no redraw was requested this frame.
    pub(super) fn invalidate_requested(&mut self, cx: &Cx2d, shared: Option<&SharedList>, env: crate::PlanEnv) {
        self.retention.calls.clear();
        self.retention.surfaces.clear();
        let slots = &mut self.slots;
        if let Some(SharedList::Scene(ink)) = shared {
            // One owner for each retained pass. Switching away from a legacy list
            // releases its snapshots, even if the same tab keeps its surface.
            for (_, entry) in self.retention.entries.drain() {
                for i in entry.slots { slots[i].retained = false; }
            }
            let budget = env.texel_budget.saturating_mul(4);
            let cache = self.retention.effects.get_or_insert_with(|| Box::new(EffectCache::new(budget)));
            cache.begin_frame();
            cache.set_budget(budget);
            let paint = self.paint;
            cache.retain(|key, e| {
                let root = &slots[e.result];
                key.placement_id == ink.head.placement_id
                    && e.blocks.iter().all(|(_, block)| block.strong_count() > 0)
                    && (root.used + 1 == paint || root.target.pass.holds_whole_paint_since(cx, e.recorded, u64::MAX))
                    && !e.slots.iter().any(|&i| cx.draw_event.draw_list_will_redraw(cx, slots[i].target.list.id()))
            });
            return;
        }
        self.retention.effects = None;
        self.retention.entries.retain(|_, e| {
            if !e.slots.iter().any(|&i| cx.draw_event.draw_list_will_redraw(cx, slots[i].target.list.id())) {
                return true;
            }
            for &i in &e.slots { slots[i].retained = false; }
            false
        });
    }

    /// Offscreen nodes may return. Nodes absent from a replacement structure
    /// cannot, and must release both their frame and their GPU targets.
    pub(crate) fn retain_nodes(&mut self, layers: &crate::CompositorLayers) {
        let slots = &mut self.slots;
        self.retention.entries.retain(|at, entry| {
            if matches!(at.owner, Owner::Node(id) if !layers.contains(id)) {
                for &slot in &entry.slots { slots[slot].retained = false; }
                return false;
            }
            true
        });
    }

    pub(super) fn note_target(&mut self, slot: usize) {
        let Some(recording) = &mut self.retention.recording else { return };
        match recording {
            Recording::Legacy(_, entry) => {
                entry.slots.push(slot);
                entry.bytes += self.slots[slot].bytes();
            }
            Recording::Effect(_, effect) => {
                effect.slots.push(slot);
                effect.bytes += self.slots[slot].bytes();
            }
        }
    }

    pub(super) fn lookup(&mut self, cx: &mut Cx2d, tree: &Subtree, inner: wt::Point,
        px: (u32, u32), stats: &mut PaintStats) -> Reuse {
        let kind = tree.spec().kind;
        if self.retention.recording.is_some() || (tree.tile.is_none() && tree.plan.layer_ranges[tree.id as usize].live)
            || matches!(kind, LayerKind::Root | LayerKind::Blend(_))
        {
            return Reuse::Paint;
        }
        let dpi = cx.current_dpi_factor();
        if let Some(SharedList::Scene(ink)) = tree.shared {
            let Some((key, pins_bitmap)) = tree.effect_key(ink, inner, px, dpi, &mut self.retention.origins) else { return Reuse::Paint };
            let cache = self.retention.effects.as_mut().unwrap();
            if let Some(effect) = cache.get_if(&key, |effect| tree.same_blocks(ink, effect)) {
                let root = &self.slots[effect.result];
                if root.used == self.paint { return Reuse::Paint; }
                cx.make_child_pass(&root.target.pass);
                // Even a stable canvas can start animating at any point.
                // Reattach all its bindings so that the next tick dirties the
                // producing pass and every downstream filter.
                for &(id, call) in &effect.surfaces {
                    self.retention.surfaces.entry(id).or_default().push(call);
                }
                for &i in &effect.slots { self.slots[i].used = self.paint; }
                return Reuse::Kept(effect.result);
            }
            if !cache.settled(&key) { return Reuse::Paint; }
            self.retention.recording = Some(Recording::Effect(key, EffectPasses {
                blocks: tree.effect_blocks(ink), surfaces: Vec::new(), slots: Vec::new(), result: 0,
                recorded: cx.repaint_id().saturating_add(1), bytes: 0, pins_bitmap,
            }));
            return Reuse::Record;
        }
        let at = tree.location(px);
        if let Some(entry) = self.retention.entries.get_mut(&at) {
            let root = &self.slots[entry.result];
            // A repeated fragment must not steal a pass already submitted this paint.
            if root.used == self.paint { return Reuse::Paint; }
            let continuous = root.used + 1 == self.paint;
            // Orphaning can clear a dirty bit before the GPU has painted the recording.
            if (continuous || root.target.pass.holds_whole_paint_since(cx, entry.recorded, u64::MAX))
                && entry.key.matches(tree, inner, dpi, stats)
            {
                cx.make_child_pass(&root.target.pass);
                entry.start = tree.start;
                // An independently cached child of an unretained parent can now
                // be under a split or host crop absent from its original recording.
                if tree.spec().parent.is_none() {
                    for &(offset, call) in &entry.calls {
                        self.retention.calls.insert(tree.start + offset, (call, Some(at)));
                    }
                }
                for &(id, call) in &entry.surfaces {
                    self.retention.surfaces.entry(id).or_default().push(call);
                }
                for &i in &entry.slots { self.slots[i].used = self.paint; }
                stats.texels_left -= entry.debit.0;
                stats.passes_left -= entry.debit.1;
                return Reuse::Kept(entry.result);
            }
            self.forget(at);
        }
        let Some(key) = LayerKey::new(tree, inner, dpi, stats) else { return Reuse::Paint };
        let bitmap_tile = tree.tile.is_some() && key.ink.iter().any(|g| matches!(g, Generation::Picture { .. }));
        self.retention.recording = Some(Recording::Legacy(at, Entry { key, bitmap_tile, start: tree.start, calls: Vec::new(), surfaces: Vec::new(), slots: Vec::new(), result: 0,
            recorded: cx.repaint_id().saturating_add(1), bytes: 0, debit: (stats.texels_left, stats.passes_left) }));
        Reuse::Record
    }

    pub(crate) fn record_surface(&mut self, id: wt::ExternalSurfaceId, call: Option<SurfaceCall>) {
        if let Some(recording) = &mut self.retention.recording {
            let surfaces = match recording {
                Recording::Legacy(_, entry) => &mut entry.surfaces,
                Recording::Effect(_, effect) => &mut effect.surfaces,
            };
            surfaces.push((id, call));
        }
        self.retention.surfaces.entry(id).or_default().push(call);
    }

    pub(crate) fn surface_calls(&self, id: wt::ExternalSurfaceId) -> Option<&[Option<SurfaceCall>]> {
        self.retention.surfaces.get(&id).map(Vec::as_slice)
    }

    pub(crate) fn record_opacity(&mut self, op: usize, call: OpacityCall, direct: bool) {
        let owner = if let Some(Recording::Legacy(at, entry)) = &mut self.retention.recording {
            if entry.key.root.spec.parent.is_some() { return; }
            entry.calls.push((op - entry.start, call));
            Some(*at)
        } else if direct {
            None
        } else { return };
        self.retention.calls.insert(op, (call, owner));
    }

    pub(crate) fn opacity_call(&self, op: usize) -> Option<OpacityCall> {
        let &(call, owner) = self.retention.calls.get(&op)?;
        if let Some(at) = owner {
            let entry = self.retention.entries.get(&at)?;
            if self.slots[entry.result].used != self.paint { return None; }
        }
        Some(call)
    }

    pub(crate) fn patch_layer_key(&mut self, cx: &Cx, op: usize, opacity: f32) {
        let Some(at) = self.retention.calls[&op].1 else { return };
        let entry = self.retention.entries.get_mut(&at).unwrap();
        match &mut entry.key.ops[op - entry.start] {
            PlanOp::Draw(draw) => draw.opacity = opacity,
            PlanOp::EndLayer(id) => entry.key.children.get_mut(id).unwrap().spec.opacity = opacity,
            _ => unreachable!(),
        }
        // If detached before submission, only a new completed paint can prove this key.
        entry.recorded = cx.repaint_id().saturating_add(1);
    }

    pub(super) fn remember(&mut self, result: usize, stats: &PaintStats) {
        let (at, mut entry) = match self.retention.recording.take().unwrap() {
            Recording::Legacy(at, entry) => (at, entry),
            Recording::Effect(key, mut effect) => {
                effect.result = result;
                let bytes = effect.bytes;
                let cache = self.retention.effects.as_mut().unwrap();
                if let Ok(effect) = cache.insert(key, Rc::new(effect), bytes) {
                    for &slot in &effect.slots { self.slots[slot].effect = Rc::downgrade(effect); }
                }
                return;
            }
        };
        entry.result = result;
        entry.debit.0 -= stats.texels_left;
        entry.debit.1 -= stats.passes_left;
        for &i in &entry.slots { self.slots[i].retained = true; }
        self.retention.entries.insert(at, entry);
    }

    fn forget(&mut self, at: Location) {
        if let Some(entry) = self.retention.entries.remove(&at) {
            for i in entry.slots { self.slots[i].retained = false; }
        }
    }

    /// Retire idle trees least-recently-used first. The current paint's passes stay
    /// attached even when a smaller viewport has reduced the budget.
    pub(crate) fn trim(&mut self, cx: &mut Cx, stats: &PaintStats) {
        // The target stays available for the next entering tile. Its source
        // textures must follow the image store's much smaller independent LRU.
        self.retention.entries.retain(|_, entry| {
            if (!entry.bitmap_tile && entry.surfaces.is_empty()) || self.slots[entry.result].used == self.paint { return true; }
            for &slot in &entry.slots { self.slots[slot].discard_recording(cx); }
            false
        });
        // A pool has one budget, shared by visible scratch, retained layers
        // and idle scratch in that order. RGBA16f costs twice a BGRA8 texel.
        let mut room = stats.layer_texels.saturating_add(stats.texels_left).saturating_mul(4);
        let mut passes = cx.hardware_budgets().offscreen_pass_budget as usize;
        for slot in &self.slots {
            if slot.used == self.paint && !slot.held() {
                room = room.saturating_sub(slot.bytes());
                passes = passes.saturating_sub(1);
            }
        }
        let (bytes, count) = if let Some(cache) = &mut self.retention.effects {
            let count = cache.trim_passes(room, passes,
                |e| !e.pins_bitmap || self.slots[e.result].used == self.paint, |e| e.slots.len());
            (cache.bytes(), count)
        } else {
            self.trim_legacy(cx, room, passes)
        };
        room = room.saturating_sub(bytes);
        passes = passes.saturating_sub(count);
        let release = std::mem::take(&mut self.release_spares);
        for slot in &mut self.slots {
            if slot.held() || slot.used == self.paint { continue; }
            let bytes = slot.bytes();
            // Return idle attachments after their last chance at reuse.
            // There need not be another paint to start the next sweep.
            if release || slot.shared.is_some() || slot.expired(self.paint + 1) || bytes > room || passes == 0 {
                slot.release(cx);
            } else if bytes != 0 {
                room -= bytes;
                passes -= 1;
                // Keep the allocation without pinning its imported pictures.
                if slot.used + 1 == self.paint { slot.discard_recording(cx); }
            }
        }
    }

    fn trim_legacy(&mut self, cx: &mut Cx, room: u64, passes: usize) -> (u64, usize) {
        let entries = &self.retention.entries;
        let mut bytes = entries.values().map(|e| e.bytes).sum::<u64>();
        let mut count = entries.values().map(|e| e.slots.len()).sum::<usize>();
        if bytes <= room && count <= passes { return (bytes, count); }
        let mut idle = entries.iter().filter_map(|(&at, entry)| {
            let used = self.slots[entry.result].used;
            (used != self.paint).then_some((used, at))
        }).collect::<Vec<_>>();
        idle.sort_unstable_by_key(|e| e.0);
        for (_, at) in idle {
            let entry = self.retention.entries.remove(&at).unwrap();
            count -= entry.slots.len();
            bytes -= entry.bytes;
            for i in entry.slots { self.slots[i].release(cx); }
            if bytes <= room && count <= passes { break; }
        }
        (bytes, count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CompositorFrame, CompositorState, LayerProperty, LayerSlot, LayoutNodeId};

    #[test]
    fn scratch_and_half_float_targets_share_the_visible_layer_budget() {
        use makepad_widgets::test_cx::{checkout_test_cx, on_test_cx};
        on_test_cx(|| {
            let mut cx = checkout_test_cx(|vm| {
                makepad_widgets::script_mod(vm);
                crate::script_mod(vm);
            });
            let mut pool = LayerPool::default();
            pool.paint = 1;
            let spare = pool.take(&mut cx, (4, 4), RenderTargetFormat::Rgba16f);
            let shared = pool.take_shared(&mut cx, spare);
            pool.paint += 1;
            let visible = pool.take(&mut cx, (4, 4), RenderTargetFormat::Bgra8);
            let stats = pool.memory_stats();
            assert_eq!((stats.active_bytes, stats.scratch_idle_bytes), (64, 128));
            pool.trim(&mut cx, &PaintStats { layer_texels: 16, texels_left: 16, ..Default::default() });
            assert_eq!(pool.slots[spare].target.size(), (0, 0));
            assert!(pool.slots[shared].shared.is_none());
            assert_eq!(pool.slots[visible].target.size(), (4, 4));
            assert_eq!(pool.memory_stats(), LayerMemoryStats { active_slots: 1, active_bytes: 64, ..Default::default() });
            pool.paint += 1;
            pool.trim(&mut cx, &PaintStats { texels_left: 16, ..Default::default() });
            assert_eq!(pool.memory_stats().scratch_idle_bytes, 64);
            let texture = pool.slots[visible].target.texture.texture_id();
            pool.paint += 1;
            let reused = pool.take(&mut cx, (4, 4), RenderTargetFormat::Bgra8);
            assert_eq!(pool.slots[reused].target.texture.texture_id(), texture);
            for _ in 0..2 {
                pool.paint += 1;
                pool.trim(&mut cx, &PaintStats { texels_left: 16, ..Default::default() });
            }
            assert_eq!(pool.memory_stats(), LayerMemoryStats::default());
            pool.release_all(&mut cx);
        });
    }

    #[test]
    fn gesture_end_releases_only_spares_after_the_final_paint() {
        use makepad_widgets::test_cx::{checkout_test_cx, on_test_cx};
        on_test_cx(|| {
            let mut cx = checkout_test_cx(|vm| {
                makepad_widgets::script_mod(vm);
                crate::script_mod(vm);
            });
            let mut pool = LayerPool::default();
            let paint = |pool: &mut LayerPool, cx: &mut Cx, width| {
                pool.paint += 1;
                let i = pool.take(cx, (width, 4), RenderTargetFormat::Bgra8);
                pool.trim(cx, &PaintStats { texels_left: 64, ..Default::default() });
                pool.slots[i].target.texture.texture_id()
            };
            let small = paint(&mut pool, &mut cx, 4);
            let large = paint(&mut pool, &mut cx, 8);
            assert_eq!(pool.memory_stats().scratch_idle_bytes, 64);
            pool.scroll_gesture(&mut cx, false, true);
            pool.scroll_gesture(&mut cx, true, false);
            assert_eq!(paint(&mut pool, &mut cx, 4), small, "an interrupt reuses the first size");
            assert_eq!(pool.memory_stats().scratch_idle_bytes, 128);
            pool.scroll_gesture(&mut cx, false, true);
            assert_eq!(paint(&mut pool, &mut cx, 8), large, "the last paint can still reuse the second size");
            assert_eq!(pool.memory_stats(), LayerMemoryStats { active_slots: 1, active_bytes: 128, ..Default::default() });
            paint(&mut pool, &mut cx, 4);
            assert_eq!(pool.memory_stats().scratch_idle_bytes, 128);
            pool.scroll_gesture(&mut cx, false, false);
            assert_eq!(pool.memory_stats(), LayerMemoryStats { active_slots: 1, active_bytes: 64, ..Default::default() });
            pool.scroll_gesture(&mut cx, false, true);
            pool.release_all(&mut cx);
            paint(&mut pool, &mut cx, 8);
            paint(&mut pool, &mut cx, 4);
            assert_eq!(pool.memory_stats().scratch_idle_bytes, 128, "the next tab has its own gesture");
            pool.release_all(&mut cx);
        });
    }

    #[test]
    fn scroll_tile_reuses_document_ink_and_rejects_replaced_text() {
        use crate::paint_plan::{plan_full_into, scroll_tiles, viewport_of};
        use wt::DisplayItem::*;
        let resources = WebResourceStore::new();
        let mut saved: Option<LayerKey> = None;
        let mut scene_key = None;
        for (y, text) in [(16., "one"), (40., "one"), (60., "two")] {
            let mut list = wt::DisplayList::new(wt::Size::new(512., 768.), wt::Size::new(512., 2048.), wt::Color::WHITE);
            list.items.push(PushScroll { id: wt::ScrollId(0), offset: wt::Point::new(0., y) });
            list.items.push(FillRect { rect: wt::Rect::new(0., 500., 200., 30.),
                color: wt::Color::BLACK, radii: wt::BorderRadii::ZERO });
            list.push_text_run(wt::Point::new(4., 560.), 50., text, &wt::FontSpec::default(), wt::Color::BLACK, Default::default());
            list.items.push(PopScroll);
            let shared = SharedList::Frame(Arc::new(list.clone()), 0);
            let mut plan = PaintPlanScratch::default();
            plan_full_into(&list, viewport_of(&list), Default::default(), &mut plan, None);
            let mut stats = plan.stats;
            stats.passes_left = 1;
            assert!(scroll_tiles(&list, &plan, wt::Point::ZERO, 1., false, &mut stats).is_none());
            let mut stats = plan.stats;
            let (tiles, whole) = scroll_tiles(&list, &plan, wt::Point::ZERO, 1., false, &mut stats).unwrap();
            assert!(whole);
            assert_eq!(stats.layer_texels, 2 * 512 * 512);
            assert_eq!(tiles[0].ops.len(), 1);
            let tile = &tiles[1];
            assert_eq!(tile.ops.len(), 2);
            let tree = Subtree { id: 0, tile: Some(tile), source: false, start: 0, ops: &tile.ops, plan: &plan,
                list: &list, shared: Some(&shared), layers: None, resources: &resources, fonts: (1, 1) };
            assert!(matches!(tree.location((512, 512)).owner, Owner::ScrollTile((0, 1))));
            let inner = wt::Point::new(0., y - 512.);
            let block = Arc::new(wt::PaintBlock {
                block_id: wt::PaintBlockId(if text == "one" { 1 } else { 2 }),
                stacking_owner: wt::LayoutBoxId { slot: 1, gen: 1 }, property: Default::default(),
                local_bounds: wt::Rect::new(0., 500., 200., 100.), items: list.items[1..3].to_vec(), text: text.into(),
                fonts: vec![wt::InternedFontId { catalog_gen: 1, index: 0 }], resource_gens: Vec::new(), subplan_3d: None,
            });
            let ink = SceneInk {
                head: wt::SceneHead { placement_id: 1, doc_incarnation: 1, nav_epoch: 1, surface_id: wt::SurfaceId(1),
                    scene_rev: 1, resource_rev: 1 },
                selection: Default::default(), blocks: vec![block].into(), ranges: vec![(1, 0)],
            };
            let (now, _) = tree.effect_key(&ink, inner, (512, 512), 1., &mut Vec::new()).unwrap();
            assert_eq!(now == *scene_key.get_or_insert(now), text == "one");
            if let Some(key) = &saved {
                assert_eq!(key.matches(&tree, inner, 1., &stats), text == "one");
            } else {
                saved = Some(LayerKey::new(&tree, inner, 1., &stats).unwrap());
            }
        }
    }

    #[test]
    fn isolated_blends_reuse_only_the_same_mask_and_internal_backdrop() {
        use wt::DisplayItem::*;
        let r = wt::Rect::new(8., 8., 48., 24.);
        let fill = |color| FillRect { rect: r, color, radii: wt::BorderRadii::ZERO };
        let mut list = wt::DisplayList::new(wt::Size::new(100., 80.), wt::Size::new(100., 80.), wt::Color::WHITE);
        list.items = vec![PushGroup { blend: wt::BlendMode::Normal, isolate: true }, fill(wt::Color::WHITE),
            PushGroup { blend: wt::BlendMode::Exclusion, isolate: false },
            PushMask { bounds: r }, fill(wt::Color::BLACK), MaskSource { luminance: false }, fill(wt::Color::WHITE),
            PopMask, PopGroup, PopGroup];
        let block = Arc::new(wt::PaintBlock {
            block_id: wt::PaintBlockId(1), stacking_owner: wt::LayoutBoxId { slot: 1, gen: 1 },
            property: Default::default(), local_bounds: r, items: list.items.clone(), text: String::new(),
            fonts: Vec::new(), resource_gens: Vec::new(), subplan_3d: None,
        });
        let mut ink = SceneInk {
            head: wt::SceneHead { placement_id: 1, doc_incarnation: 1, nav_epoch: 1, surface_id: wt::SurfaceId(1),
                scene_rev: 1, resource_rev: 1 },
            selection: Default::default(), blocks: vec![block.clone()].into(), ranges: vec![(0, 0)],
        };
        let resources = WebResourceStore::new();
        let mut plan = PaintPlanScratch::default();
        crate::paint_plan::plan_full_into(&list, wt::Rect::new(0., 0., 100., 80.), Default::default(), &mut plan, None);
        assert_eq!(plan.layers[0].kind, LayerKind::Isolate);
        assert_eq!(plan.layers[2].kind, LayerKind::Mask);
        fn group<'a>(plan: &'a PaintPlanScratch, list: &'a wt::DisplayList, resources: &'a WebResourceStore) -> Subtree<'a> {
            let start = plan.ops.iter().position(|op| *op == PlanOp::BeginLayer(0)).unwrap() + 1;
            Subtree { id: 0, tile: None, source: false, start, ops: &plan.ops[start..plan.layer_ranges[0].end],
                plan, list, shared: None, layers: None, resources, fonts: (1, 1) }
        }
        let key = |p: &PaintPlanScratch| group(p, &list, &resources).effect_key(&ink, wt::Point::ZERO, (48, 24), 1., &mut Vec::new());
        let base = key(&plan).unwrap();
        plan.layers[1].kind = LayerKind::Blend(wt::BlendMode::Multiply);
        assert_ne!(key(&plan).unwrap(), base);
        plan.layers[1].kind = LayerKind::Blend(wt::BlendMode::Exclusion);
        plan.layers[2].luminance = true;
        assert_ne!(key(&plan).unwrap(), base);
        plan.layers[2].luminance = false;
        plan.layers[0].backdrops[0].host_region = Some(r);
        assert!(key(&plan).is_none());
        plan.layers[0].backdrops[0].host_region = None;
        assert_eq!(key(&plan).unwrap(), base);

        let group = group(&plan, &list, &resources);
        let recorded = EffectPasses { blocks: group.effect_blocks(&ink), slots: Vec::new(), result: 0,
            recorded: 0, bytes: 0, pins_bitmap: false, surfaces: Vec::new() };
        assert!(group.same_blocks(&ink, &recorded));
        let mut replacement = (*block).clone();
        replacement.items[6] = fill(wt::Color::BLACK);
        ink.blocks = vec![Arc::new(replacement)].into();
        assert!(!group.same_blocks(&ink, &recorded));
    }

    #[test]
    fn isolated_blends_keep_the_child_pixel_grid_in_the_key() {
        use wt::DisplayItem::*;
        let resources = WebResourceStore::new();
        let viewport = wt::Size::new(100., 80.);
        let bounds = wt::Rect::new(0., 0., 64., 24.);
        let fill = |rect, color| FillRect { rect, color, radii: wt::BorderRadii::ZERO };
        // Both a fractional DPI and a fractional viewport origin can put
        // an edge either side of the snap threshold in the child pass.
        for (dpi, x, left) in [(1.25, 0., 179. / 64.), (2., 127. / 512. - 2. * f32::EPSILON, 3.)] {
            let edge = wt::Rect::new(left, 8., 4., 8.);
            let items = vec![PushGroup { blend: wt::BlendMode::Normal, isolate: true }, fill(bounds, wt::Color::WHITE),
                PushGroup { blend: wt::BlendMode::Multiply, isolate: false },
                fill(wt::Rect::new(2., 0., 10., 4.), wt::Color::BLACK), fill(edge, wt::Color::BLACK), PopGroup, PopGroup];
            let block = Arc::new(wt::PaintBlock {
                block_id: wt::PaintBlockId(1), stacking_owner: wt::LayoutBoxId { slot: 1, gen: 1 },
                property: Default::default(), local_bounds: bounds, items, text: String::new(),
                fonts: Vec::new(), resource_gens: Vec::new(), subplan_3d: None,
            });
            let ink = SceneInk {
                head: wt::SceneHead { placement_id: 1, doc_incarnation: 1, nav_epoch: 1, surface_id: wt::SurfaceId(1),
                    scene_rev: 1, resource_rev: 1 },
                selection: Default::default(), blocks: vec![block].into(), ranges: vec![(1, 0)],
            };
            let sample = |dx| {
                let mut list = wt::DisplayList::new(viewport, viewport, wt::Color::WHITE);
                list.items.push(PushTransform([1., 0., 0., 1., dx, 0.]));
                list.items.extend_from_slice(&ink.blocks[0].items);
                list.items.push(PopTransform);
                let mut plan = PaintPlanScratch::default();
                let env = crate::PlanEnv { dpi: dpi as f32, ..Default::default() };
                crate::paint_plan::plan_full_into(&list, wt::Rect::new(0., 0., 100., 80.), env, &mut plan, None);
                let tree = Subtree { id: 0, tile: None, source: false, start: 1, ops: &plan.ops[1..plan.layer_ranges[0].end],
                    plan: &plan, list: &list, shared: None, layers: None, resources: &resources, fonts: (1, 1) };
                let (outer, px) = layer_rect(plan.layers[0].extent, wt::Point::new(x, 0.), dpi, (1., 1.));
                let inner = wt::Point::new((f64::from(x) - outer.pos.x) as f32, 0.);
                let (child, _) = layer_rect(plan.layers[1].extent, inner, dpi, (1., 1.));
                let tx = (f64::from(inner.x) - child.pos.x) as f32 + dx;
                let xf = Affine::translation(tx, 0.);
                let snapped = crate::paint_plan::snap_rect(xf, env.dpi, edge);
                (inner.x + dx, ((snapped.x + tx) * env.dpi).round(), tree.effect_key(&ink, inner, px, dpi, &mut Vec::new()).unwrap())
            };
            let (outer, before, key) = sample(0.);
            let (moved, after, next) = sample(4.);
            assert_eq!(outer, moved);
            assert_eq!(after - before, 1.);
            assert_ne!(key, next);
        }
    }

    #[test]
    fn retained_background_depends_on_the_next_opaque_border_across_blocks() {
        use wt::DisplayItem::*;
        let rect = wt::Rect::new(8., 8., 48., 24.);
        let radii = wt::BorderRadii::all(7.);
        let block = |id, item| Arc::new(wt::PaintBlock {
            block_id: wt::PaintBlockId(id), stacking_owner: wt::LayoutBoxId { slot: 1, gen: 1 },
            property: Default::default(), local_bounds: rect, items: vec![item], text: String::new(),
            fonts: Vec::new(), resource_gens: Vec::new(), subplan_3d: None,
        });
        let fill = block(1, FillRect { rect, radii, color: wt::Color::WHITE });
        let edge = block(2, wt::DisplayItem::border(rect, wt::EdgeSizes::all(3.), [wt::Color::BLACK; 4],
            [wt::BorderStyle::Solid; 4], radii));
        let resources = WebResourceStore::new();
        let mut saved: Option<(LayerKey, EffectKey)> = None;
        for split in [false, true] {
            let size = wt::Size::new(80., 60.);
            let mut list = wt::DisplayList::new(size, size, wt::Color::WHITE);
            list.items.extend([wt::DisplayItem::push_filter(rect, vec![wt::FilterOp::Blur(1.)]), fill.items[0].clone()]);
            // An empty property scope does not survive in the layer plan, but
            // separates a background from the border which would inset it.
            if split { list.items.extend([PushTransform([1., 0., 0., 1., 0., 0.]), PopTransform]); }
            let ink = SceneInk {
                head: wt::SceneHead { placement_id: 1, doc_incarnation: 1, nav_epoch: 1, surface_id: wt::SurfaceId(1),
                    scene_rev: 1, resource_rev: 1 },
                selection: Default::default(), blocks: vec![fill.clone(), edge.clone()].into(), ranges: vec![(1, 0), (list.items.len(), 1)],
            };
            list.items.extend([edge.items[0].clone(), PopFilter]);
            let mut plan = PaintPlanScratch::default();
            crate::paint_plan::plan_full_into(&list, wt::Rect::new(0., 0., 80., 60.), Default::default(), &mut plan, None);
            let start = plan.ops.iter().position(|op| *op == PlanOp::BeginLayer(0)).unwrap() + 1;
            let tree = Subtree { id: 0, tile: None, source: false, start, ops: &plan.ops[start..plan.layer_ranges[0].end],
                plan: &plan, list: &list, shared: None, layers: None, resources: &resources, fonts: (1, 1) };
            assert_eq!(tree.ops.len(), 2);
            let (now, _) = tree.effect_key(&ink, wt::Point::ZERO, (64, 32), 1., &mut Vec::new()).unwrap();
            if let Some((old, before)) = &saved {
                assert_ne!(now, *before);
                assert!(!old.matches(&tree, wt::Point::ZERO, 1., &plan.stats));
            } else {
                saved = Some((LayerKey::new(&tree, wt::Point::ZERO, 1., &plan.stats).unwrap(), now));
            }
        }
    }

    #[test]
    fn retained_node_survives_sibling_and_text_arena_insertion() {
        use wt::DisplayItem::*;
        let node = LayoutNodeId(57);
        let resources = WebResourceStore::new();
        let mut saved = None;
        for inserted in [false, true] {
            let size = wt::Size::new(200., 100.);
            let mut list = wt::DisplayList::new(size, size, wt::Color::WHITE);
            let fill = |x| FillRect { rect: wt::Rect::new(x, 10., 25., 25.), radii: wt::BorderRadii::ZERO, color: wt::Color::BLACK };
            if inserted {
                list.push_text_run(wt::Point::ZERO, 20., "new", &wt::FontSpec::default(), wt::Color::BLACK, Default::default());
                list.items.extend([PushOpacity(0.7), fill(1.), fill(5.), PopOpacity]);
            }
            let item = list.items.len();
            list.items.extend([PushOpacity(0.5), fill(80.)]);
            list.push_text_run(wt::Point::new(80., 10.), 25., "kept", &wt::FontSpec::default(), wt::Color::BLACK, Default::default());
            list.items.extend([wt::DisplayItem::push_filter(wt::Rect::new(80., 10., 25., 25.), vec![wt::FilterOp::Blur(1.)]),
                fill(86.), PopFilter, PopOpacity]);
            let list = Arc::new(list);
            let mut state = CompositorState::default();
            state.on_frame_committed(CompositorFrame { display_list: list.clone(), ..Default::default() });
            assert!(state.install_layers(0, &[LayerSlot { node, item, property: LayerProperty::Opacity }]));
            let mut plan = PaintPlanScratch::default();
            crate::paint_plan::plan_full_into(&list, wt::Rect::new(0., 0., 200., 100.), Default::default(), &mut plan, None);
            let id = plan.layer_ranges.iter().position(|r| r.item == item).unwrap() as u32;
            let start = plan.ops.iter().position(|op| *op == PlanOp::BeginLayer(id)).unwrap() + 1;
            let end = plan.layer_ranges[id as usize].end;
            let shared = SharedList::Frame(list.clone(), 0);
            let tree = Subtree { id, tile: None, source: false, start, ops: &plan.ops[start..end], plan: &plan,
                list: &list, shared: Some(&shared), layers: Some(&state.layers), resources: &resources, fonts: (1, 1) };
            let at = tree.location((32, 32));
            assert!(matches!(at.owner, Owner::Node(owner) if owner == node));
            let key = LayerKey::new(&tree, wt::Point::ZERO, 1., &plan.stats).unwrap();
            let SharedList::Frame(backing, _) = &key.list else { panic!() };
            assert!(Arc::ptr_eq(backing, &list));
            if let Some((old_at, old)) = saved.take() {
                let old: LayerKey = old;
                assert_ne!(old.id, id);
                assert!(old_at == at && old.matches(&tree, wt::Point::ZERO, 1., &plan.stats));
            } else {
                saved = Some((at, key));
            }
        }
    }
}
