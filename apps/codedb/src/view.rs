//! `CodeDbView`: toolbar, hierarchy, the four centre modes and the
//! relationships drawer.

use crate::{
    graph::{self, Filters, GraphAction, GraphCanvas},
    lines::{self, Links},
    model::{short, split_location, FileText, Row, Tree, VisibleRow},
    row::{Click, DbRow, Face, RowAction, RowData, Run, Tone},
    theme::Palette,
    worker::{Audit, CodeSource, Detail, Relations, Reply, Request, Worker},
};
use makepad_ai_services::wire::{ServiceCall, ToolResult};
use makepad_app_module::ExecOutcome;
use makepad_strict_json::{self as json, Value};
use makepad_widgets::*;
use std::{collections::HashSet, path::PathBuf, sync::Arc};

script_mod! {
    use mod.prelude.widgets.*
    use mod.widgets.*

    let DbList = PortalList{
        width: Fill
        height: Fill
        drag_scrolling: false
        Row := DbRow{}
    }
    let Hairline = View{show_bg: true draw_bg +: {color: theme.color_shadow}}
    let Note = Label{
        padding: 0
        draw_text +: {color: theme.color_text_meta text_style: theme.font_regular{font_size: 9.0}}
    }
    let Bar = View{
        width: Fill
        height: Fit
        flow: Right
        spacing: 8
        padding: Inset{left: 12 right: 12 top: 8 bottom: 8}
        align: Align{y: 0.5}
    }
    let Field = TextInput{width: Fill height: Fit}

    mod.widgets.CodeDbViewBase = #(CodeDbView::register_widget(vm))
    mod.widgets.CodeDbView = set_type_default() do mod.widgets.CodeDbViewBase{
        width: Fill
        height: Fill
        flow: Down

        toolbar := Bar{
            package := Field{width: 200 empty_text: "Package…"}
            search := Field{empty_text: "Search symbols, #effect  (Cmd+K)"}
            mode := SegmentedControl{options: ["Inspector" "Graph" "AI Slice" "Hot / Safety"]}
            reload := Button{text: "Reload"}
            stats := Note{text: ""}
        }
        Hairline{width: Fill height: 1}
        body := View{
            width: Fill
            height: Fill
            flow: Right
            left := View{
                width: 290
                height: Fill
                flow: Down
                left_title := Note{margin: Inset{left: 12 top: 8 bottom: 6} text: "Hierarchy"}
                tree := DbList{}
            }
            Hairline{width: 1 height: Fill}
            center := View{
                width: Fill
                height: Fill
                flow: Down

                inspector := View{
                    width: Fill
                    height: Fill
                    flow: Down
                    card := View{
                        width: Fill
                        height: Fit
                        flow: Down
                        spacing: 6
                        padding: Inset{left: 14 right: 14 top: 10 bottom: 8}
                        head := View{
                            width: Fill
                            height: Fit
                            flow: Right
                            spacing: 8
                            align: Align{y: 0.5}
                            title := Label{
                                width: Fill
                                padding: 0
                                text: "No item selected"
                                draw_text +: {color: theme.color_text text_style: theme.font_bold{font_size: 11.5}}
                            }
                            scope_of_source := SegmentedControl{options: ["Item" "File"]}
                            copy_key := ButtonFlat{text: "key"}
                            open_code := Button{text: "Open in Code"}
                        }
                        meta := Note{width: Fill text: ""}
                        doc := Note{width: Fill text: "Choose a package, then an item in the hierarchy."}
                        badges := DbRow{height: 18}
                    }
                    Hairline{width: Fill height: 1}
                    source := DbList{}
                    Hairline{width: Fill height: 1}
                    strips := DbList{height: 156}
                }
                graph := View{
                    visible: false
                    width: Fill
                    height: Fill
                    flow: Down
                    filters := Bar{
                        f_callers := ButtonFlat{text: "✓ Callers"}
                        f_callees := ButtonFlat{text: "✓ Callees"}
                        f_access := ButtonFlat{text: "✓ Writers/Readers"}
                        f_locks := ButtonFlat{text: "✓ Locks"}
                        f_impact := ButtonFlat{text: "Impact"}
                        depth_label := Note{text: "Depth"}
                        depth := SegmentedControl{options: ["1" "2" "3"]}
                        graph_info := Note{width: Fill text: ""}
                    }
                    Hairline{width: Fill height: 1}
                    canvas := GraphCanvas{}
                }
                slice := View{
                    visible: false
                    width: Fill
                    height: Fill
                    flow: Down
                    slice_bar := Bar{
                        budget := Slider{width: 260 text: "Token budget" min: 250.0 max: 8000.0 step: 50.0 precision: 0. default: 4000.0}
                        format := SegmentedControl{options: ["Compact text" "JSON"]}
                        copy_slice := Button{text: "Copy Slice"}
                        meter := Note{width: Fill text: ""}
                    }
                    Hairline{width: Fill height: 1}
                    slice_lines := DbList{}
                }
                audit := View{
                    visible: false
                    width: Fill
                    height: Fill
                    flow: Down
                    audit_bar := Bar{
                        tabs := SegmentedControl{options: ["Unsafe" "Locks" "Hot" "Invariants" "Splash" "Tests"]}
                        audit_info := Note{width: Fill text: ""}
                    }
                    Hairline{width: Fill height: 1}
                    table := DbList{}
                }
            }
            right := View{
                width: 290
                height: Fill
                flow: Right
                Hairline{width: 1 height: Fill}
                drawer_column := View{
                    width: Fill
                    height: Fill
                    flow: Down
                    drawer := DbList{}
                    Hairline{width: Fill height: 1}
                    finder := View{
                        width: Fill
                        height: Fit
                        flow: Down
                        spacing: 6
                        padding: 10
                        finder_title := Note{text: "Shortest call path"}
                        from := Field{empty_text: "from"}
                        to := Field{empty_text: "to"}
                        find := Button{text: "Find path"}
                    }
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Inspector,
    Graph,
    Slice,
    Audit,
}

impl Mode {
    pub const ALL: [Mode; 4] = [Mode::Inspector, Mode::Graph, Mode::Slice, Mode::Audit];

    pub fn name(self) -> &'static str {
        match self {
            Mode::Inspector => "inspector",
            Mode::Graph => "graph",
            Mode::Slice => "slice",
            Mode::Audit => "audit",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.name() == name)
    }
}

/// Everything the view knows, apart from the widgets.
#[derive(Default)]
pub struct State {
    pub packages: Vec<String>,
    pub package: String,
    pub tree: Option<Tree>,
    pub load_ms: f64,
    pub status: String,
    pub expanded: HashSet<usize>,
    visible: Vec<VisibleRow>,
    pub query: String,
    matches: Vec<usize>,
    pub picking: Option<String>,
    pub selected: Option<usize>,
    pub mode: Mode,
    detail: Option<Detail>,
    tests: Option<Vec<Row>>,
    path: Option<Vec<Row>>,
    relations: Option<(String, usize, Relations)>,
    pub filters: Filters,
    pub depth: usize,
    pub budget: usize,
    pub slice_json: bool,
    slice: String,
    tab: usize,
    audit: [Option<Vec<Row>>; 5],
    source_rows: Vec<RowData>,
    /// The source list shows the whole file of the selection.
    pub show_file: bool,
    file: Option<FileText>,
    /// A row to bring into view on the next draw.
    scroll_source: Option<usize>,
    strip_rows: Vec<RowData>,
    drawer_rows: Vec<RowData>,
    slice_rows: Vec<RowData>,
    table_rows: Vec<RowData>,
    links: Links,
    /// Characters of code that fit the centre column.
    columns: usize,
}

#[derive(Script, Widget)]
pub struct CodeDbView {
    #[deref]
    view: View,
    #[rust]
    pub state: State,
    #[rust]
    palette: Palette,
    #[rust]
    worker: Option<Worker>,
    #[rust]
    root_dir: PathBuf,
    /// A symbol and mode to show once the package has loaded.
    #[rust]
    pending_select: Option<String>,
    #[rust]
    slice_timer: Timer,
    #[rust]
    started: bool,
    #[rust]
    width: f64,
}

impl ScriptHook for CodeDbView {
    fn on_after_apply(&mut self, vm: &mut ScriptVm, _apply: &Apply, _scope: &mut Scope, _value: ScriptValue) {
        self.palette = Palette::for_vm(vm);
        if self.state.depth == 0 {
            self.state.depth = 1;
            self.state.budget = 4000;
        }
    }
}

/// The query behind a dashboard tab; Splash (4) needs none.
fn audit_of(tab: usize) -> Option<Audit> {
    [Some(Audit::Unsafe), Some(Audit::Locks), Some(Audit::Hot), Some(Audit::Invariants), None, Some(Audit::Tests)]
        .get(tab)
        .copied()
        .flatten()
}

fn section(title: &str, count: Option<usize>) -> RowData {
    let mut runs = vec![Run::new(title, Face::Bold, Tone::Text)];
    if let Some(count) = count {
        runs.push(Run::new(count.to_string(), Face::Chip, Tone::Dim));
    }
    RowData { runs, ..Default::default() }
}

fn kind_tone(kind: &str) -> Tone {
    match kind {
        "write" | "unsafe block" | "unsafe fn" | "blocking" => Tone::Error,
        "lock" | "lock-order" | "held" | "loop" | "alloc" | "spawn" | "incomplete" => Tone::Warning,
        "read" | "test" => Tone::Ok,
        "trait-method" | "impl" | "match" | "splash" => Tone::Tertiary,
        "static" | "construct" | "path" => Tone::Info,
        _ => Tone::Dim,
    }
}

impl State {
    fn item_click(&self, path: &str) -> Click {
        if self.tree.as_ref().is_some_and(|t| t.by_path.contains_key(path)) {
            Click::Path(path.into())
        } else {
            Click::None
        }
    }

    fn relation_row(&self, row: &Row) -> RowData {
        let name = if row.path.is_empty() { row.detail.clone() } else { short(row.target()).to_string() };
        let mut runs = vec![
            Run::new(&row.kind, Face::Chip, kind_tone(&row.kind)),
            Run::new(name, Face::Ui, Tone::Text),
        ];
        let note = if row.location.is_empty() {
            row.path.rsplit_once("::").map_or("", |p| p.0).to_string()
        } else {
            split_location(&row.location).map_or_else(|| row.location.clone(), |(file, line, _)| {
                format!("{}:{line}", file.rsplit('/').next().unwrap_or(file))
            })
        };
        if !note.is_empty() {
            runs.push(Run::new(note, Face::Ui, Tone::Dim));
        }
        RowData { indent: row.depth.saturating_sub(1) as f64 * 12.0, runs, click: self.item_click(row.target()), ..Default::default() }
    }

    /// A strip: a count and as many clickable names as fit.
    fn strip(&self, title: &str, rows: Option<&[Row]>) -> RowData {
        let mut runs = vec![Run::new(format!("{title:<15}"), Face::Mono, Tone::Dim)];
        match rows {
            None => runs.push(Run::new("Load covering tests", Face::Chip, Tone::Accent).on(Click::RunTests)),
            Some(rows) => {
                runs.push(Run::new(rows.len().to_string(), Face::Chip, Tone::Text));
                for row in rows.iter().take(12) {
                    let click = self.item_click(row.target());
                    let tone = if click == Click::None { Tone::Dim } else { Tone::Accent };
                    let text = if row.kind == "splash" { row.detail.as_str() } else { short(row.target()) };
                    runs.push(Run::new(text, Face::Chip, tone).on(click));
                }
            }
        }
        RowData { runs, ..Default::default() }
    }

    fn rebuild_detail_rows(&mut self) {
        let (mut strips, mut drawer) = (Vec::new(), Vec::new());
        if let Some(d) = &self.detail {
            let tests = self.tests.as_deref();
            let access: Vec<Row> = d.writers.iter().chain(&d.readers).cloned().collect();
            let others: Vec<Row> = d.impls.iter().chain(&d.matchers).chain(&d.constructors).cloned().collect();
            strips = vec![
                self.strip("Callers", Some(&d.callers[d.callers.len().min(1)..])),
                self.strip("Callees", Some(&d.callees[d.callees.len().min(1)..])),
                self.strip("Writers/Reads", Some(&access)),
                self.strip("Impl/Match/New", Some(&others)),
                self.strip("Splash", Some(&d.splash)),
                self.strip("Tests", tests),
            ];
            for (title, rows) in [("Callers", &d.callers), ("Callees", &d.callees), ("Field writers", &d.writers), ("Field readers", &d.readers)] {
                let rows: Vec<&Row> = rows.iter().filter(|r| r.depth > 0 || !matches!(title, "Callers" | "Callees")).collect();
                drawer.push(section(title, Some(rows.len())));
                drawer.extend(rows.iter().map(|r| self.relation_row(r)));
            }
            drawer.push(section("Covering tests", tests.map(<[Row]>::len)));
            match tests {
                Some(rows) => drawer.extend(rows.iter().map(|r| self.relation_row(r))),
                None => drawer.push(RowData {
                    runs: vec![Run::new("Load covering tests", Face::Chip, Tone::Accent)],
                    click: Click::RunTests,
                    ..Default::default()
                }),
            }
        }
        if let Some(path) = &self.path {
            let mut hops = vec![section("Call path", None)];
            for row in path {
                if row.kind != "path" {
                    hops.push(RowData { runs: vec![Run::new(format!("{} {}", row.kind, row.detail), Face::Ui, Tone::Warning)], ..Default::default() });
                    continue;
                }
                for (i, hop) in row.path.split(" -> ").enumerate() {
                    hops.push(RowData {
                        runs: vec![
                            Run::new(if i == 0 { "●".to_string() } else { "↓".to_string() }, Face::Ui, Tone::Info),
                            Run::new(short(hop), Face::Bold, Tone::Accent),
                        ],
                        click: self.item_click(hop),
                        selected: true,
                        ..Default::default()
                    });
                }
            }
            drawer.splice(0..0, hops);
        }
        self.strip_rows = strips;
        self.drawer_rows = drawer;
    }

    fn rebuild_source_rows(&mut self) {
        if self.show_file {
            self.source_rows.clear();
            if let Some(file) = &self.file {
                let (rows, at) = lines::file_rows(&file.text, file.focus, file.focus_end, 160, &self.links);
                self.source_rows = rows;
                // A few lines of what precedes the item stay in sight.
                self.scroll_source = Some(at.saturating_sub(3));
            }
            return;
        }
        let (Some(tree), Some(d)) = (&self.tree, &self.detail) else {
            self.source_rows.clear();
            return;
        };
        let preferred = d.callees.iter().chain(&d.callers).map(|r| r.path.as_str());
        self.links = Links::new(tree, preferred);
        self.source_rows = match &d.outline {
            Some(outline) => lines::code_rows(outline, 0, 160, &self.links),
            None => lines::code_rows(&d.card.source, d.card.line(), 160, &self.links),
        };
    }

    fn rebuild_slice_rows(&mut self) {
        let text = match self.slice_json.then(|| json::parse(self.slice.as_bytes()).ok()).flatten() {
            Some(value) => {
                let mut out = String::new();
                lines::pretty(&value, 0, &mut out);
                out
            }
            None => self.slice.clone(),
        };
        self.slice_rows = lines::code_rows(&text, 0, self.columns.max(40), &self.links);
    }

    fn rebuild_table(&mut self) {
        let asked = audit_of(self.tab).map(|a| a as usize);
        let waiting = asked.is_some_and(|a| self.audit[a].is_none());
        let Some(tree) = &self.tree else {
            self.table_rows.clear();
            return;
        };
        self.table_rows = if let Some(asked) = asked {
            let mut rows = Vec::new();
            for r in self.audit[asked].iter().flatten() {
                let mut row = self.relation_row(r);
                row.indent = 0.0;
                if !r.detail.is_empty() && !r.path.is_empty() {
                    row.runs.push(Run::new(&r.detail, Face::Ui, Tone::Text));
                }
                rows.push(row);
            }
            rows
        } else {
            // Splash blocks are badges of the tree already loaded.
            (0..tree.items.len())
                .filter(|&i| tree.badges(i).contains(&"splash"))
                .map(|i| {
                    let item = &tree.items[i];
                    RowData {
                        runs: vec![
                            Run::new("splash", Face::Chip, kind_tone("splash")),
                            Run::new(item.name(), Face::Ui, Tone::Text),
                            Run::new(&item.path, Face::Ui, Tone::Dim),
                        ],
                        click: Click::Select(i),
                        ..Default::default()
                    }
                })
                .collect()
        };
        // An empty table says so, and why it might be.
        if self.table_rows.is_empty() {
            let note = if waiting { "Asking the index…" } else { "Nothing to report for this package." };
            self.table_rows.push(RowData { runs: vec![Run::new(note, Face::Ui, Tone::Dim)], ..Default::default() });
        }
    }

    fn rebuild_visible(&mut self) {
        self.visible = self.tree.as_ref().map_or_else(Vec::new, |t| t.visible(&self.expanded));
    }

    pub fn set_tree(&mut self, tree: Tree, ms: f64) {
        self.expanded = tree.roots.iter().copied().filter(|&r| tree.items[r].path == self.package.replace('-', "_")).collect();
        self.load_ms = ms;
        self.status = format!("{} crates · {} items · {ms:.0} ms", tree.crates(), tree.items.len());
        self.links = Links::new(&tree, std::iter::empty());
        self.tree = Some(tree);
        self.selected = None;
        self.detail = None;
        self.file = None;
        self.tests = None;
        self.path = None;
        self.relations = None;
        self.slice.clear();
        self.audit = Default::default();
        self.rebuild_visible();
        self.matches = self.tree.as_ref().map_or_else(Vec::new, |t| t.search(&self.query));
        self.rebuild_detail_rows();
        self.rebuild_source_rows();
        self.rebuild_slice_rows();
        self.rebuild_table();
    }

    /// The package's own crate, shown first after a load.
    fn own_root(&self) -> Option<usize> {
        let tree = self.tree.as_ref()?;
        let name = self.package.replace('-', "_");
        tree.roots.iter().copied().find(|&r| tree.items[r].path == name).or_else(|| tree.roots.first().copied())
    }

    fn left_count(&self) -> usize {
        if self.picking.is_some() {
            self.matching_packages().len()
        } else if !self.query.trim().is_empty() {
            self.matches.len()
        } else {
            self.visible.len()
        }
    }

    fn matching_packages(&self) -> Vec<&String> {
        let needle = self.picking.as_deref().unwrap_or("").to_lowercase();
        self.packages.iter().filter(|p| p.to_lowercase().contains(&needle)).collect()
    }

    fn tree_row(&self, index: usize, depth: usize, chevron: bool) -> RowData {
        let Some(tree) = &self.tree else { return RowData::default() };
        let item = &tree.items[index];
        let tone = if item.kind.is_scope() { Tone::Info } else { Tone::Tertiary };
        let mut runs = vec![
            Run::new(item.kind.tag(), Face::Chip, tone),
            Run::new(item.name(), if item.kind.is_scope() { Face::Bold } else { Face::Ui }, Tone::Text),
        ];
        for effect in tree.effects(index) {
            runs.push(Run::new(effect, Face::Chip, Tone::Info));
        }
        for badge in tree.badges(index) {
            let tone = match badge {
                "unsafe" => Tone::Error,
                "hot" | "lock" => Tone::Warning,
                "no_unsafe" | "test" => Tone::Ok,
                _ => Tone::Dim,
            };
            runs.push(Run::new(badge, Face::Chip, tone));
        }
        let open = self.expanded.contains(&index);
        if !item.children.is_empty() && !open && chevron {
            runs.push(Run::new(format!("+{}", item.children.len()), Face::Chip, Tone::Dim));
        }
        RowData {
            indent: depth as f64 * 12.0,
            chevron: (chevron && !item.children.is_empty()).then_some((open, index)),
            runs,
            selected: self.selected == Some(index),
            click: Click::Select(index),
        }
    }

    fn left_row(&self, row: usize) -> RowData {
        if self.picking.is_some() {
            let Some(name) = self.matching_packages().get(row).map(|s| s.to_string()) else { return RowData::default() };
            return RowData {
                selected: name == self.package,
                runs: vec![Run::new(&name, Face::Ui, Tone::Text)],
                click: Click::Package(name),
                ..Default::default()
            };
        }
        if !self.query.trim().is_empty() {
            let Some(&index) = self.matches.get(row) else { return RowData::default() };
            let mut data = self.tree_row(index, 0, false);
            if let Some(tree) = &self.tree {
                let parent = tree.items[index].path.rsplit_once("::").map_or("", |p| p.0);
                data.runs.push(Run::new(parent, Face::Ui, Tone::Dim));
            }
            return data;
        }
        match self.visible.get(row) {
            Some(v) => self.tree_row(v.item, v.depth, true),
            None => RowData::default(),
        }
    }
}

impl CodeDbView {
    pub fn configure(&mut self, package: Option<String>, select: Option<String>, mode: Option<Mode>) {
        self.state.package = package.unwrap_or_default();
        self.pending_select = select;
        self.state.mode = mode.unwrap_or_default();
    }

    pub fn ensure_started(&mut self, cx: &mut Cx) {
        if self.started {
            return;
        }
        let cli = crate::worker::Cli::locate();
        self.root_dir = cli.root.clone();
        self.start(cx, cli);
    }

    /// Start the index worker over `source`.
    pub fn start(&mut self, cx: &mut Cx, source: impl CodeSource) {
        self.started = true;
        self.worker = Worker::spawn(&cx.thread_spawner(), source);
        self.submit(Request::Packages);
        if self.state.package.is_empty() {
            self.state.picking = Some(String::new());
            self.state.status = "Choose a package".into();
        } else {
            let package = self.state.package.clone();
            self.load(cx, package);
        }
        self.show_mode(cx, self.state.mode);
    }

    pub fn shutdown(&mut self, _cx: &mut Cx) {
        self.worker = None;
    }

    fn submit(&mut self, request: Request) {
        if let Some(worker) = &mut self.worker {
            worker.submit(request);
        }
    }

    fn load(&mut self, cx: &mut Cx, package: String) {
        self.state.picking = None;
        self.state.package = package.clone();
        self.state.status = format!("Indexing {package}…");
        self.view.text_input(cx, ids!(package)).set_text(cx, &package);
        self.submit(Request::Load { package });
        self.view.redraw(cx);
    }

    fn selected_key(&self) -> Option<String> {
        Some(self.state.tree.as_ref()?.items[self.state.selected?].key.clone())
    }

    pub fn select(&mut self, cx: &mut Cx, index: usize) {
        let Some(tree) = &self.state.tree else { return };
        if index >= tree.items.len() {
            return;
        }
        let item = &tree.items[index];
        let (key, path, scope) = (item.key.clone(), item.path.clone(), item.kind.is_scope());
        tree.reveal(index, &mut self.state.expanded);
        self.state.selected = Some(index);
        self.state.detail = None;
        self.state.file = None;
        self.state.tests = None;
        self.state.path = None;
        self.state.slice.clear();
        self.state.rebuild_visible();
        self.state.rebuild_detail_rows();
        self.state.rebuild_source_rows();
        self.state.rebuild_slice_rows();
        self.view.text_input(cx, ids!(from)).set_text(cx, &path);
        let package = self.state.package.clone();
        self.submit(Request::Detail { package: package.clone(), key: key.clone(), scope });
        if self.state.show_file {
            self.submit(Request::File { package: package.clone(), key: key.clone() });
        }
        // A check of its own: cheap enough to ask unprompted on small packages.
        if self.state.load_ms < 4000.0 && !scope {
            self.submit(Request::Tests { package, key });
        }
        self.ask_for_mode(cx);
        self.view.redraw(cx);
    }

    fn ask_for_mode(&mut self, cx: &mut Cx) {
        let package = self.state.package.clone();
        match self.state.mode {
            Mode::Inspector => {}
            Mode::Graph => {
                if let Some(key) = self.selected_key() {
                    let depth = self.state.depth;
                    self.submit(Request::Graph { package, key, depth });
                }
            }
            Mode::Slice => {
                if let Some(key) = self.selected_key() {
                    let (budget, json) = (self.state.budget, self.state.slice_json);
                    self.submit(Request::Slice { package, key, budget, json });
                }
            }
            Mode::Audit => {
                match audit_of(self.state.tab) {
                    Some(tab) if self.state.tree.is_some() && self.state.audit[tab as usize].is_none() => {
                        self.submit(Request::Audit { package, tab })
                    }
                    _ => self.state.rebuild_table(),
                }
            }
        }
        self.view.redraw(cx);
    }

    pub fn show_mode(&mut self, cx: &mut Cx, mode: Mode) {
        self.state.mode = mode;
        let index = Mode::ALL.iter().position(|&m| m == mode).unwrap_or(0);
        self.view.segmented_control(cx, ids!(mode)).set_selected(cx, index);
        self.view.view(cx, ids!(inspector)).set_visible(cx, mode == Mode::Inspector);
        self.view.view(cx, ids!(graph)).set_visible(cx, mode == Mode::Graph);
        self.view.view(cx, ids!(slice)).set_visible(cx, mode == Mode::Slice);
        self.view.view(cx, ids!(audit)).set_visible(cx, mode == Mode::Audit);
        self.ask_for_mode(cx);
    }

    fn update_graph(&mut self, cx: &mut Cx) {
        let (Some(tree), Some((key, _, relations))) = (&self.state.tree, &self.state.relations) else { return };
        let Some(&center) = tree.by_key.get(key) else { return };
        let mut layout = graph::layout(&tree.items[center].path, relations, self.state.filters);
        for node in &mut layout.nodes {
            if let Some(&i) = tree.by_path.get(&node.path) {
                node.signature = tree.items[i].signature.clone();
            }
        }
        let info = format!("{} nodes · {} edges", layout.nodes.len(), layout.edges.len());
        self.view.label(cx, ids!(graph_info)).set_text(cx, &info);
        let canvas = self.view.widget(cx, ids!(canvas));
        if let Some(mut canvas) = canvas.borrow_mut::<GraphCanvas>() {
            canvas.set_graph(cx, layout, self.palette);
        };
    }

    fn apply(&mut self, cx: &mut Cx, reply: Arc<Reply>) {
        let Ok(reply) = Arc::try_unwrap(reply) else { return };
        match reply {
            Reply::Packages(packages) => self.state.packages = packages,
            Reply::Progress(note) => self.state.status = note,
            Reply::Loaded { package, tree, ms } => {
                if package != self.state.package {
                    return;
                }
                self.state.set_tree(tree, ms);
                let pending = self.pending_select.take();
                let found = pending.as_ref().and_then(|s| self.state.tree.as_ref().map(|t| t.find(s)));
                match found {
                    Some(Ok(index)) => self.select(cx, index),
                    Some(Err(error)) => self.state.status = error,
                    None => {
                        if let Some(root) = self.state.own_root() {
                            self.select(cx, root);
                        }
                    }
                }
            }
            Reply::Detail { key, detail, ms } => {
                if self.selected_key().as_deref() != Some(&key) {
                    return;
                }
                self.state.status = self.state.tree.as_ref().map_or_else(String::new, |t| {
                    format!("{} crates · {} items · {ms:.0} ms", t.crates(), t.items.len())
                });
                self.state.detail = Some(detail);
                self.state.rebuild_detail_rows();
                self.state.rebuild_source_rows();
            }
            Reply::File { key, file } => {
                if self.selected_key().as_deref() != Some(&key) {
                    return;
                }
                self.state.file = Some(file);
                self.state.rebuild_source_rows();
            }
            Reply::Tests { key, rows } => {
                if self.selected_key().as_deref() != Some(&key) {
                    return;
                }
                self.state.tests = Some(rows);
                self.state.rebuild_detail_rows();
            }
            Reply::Graph { key, depth, relations, ms: _ } => {
                if self.selected_key().as_deref() != Some(&key) {
                    return;
                }
                self.state.relations = Some((key, depth, relations));
                self.update_graph(cx);
            }
            Reply::Slice { key, budget, json, text, ms } => {
                if self.selected_key().as_deref() != Some(&key) || budget != self.state.budget || json != self.state.slice_json {
                    return;
                }
                // The index cuts a body that is over budget and says so.
                let short = text.contains("... [truncated ");
                let note = if short { " · body over budget: raise it" } else { "" };
                let meter = format!("{} of {budget} tokens (1 byte ≤ 1 token) · about {} at 4 bytes · {ms:.0} ms{note}", text.len(), text.len() / 4);
                self.view.label(cx, ids!(meter)).set_text(cx, &meter);
                self.state.slice = text;
                self.state.rebuild_slice_rows();
            }
            Reply::Audit { tab, rows } => {
                self.state.audit[tab as usize] = Some(rows);
                self.state.rebuild_table();
            }
            Reply::Path { rows } => {
                self.state.path = Some(rows);
                self.state.rebuild_detail_rows();
            }
            Reply::Failed { what, error } => self.state.status = format!("{what}: {error}"),
        }
        self.view.redraw(cx);
    }

    fn click(&mut self, cx: &mut Cx, click: Click) {
        match click {
            Click::None => {}
            Click::Toggle(index) => {
                if !self.state.expanded.remove(&index) {
                    self.state.expanded.insert(index);
                }
                self.state.rebuild_visible();
            }
            Click::Select(index) => {
                // A table row leaves the dashboard for the item itself.
                if self.state.mode == Mode::Audit {
                    self.show_mode(cx, Mode::Inspector);
                }
                self.select(cx, index);
            }
            Click::Path(path) => {
                if let Some(&index) = self.state.tree.as_ref().and_then(|t| t.by_path.get(&path)) {
                    self.click(cx, Click::Select(index));
                }
            }
            Click::Package(name) => self.load(cx, name),
            Click::RunTests => {
                if let Some(key) = self.selected_key() {
                    let package = self.state.package.clone();
                    self.submit(Request::Tests { package, key });
                }
            }
        }
        self.view.redraw(cx);
    }

    fn open_in_code(&mut self, cx: &mut Cx) {
        let Some((file, ..)) = self.state.detail.as_ref().and_then(|d| split_location(&d.card.location)) else { return };
        let path = self.root_dir.join(file);
        let request = makepad_wm_api::WmRequest::Open { app: Some("code".into()), path: path.to_string_lossy().into_owned() };
        if makepad_wm_api::send(cx, &request) {
            return;
        }
        let spawned = makepad_wm_api::sibling_app("code")
            .is_some_and(|code| std::process::Command::new(code).arg(&path).spawn().is_ok());
        if !spawned {
            cx.copy_to_clipboard(&path.to_string_lossy());
            self.state.status = "Code is not built beside this app: path copied".into();
        }
    }

    fn handle_widgets(&mut self, cx: &mut Cx, actions: &Actions) {
        for action in actions {
            if let Some(action) = action.as_widget_action() {
                if let RowAction::Click(click) = action.cast::<RowAction>() {
                    self.click(cx, click);
                }
                if let GraphAction::Select(path) = action.cast::<GraphAction>() {
                    self.click(cx, Click::Path(path));
                }
            }
        }
        let package = self.view.text_input(cx, ids!(package));
        if let Some(text) = package.changed(actions) {
            self.state.picking = Some(text);
        }
        if let Some((text, _)) = package.returned(actions) {
            let text = text.trim().to_string();
            self.state.picking = Some(text.clone());
            let name = if self.state.packages.contains(&text) {
                Some(text)
            } else {
                self.state.matching_packages().first().map(|s| s.to_string())
            };
            if let Some(name) = name {
                self.load(cx, name);
            }
        }
        if package.escaped(actions) {
            self.state.picking = None;
        }
        let search = self.view.text_input(cx, ids!(search));
        if let Some(text) = search.changed(actions) {
            self.state.picking = None;
            self.state.matches = self.state.tree.as_ref().map_or_else(Vec::new, |t| t.search(&text));
            self.state.query = text;
        }
        if search.returned(actions).is_some() {
            if let Some(&first) = self.state.matches.first() {
                self.click(cx, Click::Select(first));
            }
        }
        if search.escaped(actions) {
            self.state.query.clear();
            search.set_text(cx, "");
        }
        if let Some(index) = self.view.segmented_control(cx, ids!(mode)).selected(actions) {
            self.show_mode(cx, Mode::ALL[index.min(3)]);
        }
        if self.view.button(cx, ids!(reload)).clicked(actions) {
            let name = self.state.package.clone();
            if !name.is_empty() {
                self.pending_select = self.selected_key();
                self.load(cx, name);
            }
        }
        if let Some(index) = self.view.segmented_control(cx, ids!(scope_of_source)).selected(actions) {
            self.state.show_file = index == 1;
            self.state.rebuild_source_rows();
            if !self.state.show_file {
                self.state.scroll_source = Some(0);
            } else if self.state.file.is_none() {
                if let Some(key) = self.selected_key() {
                    let package = self.state.package.clone();
                    self.submit(Request::File { package, key });
                }
            }
            self.view.redraw(cx);
        }
        if self.view.button(cx, ids!(copy_key)).clicked(actions) {
            if let Some(key) = self.selected_key() {
                cx.copy_to_clipboard(&key);
            }
        }
        if self.view.button(cx, ids!(open_code)).clicked(actions) {
            self.open_in_code(cx);
        }
        let mut filters_changed = false;
        let buttons: [(&[LiveId], &str); 5] = [
            (ids!(f_callers), "Callers"),
            (ids!(f_callees), "Callees"),
            (ids!(f_access), "Writers/Readers"),
            (ids!(f_locks), "Locks"),
            (ids!(f_impact), "Impact"),
        ];
        for (i, (id, label)) in buttons.into_iter().enumerate() {
            let button = self.view.button(cx, id);
            if button.clicked(actions) {
                let f = &mut self.state.filters;
                let on = [&mut f.callers, &mut f.callees, &mut f.access, &mut f.locks, &mut f.impact].into_iter().nth(i);
                if let Some(on) = on {
                    *on = !*on;
                    button.set_text(cx, &if *on { format!("✓ {label}") } else { label.to_string() });
                    filters_changed = true;
                }
            }
        }
        if filters_changed {
            self.update_graph(cx);
        }
        if let Some(index) = self.view.segmented_control(cx, ids!(depth)).selected(actions) {
            self.state.depth = index + 1;
            self.ask_for_mode(cx);
        }
        if let Some(value) = self.view.slider(cx, ids!(budget)).slided(actions) {
            self.state.budget = value.round() as usize;
            cx.stop_timer(self.slice_timer);
            self.slice_timer = cx.start_timeout(0.12);
        }
        if let Some(index) = self.view.segmented_control(cx, ids!(format)).selected(actions) {
            self.state.slice_json = index == 1;
            self.ask_for_mode(cx);
        }
        if self.view.button(cx, ids!(copy_slice)).clicked(actions) && !self.state.slice.is_empty() {
            cx.copy_to_clipboard(&self.state.slice);
        }
        if let Some(index) = self.view.segmented_control(cx, ids!(tabs)).selected(actions) {
            self.state.tab = index;
            self.state.rebuild_table();
            self.ask_for_mode(cx);
        }
        let find = self.view.button(cx, ids!(find)).clicked(actions)
            || self.view.text_input(cx, ids!(to)).returned(actions).is_some();
        if find {
            let from = self.view.text_input(cx, ids!(from)).text();
            let to = self.view.text_input(cx, ids!(to)).text();
            if !from.trim().is_empty() && !to.trim().is_empty() {
                let package = self.state.package.clone();
                self.submit(Request::Path { package, from: from.trim().into(), to: to.trim().into() });
            }
        }
    }

    pub fn ai_execute(&mut self, cx: &mut Cx, call: &ServiceCall) -> ExecOutcome {
        self.ensure_started(cx);
        let id = &call.call_id;
        ExecOutcome::Done(match call.tool.as_str() {
            "state" => {
                let selected = self.state.tree.as_ref().zip(self.state.selected).map(|(t, i)| &t.items[i]);
                let item = |f: fn(&crate::model::Item) -> &String| selected.map_or(Value::Null, |i| json::s(f(i).clone()));
                let state = json::obj(vec![
                    ("package", json::s(self.state.package.clone())),
                    ("loaded", Value::Bool(self.state.tree.is_some())),
                    ("selected_key", item(|i| &i.key)),
                    ("selected_path", item(|i| &i.path)),
                    ("mode", json::s(self.state.mode.name())),
                    ("budget_tokens", Value::Int(self.state.budget as i64)),
                ]);
                ToolResult::ok(id, state.to_json(), "read the CodeDB view")
            }
            "select" => {
                let args = json::parse(call.args.as_bytes()).ok();
                let field = |name| args.as_ref().and_then(|a| a.get(name)).and_then(Value::as_str);
                let mode = field("mode").map(Mode::parse);
                match (field("symbol"), mode, &self.state.tree) {
                    (None, ..) => ToolResult::failed(id, "select needs a string argument `symbol`"),
                    (_, Some(None), _) => ToolResult::failed(id, "mode is inspector, graph, slice or audit"),
                    (_, _, None) => ToolResult::unavailable(id, "no package index is loaded yet"),
                    (Some(symbol), mode, Some(tree)) => match tree.find(symbol) {
                        Err(error) => ToolResult::failed(id, error),
                        Ok(index) => {
                            let path = tree.items[index].path.clone();
                            if let Some(mode) = mode.flatten() {
                                self.show_mode(cx, mode);
                            }
                            self.select(cx, index);
                            ToolResult::ok(id, format!("showing {path}"), "selected an item")
                        }
                    },
                }
            }
            other => ToolResult::unavailable(id, format!("codedb has no tool `{other}`")),
        })
    }

    /// The header card, from whatever is selected.
    fn fill_card(&mut self, cx: &mut Cx) {
        let selected = self.state.tree.as_ref().zip(self.state.selected);
        let (mut title, mut meta, mut doc) = ("No item selected".to_string(), String::new(), String::new());
        let mut key = "key".to_string();
        let mut badges = RowData::default();
        if let Some((tree, index)) = selected {
            let item = &tree.items[index];
            title = item.path.clone();
            key = format!("{}…", item.key.get(..12).unwrap_or(&item.key));
            doc = item.doc.clone();
            if let Some(d) = &self.state.detail {
                meta = format!("{} · {}", d.card.location, d.card.visibility());
            }
            badges = self.state.tree_row(index, 0, false);
            badges.selected = false;
            badges.click = Click::None;
            badges.runs.remove(1);
        }
        self.view.label(cx, ids!(title)).set_text(cx, &title);
        self.view.label(cx, ids!(meta)).set_text(cx, &meta);
        if self.state.selected.is_some() {
            self.view.label(cx, ids!(doc)).set_text(cx, &doc);
        }
        self.view.button(cx, ids!(copy_key)).set_text(cx, &key);
        if let Some(mut row) = self.view.widget(cx, ids!(badges)).borrow_mut::<DbRow>() {
            row.set_data(badges, self.palette);
        };
    }
}

impl Widget for CodeDbView {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        self.ensure_started(cx);
        if let Event::Signal = event {
            while let Some(reply) = self.worker.as_mut().and_then(Worker::poll) {
                self.apply(cx, reply);
            }
        }
        if self.slice_timer.is_event(event).is_some() {
            self.ask_for_mode(cx);
        }
        if let Event::KeyDown(key) = event {
            if key.key_code == KeyCode::KeyK && (key.modifiers.logo || key.modifiers.control) {
                self.view.text_input(cx, ids!(search)).set_key_focus(cx);
            }
        }
        let actions = cx.capture_actions(|cx| self.view.handle_event(cx, event, scope));
        self.handle_widgets(cx, &actions);
        cx.extend_actions(actions);
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        // Narrow windows lose the drawer first, then the hierarchy.
        let width = cx.peek_walk_turtle(walk).size.x;
        if width != self.width {
            self.width = width;
            self.view.view(cx, ids!(right)).set_visible(cx, width >= 1040.0);
            self.view.view(cx, ids!(left)).set_visible(cx, width >= 680.0);
            self.view.label(cx, ids!(stats)).set_visible(cx, width >= 1180.0);
            let centre = width - if width >= 1040.0 { 580.0 } else if width >= 680.0 { 290.0 } else { 0.0 };
            self.state.columns = ((centre - 28.0) / 7.6).max(40.0) as usize;
            self.state.rebuild_slice_rows();
        }
        self.view.label(cx, ids!(stats)).set_text(cx, &self.state.status);
        let title = if self.state.picking.is_some() {
            "Packages (Enter loads the first)"
        } else if !self.state.query.trim().is_empty() {
            "Matches"
        } else if self.state.tree.is_none() {
            &self.state.status
        } else {
            "Hierarchy"
        };
        self.view.label(cx, ids!(left_title)).set_text(cx, title);
        self.fill_card(cx);
        let found = self.state.table_rows.iter().filter(|r| r.click != Click::None || r.runs.len() > 1).count();
        let audit_info = format!("{found} rows");
        self.view.label(cx, ids!(audit_info)).set_text(cx, &audit_info);

        let lists = [
            self.view.widget(cx, ids!(tree)).widget_uid(),
            self.view.widget(cx, ids!(source)).widget_uid(),
            self.view.widget(cx, ids!(strips)).widget_uid(),
            self.view.widget(cx, ids!(drawer)).widget_uid(),
            self.view.widget(cx, ids!(slice_lines)).widget_uid(),
            self.view.widget(cx, ids!(table)).widget_uid(),
        ];
        while let Some(step) = self.view.draw_walk(cx, scope, walk).step() {
            let Some(which) = lists.iter().position(|&uid| uid == step.widget_uid()) else { continue };
            let list = step.as_portal_list();
            let Some(mut list) = list.borrow_mut() else { continue };
            let scroll = if which == 1 { self.state.scroll_source.take() } else { None };
            let s = &self.state;
            let rows = [&s.source_rows, &s.strip_rows, &s.drawer_rows, &s.slice_rows, &s.table_rows];
            let count = if which == 0 { s.left_count() } else { rows[which - 1].len() };
            list.set_item_range(cx, 0, count);
            if let Some(row) = scroll {
                list.set_first_id_and_scroll(row, 0.0);
            }
            while let Some(index) = list.next_visible_item(cx) {
                if index >= count {
                    continue;
                }
                let data = if which == 0 { s.left_row(index) } else { rows[which - 1][index].clone() };
                let item = list.item(cx, index, id!(Row));
                if let Some(mut row) = item.borrow_mut::<DbRow>() {
                    row.set_data(data, self.palette);
                }
                item.draw_all(cx, &mut Scope::empty());
            }
        }
        DrawStep::done()
    }
}
