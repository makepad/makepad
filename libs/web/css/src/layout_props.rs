#![forbid(unsafe_code)]
//! Computed CSS grid, table and affine transform values.

use crate::shorthand::{ident_in, kw, set_inh, single, Builder};
use crate::style::{Display, PropId};
use crate::tokenizer::Token;
use crate::values::{parse_length, parse_number, split_components, LengthCtx, LengthPercentage};
use std::sync::Arc;
pub(crate) use crate::grid_tracks::{
    grid_line, has_intrinsic_auto_repeat, parse_grid_template_areas_dims, parse_line_names, parse_template, parse_track_size,
    parse_track_sizes, resolve_template_tracks_px,
};
use crate::grid_tracks::auto_flow;

/// Largest positive or negative grid line number accepted in a placement.
pub const MAX_GRID_LINE: i32 = 10_000;
/// Track storage accommodates implicit lines on both sides of the explicit grid.
pub const MAX_GRID_TRACKS: usize = 2 * MAX_GRID_LINE as usize;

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


/// CSS Layout API §2. Keep the unescaped name for lookup in the document's worklet.
pub(crate) fn custom_display(v: &[Token]) -> Option<(Display, &str)> {
    let mut parts = crate::values::components(v);
    let first = parts.next()?;
    let (outer, call) = match parts.next() {
        None => (None, first),
        Some(second) if parts.next().is_none() => {
            if matches!(first.first(), Some(Token::Function(_))) { (Some(second), first) }
            else { (Some(first), second) }
        }
        _ => return None,
    };
    let (function, args) = crate::values::comp_function(call)?;
    if !function.eq_ignore_ascii_case("layout") { return None; }
    let display = match outer {
        None => Display::FlowRoot,
        Some(o) if ident_in(o, &["block"]) => Display::FlowRoot,
        Some(o) if ident_in(o, &["inline"]) => Display::InlineBlock,
        _ => return None,
    };
    let mut args = crate::values::components(args);
    let name = crate::effects::custom_ident(args.next()?, &[])?;
    args.next().is_none().then_some((display, name))
}

pub(crate) fn layout_css(display: Display, name: &str) -> String {
    let outer = if display.is_inline_level() { "inline " } else { "" };
    format!("{outer}layout({})", crate::cssom::css_escape(name))
}

macro_rules! display_keywords {
    ($($name:literal => $display:ident,)*
        extended { $($css:literal => $used:ident,)* }
    ) => {
        // Extended values need the original spelling, so prepared declarations
        // only store the ordinary keywords by index.
        pub(crate) const DISPLAY: &[(&str, Display)] = &[$(($name, Display::$display),)*];

        fn display_keyword(name: &str) -> Option<(Display, Option<&'static str>)> {
            match name {
                $($name => Some((Display::$display, None)),)*
                $($css => Some((Display::$used, Some($css))),)*
                _ => None,
            }
        }
    };
}

display_keywords! {
    "none" => None,
    "contents" => Contents,
    "block" => Block,
    "flow" => Block,
    "inline" => Inline,
    "inline-block" => InlineBlock,
    "flow-root" => FlowRoot,
    "flex" => Flex,
    "-webkit-flex" => Flex,
    "inline-flex" => InlineFlex,
    "-webkit-inline-flex" => InlineFlex,
    "grid" => Grid,
    "inline-grid" => InlineGrid,
    "table" => Table,
    "inline-table" => InlineTable,
    "table-row-group" => TableRowGroup,
    "table-header-group" => TableHeaderGroup,
    "table-footer-group" => TableFooterGroup,
    "table-row" => TableRow,
    "table-cell" => TableCell,
    "table-caption" => TableCaption,
    "table-column" => TableColumn,
    "table-column-group" => TableColumnGroup,
    "list-item" => ListItem,
    extended {
        "-webkit-box" => Flex,
        "-webkit-inline-box" => InlineFlex,
        "grid-lanes" => Grid,
        "inline-grid-lanes" => InlineGrid,
        "run-in" => Block,
        "ruby" => Inline,
        "ruby-base" => Inline,
        "ruby-text" => Inline,
        "ruby-base-container" => Inline,
        "ruby-text-container" => Inline,
        "math" => Inline,
    }
}

/// `display`: CSS Display 3 §2 full grammar, returning `(Display, Option<canonical_css>)`.
pub(crate) fn parse_display_ext(v: &[Token]) -> Option<(Display, Option<&'static str>)> {
    use Display as D;
    let mut words = crate::values::components(v);
    let first = words.next()?;
    let Some(second) = words.next() else {
        return display_keyword(&crate::values::lowercase(crate::values::comp_ident(first)?));
    };
    let [outer, inner, list] = crate::props_ext::any_order([first, second].into_iter().chain(words), &[
        &["block", "inline", "run-in"],
        &["flow", "flow-root", "table", "flex", "grid", "grid-lanes", "ruby", "math"],
        &["list-item"],
    ])?;
    if list.is_some() {
        let css = match (outer.unwrap_or("block"), inner.unwrap_or("flow")) {
            ("block", "flow") => None,
            ("block", "flow-root") => Some("flow-root list-item"),
            ("inline", "flow") => Some("inline list-item"),
            ("inline", "flow-root") => Some("inline flow-root list-item"),
            ("run-in", "flow") => Some("run-in list-item"),
            ("run-in", "flow-root") => Some("run-in flow-root list-item"),
            _ => return None,
        };
        return Some((D::ListItem, css));
    }
    Some(match (outer?, inner?) {
        ("block", "flow") => (D::Block, None), ("block", "flow-root") => (D::FlowRoot, None),
        ("block", "flex") => (D::Flex, None), ("block", "grid") => (D::Grid, None),
        ("block", "grid-lanes") => (D::Grid, Some("grid-lanes")),
        ("block", "table") => (D::Table, None), ("block", "ruby") => (D::Block, Some("block ruby")),
        ("block", "math") => (D::Block, Some("block math")),
        ("inline", "flow") => (D::Inline, None), ("inline", "flow-root") => (D::InlineBlock, None),
        ("inline", "flex") => (D::InlineFlex, None), ("inline", "grid") => (D::InlineGrid, None),
        ("inline", "grid-lanes") => (D::InlineGrid, Some("inline grid-lanes")),
        ("inline", "table") => (D::InlineTable, None), ("inline", "ruby") => (D::Inline, Some("ruby")),
        ("inline", "math") => (D::Inline, Some("math")),
        ("run-in", "flow") => (D::Block, Some("run-in")),
        ("run-in", "flow-root") => (D::FlowRoot, Some("run-in flow-root")),
        ("run-in", "flex") => (D::Flex, Some("run-in flex")),
        ("run-in", "grid") => (D::Grid, Some("run-in grid")),
        ("run-in", "grid-lanes") => (D::Grid, Some("run-in grid-lanes")),
        ("run-in", "table") => (D::Table, Some("run-in table")),
        ("run-in", "ruby") => (D::Block, Some("run-in ruby")),
        ("run-in", "math") => (D::Block, Some("run-in math")),
        _ => return None,
    })
}

/// Canonical Display 3 keyword serialization for `el.style.display`.
pub(crate) fn canonical_display_css(v: &[Token]) -> Option<&'static str> {
    let (d, ext) = parse_display_ext(v)?;
    if let Some(s) = ext {
        return Some(s);
    }
    Some(match d {
        Display::None => "none", Display::Contents => "contents", Display::Block => "block",
        Display::Inline => "inline", Display::InlineBlock => "inline-block", Display::FlowRoot => "flow-root",
        Display::Flex => "flex", Display::InlineFlex => "inline-flex", Display::Grid => "grid",
        Display::InlineGrid => "inline-grid", Display::Table => "table", Display::InlineTable => "inline-table",
        Display::TableRowGroup => "table-row-group", Display::TableHeaderGroup => "table-header-group",
        Display::TableFooterGroup => "table-footer-group", Display::TableRow => "table-row",
        Display::TableCell => "table-cell", Display::TableCaption => "table-caption",
        Display::TableColumn => "table-column", Display::TableColumnGroup => "table-column-group",
        Display::ListItem => "list-item",
    })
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

impl Builder<'_> {
    pub(crate) fn apply_layout_property(&mut self, id: PropId, v: &[Token]) -> bool {
        use PropId as P;
        let ctx = &self.ctx;
        macro_rules! assign {
            ($group:ident.$field:ident, $expr:expr) => {{
                let Some(value) = $expr else { return false };
                self.bx.$group().$field = value;
            }};
        }
        match id {
            P::AccentColor | P::CaretColor => {
                let parts = split_components(v);
                let (first, text) = match parts.as_slice() {
                    [one] => (*one, None),
                    [one, _] if ident_in(one, &["auto"]) => return false,
                    [one, two] if id == P::CaretColor && ident_in(two, &["auto"]) => (*one, None),
                    [one, two] if id == P::CaretColor => {
                        let cc = crate::ColorCtx { current: self.inherited.color, dark_mode: self.dark_mode };
                        let Some(ink) = crate::color_rcs::parse_parsed_color(two, cc) else { return false };
                        (*one, Some(ink.serialize_computed()))
                    }
                    _ => return false,
                };
                let color = if ident_in(first, &["auto"]) {
                    None
                } else {
                    let Some(color) = self.color(first, self.inherited.color) else { return false };
                    Some(color)
                };
                crate::InheritedStyle::set_ui_color_current(&mut self.inherited, id, ident_in(first, &["currentcolor"]));
                if id == P::AccentColor {
                    set_inh!(self, accent_color, color);
                } else {
                    set_inh!(self, caret_color, color);
                    // Only block carets can override the ink of the covered text.
                    if text.is_some() || self.inherited.ext.as_ref().is_some_and(|e| e.extra(id).is_some()) {
                        let ext = Arc::make_mut(&mut self.inherited).ext.get_or_insert_with(Default::default);
                        Arc::make_mut(ext).set_extra(id, text);
                    }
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
            P::TableLayout => assign!(misc_mut.table_layout, kw(v, &[("auto", TableLayout::Auto), ("fixed", TableLayout::Fixed)])),
            P::GridTemplateColumns | P::GridTemplateRows => {
                let columns = id == P::GridTemplateColumns;
                let subgrid = crate::grid_shorthand::parse_subgrid_line_list(v);
                let (entries, names) = if subgrid.is_some() {
                    (Vec::new(), Vec::new())
                } else {
                    let Some(template) = parse_template(v, ctx) else { return false };
                    template
                };
                self.bx.set_template_tracks(columns, entries, (!names.is_empty()).then_some(names));
                crate::grid_shorthand::set_subgrid(&mut self.bx, usize::from(!columns), subgrid);
            }
            P::GridAutoColumns => assign!(grid_mut.grid_auto_columns, parse_track_sizes(v, ctx)),
            P::GridAutoRows => assign!(grid_mut.grid_auto_rows, parse_track_sizes(v, ctx)),
            P::GridAutoFlow => assign!(grid_mut.grid_auto_flow, auto_flow(v)),
            P::GridColumnStart => assign!(grid_mut.grid_column_start, grid_line(v)),
            P::GridColumnEnd => assign!(grid_mut.grid_column_end, grid_line(v)),
            P::GridRowStart => assign!(grid_mut.grid_row_start, grid_line(v)),
            P::GridRowEnd => assign!(grid_mut.grid_row_end, grid_line(v)),
            P::AspectRatio => assign!(limits_mut.aspect_ratio, parse_aspect_ratio(v, ctx)),
            P::GridTemplateAreas => {
                let Some((areas, dims)) = parse_grid_template_areas_dims(v) else { return false };
                self.bx.grid_mut().grid_template_areas = areas;
                if dims.is_some() || self.bx.ext.as_ref().is_some_and(|e| e.grid_areas_dims.is_some()) {
                    self.bx.ext.get_or_insert_with(Default::default).grid_areas_dims = dims;
                }
            }
            P::JustifyItems | P::JustifySelf => {
                return self.apply_alignment(id, v);
            }
            _ => unreachable!("not a layout property"),
        }
        true
    }
}
