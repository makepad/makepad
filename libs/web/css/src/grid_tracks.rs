#![forbid(unsafe_code)]

//! CSS Grid 1/2 track-list grammar: `<line-names>`, `<track-size>`,
//! `<track-list>` / `<auto-track-list>`, `grid-template-areas`, grid line
//! placement and the used sizes of an empty grid's explicit tracks.

use crate::layout_props::{GridArea, GridAutoFlow, GridLine, LineName, TrackBreadth, TrackEntry, TrackRepeat, TrackSize, MAX_GRID_LINE};
use crate::shorthand::{ident_in, kw, parse_lp, trim};
use crate::style::BoxStyle;
use crate::tokenizer::Token;
use crate::values::{comp_function, split_commas, components, LengthCtx, LengthPercentage};

pub(crate) fn integer(v: &[Token]) -> Option<i32> {
    crate::calc::parse_integer(v, &LengthCtx::default())
}

/// A `<custom-ident>` usable as a grid line or area name.
pub(crate) fn line_name(c: &[Token]) -> Option<String> {
    let w = crate::values::comp_ident(c)?;
    let reserved = ["span", "auto", "inherit", "initial", "unset", "revert", "revert-layer", "default"];
    (!reserved.iter().any(|r| w.eq_ignore_ascii_case(r))).then(|| w.to_owned())
}

impl GridLine {
    pub(crate) fn is_bare_name(&self) -> bool {
        matches!(self, Self::Named(_, 0))
    }
}

/// A missing grid line copies a bare name from this position, or defaults to
/// `auto`. Column-start copies row-start and each end copies its start (Grid 1 §8.4).
pub(crate) fn placement_source(index: usize) -> usize {
    if index == 3 { 1 } else { 0 }
}

/// `auto | <custom-ident> | [<integer> && <custom-ident>?] | [span && [<integer> || <custom-ident>]]`.
pub(crate) fn grid_line(v: &[Token]) -> Option<GridLine> {
    let limit = MAX_GRID_LINE;
    if ident_in(v, &["auto"]) {
        return Some(GridLine::Auto);
    }
    let mut count_is_calc = false;
    let (mut span, mut count, mut name) = (false, None, None);
    let mut parts = components(v).peekable();
    while let Some(c) = parts.next() {
        let at_edge = (count.is_none() && name.is_none()) || parts.peek().is_none();
        if ident_in(c, &["span"]) && !span && at_edge {
            span = true;
        } else if let (Some(n), None) = (integer(c), count) {
            count_is_calc = matches!(c.first(), Some(Token::Function(_)));
            count = Some(n);
        } else if let (Some(n), None) = (line_name(c), &name) {
            name = Some(n);
        } else {
            return None;
        }
    }
    if span && count.is_none() && name.is_none() {
        return None;
    }
    let mut n = count.unwrap_or(if span { 1 } else { 0 });
    if span && n <= 0 {
        if count_is_calc { n = 1; } else { return None; }
    }
    match (span, name) {
        (true, None) => Some(GridLine::Span(n.min(limit) as u16)),
        (true, Some(name)) => Some(GridLine::SpanNamed(n.min(limit) as u16, LineName::new(&name))),
        (false, None) => (n != 0).then(|| GridLine::Line(n.clamp(-limit, limit))),
        (false, Some(name)) => (count != Some(0)).then(|| GridLine::Named(LineName::new(&name), n.clamp(-limit, limit))),
    }
}

fn track_length(value: &[Token], ctx: &LengthCtx) -> Option<LengthPercentage> {
    if crate::values::negative_literal(value) { return None; }
    match parse_lp(value, ctx)? {
        LengthPercentage::Px(n) | LengthPercentage::Percent(n) if !n.is_finite() => None,
        length => Some(crate::cascade::non_negative(length)),
    }
}

fn breadth(value: &[Token], ctx: &LengthCtx) -> Option<TrackBreadth> {
    if let [Token::Dimension { value, unit, .. }] = value {
        if unit.eq_ignore_ascii_case("fr") {
            return (value.is_finite() && *value >= 0.0).then_some(TrackBreadth::Fr(*value));
        }
    }
    if matches!(value.first(), Some(Token::Function(_))) {
        if let Some(fr) = crate::calc::parse_flex(value, ctx) {
            return fr.is_finite().then_some(TrackBreadth::Fr(fr.max(0.0)));
        }
    }
    if ident_in(value, &["auto"]) {
        Some(TrackBreadth::Auto)
    } else if ident_in(value, &["min-content"]) {
        Some(TrackBreadth::MinContent)
    } else if ident_in(value, &["max-content"]) {
        Some(TrackBreadth::MaxContent)
    } else {
        track_length(value, ctx).map(TrackBreadth::Length)
    }
}

pub(crate) fn parse_track_size(value: &[Token], ctx: &LengthCtx) -> Option<TrackSize> {
    if let Some((name, args)) = comp_function(value) {
        if name.eq_ignore_ascii_case("fit-content") {
            return track_length(trim(args), ctx).map(TrackSize::FitContent);
        }
        if name.eq_ignore_ascii_case("minmax") {
            let parts = split_commas(args);
            let [min, max] = parts.as_slice() else { return None };
            let min = breadth(trim(min), ctx)?;
            if matches!(min, TrackBreadth::Fr(_)) {
                return None;
            }
            return Some(TrackSize::MinMax(min, breadth(trim(max), ctx)?));
        }
    }
    breadth(value, ctx).map(TrackSize::Single)
}

fn is_fixed_track(t: &TrackSize) -> bool {
    match t {
        TrackSize::Single(TrackBreadth::Length(_)) => true,
        TrackSize::MinMax(TrackBreadth::Length(_), _) => true,
        TrackSize::MinMax(_, TrackBreadth::Length(_)) => true,
        _ => false,
    }
}

fn is_fixed_or_intrinsic(t: &TrackSize) -> bool {
    if is_fixed_track(t) {
        return true;
    }
    match t {
        TrackSize::Single(TrackBreadth::Auto | TrackBreadth::MinContent | TrackBreadth::MaxContent) => true,
        TrackSize::FitContent(_) => true,
        TrackSize::MinMax(a, b) => !matches!(a, TrackBreadth::Fr(_)) && !matches!(b, TrackBreadth::Fr(_)),
        _ => false,
    }
}

/// True when `entries` uses a CSS Grid 3 intrinsic `repeat(auto-fill|auto-fit, ...)`.
pub(crate) fn has_intrinsic_auto_repeat(entries: &[TrackEntry]) -> bool {
    entries.iter().any(|e| {
        matches!(e, TrackEntry::Repeat(TrackRepeat::AutoFill | TrackRepeat::AutoFit, s) if s.iter().any(|t| !is_fixed_track(t)))
    })
}

pub(crate) fn parse_track_sizes(v: &[Token], ctx: &LengthCtx) -> Option<Vec<TrackSize>> {
    track_list(v, ctx, false).map(|(sizes, _)| sizes)
}

/// A repeat pattern may include line names. Automatic tracks never do.
/// Allocate the parallel line slots only if a group is present.
fn track_list(v: &[Token], ctx: &LengthCtx, allow_names: bool) -> Option<(Vec<TrackSize>, Vec<Vec<String>>)> {
    let mut sizes = Vec::new();
    let mut names = Vec::new();
    let mut prev_names = false;
    for part in components(v) {
        if part.first() == Some(&Token::LeftBracket) {
            if !allow_names || prev_names { return None; }
            names.resize_with(sizes.len() + 1, Vec::new);
            names[sizes.len()] = parse_line_names(part)?;
            prev_names = true;
        } else {
            prev_names = false;
            let size = parse_track_size(part, ctx)?;
            if sizes.len() < MAX_GRID_LINE as usize { sizes.push(size); }
        }
    }
    if !names.is_empty() { names.resize_with(sizes.len() + 1, Vec::new); }
    (!sizes.is_empty()).then_some((sizes, names))
}

/// `[a b]`: the names of one grid line.
pub(crate) fn parse_line_names(c: &[Token]) -> Option<Vec<String>> {
    let [Token::LeftBracket, inner @ .., Token::RightBracket] = c else { return None };
    components(inner).map(line_name).collect()
}

pub(crate) type RepeatNames = (usize, Vec<Vec<String>>);

impl BoxStyle {
    /// Tracks and the names of the lines inside each `repeat()`, on one axis.
    pub(crate) fn template_tracks(&self, columns: bool) -> (&[TrackEntry], Option<&[RepeatNames]>) {
        let grid = &self.grid;
        let ext = self.ext.as_ref();
        if columns {
            (&grid.grid_template_columns, ext.and_then(|e| e.grid_col_repeat_names.as_deref()))
        } else {
            (&grid.grid_template_rows, ext.and_then(|e| e.grid_row_repeat_names.as_deref()))
        }
    }

    pub(crate) fn set_template_tracks(&mut self, columns: bool, entries: Vec<TrackEntry>, names: Option<Vec<RepeatNames>>) {
        let grid = self.grid_mut();
        let tracks = if columns { &mut grid.grid_template_columns } else { &mut grid.grid_template_rows };
        *tracks = entries;
        if names.is_some() || self.ext.is_some() {
            let ext = self.ext.get_or_insert_with(Default::default);
            let slot = if columns { &mut ext.grid_col_repeat_names } else { &mut ext.grid_row_repeat_names };
            *slot = names;
        }
    }
}

pub(crate) fn parse_template(v: &[Token], ctx: &LengthCtx) -> Option<(Vec<TrackEntry>, Vec<RepeatNames>)> {
    if ident_in(v, &["none"]) {
        return Some((Vec::new(), Vec::new()));
    }
    let mut result = Vec::new();
    let mut repeat_names = Vec::new();
    let mut prev_names = false;
    let mut has_auto_repeat = false;
    let mut has_non_fixed = false;
    for part in components(v) {
        if part.first() == Some(&Token::LeftBracket) {
            if prev_names {
                return None;
            }
            let ln = parse_line_names(part)?;
            prev_names = true;
            if !ln.is_empty() {
                result.push(TrackEntry::LineNames(ln));
            }
            continue;
        }
        prev_names = false;
        let mut rnames: Option<Vec<Vec<String>>> = None;
        let entry = if let Some((_, args)) = comp_function(part).filter(|(name, _)| name.eq_ignore_ascii_case("repeat")) {
            let parts = split_commas(args);
            let [count, pattern] = parts.as_slice() else { return None };
            let count = trim(count);
            let repeat = if ident_in(count, &["auto-fit"]) {
                TrackRepeat::AutoFit
            } else if ident_in(count, &["auto-fill"]) {
                TrackRepeat::AutoFill
            } else {
                let n = integer(count)?;
                if n <= 0 {
                    return None;
                }
                TrackRepeat::Count(n.min(MAX_GRID_LINE) as u16)
            };
            let (sizes, lns) = track_list(pattern, ctx, true)?;
            if lns.iter().any(|slot| !slot.is_empty()) {
                rnames = Some(lns);
            }
            let is_auto = matches!(repeat, TrackRepeat::AutoFit | TrackRepeat::AutoFill);
            if is_auto {
                if has_auto_repeat || !sizes.iter().all(is_fixed_or_intrinsic) {
                    return None;
                }
                has_auto_repeat = true;
            } else if !sizes.iter().all(is_fixed_track) {
                has_non_fixed = true;
            }
            TrackEntry::Repeat(repeat, sizes)
        } else {
            let sz = parse_track_size(part, ctx)?;
            if !is_fixed_track(&sz) {
                has_non_fixed = true;
            }
            TrackEntry::Size(sz)
        };
        if result.len() < MAX_GRID_LINE as usize {
            if let Some(lns) = rnames {
                repeat_names.push((result.len(), lns));
            }
            result.push(entry);
        }
    }
    if has_auto_repeat && has_non_fixed {
        return None;
    }
    result.iter().any(|e| !matches!(e, TrackEntry::LineNames(_))).then_some((result, repeat_names))
}

pub(crate) fn auto_flow(v: &[Token]) -> Option<GridAutoFlow> {
    let mut axis = None;
    let mut dense = false;
    for part in components(v) {
        if ident_in(part, &["dense"]) && !dense {
            dense = true;
        } else if axis.is_none() {
            axis = Some(kw(part, &[("row", false), ("column", true)])?);
        } else {
            return None;
        }
    }
    if axis.is_none() && !dense {
        return None;
    }
    Some(GridAutoFlow::from_flags(axis.unwrap_or(false), dense))
}

impl GridAutoFlow {
    pub(crate) fn from_flags(column: bool, dense: bool) -> Self {
        match (column, dense) {
            (false, false) => Self::Row,
            (true, false) => Self::Column,
            (false, true) => Self::RowDense,
            (true, true) => Self::ColumnDense,
        }
    }

    pub(crate) fn css(self) -> &'static str {
        match self {
            Self::Row => "row",
            Self::Column => "column",
            Self::RowDense => "dense",
            Self::ColumnDense => "column dense",
        }
    }
}

/// `none | <string>+`: every row has the same number of cells, and every
/// named area is one filled rectangle (Grid 1 §7.3).
pub(crate) fn parse_grid_template_areas_dims(v: &[Token]) -> Option<(Vec<GridArea>, Option<(usize, usize)>)> {
    if ident_in(v, &["none"]) {
        return Some((Vec::new(), None));
    }
    let mut rows: Vec<Vec<Option<String>>> = Vec::new();
    for c in components(v) {
        let [Token::String(row)] = c else { return None };
        let cells: Vec<Option<String>> = row.split_ascii_whitespace().map(|cell| {
            if cell.bytes().all(|b| b == b'.') {
                Some(None)
            } else if cell.chars().all(|ch| ch.is_alphanumeric() || ch == '-' || ch == '_' || !ch.is_ascii()) {
                Some(Some(cell.to_owned()))
            } else {
                None
            }
        }).collect::<Option<_>>()?;
        if cells.is_empty() || rows.first().is_some_and(|r| r.len() != cells.len()) {
            return None;
        }
        rows.push(cells);
    }
    let mut areas: Vec<GridArea> = Vec::new();
    for (r, row) in rows.iter().enumerate() {
        for (c, cell) in row.iter().enumerate() {
            let Some(name) = cell else { continue };
            match areas.iter_mut().find(|a| a.name == *name) {
                Some(a) => {
                    a.row_start = a.row_start.min(r);
                    a.row_end = a.row_end.max(r + 1);
                    a.col_start = a.col_start.min(c);
                    a.col_end = a.col_end.max(c + 1);
                }
                None => areas.push(GridArea { name: name.clone(), row_start: r, row_end: r + 1, col_start: c, col_end: c + 1 }),
            }
        }
    }
    let count = |n: &str| rows.iter().flatten().filter(|c| c.as_deref() == Some(n)).count();
    let rect = |a: &GridArea| (a.row_end - a.row_start) * (a.col_end - a.col_start) == count(&a.name);
    let dims = (rows.len(), rows.first().map_or(0, Vec::len));
    (!rows.is_empty() && areas.iter().all(rect)).then_some((areas, Some(dims)))
}

/// The used sizes of an empty grid's explicit tracks (Grid 1 §12): repeats
/// expanded (`auto-fill`/`auto-fit` fill `available`; `auto-fit` tracks,
/// being empty, collapse), `fr` found by §12.7.1 and leftover space given to
/// `auto` tracks when `stretch`. Content-sized tracks are zero.
pub(crate) fn resolve_template_tracks_px(entries: &[TrackEntry], available: f32, gap: f32, stretch: bool) -> Vec<f32> {
    let fixed = |b: &TrackBreadth| match b {
        TrackBreadth::Length(l) => Some(l.resolve(available).max(0.0)),
        _ => None,
    };
    // (base, max: None = flexible or content sized, fr factor, auto max, collapsed).
    let limits = |t: &TrackSize| -> (f32, Option<f32>, f32, bool) {
        match t {
            TrackSize::Single(b) => (fixed(b).unwrap_or(0.0), fixed(b), if let TrackBreadth::Fr(f) = b { *f } else { 0.0 }, *b == TrackBreadth::Auto),
            TrackSize::MinMax(a, b) => {
                let base = fixed(a).unwrap_or(0.0);
                (base, fixed(b).map(|m| m.max(base)), if let TrackBreadth::Fr(f) = b { *f } else { 0.0 }, *b == TrackBreadth::Auto)
            }
            TrackSize::FitContent(_) => (0.0, None, 0.0, false),
        }
    };
    let mut tracks: Vec<(f32, Option<f32>, f32, bool, bool)> = Vec::new();
    for e in entries {
        match e {
            TrackEntry::Size(t) if tracks.len() < MAX_GRID_LINE as usize => {
                let (b, m, f, a) = limits(t);
                tracks.push((b, m, f, a, false));
            }
            TrackEntry::Size(_) => {}
            TrackEntry::Repeat(rep, sizes) => {
                let n = match rep {
                    TrackRepeat::Count(n) => *n as usize,
                    _ => {
                        let one: f32 = sizes.iter().map(|t| { let (b, m, ..) = limits(t); m.unwrap_or(b) }).sum::<f32>() + gap * sizes.len() as f32;
                        // Every other track, fixed or in a counted repeat, takes its room first.
                        let fixed_rest: f32 = entries.iter().map(|x| match x {
                            TrackEntry::Size(t) => { let (b, m, ..) = limits(t); m.unwrap_or(b) + gap }
                            TrackEntry::Repeat(TrackRepeat::Count(c), s) => *c as f32 * s.iter().map(|t| { let (b, m, ..) = limits(t); m.unwrap_or(b) + gap }).sum::<f32>(),
                            _ => 0.0,
                        }).sum();
                        if one > 0.0 { (((available - fixed_rest + gap) / one).floor() as usize).max(1) } else { 1 }
                    }
                };
                // The cap counts every track of the axis, not each repeat alone.
                'repeat: for _ in 0..n {
                    for t in sizes {
                        if tracks.len() >= MAX_GRID_LINE as usize {
                            break 'repeat;
                        }
                        let (b, m, f, a) = limits(t);
                        tracks.push((b, m, f, a, *rep == TrackRepeat::AutoFit));
                    }
                }
            }
            TrackEntry::LineNames(_) => {}
        }
    }
    let live = tracks.iter().filter(|t| !t.4).count();
    let gaps = gap * live.saturating_sub(1) as f32;
    let mut size: Vec<f32> = tracks.iter().map(|t| if t.4 { 0.0 } else { t.1.unwrap_or(t.0) }).collect();
    // §12.7.1: an fr unit; a flexible track whose base exceeds its share is frozen.
    let mut frozen: Vec<bool> = tracks.iter().map(|t| t.2 <= 0.0 || t.4).collect();
    loop {
        let used: f32 = (0..tracks.len()).filter(|&i| frozen[i]).map(|i| size[i]).sum();
        let flex: f32 = (0..tracks.len()).filter(|&i| !frozen[i]).map(|i| tracks[i].2).sum();
        if flex <= 0.0 {
            break;
        }
        let fr = (available - gaps - used).max(0.0) / flex.max(1.0);
        let over: Vec<usize> = (0..tracks.len()).filter(|&i| !frozen[i] && tracks[i].0 > fr * tracks[i].2).collect();
        if over.is_empty() {
            for i in (0..tracks.len()).filter(|&i| !frozen[i]) {
                size[i] = fr * tracks[i].2;
            }
            break;
        }
        for i in over {
            frozen[i] = true;
            size[i] = tracks[i].0;
        }
    }
    let autos: Vec<usize> = (0..tracks.len()).filter(|&i| tracks[i].3 && !tracks[i].4).collect();
    let free = available - gaps - size.iter().sum::<f32>();
    if stretch && free > 0.0 && !autos.is_empty() && tracks.iter().all(|t| t.2 <= 0.0) {
        for i in &autos {
            size[*i] += free / autos.len() as f32;
        }
    }
    size
}
