#![forbid(unsafe_code)]
use super::{Ctx, Frag, Grid, Item, Range};

/// Baselines along physical x, shared across inherited columns in horizontal
/// grids and inherited rows in vertical grids. Metrics are measured from the
/// logical alignment edge and projected into the parent track after alignment.
#[derive(Default)]
pub(crate) struct InlineGroups(Vec<InlineMember>);

struct InlineMember {
    track: usize,
    end: bool,
    metric: f32,
    item: usize,
    ancestors: Vec<usize>,
    /// An `align-content` participant: pad it rather than move it; `true` when
    /// its width follows its content.
    content: Option<bool>,
}

impl InlineGroups {
    pub(crate) fn collect(
        &mut self, ctx: &mut Ctx,
        g: &Grid<'_>,
        it: &Item<'_>,
        span: &Range<usize>,
        e: &crate::sizing::BoxEdges,
        content: Option<bool>,
        index: usize,
        frag: &mut Frag<'_>,
    ) -> Option<bool> {
        let local = crate::grid::baseline::inline_metric(ctx, g, it, span, e, frag.size.width, Some(frag), None);
        self.collect_measured(local, content, index, frag);
        local.filter(|_| content.is_none()).map(|(_, end, _)| end)
    }

    pub(crate) fn collect_measured(
        &mut self, local: Option<(usize, bool, f32)>, content: Option<bool>, index: usize, frag: &mut Frag<'_>,
    ) {
        if let Some((track, end, metric)) = local {
            self.0.push(InlineMember {
                track,
                end,
                metric,
                item: index,
                ancestors: Vec::new(),
                content,
            });
        }
        if let Some(info) = frag.grid_abspos.as_mut() {
            for mut m in info.inline.0.drain(..) {
                m.ancestors.push(index);
                self.0.push(m);
            }
        }
    }

    pub(crate) fn align(mut self, grid: &Grid<'_>, inner: &mut crate::bfc::Inner<'_>) -> Self {
        if self.0.is_empty() {
            return self;
        }
        let axis = usize::from(grid.vertical);
        let reverse = crate::writing_flex_pos::start_at_max(grid.style.inherited.writing_space(), true);
        let mut targets = vec![[f32::NEG_INFINITY; 2]; grid.tracks[axis].len()];
        for m in &self.0 {
            let target = &mut targets[m.track][usize::from(m.end)];
            *target = target.max(m.metric);
        }
        for m in &mut self.0 {
            let target = targets[m.track][usize::from(m.end)];
            let shim = target - m.metric;
            if shim != 0.0 {
                let mut children = &mut inner.children;
                for &index in m.ancestors.iter().rev() {
                    children = &mut children[index].children;
                }
                let (item, high) = (&mut children[m.item], m.end != reverse);
                if let Some(grows) = m.content {
                    // The box stays against the group's edge as it grows.
                    crate::grid::baseline::pad(item, shim.max(0.0), true, high, grows);
                    if grows && high { item.pos.x -= shim; }
                } else {
                    item.pos.x += if high { -shim } else { shim };
                }
            }
            if let Some(a) = &grid.shared[axis] {
                let span = m.track..m.track + 1;
                m.metric = target + a.edges(&span)[usize::from(m.end)];
                m.track = a.project(&span).start;
                m.end ^= a.reverse;
            }
        }
        if grid.shared[axis].is_some() {
            self
        } else {
            Self::default()
        }
    }
}
