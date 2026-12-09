//! The painter retains only indices into the current display list. Public plans resolve
//! those indices against the same list before returning to their caller.
use super::*;

#[derive(Clone, Debug, PartialEq)]
pub enum PlanOp {
    PushClip(wt::Rect),
    PopClip,
    Draw(DrawItem<usize>),
    BeginLayer(u32),
    MaskSource(u32),
    EndLayer(u32),
    Backdrop { layer: u32, index: u32 },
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
            Self::Draw(d) => PaintOp::Draw(PlannedItem {
                item: &list.items[d.item], transform: d.transform, opacity: d.opacity,
                matrix: d.matrix, rounded_clip: d.rounded_clip,
            }),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct IndexedShape {
    pub(super) index: usize,
    pub(super) transform: Affine,
}

impl IndexedShape {
    pub(crate) fn borrowed<'a>(&self, list: &'a wt::DisplayList) -> ShapeMask<'a> {
        let wt::DisplayItem::PushClipShape(shape) = &list.items[self.index] else { unreachable!() };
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

/// Workspace for successive frames. Every item and mask index belongs to the most
/// recently planned display list. Neither the list nor its strings or polygons are retained.
#[derive(Default)]
pub struct PaintPlanScratch {
    pub ops: Vec<PlanOp>,
    pub layers: Vec<LayerSpec>,
    pub stats: PaintStats,
    pub(super) scopes: Vec<Scope>,
    pub(super) stack: Vec<Frame>,
    pub(super) clips: Vec<wt::Rect>,
    pub(super) pool: ScratchPool,
    pub(crate) hits: Vec<usize>,
    pub(crate) ranges: Vec<(usize, usize)>,
    /// Peeled spatial-index scopes the current query emits.
    pub(crate) scope_marks: Vec<bool>,
}

impl PaintPlanScratch {
    pub(super) fn reset(&mut self) {
        self.ops.clear();
        for mut layer in self.layers.drain(..) { self.pool.recycle_layer(&mut layer); }
        self.stats = PaintStats::default();
        self.pool.budget.chain.passes.clear();
        self.pool.budget.chain.composite = None;
        self.pool.next_matrix = 0;
    }

    pub(super) fn finish_scope(&mut self, mut scope: Scope) {
        if let Some(extra) = scope.extras.take() { self.pool.recycle_extras(extra); }
        if scope.id.is_some() {
            self.layers.push(scope.layer);
        } else {
            self.pool.recycle_layer(&mut scope.layer);
        }
    }

    pub(crate) fn into_borrowed(self, list: &wt::DisplayList) -> PaintPlan<'_> {
        PaintPlan {
            ops: self.ops.into_iter().map(|op| op.into_borrowed(list)).collect(),
            layers: self.layers.into_iter().map(|layer| layer.into_borrowed(list)).collect(),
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
        trim(&mut self.scopes);
        trim(&mut self.stack);
        trim(&mut self.clips);
        trim(&mut self.hits);
        trim(&mut self.ranges);
        trim(&mut self.scope_marks);
        // Cold effect payloads can retain many small buffers from the old page.
        self.pool = ScratchPool::default();
    }
}
