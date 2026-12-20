#![forbid(unsafe_code)]

//! Flexbox line distribution, flexible length resolution (§9.7), and
//! cross-axis / baseline alignment helpers extracted from `flex.rs`.

use crate::align_util::{FlexDist, SelfAlign, SelfKw};
use crate::bfc::clamp;
use crate::box_tree::BoxNode;
use crate::paintable::Frag;
use crate::writing_flex_pos::{item_cross_baseline, FlexAxes, VerticalItem};

pub(crate) struct FlexItem<'a> {
    pub b: &'a BoxNode<'a>,
    pub e: crate::bfc::BoxEdges,
    /// Padding plus border on each axis.
    pub pb_main: f32,
    pub pb_cross: f32,
    /// Margins on each axis; auto margins count as zero.
    pub m_main: f32,
    pub m_cross: f32,
    /// Content-box flex base size and main-size limits.
    pub base: f32,
    pub min: f32,
    pub max: f32,
    pub definite_basis: bool,
    /// The content-box main size after flexing.
    pub target: f32,
    /// The line used flex-grow, so no item was asked to shrink below its base.
    pub growing_line: bool,
    pub frozen: bool,
    pub violation: f32,
    pub self_align: SelfAlign,
    pub stretches: bool,
    /// A definite margin-box stretch value, resolved to a border-box cross size.
    pub cross_stretch: Option<f32>,
    /// A column item's width.
    pub width_mode: crate::bfc::WidthMode,
    pub frag: Option<Frag<'a>>,
    pub vertical: Option<VerticalItem>,
    /// Border-box positions along each axis, before any reversal.
    pub main_pos: f32,
    pub cross_pos: f32,
    /// Non-`None` for a `visibility: collapse` item replaced by a 0-main-size
    /// strut with this cross size during the second pass (Flexbox 1 §4.4).
    pub collapsed_strut: Option<f32>,
}

impl<'a> FlexItem<'a> {
    pub fn hypothetical(&self) -> f32 {
        if self.collapsed_strut.is_some() {
            0.0
        } else {
            clamp(self.base, self.min, self.max)
        }
    }

    pub fn outer_main(&self, content: f32) -> f32 {
        if self.collapsed_strut.is_some() {
            0.0
        } else {
            content + self.pb_main + self.m_main
        }
    }

    /// Auto margins at the main start, main end, cross start and cross end.
    pub fn auto_margins(&self, row: bool) -> [bool; 4] {
        let a = self.e.auto;
        if row {
            [a[3], a[1], a[0], a[2]]
        } else {
            [a[0], a[2], a[3], a[1]]
        }
    }

    pub fn cross_size(&self, row: bool) -> f32 {
        self.frag.as_ref().map_or(0.0, |f| if row { f.size.height } else { f.size.width })
    }
}

/// Resolves the flexible lengths of one line (section 9.7), ignoring
/// `visibility: collapse` struts (which occupy 0 main size and take no gaps).
pub(crate) fn resolve_flexible(items: &mut [FlexItem], main_size: f32, gap: f32) {
    let active_count = items.iter().filter(|it| it.collapsed_strut.is_none()).count();
    let gaps = gap * active_count.saturating_sub(1) as f32;
    let hypothetical: f32 = items.iter().map(|it| it.outer_main(it.hypothetical())).sum::<f32>() + gaps;
    let grow = hypothetical < main_size;
    let factor = |it: &FlexItem| {
        let bs = &it.b.style.box_style;
        if grow { bs.limits.flex_grow } else { bs.limits.flex_shrink }
    };
    for it in items.iter_mut() {
        it.growing_line = grow;
        if it.collapsed_strut.is_some() {
            it.frozen = true;
            it.target = 0.0;
            continue;
        }
        let h = it.hypothetical();
        it.frozen = factor(it) == 0.0 || (grow && it.base > h) || (!grow && it.base < h);
        it.target = h;
    }
    let free = |items: &[FlexItem]| {
        main_size
            - gaps
            - items
                .iter()
                .filter(|it| it.collapsed_strut.is_none())
                .map(|it| it.outer_main(if it.frozen { it.target } else { it.base }))
                .sum::<f32>()
    };
    let initial_free = free(items);
    while items.iter().any(|it| !it.frozen) {
        let mut remaining = free(items);
        let inf_grow = grow && items.iter().any(|it| !it.frozen && !it.b.style.box_style.limits.flex_grow.is_finite());
        let inf_shrink = !grow
            && items.iter().any(|it| !it.frozen && !(it.b.style.box_style.limits.flex_shrink * it.base).is_finite());
        let inf_count = if inf_grow {
            items.iter().filter(|it| !it.frozen && !it.b.style.box_style.limits.flex_grow.is_finite()).count() as f32
        } else if inf_shrink {
            items.iter().filter(|it| !it.frozen && !(it.b.style.box_style.limits.flex_shrink * it.base).is_finite()).count()
                as f32
        } else {
            0.0
        };
        let factors: f32 = items.iter().filter(|it| !it.frozen).map(factor).sum();
        if factors < 1.0 {
            let scaled = initial_free * factors;
            if scaled.abs() < remaining.abs() {
                remaining = scaled;
            }
        }
        let scaled_shrink: f32 =
            items.iter().filter(|it| !it.frozen).map(|it| it.b.style.box_style.limits.flex_shrink * it.base).sum();
        let mut total = 0.0;
        for it in items.iter_mut().filter(|it| !it.frozen) {
            let bs = &it.b.style.box_style;
            let mut size = it.base;
            if grow {
                if remaining > 0.0 {
                    if inf_grow {
                        if !bs.limits.flex_grow.is_finite() {
                            size += remaining / inf_count;
                        }
                    } else if factors > 0.0 {
                        size += remaining * bs.limits.flex_grow / factors;
                    }
                }
            } else if remaining < 0.0 {
                if inf_shrink {
                    if !(bs.limits.flex_shrink * it.base).is_finite() {
                        size += remaining / inf_count;
                    }
                } else if scaled_shrink > 0.0 {
                    size += remaining * (bs.limits.flex_shrink * it.base) / scaled_shrink;
                }
            }
            let clamped = clamp(size, it.min, it.max).max(0.0);
            it.violation = clamped - size;
            it.target = clamped;
            total += it.violation;
        }
        let mut progressed = false;
        for it in items.iter_mut().filter(|it| !it.frozen) {
            it.frozen = total.abs() < 1e-3 || (total > 0.0 && it.violation > 0.0) || (total < 0.0 && it.violation < 0.0);
            progressed |= it.frozen;
        }
        if !progressed {
            break;
        }
    }
}

/// The offset of the first item and the space between two items for a
/// distribution of `free` space over `count` items.
pub(crate) fn distribute(
    free: f32,
    count: usize,
    start: bool,
    end: bool,
    center: bool,
    between: bool,
    around: bool,
) -> (f32, f32) {
    let n = count as f32;
    if end {
        (free, 0.0)
    } else if center || (!start && !between && free <= 0.0) {
        (free / 2.0, 0.0)
    } else if free <= 0.0 || start || count == 0 {
        (0.0, 0.0)
    } else if between {
        if count > 1 { (0.0, free / (n - 1.0)) } else { (0.0, 0.0) }
    } else if around {
        (free / n / 2.0, free / n)
    } else {
        (free / (n + 1.0), free / (n + 1.0))
    }
}

pub(crate) fn distribute_flex(free: f32, count: usize, d: FlexDist) -> (f32, f32) {
    if d.safe && free < 0.0 {
        return (if d.safe_start_at_end { free } else { 0.0 }, 0.0);
    }
    distribute(free, count, d.start, d.end, d.center, d.between, d.around)
}

pub(crate) fn item_baseline(f: &Frag<'_>, first: bool) -> f32 {
    if first { f.first_baseline } else { f.last_baseline }.unwrap_or(f.size.height)
}

/// Distances from the two physical line edges to their baseline groups.
#[derive(Default)]
pub(crate) struct LineMetrics {
    pub pos: f32,
    pub cross: f32,
    pub low_ascent: f32,
    pub high_descent: f32,
}

pub(crate) fn measure_line_cross(items: &[FlexItem<'_>], axes: FlexAxes) -> LineMetrics {
    let mut cross = 0.0f32;
    let mut groups = [(f32::NEG_INFINITY, f32::NEG_INFINITY); 2];
    for it in items {
        if let Some(strut) = it.collapsed_strut {
            cross = cross.max(strut);
            continue;
        }
        let outer = it.cross_size(axes.main_x) + it.m_cross;
        cross = cross.max(outer);
        let auto = it.auto_margins(axes.main_x);
        if auto[2] || auto[3] { continue; }
        let first = match it.self_align.kw {
            SelfKw::FirstBaseline => true,
            SelfKw::LastBaseline => false,
            _ => continue,
        };
        if let Some(f) = &it.frag {
            let (pos, high) = item_cross_baseline(f, Some(it.b), it.vertical, axes, first);
            let above = pos + if axes.main_x { it.e.margin.top } else { it.e.margin.left };
            let group = &mut groups[usize::from(high)];
            group.0 = group.0.max(above);
            group.1 = group.1.max(outer - above);
        }
    }
    for (asc, desc) in groups {
        cross = cross.max(asc + desc);
    }
    LineMetrics { pos: 0., cross, low_ascent: groups[0].0, high_descent: groups[1].1 }
}
