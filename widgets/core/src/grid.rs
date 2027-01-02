use {
    crate::{
        makepad_derive_widget::*, makepad_draw::*, view::EventOrder, widget::*,
        widget_tree::CxWidgetExt,
    },
    std::collections::HashSet,
};

script_mod! {
    use mod.prelude.widgets_internal.*

    mod.widgets.AutoFlow = #(AutoFlow::script_api(vm))
    mod.widgets.RepeatMode = #(RepeatMode::script_api(vm))
    mod.widgets.TrackLen = #(TrackLen::script_api(vm))
    mod.widgets.Track = #(Track::script_api(vm))
    mod.widgets.GridBase = set_type_default() do #(Grid::register_widget(vm))
    mod.widgets.Grid = set_type_default() do mod.widgets.GridBase{}
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Script, ScriptHook)]
pub enum AutoFlow {
    #[default]
    #[pick]
    Row,
    Column,
}

#[derive(Clone, Copy, Debug, PartialEq, Script, ScriptHook)]
pub enum RepeatMode {
    #[pick(1)]
    Count(u32),
    AutoFill,
    AutoFit,
}

impl Default for RepeatMode {
    fn default() -> Self {
        Self::Count(1)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Script)]
pub enum TrackLen {
    #[pick(0.0)]
    Px(f64),
    #[live(0.0)]
    Pct(f64),
    #[live(1.0)]
    Fr(f64),
    #[live(SizeExprId::INVALID)]
    Expr(SizeExprId),
}

impl Default for TrackLen {
    fn default() -> Self {
        Self::Expr(SizeExprId::INVALID)
    }
}

impl ScriptHook for TrackLen {
    fn on_custom_to_value(&self, vm: &mut ScriptVm) -> Option<ScriptValue> {
        let text = track_len_css(vm, *self)?;
        Some(vm.new_string(&text))
    }

    fn on_type_check(_heap: &ScriptHeap, value: ScriptValue) -> bool {
        value.is_number() || value.is_string_like() || value.is_object()
    }

    fn on_custom_apply(
        &mut self,
        vm: &mut ScriptVm,
        _apply: &Apply,
        _scope: &mut Scope,
        value: ScriptValue,
    ) -> bool {
        if let Some(value) = value.as_number() {
            if valid_nonnegative(value) {
                *self = Self::Px(value);
            } else {
                *self = Self::default();
                grid_diagnostic_once(vm, "Grid track lengths must be finite and nonnegative");
            }
            return true;
        }
        if let Some(source) = script_string(vm, value) {
            match parse_track_len(vm, &source) {
                Ok(parsed) => *self = parsed,
                Err(message) => {
                    *self = Self::default();
                    grid_diagnostic_once(vm, &message);
                }
            }
            return true;
        }
        false
    }
}

#[derive(Clone, Debug, PartialEq, Script)]
pub enum Track {
    #[pick(0.0)]
    Px(f64),
    #[live(0.0)]
    Pct(f64),
    #[live(1.0)]
    Fr(f64),
    #[live(SizeExprId::INVALID)]
    Expr(SizeExprId),
    #[live {
        min: TrackLen::Px(0.0),
        max: TrackLen::Px(0.0),
    }]
    MinMax { min: TrackLen, max: TrackLen },
    #[live {
        mode: RepeatMode::Count(1),
        min: TrackLen::Px(0.0),
        max: TrackLen::Px(0.0),
    }]
    Repeat {
        mode: RepeatMode,
        min: TrackLen,
        max: TrackLen,
    },
}

impl Default for Track {
    fn default() -> Self {
        Self::Expr(SizeExprId::INVALID)
    }
}

impl ScriptHook for Track {
    fn on_custom_to_value(&self, vm: &mut ScriptVm) -> Option<ScriptValue> {
        let text = track_css(vm, self)?;
        Some(vm.new_string(&text))
    }

    fn on_type_check(_heap: &ScriptHeap, value: ScriptValue) -> bool {
        value.is_number() || value.is_string_like() || value.is_object()
    }

    fn on_custom_apply(
        &mut self,
        vm: &mut ScriptVm,
        _apply: &Apply,
        _scope: &mut Scope,
        value: ScriptValue,
    ) -> bool {
        if let Some(value) = value.as_number() {
            if valid_nonnegative(value) {
                *self = Self::Px(value);
            } else {
                *self = Self::default();
                grid_diagnostic_once(vm, "Grid tracks must be finite and nonnegative");
            }
            return true;
        }
        if let Some(source) = script_string(vm, value) {
            match parse_track(vm, &source) {
                Ok(parsed) => *self = parsed,
                Err(message) => {
                    *self = Self::default();
                    grid_diagnostic_once(vm, &message);
                }
            }
            return true;
        }
        false
    }
}

/// A track length the way it is written: `70px`, `20%`, `1fr`, or the
/// expression's own text. None for an expression the store does not hold.
fn track_len_css(vm: &mut ScriptVm, len: TrackLen) -> Option<String> {
    Some(match len {
        TrackLen::Px(value) => format!("{}px", css_number(value)),
        TrackLen::Pct(value) => format!("{}%", css_number(value * 100.0)),
        TrackLen::Fr(value) => format!("{}fr", css_number(value)),
        TrackLen::Expr(id) => vm.cx().get_global_ref::<SizeExprStore>()?.source(id)?.to_string(),
    })
}

/// A track the way it is written, `minmax()` and `repeat()` included.
fn track_css(vm: &mut ScriptVm, track: &Track) -> Option<String> {
    Some(match track {
        Track::Px(value) => format!("{}px", css_number(*value)),
        Track::Pct(value) => format!("{}%", css_number(*value * 100.0)),
        Track::Fr(value) => format!("{}fr", css_number(*value)),
        Track::Expr(id) => vm.cx().get_global_ref::<SizeExprStore>()?.source(*id)?.to_string(),
        Track::MinMax { min, max } => {
            format!("minmax({}, {})", track_len_css(vm, *min)?, track_len_css(vm, *max)?)
        }
        Track::Repeat { mode, min, max } => {
            let mode = match mode {
                RepeatMode::Count(count) => count.to_string(),
                RepeatMode::AutoFill => "auto-fill".to_string(),
                RepeatMode::AutoFit => "auto-fit".to_string(),
            };
            format!(
                "repeat({mode}, minmax({}, {}))",
                track_len_css(vm, *min)?,
                track_len_css(vm, *max)?
            )
        }
    })
}

/// `70`, not `70.0`; four decimals at most, as a person would write them.
fn css_number(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1.0e15 {
        format!("{}", value as i64)
    } else {
        format!("{}", (value * 10000.0).round() / 10000.0)
    }
}

#[derive(Default)]
struct GridDiagnostics(HashSet<String>);

fn grid_diagnostic_once(vm: &mut ScriptVm, message: &str) {
    if vm
        .cx_mut()
        .global::<GridDiagnostics>()
        .0
        .insert(message.to_string())
    {
        error!("{message}");
    }
}

fn script_string(vm: &mut ScriptVm, value: ScriptValue) -> Option<String> {
    vm.heap()
        .string_with(value, |_, source| source.to_string())
}

fn valid_nonnegative(value: f64) -> bool {
    value.is_finite() && value >= 0.0
}

fn split_function<'a>(source: &'a str, name: &str) -> Option<Vec<&'a str>> {
    let source = source.trim();
    let body = source.strip_prefix(name)?.trim_start();
    let body = body.strip_prefix('(')?.strip_suffix(')')?;
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut parts = Vec::new();
    for (index, ch) in body.char_indices() {
        match ch {
            '(' => depth = depth.checked_add(1)?,
            ')' => depth = depth.checked_sub(1)?,
            ',' if depth == 0 => {
                parts.push(body[start..index].trim());
                start = index + 1;
            }
            _ => {}
        }
    }
    if depth != 0 {
        return None;
    }
    parts.push(body[start..].trim());
    Some(parts)
}

fn unsupported_intrinsic(source: &str) -> bool {
    matches!(
        source.trim().to_ascii_lowercase().as_str(),
        "auto" | "min-content" | "max-content" | "fit-content"
    )
}

fn parse_number(source: &str, suffix: &str) -> Option<f64> {
    let value: f64 = source.trim().strip_suffix(suffix)?.trim().parse().ok()?;
    valid_nonnegative(value).then_some(value)
}

fn parse_track_len(vm: &mut ScriptVm, source: &str) -> Result<TrackLen, String> {
    let source = source.trim();
    if unsupported_intrinsic(source) {
        return Err(format!(
            "Grid intrinsic track length {source:?} is unsupported in the definite release"
        ));
    }
    if let Some(value) = parse_number(source, "fr") {
        return Ok(TrackLen::Fr(value));
    }
    if let Some(value) = parse_number(source, "%") {
        return Ok(TrackLen::Pct(value * 0.01));
    }
    if let Some(value) = parse_number(source, "px") {
        return Ok(TrackLen::Px(value));
    }
    if let Ok(value) = source.parse::<f64>() {
        return valid_nonnegative(value)
            .then_some(TrackLen::Px(value))
            .ok_or_else(|| "Grid track lengths must be finite and nonnegative".to_string());
    }
    let id = vm
        .cx_mut()
        .global::<SizeExprStore>()
        .intern_id(source)
        .map_err(|error| format!("invalid Grid track expression {source:?}: {error}"))?;
    Ok(TrackLen::Expr(id))
}

fn parse_track(vm: &mut ScriptVm, source: &str) -> Result<Track, String> {
    let source = source.trim();
    if let Some(parts) = split_function(source, "minmax") {
        if parts.len() != 2 {
            return Err("Grid minmax() requires exactly two arguments".to_string());
        }
        let min = parse_track_len(vm, parts[0])?;
        if matches!(min, TrackLen::Fr(_)) {
            return Err("Grid minmax() minimum must be definite".to_string());
        }
        return Ok(Track::MinMax {
            min,
            max: parse_track_len(vm, parts[1])?,
        });
    }
    if let Some(parts) = split_function(source, "repeat") {
        if parts.len() != 2 {
            return Err("Grid repeat() requires exactly two arguments".to_string());
        }
        let mode = match parts[0] {
            "auto-fill" => RepeatMode::AutoFill,
            "auto-fit" => RepeatMode::AutoFit,
            count => RepeatMode::Count(
                count
                    .parse::<u32>()
                    .map_err(|_| "Grid repeat count must be a nonnegative integer".to_string())?,
            ),
        };
        let Some(segment) = split_function(parts[1], "minmax") else {
            return Err("Grid repeat() currently requires a minmax() segment".to_string());
        };
        if segment.len() != 2 {
            return Err("Grid repeated minmax() requires exactly two arguments".to_string());
        }
        let min = parse_track_len(vm, segment[0])?;
        if matches!(min, TrackLen::Fr(_)) {
            return Err("Grid repeat() minimum must be definite".to_string());
        }
        return Ok(Track::Repeat {
            mode,
            min,
            max: parse_track_len(vm, segment[1])?,
        });
    }
    Ok(match parse_track_len(vm, source)? {
        TrackLen::Px(value) => Track::Px(value),
        TrackLen::Pct(value) => Track::Pct(value),
        TrackLen::Fr(value) => Track::Fr(value),
        TrackLen::Expr(value) => Track::Expr(value),
    })
}

fn track_len_is_valid(value: TrackLen, store: Option<&SizeExprStore>) -> bool {
    match value {
        TrackLen::Px(value) | TrackLen::Pct(value) | TrackLen::Fr(value) => {
            valid_nonnegative(value)
        }
        TrackLen::Expr(id) => store.and_then(|store| store.source(id)).is_some(),
    }
}

fn track_is_valid(track: &Track, store: Option<&SizeExprStore>) -> bool {
    match track {
        Track::Px(value) | Track::Pct(value) | Track::Fr(value) => valid_nonnegative(*value),
        Track::Expr(id) => store.and_then(|store| store.source(*id)).is_some(),
        Track::MinMax { min, max } => {
            !matches!(min, TrackLen::Fr(_))
                && track_len_is_valid(*min, store)
                && track_len_is_valid(*max, store)
        }
        Track::Repeat { min, max, .. } => {
            !matches!(min, TrackLen::Fr(_))
                && track_len_is_valid(*min, store)
                && track_len_is_valid(*max, store)
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Placement {
    col: usize,
    row: usize,
    col_span: usize,
    row_span: usize,
}

impl Placement {
    fn end_col(self) -> usize {
        self.col + self.col_span
    }

    fn end_row(self) -> usize {
        self.row + self.row_span
    }
}

#[derive(Clone, Debug)]
struct ExpandedTrack {
    track: Track,
    auto_fit: bool,
}

#[derive(Clone, Debug, Default)]
struct AxisGeometry {
    lengths: Vec<f64>,
    offsets: Vec<f64>,
    extent: f64,
}

#[derive(Clone)]
enum DrawState {
    Drawing {
        child_index: usize,
        cell_open: bool,
    },
}

#[derive(Script, WidgetRef, WidgetSet, WidgetRegister)]
pub struct Grid {
    #[uid]
    uid: WidgetUid,
    #[source]
    pub source: ScriptObjectRef,
    #[live]
    pub draw_bg: DrawQuad,
    #[live(false)]
    pub show_bg: bool,
    #[layout]
    pub layout: Layout,
    #[walk]
    pub walk: Walk,
    #[live]
    pub columns: Vec<Track>,
    #[live]
    pub rows: Vec<Track>,
    #[live]
    pub column_gap: f64,
    #[live]
    pub row_gap: f64,
    #[live]
    pub auto_flow: AutoFlow,
    #[live]
    pub justify_items: CellAlign,
    #[live]
    pub align_items: CellAlign,
    /// One whitespace-separated row per string; `.` denotes an unnamed cell.
    #[live]
    pub areas: Vec<String>,
    #[live]
    pub implicit_column_size: f64,
    #[live]
    pub implicit_row_size: f64,
    #[live]
    event_order: EventOrder,
    #[live(true)]
    #[apply_state]
    pub visible: bool,

    #[rust]
    area: Area,
    #[rust]
    draw_state: DrawStateWrap<DrawState>,
    #[rust]
    pub children: SmallVec<[(LiveId, WidgetRef); 2]>,
    #[rust]
    live_update_order: SmallVec<[LiveId; 1]>,
    #[rust]
    area_map: FastHashMap<LiveId, Placement>,
    #[rust]
    expanded_columns: Vec<ExpandedTrack>,
    #[rust]
    expanded_rows: Vec<ExpandedTrack>,
    #[rust]
    column_geometry: AxisGeometry,
    #[rust]
    row_geometry: AxisGeometry,
    #[rust]
    active_columns: Vec<bool>,
    #[rust]
    active_rows: Vec<bool>,
    #[rust]
    column_weights: Vec<f64>,
    #[rust]
    row_weights: Vec<f64>,
    #[rust]
    column_growth_limits: Vec<f64>,
    #[rust]
    row_growth_limits: Vec<f64>,
    #[rust]
    placements: Vec<Option<Placement>>,
    #[rust]
    child_walks: Vec<Walk>,
    #[rust]
    occupancy: Occupancy,
    #[rust]
    prior_columns: Vec<Track>,
    #[rust]
    prior_rows: Vec<Track>,
    #[rust]
    prior_scalars: [f64; 4],
    #[rust]
    indefinite_logged: [bool; 2],
}

impl ScriptHook for Grid {
    fn on_before_apply(
        &mut self,
        _vm: &mut ScriptVm,
        apply: &Apply,
        _scope: &mut Scope,
        _value: ScriptValue,
    ) {
        if !apply.is_eval() {
            self.live_update_order.clear();
        }
        self.prior_columns.clone_from(&self.columns);
        self.prior_rows.clone_from(&self.rows);
        self.prior_scalars = [
            self.column_gap,
            self.row_gap,
            self.implicit_column_size,
            self.implicit_row_size,
        ];
    }

    fn on_after_apply(
        &mut self,
        vm: &mut ScriptVm,
        apply: &Apply,
        scope: &mut Scope,
        value: ScriptValue,
    ) {
        if !apply.is_eval() {
            if let Some(object) = value.as_object() {
                let mut anonymous = 0usize;
                vm.vec_with(object, |vm, values| {
                    for value in values {
                        let id = if let Some(id) = value.key.as_id() {
                            Some(id)
                        } else if value.key.is_nil() {
                            let id = LiveId(anonymous as u64);
                            anonymous += 1;
                            Some(id)
                        } else {
                            None
                        };
                        let Some(id) = id else { continue };
                        if !WidgetRef::value_is_newable_widget(vm, value.value) {
                            continue;
                        }
                        if apply.is_reload() {
                            self.live_update_order.push(id);
                        }
                        if let Some((_, child)) =
                            self.children.iter_mut().find(|(child_id, _)| *child_id == id)
                        {
                            child.script_apply(vm, apply, scope, value.value);
                        } else {
                            self.children.push((
                                id,
                                WidgetRef::script_from_value_scoped(vm, scope, value.value),
                            ));
                        }
                    }
                });
            }
        }
        if apply.is_reload() && (!self.live_update_order.is_empty() || self.children.is_empty()) {
            for (index, id) in self.live_update_order.iter().enumerate() {
                if let Some(position) = self.children.iter().position(|(old, _)| old == id) {
                    self.children.swap(index, position);
                }
            }
            self.children.truncate(self.live_update_order.len());
        }

        let store = vm.cx().get_global_ref::<SizeExprStore>();
        if !self
            .columns
            .iter()
            .all(|track| track_is_valid(track, store))
        {
            self.columns = std::mem::take(&mut self.prior_columns);
            grid_diagnostic_once(vm, "invalid Grid columns; keeping the previous valid value");
        }
        let store = vm.cx().get_global_ref::<SizeExprStore>();
        if !self.rows.iter().all(|track| track_is_valid(track, store)) {
            self.rows = std::mem::take(&mut self.prior_rows);
            grid_diagnostic_once(vm, "invalid Grid rows; keeping the previous valid value");
        }
        let scalar_names = [
            "column_gap",
            "row_gap",
            "implicit_column_size",
            "implicit_row_size",
        ];
        let scalars = [
            &mut self.column_gap,
            &mut self.row_gap,
            &mut self.implicit_column_size,
            &mut self.implicit_row_size,
        ];
        let mut scalar_messages = Vec::new();
        for ((value, previous), name) in scalars
            .into_iter()
            .zip(self.prior_scalars)
            .zip(scalar_names)
        {
            if !valid_nonnegative(*value) {
                *value = previous;
                scalar_messages.push(format!(
                    "invalid Grid {name}; keeping the previous valid value"
                ));
            }
        }
        for message in scalar_messages {
            grid_diagnostic_once(vm, &message);
        }

        let (area_map, diagnostics) = parse_named_areas(&self.areas);
        self.area_map = area_map;
        for diagnostic in diagnostics {
            grid_diagnostic_once(vm, &diagnostic);
        }
        vm.cx_mut().widget_tree_mark_dirty(self.uid);
    }
}

impl WidgetNode for Grid {
    fn widget_uid(&self) -> WidgetUid {
        self.uid
    }

    fn walk(&mut self, _cx: &mut Cx) -> Walk {
        self.walk
    }

    fn area(&self) -> Area {
        self.area
    }

    fn set_scroll_pos(&mut self, cx: &mut Cx, position: Vec2d) {
        self.layout.scroll = position;
        self.redraw(cx);
    }

    fn redraw(&mut self, cx: &mut Cx) {
        self.area.redraw(cx);
        for (_, child) in &mut self.children {
            child.redraw(cx);
        }
    }

    fn children(&self, visit: &mut dyn FnMut(LiveId, WidgetRef)) {
        for (id, child) in &self.children {
            visit(*id, child.clone());
        }
    }

    fn find_widgets_from_point(&self, cx: &Cx, point: DVec2, found: &mut dyn FnMut(&WidgetRef)) {
        for (_, child) in &self.children {
            child.find_widgets_from_point(cx, point, found);
        }
    }

    fn set_visible(&mut self, cx: &mut Cx, visible: bool) {
        if self.visible != visible {
            self.visible = visible;
            if visible && matches!(self.area, Area::Empty) {
                cx.redraw_all();
            } else {
                self.redraw(cx);
            }
        }
    }

    fn visible(&self) -> bool {
        self.visible
    }

    fn layer_areas(&self) -> Vec<(&'static str, Area)> {
        self.show_bg
            .then(|| vec![("draw_bg", self.draw_bg.area())])
            .unwrap_or_default()
    }
}

impl Widget for Grid {
    fn semantics(&self, cx: &Cx, node: &mut a11y_tree::Node) {
        let _ = cx;
        node.role = a11y_tree::Role::Group;
        makepad_platform::a11y::set_string(&mut node.name, &self.text());
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        if !self.visible && event.requires_visibility() {
            return;
        }
        match &self.event_order {
            EventOrder::Up => {
                for (_, child) in self.children.iter_mut().rev() {
                    child.handle_event(cx, event, scope);
                }
            }
            EventOrder::Down => {
                for (_, child) in &mut self.children {
                    child.handle_event(cx, event, scope);
                }
            }
            EventOrder::List(order) => {
                for id in order {
                    if let Some((_, child)) =
                        self.children.iter_mut().find(|(child_id, _)| child_id == id)
                    {
                        child.handle_event(cx, event, scope);
                    }
                }
            }
        }
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        if self.draw_state.begin(
            cx,
            DrawState::Drawing {
                child_index: 0,
                cell_open: false,
            },
        ) {
            if !self.visible {
                self.draw_state.end();
                return DrawStep::done();
            }
            let layout = Layout {
                flow: Flow::Overlay,
                align: Align::default(),
                distribute: Distribute::Start,
                spacing: 0.0,
                wrap_spacing: 0.0,
                ..self.layout
            };
            if self.show_bg {
                self.draw_bg.begin(cx, walk, layout);
            } else {
                cx.begin_turtle(walk, layout);
            }
            self.prepare_layout(cx);
            let origin = cx.turtle().inner_origin();
            cx.walk_turtle(
                Walk::fixed(
                    self.column_geometry.extent,
                    self.row_geometry.extent,
                )
                .with_abs_pos(origin),
            );
        }

        while let Some(DrawState::Drawing {
            child_index,
            cell_open,
        }) = self.draw_state.get()
        {
            if child_index >= self.children.len() {
                if self.show_bg {
                    self.draw_bg.end(cx);
                    self.area = self.draw_bg.area();
                } else {
                    cx.end_turtle_with_area(&mut self.area);
                }
                self.draw_state.end();
                break;
            }
            let Some(placement) = self
                .placements
                .get(child_index)
                .copied()
                .flatten()
            else {
                self.draw_state.set(DrawState::Drawing {
                    child_index: child_index + 1,
                    cell_open: false,
                });
                continue;
            };

            let authored = self.child_walks[child_index];
            if !cell_open {
                let rect = self.cell_rect(cx.turtle().inner_origin(), placement);
                let placement_meta = authored.cell.unwrap_or_default();
                let justify = placement_meta.justify_self.unwrap_or(self.justify_items);
                let align = placement_meta.align_self.unwrap_or(self.align_items);
                cx.begin_turtle(
                    Walk::abs_rect(rect),
                    cell_layout(justify, align),
                );
                self.draw_state.set(DrawState::Drawing {
                    child_index,
                    cell_open: true,
                });
            }

            let placement_meta = authored.cell.unwrap_or_default();
            let child_walk = child_walk_in_cell(
                authored,
                cx.turtle().inner_size(),
                placement_meta.justify_self.unwrap_or(self.justify_items),
                placement_meta.align_self.unwrap_or(self.align_items),
            );
            self.children[child_index]
                .1
                .draw_walk(cx, scope, child_walk)?;
            cx.end_turtle();
            self.draw_state.set(DrawState::Drawing {
                child_index: child_index + 1,
                cell_open: false,
            });
        }
        DrawStep::done()
    }
}

fn cell_align_factor(align: CellAlign) -> f64 {
    match align {
        CellAlign::Stretch | CellAlign::Start => 0.0,
        CellAlign::Center => 0.5,
        CellAlign::End => 1.0,
    }
}

fn cell_layout(justify: CellAlign, align: CellAlign) -> Layout {
    Layout {
        flow: Flow::Overlay,
        align: Align {
            x: cell_align_factor(justify),
            y: cell_align_factor(align),
        },
        clip_x: false,
        clip_y: false,
        ..Default::default()
    }
}

fn child_walk_in_cell(
    mut walk: Walk,
    cell_size: Vec2d,
    justify: CellAlign,
    align: CellAlign,
) -> Walk {
    walk.abs_pos = None;
    if justify == CellAlign::Stretch {
        walk.width = Size::Fixed((cell_size.x - walk.margin.width()).max(0.0));
    }
    if align == CellAlign::Stretch {
        walk.height = Size::Fixed((cell_size.y - walk.margin.height()).max(0.0));
    }
    walk
}

impl Grid {
    fn prepare_layout(&mut self, cx: &mut Cx2d) {
        let inner_size = cx.turtle().inner_size();
        let definite_width = inner_size.x.is_finite().then_some(inner_size.x.max(0.0));
        let definite_height = inner_size.y.is_finite().then_some(inner_size.y.max(0.0));
        expand_tracks(
            &self.columns,
            self.column_gap,
            definite_width,
            |id| eval_grid_expr(cx, id, true, definite_width),
            &mut self.expanded_columns,
        );
        expand_tracks(
            &self.rows,
            self.row_gap,
            definite_height,
            |id| eval_grid_expr(cx, id, false, definite_height),
            &mut self.expanded_rows,
        );

        self.prepare_placements(cx);
        used_tracks_into(
            &self.placements,
            self.expanded_columns.len(),
            true,
            &mut self.active_columns,
        );
        for (active, track) in self.active_columns.iter_mut().zip(&self.expanded_columns) {
            *active = !track.auto_fit || *active;
        }
        used_tracks_into(
            &self.placements,
            self.expanded_rows.len(),
            false,
            &mut self.active_rows,
        );
        for (active, track) in self.active_rows.iter_mut().zip(&self.expanded_rows) {
            *active = !track.auto_fit || *active;
        }
        resolve_axis_into(
            &self.expanded_columns,
            &self.active_columns,
            self.column_gap,
            definite_width,
            |id| eval_grid_expr(cx, id, true, definite_width),
            &mut self.column_geometry,
            &mut self.column_weights,
            &mut self.column_growth_limits,
        );
        resolve_axis_into(
            &self.expanded_rows,
            &self.active_rows,
            self.row_gap,
            definite_height,
            |id| eval_grid_expr(cx, id, false, definite_height),
            &mut self.row_geometry,
            &mut self.row_weights,
            &mut self.row_growth_limits,
        );

        if definite_width.is_none()
            && axis_has_indefinite_share(&self.expanded_columns, |id| {
                cx.size_expr_is_content_independent(id)
            })
            && !self.indefinite_logged[0]
        {
            self.indefinite_logged[0] = true;
            error!("Grid indefinite columns resolve percentage/fr shares to zero and minmax to its definite minimum");
        }
        if definite_height.is_none()
            && axis_has_indefinite_share(&self.expanded_rows, |id| {
                cx.size_expr_is_content_independent(id)
            })
            && !self.indefinite_logged[1]
        {
            self.indefinite_logged[1] = true;
            error!("Grid indefinite rows resolve percentage/fr shares to zero and minmax to its definite minimum");
        }
    }

    /// Where every visible child goes: named and fully explicit items first,
    /// then each other one at the first free cells in flow order. A grid of
    /// any size places every child.
    fn prepare_placements(&mut self, cx: &mut Cx2d) {
        let count = self.children.len();
        self.occupancy.clear();
        self.placements.clear();
        self.placements.resize(count, None);
        self.child_walks.clear();
        self.child_walks.resize(count, Walk::default());

        for (index, (_, child)) in self.children.iter_mut().enumerate() {
            if child.visible() {
                self.child_walks[index] = child.walk(cx);
            }
        }

        // Named and fully explicit items reserve cells before automatic items,
        // while the final draw still follows source order.
        for index in 0..count {
            if !self.children[index].1.visible() {
                continue;
            }
            let cell = self.child_walks[index].cell.unwrap_or_default();
            let named = (cell.area != LiveId(0))
                .then(|| self.area_map.get(&cell.area).copied())
                .flatten();
            let explicit = named.or_else(|| {
                (cell.col != 0 && cell.row != 0).then(|| Placement {
                    col: cell.col as usize - 1,
                    row: cell.row as usize - 1,
                    col_span: normalized_span(cell.col_span),
                    row_span: normalized_span(cell.row_span),
                })
            });
            if let Some(placement) = explicit {
                self.ensure_implicit_tracks(placement);
                self.occupancy.occupy(placement);
                self.placements[index] = Some(placement);
            }
        }

        let mut cursor = AutoCursor::default();
        for index in 0..count {
            if !self.children[index].1.visible() || self.placements[index].is_some() {
                continue;
            }
            let cell = self.child_walks[index].cell.unwrap_or_default();
            // `then`, not `then_some`: the latter takes its argument by
            // value and so evaluates it whatever the condition says. With a
            // cell at column zero that is `0usize - 1`, which panics in debug
            // and — far worse — wraps to usize::MAX in release, handing the
            // placer a fixed column that cannot exist.
            let item = AutoItem {
                col_span: normalized_span(cell.col_span),
                row_span: normalized_span(cell.row_span),
                fixed_col: (cell.col != 0).then(|| cell.col as usize - 1),
                fixed_row: (cell.row != 0).then(|| cell.row as usize - 1),
            };
            let placement = find_auto_placement(
                &self.occupancy,
                (self.expanded_columns.len(), self.expanded_rows.len()),
                item,
                self.auto_flow,
                &mut cursor,
            );
            self.ensure_implicit_tracks(placement);
            self.occupancy.occupy(placement);
            cursor.advance(&self.occupancy, self.auto_flow);
            self.placements[index] = Some(placement);
        }
    }

    fn ensure_implicit_tracks(&mut self, placement: Placement) {
        append_implicit(
            &mut self.expanded_columns,
            placement.end_col(),
            self.implicit_column_size,
        );
        append_implicit(
            &mut self.expanded_rows,
            placement.end_row(),
            self.implicit_row_size,
        );
    }

    fn cell_rect(&self, origin: Vec2d, placement: Placement) -> Rect {
        Rect {
            pos: origin
                + dvec2(
                    self.column_geometry.offsets[placement.col],
                    self.row_geometry.offsets[placement.row],
                ),
            size: dvec2(
                span_length(&self.column_geometry, placement.col, placement.col_span),
                span_length(&self.row_geometry, placement.row, placement.row_span),
            ),
        }
    }
}

fn normalized_span(span: u32) -> usize {
    span.max(1) as usize
}

/// The columns `Occupancy` holds as bits.
const BIT_COLUMNS: usize = u64::BITS as usize;

/// The cells taken so far: one word of bits per row for the first 64 columns, and a sparse
/// set for the cells past those, so a grid of any size costs at most a word per row and an
/// entry per covered far cell.
#[derive(Default)]
struct Occupancy {
    rows: Vec<u64>,
    far: FastHashSet<(usize, usize)>,
}

impl Occupancy {
    fn clear(&mut self) {
        self.rows.clear();
        self.far.clear();
    }

    /// The bits of the columns `placement` covers, and its columns past them.
    fn split(placement: Placement) -> (u64, std::ops::Range<usize>) {
        let below = |col: usize| if col < BIT_COLUMNS { (1u64 << col) - 1 } else { u64::MAX };
        let end = placement.end_col();
        (below(end) & !below(placement.col), placement.col.max(BIT_COLUMNS)..end)
    }

    /// Marks the cells `placement` covers.
    fn occupy(&mut self, placement: Placement) {
        let (bits, far) = Self::split(placement);
        if bits != 0 {
            if self.rows.len() < placement.end_row() {
                self.rows.resize(placement.end_row(), 0);
            }
            for row in &mut self.rows[placement.row..placement.end_row()] {
                *row |= bits;
            }
        }
        for row in placement.row..placement.end_row() {
            self.far.extend(far.clone().map(|col| (row, col)));
        }
    }

    fn is_free(&self, placement: Placement) -> bool {
        let (bits, far) = Self::split(placement);
        (placement.row..placement.end_row()).all(|row| {
            self.rows.get(row).is_none_or(|taken| taken & bits == 0)
                && far.clone().all(|col| !self.far.contains(&(row, col)))
        })
    }

    fn contains(&self, (row, col): (usize, usize)) -> bool {
        if col < BIT_COLUMNS {
            self.rows.get(row).is_some_and(|taken| taken >> col & 1 != 0)
        } else {
            self.far.contains(&(row, col))
        }
    }
}

/// An automatically placed item: its spans, and the line it is fixed to on
/// one axis, if any.
#[derive(Clone, Copy, Debug)]
struct AutoItem {
    col_span: usize,
    row_span: usize,
    fixed_col: Option<usize>,
    fixed_row: Option<usize>,
}

/// The first cell in flow order that may be free, in a grid `across` tracks
/// wide on the flow's inner axis (columns in row flow, rows in column flow):
/// every cell before it is occupied, so no automatic item can start there and
/// the scan starts here. It moves only forward while the grid keeps its
/// width, so filling a grid costs one step per covered cell, not a scan from
/// the first cell per item; a grid that grew wider starts it over.
#[derive(Clone, Copy, Debug, Default)]
struct AutoCursor {
    across: usize,
    /// `(major, minor)`: `(row, col)` in row flow, `(col, row)` in column flow.
    at: (usize, usize),
}

impl AutoCursor {
    /// Past the occupied cells it stands on (after a placement).
    fn advance(&mut self, occupancy: &Occupancy, flow: AutoFlow) {
        if self.across == 0 {
            return;
        }
        while occupancy.contains(flow_cell(flow, self.at)) {
            self.at.1 += 1;
            if self.at.1 == self.across {
                self.at = (self.at.0 + 1, 0);
            }
        }
    }
}

/// The `(row, col)` key of a `(major, minor)` flow position.
fn flow_cell(flow: AutoFlow, (major, minor): (usize, usize)) -> (usize, usize) {
    match flow {
        AutoFlow::Row => (major, minor),
        AutoFlow::Column => (minor, major),
    }
}

/// The first place in flow order where `item` fits (dense: earlier holes are
/// filled). There always is one: the grid grows along its flow without bound,
/// so the scan ends past the last occupied cell at the latest.
fn find_auto_placement(
    occupancy: &Occupancy,
    (columns, rows): (usize, usize),
    item: AutoItem,
    flow: AutoFlow,
    cursor: &mut AutoCursor,
) -> Placement {
    let AutoItem { col_span, row_span, .. } = item;
    let fits = |col: usize, row: usize| {
        let placement = Placement { col, row, col_span, row_span };
        occupancy.is_free(placement).then_some(placement)
    };
    if let Some(col) = item.fixed_col {
        let mut row = 0;
        loop {
            if let Some(placement) = fits(col, row) {
                return placement;
            }
            row += 1;
        }
    }
    if let Some(row) = item.fixed_row {
        let mut col = 0;
        loop {
            if let Some(placement) = fits(col, row) {
                return placement;
            }
            col += 1;
        }
    }

    let (across, minor_span) = match flow {
        AutoFlow::Row => (columns, col_span),
        AutoFlow::Column => (rows, row_span),
    };
    if cursor.across != across {
        *cursor = AutoCursor { across, at: (0, 0) };
    }
    // An item wider than the grid starts at its first line, and the grid
    // grows to hold it.
    let last_minor = across.max(minor_span) - minor_span;
    let (mut major, mut minor) = cursor.at;
    loop {
        while minor <= last_minor {
            let (row, col) = flow_cell(flow, (major, minor));
            if let Some(placement) = fits(col, row) {
                return placement;
            }
            minor += 1;
        }
        major += 1;
        minor = 0;
    }
}

fn append_implicit(tracks: &mut Vec<ExpandedTrack>, required: usize, size: f64) {
    tracks.reserve(required.saturating_sub(tracks.len()));
    while tracks.len() < required {
        tracks.push(ExpandedTrack {
            track: Track::Px(size),
            auto_fit: false,
        });
    }
}

fn parse_named_areas(rows: &[String]) -> (FastHashMap<LiveId, Placement>, Vec<String>) {
    let mut diagnostics = Vec::new();
    if rows.is_empty() {
        return (FastHashMap::default(), diagnostics);
    }
    let cells: Vec<Vec<&str>> = rows
        .iter()
        .map(|row| row.split_whitespace().collect())
        .collect();
    let width = cells[0].len();
    if width == 0 {
        diagnostics.push("Grid named area rows must not be empty".to_string());
        return (FastHashMap::default(), diagnostics);
    }
    if cells.iter().any(|row| row.len() != width) {
        diagnostics.push("Grid named area rows must not be ragged".to_string());
        return (FastHashMap::default(), diagnostics);
    }

    let mut positions: FastHashMap<LiveId, Vec<(usize, usize)>> = FastHashMap::default();
    for (row, values) in cells.iter().enumerate() {
        for (col, value) in values.iter().enumerate() {
            if *value != "." {
                positions
                    .entry(LiveId::from_str(value))
                    .or_default()
                    .push((col, row));
            }
        }
    }
    let mut areas = FastHashMap::default();
    for (id, positions) in positions {
        let min_col = positions.iter().map(|(col, _)| *col).min().unwrap();
        let max_col = positions.iter().map(|(col, _)| *col).max().unwrap();
        let min_row = positions.iter().map(|(_, row)| *row).min().unwrap();
        let max_row = positions.iter().map(|(_, row)| *row).max().unwrap();
        let col_span = max_col - min_col + 1;
        let row_span = max_row - min_row + 1;
        let rectangular = col_span
            .checked_mul(row_span)
            .is_some_and(|count| count == positions.len())
            && (min_row..=max_row).all(|row| {
                (min_col..=max_col).all(|col| cells[row][col] != "." && LiveId::from_str(cells[row][col]) == id)
            });
        if rectangular {
            areas.insert(
                id,
                Placement {
                    col: min_col,
                    row: min_row,
                    col_span,
                    row_span,
                },
            );
        } else {
            diagnostics.push(format!("Grid named area {id:?} is not rectangular; ignoring it"));
        }
    }
    (areas, diagnostics)
}

fn track_minimum(
    track: &Track,
    definite: Option<f64>,
    eval_expr: &mut impl FnMut(SizeExprId) -> Option<f64>,
) -> f64 {
    match track {
        Track::Px(value) => finite_length(*value),
        Track::Pct(value) => definite.map_or(0.0, |size| finite_length(size * value)),
        Track::Expr(id) => finite_length(eval_expr(*id).unwrap_or(0.0)),
        Track::Fr(_) => 0.0,
        Track::MinMax { min, .. } | Track::Repeat { min, .. } => {
            resolve_track_len(*min, definite, eval_expr).unwrap_or(0.0)
        }
    }
}

fn track_count_size(
    track: &Track,
    definite: Option<f64>,
    eval_expr: &mut impl FnMut(SizeExprId) -> Option<f64>,
) -> f64 {
    match track {
        Track::MinMax { min, max } | Track::Repeat { min, max, .. } => {
            let minimum = resolve_track_len(*min, definite, eval_expr).unwrap_or(0.0);
            resolve_track_len(*max, definite, eval_expr)
                .unwrap_or(minimum)
                .max(minimum)
        }
        _ => track_minimum(track, definite, eval_expr),
    }
}

fn eval_grid_expr(
    cx: &Cx2d,
    id: SizeExprId,
    horizontal: bool,
    definite: Option<f64>,
) -> Option<f64> {
    if definite.is_none() && !cx.size_expr_is_content_independent(id) {
        None
    } else {
        cx.eval_size_expr_in_current_turtle(id, horizontal)
    }
}

fn expanded_once_count(track: &Track) -> usize {
    match track {
        Track::Repeat {
            mode: RepeatMode::Count(count),
            ..
        } => *count as usize,
        _ => 1,
    }
}

fn expand_tracks(
    declared: &[Track],
    gap: f64,
    definite: Option<f64>,
    mut eval_expr: impl FnMut(SizeExprId) -> Option<f64>,
    output: &mut Vec<ExpandedTrack>,
) {
    output.clear();
    let gap = finite_length(gap);
    let mut remaining_count = declared
        .iter()
        .map(expanded_once_count)
        .fold(0usize, usize::saturating_add);
    let mut remaining_measure = declared.iter().fold(0.0, |sum, track| {
        sum + track_count_size(track, definite, &mut eval_expr)
            * expanded_once_count(track) as f64
    });
    let mut emitted_measure = 0.0;

    for track in declared {
        let once_count = expanded_once_count(track);
        let once_measure = track_count_size(track, definite, &mut eval_expr);
        let once_total = once_measure * once_count as f64;
        remaining_count = remaining_count.saturating_sub(once_count);
        remaining_measure = (remaining_measure - once_total).max(0.0);
        match track {
            Track::Repeat { mode, min, max } => {
                let repeat_track = Track::MinMax {
                    min: *min,
                    max: *max,
                };
                let minimum = track_minimum(&repeat_track, definite, &mut eval_expr);
                let count_size = track_count_size(&repeat_track, definite, &mut eval_expr);
                let count = match mode {
                    RepeatMode::Count(count) => *count as usize,
                    RepeatMode::AutoFill | RepeatMode::AutoFit => {
                        if let Some(axis) =
                            definite.filter(|_| minimum > 0.0 && count_size > 0.0)
                        {
                            let other_count = output.len().saturating_add(remaining_count);
                            let other_measure = emitted_measure + remaining_measure;
                            let room = if other_count == 0 {
                                axis + gap
                            } else {
                                axis - other_measure - gap * (other_count - 1) as f64
                            };
                            (room / (count_size + gap)).floor().max(1.0) as usize
                        } else {
                            1
                        }
                    }
                };
                for _ in 0..count {
                    output.push(ExpandedTrack {
                        track: repeat_track.clone(),
                        auto_fit: matches!(mode, RepeatMode::AutoFit),
                    });
                }
                emitted_measure += count_size * count as f64;
            }
            track => {
                output.push(ExpandedTrack {
                    track: track.clone(),
                    auto_fit: false,
                });
                emitted_measure += once_measure;
            }
        }
    }
}

fn finite_length(value: f64) -> f64 {
    if valid_nonnegative(value) { value } else { 0.0 }
}

fn resolve_track_len(
    track: TrackLen,
    definite: Option<f64>,
    eval_expr: &mut impl FnMut(SizeExprId) -> Option<f64>,
) -> Option<f64> {
    match track {
        TrackLen::Px(value) => Some(finite_length(value)),
        TrackLen::Pct(value) => definite.map(|size| finite_length(size * value)),
        TrackLen::Fr(_) => None,
        TrackLen::Expr(id) => eval_expr(id).map(finite_length),
    }
}

fn resolve_axis_into(
    tracks: &[ExpandedTrack],
    active: &[bool],
    gap: f64,
    definite: Option<f64>,
    mut eval_expr: impl FnMut(SizeExprId) -> Option<f64>,
    output: &mut AxisGeometry,
    weights: &mut Vec<f64>,
    growth_limits: &mut Vec<f64>,
) {
    let gap = finite_length(gap);
    let active_count = active.iter().filter(|active| **active).count();
    let gap_total = gap * active_count.saturating_sub(1) as f64;
    output.lengths.clear();
    output.lengths.resize(tracks.len(), 0.0);
    output.offsets.clear();
    output.offsets.resize(tracks.len(), 0.0);
    weights.clear();
    weights.resize(tracks.len(), 0.0);
    growth_limits.clear();
    growth_limits.resize(tracks.len(), 0.0);
    for (index, expanded) in tracks.iter().enumerate() {
        if !active.get(index).copied().unwrap_or(false) {
            continue;
        }
        match &expanded.track {
            Track::Px(value) => output.lengths[index] = finite_length(*value),
            Track::Pct(value) => {
                output.lengths[index] = definite.map_or(0.0, |size| finite_length(size * value))
            }
            Track::Expr(id) => {
                output.lengths[index] = finite_length(eval_expr(*id).unwrap_or(0.0))
            }
            Track::Fr(weight) => weights[index] = finite_length(*weight),
            Track::MinMax { min, max } => {
                output.lengths[index] =
                    resolve_track_len(*min, definite, &mut eval_expr).unwrap_or(0.0);
                if let TrackLen::Fr(weight) = max {
                    weights[index] = finite_length(*weight);
                } else if let Some(maximum) = resolve_track_len(*max, definite, &mut eval_expr) {
                    growth_limits[index] = maximum.max(output.lengths[index]);
                }
            }
            Track::Repeat { .. } => unreachable!("repeat tracks must be expanded"),
        }
    }
    for (limit, length) in growth_limits.iter_mut().zip(&output.lengths) {
        *limit = limit.max(*length);
    }
    if let Some(size) = definite {
        let free = (size - output.lengths.iter().sum::<f64>() - gap_total).max(0.0);
        grow_tracks_to_limits(&mut output.lengths, growth_limits, free);
    }
    let fixed: f64 = output.lengths.iter().sum();
    let weight: f64 = weights.iter().filter(|value| **value > 0.0).sum();
    let remaining = definite
        .map(|size| (size - fixed - gap_total).max(0.0))
        .unwrap_or(0.0);
    if weight.is_finite() && weight > 0.0 && remaining > 0.0 {
        for (length, weight_value) in output.lengths.iter_mut().zip(weights.iter().copied()) {
            if weight_value.is_finite() && weight_value > 0.0 {
                *length += remaining * weight_value / weight;
            }
        }
    }

    let mut cursor = 0.0;
    let mut seen_active = false;
    for index in 0..tracks.len() {
        if active.get(index).copied().unwrap_or(false) {
            if seen_active {
                cursor += gap;
            }
            output.offsets[index] = cursor;
            cursor += output.lengths[index];
            seen_active = true;
        } else {
            output.offsets[index] = cursor;
        }
    }
    output.extent = cursor;
}

#[cfg(test)]
fn resolve_axis(
    tracks: &[ExpandedTrack],
    active: &[bool],
    gap: f64,
    definite: Option<f64>,
    eval_expr: impl FnMut(SizeExprId) -> Option<f64>,
) -> AxisGeometry {
    let mut output = AxisGeometry::default();
    let mut weights = Vec::new();
    let mut growth_limits = Vec::new();
    resolve_axis_into(
        tracks,
        active,
        gap,
        definite,
        eval_expr,
        &mut output,
        &mut weights,
        &mut growth_limits,
    );
    output
}

fn grow_tracks_to_limits(lengths: &mut [f64], limits: &[f64], mut remaining: f64) {
    while remaining > f64::EPSILON {
        let active = lengths
            .iter()
            .zip(limits)
            .filter(|(length, limit)| **limit > **length + f64::EPSILON)
            .count();
        if active == 0 {
            break;
        }
        let share = remaining / active as f64;
        let mut consumed = 0.0;
        for (length, limit) in lengths.iter_mut().zip(limits) {
            if *limit > *length + f64::EPSILON {
                let delta = (*limit - *length).min(share);
                *length += delta;
                consumed += delta;
            }
        }
        if consumed <= f64::EPSILON {
            break;
        }
        remaining = (remaining - consumed).max(0.0);
    }
}

fn used_tracks_into(
    placements: &[Option<Placement>],
    count: usize,
    columns: bool,
    used: &mut Vec<bool>,
) {
    used.clear();
    used.resize(count, false);
    for placement in placements.iter().flatten() {
        let (start, span) = if columns {
            (placement.col, placement.col_span)
        } else {
            (placement.row, placement.row_span)
        };
        for value in start..start.saturating_add(span).min(count) {
            used[value] = true;
        }
    }
}

fn axis_has_indefinite_share(
    tracks: &[ExpandedTrack],
    mut expression_is_content_independent: impl FnMut(SizeExprId) -> bool,
) -> bool {
    tracks.iter().any(|track| match track.track {
        Track::Pct(_) | Track::Fr(_) => true,
        Track::Expr(id) => !expression_is_content_independent(id),
        Track::MinMax { min, max } => {
            matches!(min, TrackLen::Pct(_) | TrackLen::Fr(_))
                || matches!(min, TrackLen::Expr(id) if !expression_is_content_independent(id))
                || matches!(max, TrackLen::Pct(_) | TrackLen::Fr(_))
                || matches!(max, TrackLen::Expr(id) if !expression_is_content_independent(id))
        }
        _ => false,
    })
}

fn span_length(geometry: &AxisGeometry, start: usize, span: usize) -> f64 {
    let last = start + span - 1;
    geometry.offsets[last] + geometry.lengths[last] - geometry.offsets[start]
}

#[cfg(test)]
#[path = "grid_tests.rs"]
mod tests;
