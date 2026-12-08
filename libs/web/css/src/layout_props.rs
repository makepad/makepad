//! Computed CSS grid, table and affine transform values.

use crate::shorthand::{ident_in, kw, parse_lp, set_inh, single, trim, Builder};
use crate::style::{Display, PropId};
use crate::tokenizer::Token;
use crate::values::{comp_function, parse_length, parse_number, split_commas, split_components, LengthCtx, LengthPercentage};
use std::sync::Arc;

/// Maximum number of tracks per axis, including implicit tracks.
pub const MAX_GRID_TRACKS: usize = 1_000;

#[derive(Clone, Debug, PartialEq)]
pub enum TrackBreadth {
    Length(LengthPercentage),
    Fr(f32),
    Auto,
    MinContent,
    MaxContent,
}

#[derive(Clone, Debug, PartialEq)]
pub enum TrackSize {
    Single(TrackBreadth),
    MinMax(TrackBreadth, TrackBreadth),
    FitContent(LengthPercentage),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackRepeat {
    Count(u16),
    AutoFill,
    AutoFit,
}

#[derive(Clone, Debug, PartialEq)]
pub enum TrackEntry {
    Size(TrackSize),
    Repeat(TrackRepeat, Vec<TrackSize>),
    /// `[name1 name2]`: the names of the line at this point of the template.
    LineNames(Vec<String>),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum GridLine {
    #[default]
    Auto,
    Line(i32),
    Span(u16),
    /// `<custom-ident>` or `<integer> <custom-ident>` (0 is the bare name).
    Named(LineName, i32),
    /// `span <integer>? <custom-ident>`.
    SpanNamed(u16, LineName),
}

/// A reference-counted grid line name: cloning shares the string and
/// dropping the last style that names it frees it.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LineName(Arc<str>);

impl LineName {
    pub fn new(name: &str) -> Self {
        Self(Arc::from(name))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::ops::Deref for LineName {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

impl From<&str> for LineName {
    fn from(name: &str) -> Self {
        Self::new(name)
    }
}

impl std::fmt::Debug for LineName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&*self.0, f)
    }
}

impl std::fmt::Display for LineName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// `aspect-ratio` (CSS Sizing 4 §2.1).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AspectRatio {
    /// True for `auto` and `auto <ratio>`.
    pub auto: bool,
    /// `(w, h)`, so `1` serializes as `1 / 1`.
    pub ratio: Option<(f32, f32)>,
}

impl Default for AspectRatio {
    fn default() -> Self {
        Self::AUTO
    }
}

impl AspectRatio {
    pub const AUTO: Self = Self { auto: true, ratio: None };

    /// The used `w / h`, when there is one: a replaced element's natural
    /// ratio wins under `auto`; a degenerate ratio (`0 / 1`) is none.
    pub fn effective(&self, intrinsic: Option<f32>) -> Option<f32> {
        let natural = intrinsic.filter(|r| r.is_finite() && *r > 0.0);
        if self.auto && natural.is_some() {
            return natural;
        }
        self.ratio.map(|(w, h)| w / h).filter(|r| r.is_finite() && *r > 0.0)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BackgroundClip {
    #[default]
    BorderBox,
    PaddingBox,
    ContentBox,
}

/// A named area of `grid-template-areas`: 0-based lines, ends exclusive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GridArea {
    pub name: String,
    pub row_start: usize,
    pub row_end: usize,
    pub col_start: usize,
    pub col_end: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GridAutoFlow {
    #[default]
    Row,
    Column,
    RowDense,
    ColumnDense,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum JustifyItems {
    #[default]
    Normal,
    Stretch,
    Start,
    End,
    Center,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum JustifySelf {
    #[default]
    Auto,
    Normal,
    Stretch,
    Start,
    End,
    Center,
}

impl JustifySelf {
    pub fn resolve(self, container: JustifyItems) -> JustifyItems {
        match self {
            Self::Auto => container,
            Self::Normal => JustifyItems::Normal,
            Self::Stretch => JustifyItems::Stretch,
            Self::Start => JustifyItems::Start,
            Self::End => JustifyItems::End,
            Self::Center => JustifyItems::Center,
        }
    }
}

/// `object-fit` (CSS Images 3 §5.5).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ObjectFit {
    #[default]
    Fill,
    Contain,
    Cover,
    None,
    ScaleDown,
}

/// `object-position` (CSS Images 3 §5.6): offsets of the object inside its
/// content box; percentages are of the free space.
#[derive(Clone, Debug, PartialEq)]
pub struct ObjectPosition {
    pub x: LengthPercentage,
    pub y: LengthPercentage,
}

impl Default for ObjectPosition {
    fn default() -> Self {
        Self { x: LengthPercentage::Percent(50.0), y: LengthPercentage::Percent(50.0) }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BorderCollapse {
    #[default]
    Separate,
    Collapse,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TableLayout {
    #[default]
    Auto,
    Fixed,
}

fn integer(v: &[Token]) -> Option<i32> {
    match v {
        [Token::Number { value, is_integer: true, .. }] if value.is_finite() => Some(*value as i32),
        _ => None,
    }
}

/// A `<custom-ident>` usable as a grid line or area name.
fn line_name(c: &[Token]) -> Option<String> {
    let w = crate::values::comp_ident(c)?;
    let reserved = ["span", "auto", "inherit", "initial", "unset", "revert", "revert-layer", "default"];
    (!reserved.iter().any(|r| w.eq_ignore_ascii_case(r))).then(|| w.to_owned())
}

/// `auto | <custom-ident> | [<integer> && <custom-ident>?] | [span && [<integer> || <custom-ident>]]`.
pub(crate) fn grid_line(v: &[Token]) -> Option<GridLine> {
    let limit = MAX_GRID_TRACKS as i32;
    if ident_in(v, &["auto"]) {
        return Some(GridLine::Auto);
    }
    let (mut span, mut count, mut name) = (false, None, None);
    for c in split_components(v) {
        if ident_in(c, &["span"]) && !span && count.is_none() == name.is_none() {
            span = true;
        } else if let (Some(n), None) = (integer(c), count) {
            count = Some(n);
        } else if let (Some(n), None) = (line_name(c), &name) {
            name = Some(n);
        } else {
            return None;
        }
    }
    let n = count.unwrap_or(if span { 1 } else { 0 });
    match (span, name) {
        (true, _) if n <= 0 => None,
        (true, None) => Some(GridLine::Span(n.min(limit) as u16)),
        (true, Some(name)) => Some(GridLine::SpanNamed(n.min(limit) as u16, LineName::new(&name))),
        (false, None) => (n != 0).then(|| GridLine::Line(n.clamp(-limit, limit))),
        (false, Some(name)) => (count != Some(0)).then(|| GridLine::Named(LineName::new(&name), n.clamp(-limit, limit))),
    }
}

fn track_length(value: &[Token], ctx: &LengthCtx) -> Option<LengthPercentage> {
    let length = parse_lp(value, ctx)?;
    if matches!(length, LengthPercentage::Px(n) | LengthPercentage::Percent(n) if !n.is_finite() || n < 0.0) {
        return None;
    }
    Some(length)
}

fn breadth(value: &[Token], ctx: &LengthCtx) -> Option<TrackBreadth> {
    if let [Token::Dimension { value, unit, .. }] = value {
        if unit.eq_ignore_ascii_case("fr") {
            return value.is_finite().then(|| TrackBreadth::Fr(value.max(0.0)));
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

fn track(value: &[Token], ctx: &LengthCtx) -> Option<TrackSize> {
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

fn track_sizes(v: &[Token], ctx: &LengthCtx) -> Option<Vec<TrackSize>> {
    let parts = split_components(v);
    if parts.is_empty() {
        return None;
    }
    let mut sizes = Vec::new();
    for part in parts {
        if names(part).is_some() {
            continue;
        }
        let size = track(part, ctx)?;
        if sizes.len() < MAX_GRID_TRACKS {
            sizes.push(size);
        }
    }
    Some(sizes)
}

/// `[a b]`: the names of one grid line.
fn names(c: &[Token]) -> Option<Vec<String>> {
    let [Token::LeftBracket, inner @ .., Token::RightBracket] = c else { return None };
    split_components(inner).into_iter().map(line_name).collect()
}

fn template(v: &[Token], ctx: &LengthCtx) -> Option<Vec<TrackEntry>> {
    if ident_in(v, &["none"]) {
        return Some(Vec::new());
    }
    let mut result = Vec::new();
    for part in split_components(v) {
        if part.first() == Some(&Token::LeftBracket) {
            result.push(TrackEntry::LineNames(names(part)?));
            continue;
        }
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
                TrackRepeat::Count(n.min(MAX_GRID_TRACKS as i32) as u16)
            };
            TrackEntry::Repeat(repeat, track_sizes(pattern, ctx)?)
        } else {
            TrackEntry::Size(track(part, ctx)?)
        };
        if result.len() < MAX_GRID_TRACKS {
            result.push(entry);
        }
    }
    result.iter().any(|e| !matches!(e, TrackEntry::LineNames(_))).then_some(result)
}

fn auto_flow(v: &[Token]) -> Option<GridAutoFlow> {
    let mut axis = None;
    let mut dense = false;
    for part in split_components(v) {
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
    Some(match (axis.unwrap_or(false), dense) {
        (false, false) => GridAutoFlow::Row,
        (true, false) => GridAutoFlow::Column,
        (false, true) => GridAutoFlow::RowDense,
        (true, true) => GridAutoFlow::ColumnDense,
    })
}

/// `display`: a legacy keyword or `<display-outside> || <display-inside>` (Display 3 §2).
pub(crate) fn parse_display(v: &[Token]) -> Option<Display> {
    use Display as D;
    let words: Vec<String> = split_components(v).iter().map(|c| crate::values::comp_ident(c).map(str::to_ascii_lowercase)).collect::<Option<_>>()?;
    let w: Vec<&str> = words.iter().map(String::as_str).collect();
    let single = |w: &str| Some(match w {
        "none" => D::None, "contents" => D::Contents, "block" | "flow" => D::Block, "inline" => D::Inline,
        "inline-block" => D::InlineBlock, "flex" | "-webkit-box" | "-webkit-flex" => D::Flex,
        "inline-flex" | "-webkit-inline-box" | "-webkit-inline-flex" => D::InlineFlex, "grid" => D::Grid,
        "inline-grid" => D::InlineGrid, "table" => D::Table, "inline-table" => D::InlineTable,
        "table-row-group" => D::TableRowGroup, "table-header-group" => D::TableHeaderGroup,
        "table-footer-group" => D::TableFooterGroup, "table-row" => D::TableRow, "table-cell" => D::TableCell,
        "table-caption" => D::TableCaption, "table-column" => D::TableColumn,
        "table-column-group" => D::TableColumnGroup, "list-item" => D::ListItem, "flow-root" => D::FlowRoot,
        "run-in" => D::Block, "ruby" => D::Inline,
        _ => return None,
    });
    let pair = |outer: &str, inner: &str| Some(match (outer, inner) {
        ("block", "flow") => D::Block, ("block", "flow-root") => D::FlowRoot, ("block", "flex") => D::Flex,
        ("block", "grid") => D::Grid, ("block", "table") => D::Table, ("inline", "flow") => D::Inline,
        ("inline", "flow-root") => D::InlineBlock, ("inline", "flex") => D::InlineFlex,
        ("inline", "grid") => D::InlineGrid, ("inline", "table") => D::InlineTable,
        _ => return None,
    });
    let outer = |x: &str| matches!(x, "block" | "inline");
    match w.as_slice() {
        [one] => single(one),
        [a, b] if outer(a) && !outer(b) => pair(a, b),
        [a, b] if outer(b) && !outer(a) => pair(b, a),
        // `list-item` with `block` and/or `flow`, in any order.
        _ if w.contains(&"list-item") && w.len() <= 3 => {
            let rest: Vec<&str> = w.iter().copied().filter(|x| *x != "list-item").collect();
            let ok = matches!(rest.as_slice(), [] | ["block"] | ["flow"] | ["block", "flow"] | ["flow", "block"]);
            ok.then_some(D::ListItem)
        }
        _ => None,
    }
}

/// `auto || <ratio>`, where `<ratio>` is `<number [0,∞]> [ / <number [0,∞]> ]?`.
pub(crate) fn parse_aspect_ratio(v: &[Token], ctx: &LengthCtx) -> Option<AspectRatio> {
    let comps = split_components(v);
    let num = |c: &[Token]| parse_number(c, ctx).filter(|n| n.is_finite() && *n >= 0.0);
    let ratio = |c: &[&[Token]]| match c {
        [w] => Some((num(w)?, 1.0)),
        [w, [Token::Delim('/')], h] => Some((num(w)?, num(h)?)),
        _ => None,
    };
    match comps.as_slice() {
        [a] if ident_in(a, &["auto"]) => Some(AspectRatio::AUTO),
        [a, rest @ ..] if ident_in(a, &["auto"]) => Some(AspectRatio { auto: true, ratio: Some(ratio(rest)?) }),
        [rest @ .., a] if ident_in(a, &["auto"]) => Some(AspectRatio { auto: true, ratio: Some(ratio(rest)?) }),
        rest => Some(AspectRatio { auto: false, ratio: Some(ratio(rest)?) }),
    }
}

pub(crate) fn serialize_aspect_ratio(ar: AspectRatio) -> String {
    match (ar.auto, ar.ratio) {
        (_, None) => "auto".into(),
        (auto, Some((w, h))) => format!("{}{w} / {h}", if auto { "auto " } else { "" }),
    }
}

/// `none | <string>+`: every row has the same number of cells, and every
/// named area is one filled rectangle (Grid 1 §7.3).
pub(crate) fn parse_grid_template_areas(v: &[Token]) -> Option<Vec<GridArea>> {
    if ident_in(v, &["none"]) {
        return Some(Vec::new());
    }
    let mut rows: Vec<Vec<Option<String>>> = Vec::new();
    for c in split_components(v) {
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
    (!rows.is_empty() && areas.iter().all(rect)).then_some(areas)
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
            TrackEntry::Size(t) if tracks.len() < MAX_GRID_TRACKS => {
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
                        if tracks.len() >= MAX_GRID_TRACKS {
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

impl Builder<'_> {
    pub(crate) fn apply_layout_property(&mut self, id: PropId, v: &[Token]) -> bool {
        use PropId as P;
        let ctx = &self.ctx;
        macro_rules! assign {
            ($field:ident, $expr:expr) => {{
                let Some(value) = $expr else { return false };
                self.bx.$field = value;
            }};
        }
        match id {
            P::Appearance => {
                // `auto` and the compatibility keywords keep the native look (CSS UI 4 §7.2).
                let auto = ["auto", "menulist-button", "textfield", "searchfield", "textarea", "push-button", "slider-horizontal",
                    "checkbox", "radio", "square-button", "menulist", "listbox", "meter", "progress-bar", "button"];
                let none = ident_in(v, &["none"]);
                if !none && !ident_in(v, &auto) {
                    return false;
                }
                self.bx.appearance_none = none;
            }
            P::AccentColor | P::CaretColor => {
                let color = if ident_in(v, &["auto"]) {
                    None
                } else {
                    let Some(color) = single(v).and_then(|c| self.color(c, self.inherited.color)) else { return false };
                    Some(color)
                };
                if id == P::AccentColor {
                    set_inh!(self, accent_color, color);
                } else {
                    set_inh!(self, caret_color, color);
                }
            }
            P::BorderCollapse => {
                let table = [("separate", BorderCollapse::Separate), ("collapse", BorderCollapse::Collapse)];
                let Some(collapse) = kw(v, &table) else { return false };
                set_inh!(self, border_collapse, collapse);
            }
            P::BorderSpacingH | P::BorderSpacingV => {
                let px = single(v).and_then(|c| parse_length(c, ctx)).filter(|n| n.is_finite() && *n >= 0.0);
                let Some(px) = px else { return false };
                if id == P::BorderSpacingH {
                    set_inh!(self, border_spacing_h, px);
                } else {
                    set_inh!(self, border_spacing_v, px);
                }
            }
            P::TableLayout => assign!(table_layout, kw(v, &[("auto", TableLayout::Auto), ("fixed", TableLayout::Fixed)])),
            P::GridTemplateColumns => assign!(grid_template_columns, template(v, ctx)),
            P::GridTemplateRows => assign!(grid_template_rows, template(v, ctx)),
            P::GridAutoColumns => assign!(grid_auto_columns, track_sizes(v, ctx)),
            P::GridAutoRows => assign!(grid_auto_rows, track_sizes(v, ctx)),
            P::GridAutoFlow => assign!(grid_auto_flow, auto_flow(v)),
            P::GridColumnStart => assign!(grid_column_start, grid_line(v)),
            P::GridColumnEnd => assign!(grid_column_end, grid_line(v)),
            P::GridRowStart => assign!(grid_row_start, grid_line(v)),
            P::GridRowEnd => assign!(grid_row_end, grid_line(v)),
            P::AspectRatio => assign!(aspect_ratio, parse_aspect_ratio(v, ctx)),
            P::GridTemplateAreas => assign!(grid_template_areas, parse_grid_template_areas(v)),
            P::JustifyItems | P::JustifySelf => {
                let value = kw(v, &[
                    ("auto", JustifySelf::Auto), ("normal", JustifySelf::Normal), ("stretch", JustifySelf::Stretch),
                    ("start", JustifySelf::Start), ("flex-start", JustifySelf::Start),
                    ("end", JustifySelf::End), ("flex-end", JustifySelf::End), ("center", JustifySelf::Center),
                ]);
                let Some(value) = value else { return false };
                if id == P::JustifySelf {
                    self.bx.justify_self = value;
                } else if value != JustifySelf::Auto {
                    self.bx.justify_items = value.resolve(JustifyItems::Stretch);
                } else {
                    return false;
                }
            }
            _ => unreachable!("not a layout property"),
        }
        true
    }
}
