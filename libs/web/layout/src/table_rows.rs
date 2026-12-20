#![forbid(unsafe_code)]

//! Row and row-group height distribution (CSS Tables 3 §3.10).

use super::{LengthOrAuto, Table};
use makepad_web_css::{Display, LengthPercentage};

#[derive(Clone, Copy, Default)]
pub(super) struct RowSize {
    pub(super) height: f32,
    /// A length height was specified.
    pub(super) fixed: bool,
    /// A percentage height, as a fraction of the distributed table or group height.
    pub(super) percent: Option<f32>,
    /// A cell spanning more than one row starts here.
    pub(super) starts_span: bool,
}

impl RowSize {
    pub(super) fn specify(&mut self, value: &LengthOrAuto) {
        match value {
            LengthOrAuto::Length(LengthPercentage::Percent(p)) => {
                self.percent = Some(self.percent.unwrap_or(0.0).max(p / 100.0));
            }
            _ => if let Some(v) = value.resolve_opt(None) {
                self.height = self.height.max(v);
                self.fixed = true;
            }
        }
    }
}

/// Grow toward percentage heights of `base`; returns the space left over.
fn grow_percent(heights: &mut [&mut f32], percents: &[Option<f32>], base: f32, extra: f32) -> f32 {
    let want: Vec<f32> = heights.iter().zip(percents)
        .map(|(h, p)| p.map_or(0.0, |p| (p * base - **h).max(0.0))).collect();
    let total: f32 = want.iter().sum();
    if total <= 0.0 { return extra }
    let give = extra.min(total);
    for (h, w) in heights.iter_mut().zip(want) {
        **h += give * w / total;
    }
    extra - give
}

/// Add `extra` to the chosen entries in proportion to their height, or equally
/// when all are zero. Returns whether any entry was chosen.
fn share<T>(items: &mut [T], extra: f32, choose: impl Fn(&T) -> bool, height: impl Fn(&mut T) -> &mut f32) -> bool {
    let (mut count, mut total) = (0usize, 0.0f32);
    for item in items.iter_mut().filter(|i| choose(i)) {
        count += 1;
        total += *height(item);
    }
    if count == 0 { return false }
    for item in items.iter_mut().filter(|i| choose(i)) {
        let h = height(item);
        *h += extra * if total > 0.0 { *h / total } else { 1.0 / count as f32 };
    }
    true
}

/// Spread `extra` over `rows`. `base` resolves percentage rows; `spanning`
/// selects the rules for one cell spanning these rows rather than a group or
/// table height.
pub(super) fn distribute_rows(rows: &mut [RowSize], mut extra: f32, base: Option<f32>, spanning: bool) {
    if extra <= 0.0 || rows.is_empty() { return }
    if let Some(base) = base {
        let percents: Vec<_> = rows.iter().map(|r| r.percent).collect();
        let mut heights: Vec<_> = rows.iter_mut().map(|r| &mut r.height).collect();
        extra = grow_percent(&mut heights, &percents, base, extra);
        if extra <= 0.0 { return }
    }
    if spanning {
        let count = rows[1..].iter().filter(|r| r.starts_span).count();
        if count > 0 {
            for row in rows[1..].iter_mut().filter(|r| r.starts_span) {
                row.height += extra / count as f32;
            }
            return;
        }
    }
    let constrained = |r: &RowSize| r.fixed || base.is_some() && r.percent.is_some();
    if share(rows, extra, |r| !constrained(r) && r.height > 0.0, |r| &mut r.height) { return }
    if spanning && rows.iter().all(|r| r.height <= 0.0) {
        rows.last_mut().unwrap().height += extra;
        return;
    }
    if !spanning && share(rows, extra, |r| !constrained(r), |r| &mut r.height) { return }
    if share(rows, extra, |r| r.height > 0.0, |r| &mut r.height) { return }
    share(rows, extra, |_| true, |r| &mut r.height);
}

struct Section {
    height: f32,
    body: bool,
    fixed: bool,
    percent: Option<f32>,
}

/// Grow the row groups (and their rows) until the grid is `target` tall.
/// Returns each group's height excluding the spacing around it.
pub(super) fn distribute_table(table: &Table<'_>, rows: &mut [RowSize], target: Option<f32>) -> Vec<f32> {
    let vgap = table.vgap;
    let inner_gaps = |n: usize| n.saturating_sub(1) as f32 * vgap;
    let mut sections: Vec<Section> = table.groups.iter().map(|g| {
        let mut spec = RowSize::default();
        spec.specify(table.flow.block_size(&g.node.style.box_style));
        let range = g.rows.clone();
        let gaps = inner_gaps(range.len());
        let row_percent: f32 = rows[range.clone()].iter().filter_map(|r| r.percent).sum();
        let mut height = rows[range.clone()].iter().map(|r| r.height).sum::<f32>() + gaps;
        // A group's own length height is a minimum for its rows.
        if spec.fixed && spec.height > height {
            distribute_rows(&mut rows[range.clone()], spec.height - height, Some((spec.height - gaps).max(0.0)), false);
            height = spec.height;
        }
        let percent = spec.percent.or((row_percent > 0.0).then_some(row_percent.min(1.0)));
        let fixed = spec.fixed || !range.is_empty() && rows[range].iter().all(|r| r.fixed);
        Section { height, body: g.node.style.box_style.display == Display::TableRowGroup, fixed, percent }
    }).collect();
    let Some(target) = target else {
        return sections.iter().map(|s| s.height).collect();
    };
    let occupied = |s: &Section, rows: usize| rows > 0 || s.height > 0.0;
    let count = sections.iter().zip(&table.groups).filter(|(s, g)| occupied(s, g.rows.len())).count();
    let used = sections.iter().map(|s| s.height).sum::<f32>() + (count + 1) as f32 * vgap;
    let mut extra = (target - used).max(0.0);
    let base = (target - (rows.len() + 1) as f32 * vgap).max(0.0);
    let before: Vec<f32> = sections.iter().map(|s| s.height).collect();
    if extra > 0.0 {
        let percents: Vec<_> = sections.iter().map(|s| s.percent).collect();
        let mut heights: Vec<_> = sections.iter_mut().map(|s| &mut s.height).collect();
        extra = grow_percent(&mut heights, &percents, base, extra);
    }
    if extra > 0.0 {
        // Automatic groups with content grow together; header and footer groups
        // that are empty or specified leave the rest to the body groups.
        let bodies = sections.iter().any(|s| s.body);
        let pool = |s: &Section| !bodies || s.body;
        let auto = |s: &Section| !s.fixed && s.percent.is_none();
        let _ = share(&mut sections, extra, |s| auto(s) && s.height > 0.0, |s| &mut s.height)
            || share(&mut sections, extra, |s| pool(s) && auto(s), |s| &mut s.height)
            || share(&mut sections, extra, |s| pool(s) && s.fixed, |s| &mut s.height)
            || share(&mut sections, extra, pool, |s| &mut s.height);
    }
    for ((g, section), before) in table.groups.iter().zip(&sections).zip(before) {
        distribute_rows(&mut rows[g.rows.clone()], section.height - before, Some(base), false);
    }
    sections.iter().map(|s| s.height).collect()
}
