#![forbid(unsafe_code)]
//! CSS Grid 2 §9 `subgrid <line-name-list>?`: the parsed line-name list, the
//! shared-axis decision made at style finalization, and the computed and
//! resolved (CSSOM) serializations.

use std::ops::Range;
use std::sync::Arc;

use crate::layout_props::parse_line_names;
use crate::prop_id::PropId;
use crate::shorthand::{ident_in, trim};
use crate::style::{BoxStyle, ComputedStyle, Display, InheritedStyle};
use crate::tokenizer::Token;
use crate::values::{comp_function, split_commas, components, split_components, LengthCtx};

const TEMPLATES: [PropId; 2] = [PropId::GridTemplateColumns, PropId::GridTemplateRows];

/// One item of a `<line-name-list>`.
#[derive(Clone, Debug, PartialEq)]
enum Item {
    /// A bracketed `<line-names>` group, which names one grid line.
    Names(Vec<String>),
    /// `repeat(<integer [1,∞]> | auto-fill, <line-names>+)`; `None` is `auto-fill`.
    Repeat(Option<u32>, Vec<Vec<String>>),
}

/// The authored `<line-name-list>` of a `subgrid` track list: decoded
/// identifiers in source order, with empty groups and duplicates kept.
#[derive(Clone, Debug, PartialEq)]
pub struct SubgridLineList {
    items: Vec<Item>,
}

/// The grid formatting context a box's children take part in, as subgrid
/// eligibility needs it. A `display: contents` box carries its parent's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GridContext {
    /// The grid's inline axis is vertical.
    vertical: bool,
    /// The grid-lanes stacking axis (0 columns, 1 rows); `None` for a grid.
    lane_axis: Option<u8>,
}

/// Parses `subgrid <line-name-list>?`.
pub(crate) fn parse_subgrid_line_list(v: &[Token]) -> Option<SubgridLineList> {
    let comps = split_components(v);
    let (first, rest) = comps.split_first()?;
    if !ident_in(first, &["subgrid"]) {
        return None;
    }
    let mut items = Vec::with_capacity(rest.len());
    let mut has_auto_fill = false;
    for c in rest {
        let Some((name, args)) = comp_function(c) else {
            items.push(Item::Names(parse_line_names(c)?));
            continue;
        };
        if !name.eq_ignore_ascii_case("repeat") {
            return None;
        }
        let parts = split_commas(args);
        let [count, list] = parts.as_slice() else { return None };
        let count = trim(count);
        let count = if ident_in(count, &["auto-fill"]) {
            if std::mem::replace(&mut has_auto_fill, true) {
                return None;
            }
            None
        } else {
            let n = crate::calc::parse_integer(count, &LengthCtx::default())?;
            Some(u32::try_from(n).ok().filter(|n| *n >= 1)?)
        };
        let groups = components(list).map(parse_line_names).collect::<Option<Vec<_>>>()?;
        if groups.is_empty() {
            return None;
        }
        items.push(Item::Repeat(count, groups));
    }
    Some(SubgridLineList { items })
}

fn push_group(out: &mut String, names: &[String], escape: bool) {
    out.push_str(" [");
    for (i, name) in names.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        if escape {
            out.push_str(&crate::cssom::css_escape(name));
        } else {
            out.push_str(name);
        }
    }
    out.push(']');
}

impl SubgridLineList {
    /// The computed value as authored, identifiers decoded: the text layout reads.
    pub(crate) fn to_css(&self) -> String {
        self.write(false)
    }

    /// The computed value as CSSOM serializes it, identifiers escaped.
    pub(crate) fn to_css_escaped(&self) -> String {
        self.write(true)
    }

    fn write(&self, escape: bool) -> String {
        let mut out = String::from("subgrid");
        for item in &self.items {
            match item {
                Item::Names(names) => push_group(&mut out, names, escape),
                Item::Repeat(count, groups) => {
                    match count {
                        Some(n) => out.push_str(&format!(" repeat({n},")),
                        None => out.push_str(" repeat(auto-fill,"),
                    }
                    for names in groups {
                        push_group(&mut out, names, escape);
                    }
                    out.push(')');
                }
            }
        }
        out
    }
}

/// Writes the resolved value of a subgridded axis with `line_count` lines:
/// one group per line in source order, `auto-fill` repeated as many whole
/// times as fit beside every fixed group, cut at the last line and padded
/// with `[]`. Costs linear time in the authored groups plus the output.
pub(crate) fn write_resolved_subgrid(list: &SubgridLineList, line_count: usize, out: &mut String) {
    let fixed = list.items.iter().fold(0usize, |sum, item| {
        sum.saturating_add(match item {
            Item::Names(_) => 1,
            Item::Repeat(Some(n), groups) => (*n as usize).saturating_mul(groups.len()),
            Item::Repeat(None, _) => 0,
        })
    });
    out.push_str("subgrid");
    let mut left = line_count;
    for item in &list.items {
        let (cycles, groups) = match item {
            Item::Names(names) => (1, std::slice::from_ref(names)),
            Item::Repeat(Some(n), groups) => (*n as usize, &groups[..]),
            Item::Repeat(None, groups) => (line_count.saturating_sub(fixed) / groups.len().max(1), &groups[..]),
        };
        let lines = cycles.saturating_mul(groups.len()).min(left);
        for names in groups.iter().cycle().take(lines) {
            push_group(out, names, true);
        }
        left -= lines;
    }
    for _ in 0..left {
        out.push_str(" []");
    }
}

/// The grid-lanes stacking axis as layout picks it: an explicit `column` or
/// `row` direction, else rows only when rows alone have a template (a
/// `subgrid` one included).
fn lane_axis(b: &BoxStyle) -> Option<u8> {
    let ext = b.ext.as_ref()?;
    if !matches!(ext.display_css?, "grid-lanes" | "inline-grid-lanes" | "inline grid-lanes" | "run-in grid-lanes") {
        return None;
    }
    match ext.extra(PropId::GridLanesDirection).and_then(|s| s.split_ascii_whitespace().next()) {
        Some("column") => return Some(0),
        Some("row") => return Some(1),
        _ => {}
    }
    let cols = !b.grid.grid_template_columns.is_empty() || ext.extra(PropId::GridTemplateColumns).is_some();
    let rows = !b.grid.grid_template_rows.is_empty() || ext.extra(PropId::GridTemplateRows).is_some();
    Some(u8::from(!cols && rows))
}

/// The grid context the children of `parent` take part in.
pub(crate) fn grid_context(parent: &ComputedStyle) -> Option<GridContext> {
    let b = &parent.box_style;
    match b.display {
        Display::Grid | Display::InlineGrid => {
            Some(GridContext { vertical: parent.inherited.writing_space().inline_is_y(), lane_axis: lane_axis(b) })
        }
        Display::Contents => b.ext.as_ref()?.contents_grid,
        _ => None,
    }
}

/// Layout and paint containment and skipped contents make an independent
/// formatting context, which cannot be a subgrid.
fn independent(b: &BoxStyle) -> bool {
    let Some(ext) = b.ext.as_ref() else { return false };
    ext.extra(PropId::Contain)
        .is_some_and(|css| css.split_ascii_whitespace().any(|v| matches!(v, "layout" | "paint" | "strict" | "content")))
        || matches!(ext.extra(PropId::ContentVisibility), Some("auto" | "hidden"))
}

/// Decides, at style finalization, which declared `subgrid` axes of a grid
/// container share their parent grid's tracks, with layout's rules: an
/// in-flow item of a grid (or of a grid reached through `display: contents`)
/// that is no query container and no independent formatting context, on an
/// axis that is neither its own nor its parent's grid-lanes stacking axis.
/// The child's axis maps to the parent's through the writing modes; RTL
/// reverses positions but does not swap axes. A `display: contents` box
/// records the context its children join.
pub(crate) fn finish_subgrid(b: &mut BoxStyle, parent: &ComputedStyle, own: &InheritedStyle, out_of_flow: bool) {
    let ctx = grid_context(parent);
    if b.display == Display::Contents {
        if ctx.is_some() || b.ext.is_some() {
            b.ext.get_or_insert_with(Default::default).contents_grid = ctx;
        }
        return;
    }
    if !matches!(b.display, Display::Grid | Display::InlineGrid)
        || b.ext.as_ref().is_none_or(|e| e.subgrid_lines.iter().all(Option::is_none))
    {
        return;
    }
    let shared = ctx.filter(|_| !out_of_flow && !b.is_size_container() && !independent(b));
    let own_lanes = lane_axis(b);
    let vertical = own.writing_space().inline_is_y();
    let Some(ext) = b.ext.as_mut() else { return };
    for (i, id) in TEMPLATES.into_iter().enumerate() {
        let participates = shared.is_some_and(|g| {
            let parent_axis = if vertical == g.vertical { i } else { 1 - i };
            own_lanes.is_none_or(|a| usize::from(a) == i) && g.lane_axis.is_none_or(|a| usize::from(a) == parent_axis)
        });
        ext.subgrid_standalone[i] = ext.subgrid_lines[i].is_some() && !participates;
        // Without a parent grid the used value is `none` (Grid 2 §9).
        if ctx.is_none() && ext.subgrid_lines[i].is_some() {
            ext.set_extra(id, None);
        }
    }
}

/// The CSS-wide-keyword copy of one axis's `subgrid` state from `src`,
/// rebuilding the layout text a standalone source may have dropped.
pub(crate) fn copy_subgrid(dst: &mut BoxStyle, src: &BoxStyle, axis: usize) {
    let lines = src.ext.as_ref().and_then(|e| e.subgrid_lines[axis].clone());
    let text = match &lines {
        Some(list) => Some(list.to_css()),
        None => src.ext.as_ref().and_then(|e| e.extra(TEMPLATES[axis])).map(str::to_owned),
    };
    if text.is_some() || dst.ext.is_some() {
        let ext = dst.ext.get_or_insert_with(Default::default);
        ext.set_extra(TEMPLATES[axis], text);
        ext.subgrid_lines[axis] = lines;
    }
}

/// Stores a parsed `subgrid` declaration, or clears one for an ordinary template.
pub(crate) fn set_subgrid(b: &mut BoxStyle, axis: usize, list: Option<SubgridLineList>) {
    if list.is_none() && b.ext.is_none() {
        return;
    }
    let ext = b.ext.get_or_insert_with(Default::default);
    ext.set_extra(TEMPLATES[axis], list.as_ref().map(SubgridLineList::to_css));
    ext.subgrid_lines[axis] = list.map(Arc::new);
}

/// The resolved `grid-template-columns` / `-rows` of a declared `subgrid`
/// axis, or `None` to resolve ordinary tracks (no `subgrid`, or a standalone
/// axis of a generated grid box). `axis` is layout's used sizes and explicit
/// range for the axis; a shared axis lists one group per explicit line.
/// Without a generated grid box (`has_box` false, or no grid) the resolved
/// value is the computed list, as it is without layout evidence.
pub(crate) fn resolved_subgrid(b: &BoxStyle, cols: bool, axis: Option<(&[f32], Range<usize>)>, has_box: bool) -> Option<String> {
    let i = usize::from(!cols);
    let ext = b.ext.as_ref()?;
    let list = ext.subgrid_lines[i].as_deref();
    if !has_box || !matches!(b.display, Display::Grid | Display::InlineGrid) {
        return list.map(SubgridLineList::to_css_escaped).or_else(|| ext.extra(TEMPLATES[i]).map(str::to_owned));
    }
    if ext.subgrid_standalone[i] {
        return None;
    }
    let text = ext.extra(TEMPLATES[i])?;
    match (list, axis) {
        (Some(list), Some((sizes, explicit))) => {
            let end = explicit.end.min(sizes.len());
            let start = explicit.start.min(end);
            let mut out = String::new();
            write_resolved_subgrid(list, end - start + 1, &mut out);
            Some(out)
        }
        (Some(list), None) => Some(list.to_css_escaped()),
        (None, _) => Some(text.to_owned()),
    }
}
