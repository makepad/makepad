//! The painter retains only indices into the current display list. Public plans resolve
//! those indices against the same list before returning to their caller.
use super::*;
use super::plane3d::{Piece, PlaneSort, Scene};

#[derive(Clone, Debug, PartialEq)]
pub enum PlanOp {
    PushClip(wt::Rect),
    PopClip,
    Draw(DrawItem<usize>),
    BeginLayer(u32),
    MaskSource(u32),
    EndLayer(u32),
    Backdrop { layer: u32, index: u32 },
    BeginPlane(u32),
    EndPlane,
}

impl PlanOp {
    pub(crate) fn into_borrowed<'a>(self, list: &'a wt::DisplayList) -> PaintOp<'a> {
        match self {
            Self::PushClip(rect) => PaintOp::PushClip(rect),
            Self::PopClip => PaintOp::PopClip,
            Self::BeginLayer(id) => PaintOp::BeginLayer(id),
            Self::EndLayer(id) => PaintOp::EndLayer(id),
            Self::MaskSource(id) => PaintOp::MaskSource(id),
            Self::Backdrop { layer, index } => PaintOp::Backdrop { layer, index },
            Self::BeginPlane(id) => PaintOp::BeginPlane(id),
            Self::EndPlane => PaintOp::EndPlane,
            Self::Draw(d) => PaintOp::Draw(PlannedItem {
                item: &list.items[d.item], transform: d.transform, opacity: d.opacity,
                matrix: d.matrix, rounded_clip: d.rounded_clip, on_grid: d.on_grid, pixelated: d.pixelated,
            }),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct IndexedShape {
    pub(crate) index: usize,
    pub(crate) transform: Affine,
    /// Only a live box differing from the list needs a copy in the fitted layer.
    pub(crate) resolved: Option<Arc<RoundedClip>>,
}

impl IndexedShape {
    /// The item that names the shape.
    pub(crate) fn item<'a>(&self, list: &'a wt::DisplayList) -> &'a wt::DisplayItem { &list.items[self.index] }

    pub(crate) fn borrowed<'a>(&self, list: &'a wt::DisplayList) -> ShapeMask<'a> {
        let shape = match self.item(list) {
            wt::DisplayItem::PushClipShape(shape) => MaskShape::Shape(shape),
            wt::DisplayItem::PushClip { rect, radii } =>
                MaskShape::Box(self.resolved.as_deref().copied().unwrap_or(RoundedClip { rect: *rect, radii: *radii })),
            wt::DisplayItem::PushSvgClipPath(clip) => MaskShape::SvgClip(clip),
            wt::DisplayItem::PushSvgMask(mask) => MaskShape::SvgMask(mask),
            _ => unreachable!(),
        };
        ShapeMask { shape, transform: self.transform }
    }
}

pub type LayerSpec = LayerDescriptor<IndexedShape>;

impl LayerSpec {
    pub(super) fn into_borrowed(self, list: &wt::DisplayList) -> LayerPlan<'_> {
        let LayerDescriptor { kind, parent, extent, opacity, stages, shape, luminance,
            content_splits, backdrops, outer_clip, layered } = self;
        LayerDescriptor { kind, parent, extent, opacity, stages, shape: shape.map(|s| s.borrowed(list)),
            luminance, content_splits, backdrops, outer_clip, layered }
    }
}

#[derive(Default)]
pub(super) struct ScratchPool {
    pub(super) extras: Vec<Box<ScopeExtras>>,
    pub(super) stages: Vec<Vec<FxStage>>,
    pub(super) clips: Vec<Vec<wt::Rect>>,
    pub(super) backdrops: Vec<Vec<BackdropPlan>>,
    matrices: Vec<Arc<ColorMatrix>>,
    next_matrix: usize,
    pub(super) budget: budget::BudgetScratch,
}

fn recycle<T>(buf: &mut Vec<T>, pool: &mut Vec<Vec<T>>) {
    if buf.capacity() != 0 {
        buf.clear();
        pool.push(std::mem::take(buf));
    }
}

impl ScratchPool {
    pub(super) fn matrix(&mut self, value: ColorMatrix) -> Arc<ColorMatrix> {
        let i = self.next_matrix;
        self.next_matrix += 1;
        if i == self.matrices.len() {
            self.matrices.push(Arc::new(value));
        } else {
            *Arc::make_mut(&mut self.matrices[i]) = value;
        }
        Arc::clone(&self.matrices[i])
    }

    pub(super) fn recycle_stages(&mut self, stages: &mut Vec<FxStage>) {
        recycle(stages, &mut self.stages);
    }

    pub(super) fn recycle_backdrop(&mut self, b: &mut BackdropPlan) {
        self.recycle_stages(&mut b.stages);
        recycle(&mut b.open_clips, &mut self.clips);
    }

    fn recycle_layer(&mut self, layer: &mut LayerSpec) {
        self.recycle_stages(&mut layer.stages);
        for b in &mut layer.backdrops { self.recycle_backdrop(b); }
        recycle(&mut layer.backdrops, &mut self.backdrops);
    }

    fn recycle_extras(&mut self, mut extra: Box<ScopeExtras>) {
        for (_, mut b) in extra.pending.drain(..) { self.recycle_backdrop(&mut b); }
        extra.blends.clear();
        extra.host_crops.clear();
        self.extras.push(extra);
    }
}

#[derive(Default)]
pub(crate) struct LayerRange {
    pub(crate) item: usize,
    pub(crate) source: Option<usize>,
    pub(crate) end: usize,
    pub(crate) live: bool,
}

#[derive(Clone, Copy)]
pub(super) enum OpacityTarget {
    Layer(u32),
    Draw(usize),
}

/// Workspace for successive frames. Every item and mask index belongs to the most
/// recently planned display list. Neither the list nor its strings or polygons are retained.
#[derive(Default)]
pub struct PaintPlanScratch {
    #[cfg(test)]
    pub(crate) resets: usize,
    pub ops: Vec<PlanOp>,
    pub layers: Vec<LayerSpec>,
    pub(crate) layer_ranges: Vec<LayerRange>,
    pub(crate) overrides: crate::compositor::LayerOverrides,
    pub(super) opacities: HashMap<usize, OpacityTarget>,
    /// A replaced or newly resolved SVG definition changes the actual pass graph.
    pub(super) filter_sources: HashMap<wt::SvgHandle, Option<u64>>,
    pub(crate) filter_index: crate::spatial_plan::FilterIndex,
    /// The 3D planes `PlanOp::BeginPlane` names.
    pub planes: Vec<PlanePlan>,
    pub stats: PaintStats,
    pub(super) plane_sort: Vec<PlaneSort>,
    pub(super) scenes: Vec<Scene>,
    pub(super) pieces: Vec<Piece>,
    pub(super) piece_scratch: Vec<Piece>,
    pub(super) scene_ops: Vec<PlanOp>,
    pub(super) scopes: Vec<Scope>,
    pub(super) stack: Vec<Frame>,
    pub(super) clips: Vec<wt::Rect>,
    pub(super) pool: ScratchPool,
    pub(crate) hits: Vec<usize>,
    pub(crate) ranges: Vec<(usize, usize)>,
    /// Peeled spatial-index scopes the current query emits.
    pub(crate) scope_marks: Vec<bool>,
    /// Widths of the runs measured by their characters, for the list being planned.
    pub(super) text_memo: TextBoundsMemo,
}

impl PaintPlanScratch {
    pub(crate) fn filters_current(&self, res: &WebResourceStore) -> bool {
        self.filter_index.current(Some(res))
            && self.filter_sources.iter().all(|(&id, &generation)| res.svg(id).map(|svg| svg.generation) == generation)
    }

    pub(super) fn reset(&mut self) {
        #[cfg(test)]
        { self.resets += 1; }
        self.ops.clear();
        self.layer_ranges.clear();
        self.opacities.clear();
        self.filter_sources.clear();
        self.planes.clear();
        self.plane_sort.clear();
        self.scenes.clear();
        self.pieces.clear();
        for mut layer in self.layers.drain(..) { self.pool.recycle_layer(&mut layer); }
        self.stats = PaintStats::default();
        self.pool.budget.chain.passes.clear();
        self.pool.budget.chain.composite = None;
        self.pool.next_matrix = 0;
    }

    /// Index the final op order, after any 3D context has reordered its pieces.
    pub(super) fn index_layers(&mut self, list: &wt::DisplayList) {
        if self.layers.is_empty() { return; }
        // The last live draw identifies all enclosing layers in one linear walk.
        let mut last_live = None;
        for (i, op) in self.ops.iter().enumerate() {
            match op {
                PlanOp::Draw(draw) if matches!(list.items[draw.item],
                    wt::DisplayItem::DrawVideo { .. } | wt::DisplayItem::EmbedSurface { .. }) => last_live = Some(i),
                PlanOp::BeginLayer(id) => self.layer_ranges[*id as usize].end = i,
                PlanOp::MaskSource(id) => self.layer_ranges[*id as usize].source = Some(i),
                PlanOp::EndLayer(id) => {
                    let range = &mut self.layer_ranges[*id as usize];
                    range.live = last_live.is_some_and(|at| at > range.end);
                    range.end = i;
                }
                _ => {}
            }
        }
    }

    /// The op that emitted the instance. A layer applies opacity at composite time.
    pub(crate) fn opacity_op(&self, item: usize) -> Option<usize> {
        Some(match *self.opacities.get(&item)? {
            OpacityTarget::Draw(i) => i,
            OpacityTarget::Layer(id) => self.layer_ranges[id as usize].end,
        })
    }

    pub(crate) fn patch_opacity(&mut self, item: usize, opacity: f32) -> bool {
        // At zero the subtree may disappear. At one an isolation boundary may disappear.
        if !(opacity > 0. && opacity < 1.) { return false; }
        match self.opacities.get(&item) {
            Some(OpacityTarget::Layer(id)) => self.layers[*id as usize].opacity = opacity,
            Some(OpacityTarget::Draw(i)) => {
                let PlanOp::Draw(draw) = &mut self.ops[*i] else { return false };
                draw.opacity = opacity;
            }
            None => return false,
        }
        true
    }

    pub(super) fn finish_scope(&mut self, mut scope: Scope) {
        if let Some(extra) = scope.extras.take() { self.pool.recycle_extras(extra); }
        if scope.id.is_some() {
            self.layer_ranges.push(LayerRange { item: scope.open_item, ..Default::default() });
            self.layers.push(scope.layer);
        } else {
            self.pool.recycle_layer(&mut scope.layer);
        }
    }

    pub(crate) fn into_borrowed(self, list: &wt::DisplayList) -> PaintPlan<'_> {
        PaintPlan {
            ops: self.ops.into_iter().map(|op| op.into_borrowed(list)).collect(),
            layers: self.layers.into_iter().map(|layer| layer.into_borrowed(list)).collect(),
            planes: self.planes,
            stats: self.stats,
        }
    }

    pub(crate) fn clear_document(&mut self) {
        self.reset();
        const LIMIT: usize = 64 * 1024;
        fn trim<T>(vec: &mut Vec<T>) {
            vec.clear();
            if vec.capacity() > LIMIT { *vec = Vec::new(); }
        }
        trim(&mut self.ops);
        trim(&mut self.layers);
        trim(&mut self.layer_ranges);
        self.opacities = HashMap::new();
        self.filter_index = Default::default();
        self.filter_sources = HashMap::new();
        trim(&mut self.scopes);
        trim(&mut self.stack);
        trim(&mut self.clips);
        trim(&mut self.hits);
        trim(&mut self.ranges);
        trim(&mut self.scope_marks);
        trim(&mut self.planes);
        trim(&mut self.plane_sort);
        trim(&mut self.scene_ops);
        // Cold effect payloads can retain many small buffers from the old page.
        self.pool = ScratchPool::default();
        self.text_memo = TextBoundsMemo::default();
    }
}
