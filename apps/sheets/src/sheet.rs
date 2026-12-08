//! The document model: cells, a dependency graph with topological
//! recalculation, per-cell formatting, undo/redo, and CSV.
//!
//! Nothing here knows about Makepad either — the whole workbook can be driven
//! and asserted from tests.

use crate::formula::{self, CellRef, ErrKind, Expr, Value, ValueCache};
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;

pub type Pos = (usize, usize);

/// How many cells a single formula may register as precedents. A range larger
/// than this still evaluates, it just does not wire up auto-recalculation.
const DEP_CAP: usize = 20_000;

// ---------------------------------------------------------------------------
// formatting
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Hash)]
pub enum NumFormat {
    #[default]
    General,
    /// `0.00`
    Fixed2,
    /// `#,##0.00`
    Thousands,
    /// `0.0%`
    Percent,
    CurrencyUsd,
    CurrencyEur,
    CurrencyGbp,
    IsoDate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Hash)]
pub enum HAlign {
    /// Numbers right, text left — the spreadsheet default.
    #[default]
    Auto,
    Left,
    Center,
    Right,
}

impl HAlign {
    /// The 0.0/0.5/1.0 the grid's `CellStyle` wants.
    pub fn factor(self, is_num: bool) -> f64 {
        match self {
            HAlign::Auto => {
                if is_num {
                    1.0
                } else {
                    0.0
                }
            }
            HAlign::Left => 0.0,
            HAlign::Center => 0.5,
            HAlign::Right => 1.0,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct CellFormat {
    pub bold: bool,
    pub italic: bool,
    pub align: HAlign,
    pub num: NumFormat,
}

impl CellFormat {
    pub fn is_default(&self) -> bool {
        *self == CellFormat::default()
    }
}

/// Group the integer part with thousands separators.
fn group_thousands(int_part: &str) -> String {
    let (sign, digits) = match int_part.strip_prefix('-') {
        Some(d) => ("-", d),
        None => ("", int_part),
    };
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    format!("{sign}{out}")
}

/// Render a value for the grid, applying the cell's number format. Non-numeric
/// values ignore the format entirely, exactly as in Excel.
pub fn display_value(v: &Value, fmt: NumFormat) -> String {
    let Value::Num(n) = v else {
        return v.to_text();
    };
    match fmt {
        NumFormat::General => formula::format_general(*n),
        NumFormat::Fixed2 => format!("{:.2}", n),
        NumFormat::IsoDate => makepad_civil_time::format_iso(excel_day(*n)),
        NumFormat::Thousands
        | NumFormat::CurrencyUsd
        | NumFormat::CurrencyEur
        | NumFormat::CurrencyGbp => {
            let s = format!("{:.2}", n);
            let (i, f) = s.split_once('.').unwrap_or((s.as_str(), "00"));
            let symbol = match fmt {
                NumFormat::CurrencyUsd => "$",
                NumFormat::CurrencyEur => "€",
                NumFormat::CurrencyGbp => "£",
                _ => "",
            };
            format!("{symbol}{}.{}", group_thousands(i), f)
        }
        NumFormat::Percent => format!("{:.1}%", n * 100.0),
    }
}

// ---------------------------------------------------------------------------
// cells
// ---------------------------------------------------------------------------

pub(crate) fn excel_day(serial: f64) -> makepad_civil_time::Day {
    (serial.floor() - if serial >= 60.0 { 25569.0 } else { 25568.0 }) as i32
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CellHyperlink {
    pub target: String,
    pub tooltip: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct Cell {
    /// Exactly what the user typed, `=` and all.
    pub input: String,
    /// Parsed formula, if the input started with `=`.
    pub ast: Option<Rc<Expr>>,
    /// Typed literal, or an imported cached result for a formula the engine cannot evaluate.
    pub literal: Value,
    pub format: CellFormat,
    pub hyperlink: Option<CellHyperlink>,
}

impl Cell {
    fn set_input(&mut self, input: &str) {
        self.input = input.to_string();
        self.ast = None;
        self.literal = Value::Empty;
        if let Some(src) = input.strip_prefix('=') {
            match formula::parse(src) {
                Ok(e) => self.ast = Some(Rc::new(e)),
                // A formula that will not parse is stored as a parse error, so
                // the text stays editable but the cell shows #ERROR!.
                Err(_) => self.ast = Some(Rc::new(Expr::ErrLit(ErrKind::Parse))),
            }
            return;
        }
        self.literal = coerce_literal(input);
    }
}

/// Typed text becomes a number when it reads as one, a bool for TRUE/FALSE,
/// text otherwise. A trailing `%` makes a percentage.
fn coerce_literal(input: &str) -> Value {
    let t = input.trim();
    if t.is_empty() {
        return Value::Empty;
    }
    if let Ok(n) = t.parse::<f64>() {
        if n.is_finite() {
            return Value::Num(n);
        }
    }
    if let Some(p) = t.strip_suffix('%') {
        if let Ok(n) = p.trim().parse::<f64>() {
            if n.is_finite() {
                return Value::Num(n / 100.0);
            }
        }
    }
    match t.to_ascii_uppercase().as_str() {
        "TRUE" => Value::Bool(true),
        "FALSE" => Value::Bool(false),
        _ => Value::Text(input.to_string()),
    }
}

// ---------------------------------------------------------------------------
// sheet
// ---------------------------------------------------------------------------

#[derive(Default)]
pub struct Sheet {
    pub name: String,
    pub hidden: bool,
    bounds: std::cell::Cell<Option<(Pos, Pos)>>,
    bounds_dirty: std::cell::Cell<bool>,
    cells: HashMap<Pos, Cell>,
    values: ValueCache,
    /// cell -> the cells it reads
    precedents: HashMap<Pos, HashSet<Pos>>,
    /// cell -> the cells that read it
    dependents: HashMap<Pos, HashSet<Pos>>,
    /// Positions with qualified references, independent of the referenced range sizes.
    qualified: HashSet<Pos>,
    /// display column -> width in points, when the user resized it
    pub col_widths: HashMap<usize, f64>,
    /// The file (or storage key) this sheet was opened from or last saved
    /// to. Save only replaces an existing file without asking when it is
    /// this one; any other existing target needs a second press.
    pub file: Option<String>,
}

impl Sheet {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ..Default::default()
        }
    }

    /// The raw text of a cell — what the formula bar shows.
    pub fn input(&self, pos: Pos) -> &str {
        self.cells.get(&pos).map(|c| c.input.as_str()).unwrap_or("")
    }

    pub fn value(&self, pos: Pos) -> Value {
        self.values.get(pos).cloned().unwrap_or(Value::Empty)
    }

    pub fn format(&self, pos: Pos) -> CellFormat {
        self.cells
            .get(&pos)
            .map(|c| c.format.clone())
            .unwrap_or_default()
    }

    /// What the grid prints in this cell.
    pub fn display(&self, pos: Pos) -> String {
        let v = self.value(pos);
        if matches!(v, Value::Empty) {
            return String::new();
        }
        display_value(&v, self.format(pos).num)
    }

    /// How many cells hold a formula. CSV stores what cells show, so Save
    /// reports this many formulas written as their values.
    pub fn formula_count(&self) -> usize {
        self.cells.values().filter(|c| c.ast.is_some()).count()
    }

    /// Bounding box of every non-empty cell, or None when the sheet is blank.
    pub fn used_range(&self) -> Option<(Pos, Pos)> {
        if !self.bounds_dirty.replace(false) {
            return self.bounds.get();
        }
        self.bounds.set(None);
        let mut it = self
            .cells
            .iter()
            .filter(|(_, c)| !c.input.is_empty())
            .map(|(p, _)| *p);
        let first = it.next()?;
        let (mut r0, mut c0, mut r1, mut c1) = (first.0, first.1, first.0, first.1);
        for (r, c) in it {
            r0 = r0.min(r);
            c0 = c0.min(c);
            r1 = r1.max(r);
            c1 = c1.max(c);
        }
        self.bounds.set(Some(((r0, c0), (r1, c1))));
        self.bounds.get()
    }

    pub fn cells_iter(&self) -> impl Iterator<Item = (Pos, &Cell)> {
        self.cells.iter().map(|(pos, cell)| (*pos, cell))
    }

    pub fn hyperlink(&self, pos: Pos) -> Option<&CellHyperlink> {
        self.cells.get(&pos)?.hyperlink.as_ref()
    }

    pub fn set_hyperlink(&mut self, pos: Pos, link: Option<CellHyperlink>) {
        self.cells.entry(pos).or_default().hyperlink = link;
        self.write_format(pos, |_| {});
    }

    pub fn set_cell_raw(
        &mut self,
        pos: Pos,
        input: &str,
        format: CellFormat,
        hyperlink: Option<CellHyperlink>,
    ) {
        self.write(pos, input);
        self.cells.entry(pos).or_default().hyperlink = hyperlink;
        self.write_format(pos, |f| *f = format);
    }

    // Imported OOXML distinguishes explicit text, booleans and errors even when
    // their spelling could be parsed as a formula or a number in the editor.
    pub(crate) fn set_literal_raw(
        &mut self,
        pos: Pos,
        input: String,
        value: Value,
        format: CellFormat,
    ) {
        self.write(pos, "");
        self.update_bounds(pos, !input.is_empty());
        self.cells.insert(
            pos,
            Cell {
                input,
                literal: value,
                format,
                ..Default::default()
            },
        );
    }

    pub(crate) fn set_formula_cache(&mut self, pos: Pos, value: Value) {
        if let Some(cell) = self.cells.get_mut(&pos) {
            cell.literal = value;
        }
    }

    fn update_bounds(&mut self, pos: Pos, present: bool) {
        match (self.bounds.get(), present) {
            (Some((a, b)), true) => self.bounds.set(Some((
                (a.0.min(pos.0), a.1.min(pos.1)),
                (b.0.max(pos.0), b.1.max(pos.1)),
            ))),
            (None, true) => self.bounds.set(Some((pos, pos))),
            (Some((a, b)), false)
                if self.cells.get(&pos).is_some_and(|c| !c.input.is_empty())
                    && (a.0 == pos.0 || b.0 == pos.0 || a.1 == pos.1 || b.1 == pos.1) =>
            {
                self.bounds_dirty.set(true)
            }
            _ => {}
        }
    }

    // -- mutation ---------------------------------------------------------

    /// Set a cell's text and rewire its dependencies. Does **not** recalculate;
    /// callers batch a set of writes and then call [`Sheet::recalc`].
    fn write(&mut self, pos: Pos, input: &str) {
        self.update_bounds(pos, !input.is_empty());
        self.remove_precedents(pos);
        self.qualified.remove(&pos);
        if input.is_empty() {
            // Keep a cell that still carries formatting.
            match self.cells.get_mut(&pos) {
                Some(c) if !c.format.is_default() || c.hyperlink.is_some() => {
                    c.set_input("");
                }
                _ => {
                    self.cells.remove(&pos);
                }
            }
            self.values.set(pos, Value::Empty);
            return;
        }
        let cell = self.cells.entry(pos).or_default();
        cell.set_input(input);
        if let Some(ast) = cell.ast.clone() {
            let mut qualified = false;
            ast.each_sheet_ref(&mut |_| qualified = true);
            if qualified {
                self.qualified.insert(pos);
            }
            self.add_precedents(pos, &ast);
        }
    }

    fn remove_precedents(&mut self, pos: Pos) {
        if let Some(old) = self.precedents.remove(&pos) {
            for p in old {
                if let Some(set) = self.dependents.get_mut(&p) {
                    set.remove(&pos);
                    if set.is_empty() {
                        self.dependents.remove(&p);
                    }
                }
            }
        }
    }

    fn add_precedents(&mut self, pos: Pos, ast: &Expr) {
        let mut set = HashSet::new();
        let mut add = |r, c| {
            set.insert((r, c));
        };
        if self.qualified.contains(&pos) {
            ast.each_ref_on(Some(&self.name), DEP_CAP, &mut add);
        } else {
            ast.each_ref(DEP_CAP, &mut add);
        }
        for p in &set {
            self.dependents.entry(*p).or_default().insert(pos);
        }
        self.precedents.insert(pos, set);
    }

    fn write_format(&mut self, pos: Pos, f: impl FnOnce(&mut CellFormat)) {
        let cell = self.cells.entry(pos).or_default();
        f(&mut cell.format);
        if cell.input.is_empty()
            && cell.literal == Value::Empty
            && cell.format.is_default()
            && cell.hyperlink.is_none()
        {
            self.cells.remove(&pos);
        }
    }

    /// Recompute `seeds` and everything downstream of them, in dependency
    /// order. Cells that take part in a cycle (or read one) get `#CIRC!`.
    pub fn recalc(&mut self, seeds: &[Pos]) {
        self.recalc_with(seeds, |_| None, &HashSet::new());
    }

    fn recalc_with<'a>(
        &mut self,
        seeds: &[Pos],
        lookup: impl Fn(&str) -> Option<&'a Sheet>,
        circular: &HashSet<Pos>,
    ) {
        // 1. dirty set = seeds + transitive dependents
        let mut dirty: HashSet<Pos> = HashSet::new();
        let mut queue: VecDeque<Pos> = seeds.iter().copied().collect();
        while let Some(p) = queue.pop_front() {
            if !dirty.insert(p) {
                continue;
            }
            if let Some(deps) = self.dependents.get(&p) {
                for d in deps {
                    if !dirty.contains(d) {
                        queue.push_back(*d);
                    }
                }
            }
        }

        // 2. Kahn over the dirty subgraph: a cell is ready once every
        //    precedent that is itself dirty has been computed.
        let mut indegree: HashMap<Pos, usize> = HashMap::new();
        for p in &dirty {
            let n = self
                .precedents
                .get(p)
                .map(|s| s.iter().filter(|q| dirty.contains(q)).count())
                .unwrap_or(0);
            indegree.insert(*p, n);
        }
        let mut ready: VecDeque<Pos> = indegree
            .iter()
            .filter(|(_, n)| **n == 0)
            .map(|(p, _)| *p)
            .collect();
        let mut order: Vec<Pos> = Vec::with_capacity(dirty.len());
        while let Some(p) = ready.pop_front() {
            order.push(p);
            if let Some(deps) = self.dependents.get(&p) {
                for d in deps {
                    if let Some(n) = indegree.get_mut(d) {
                        *n -= 1;
                        if *n == 0 {
                            ready.push_back(*d);
                        }
                    }
                }
            }
        }

        // 3. evaluate in order
        for pos in &order {
            let v = if circular.contains(pos) {
                Value::Err(ErrKind::Circ)
            } else {
                self.eval_one(*pos, &lookup)
            };
            self.values.set(*pos, v);
        }

        // 4. anything left never became ready: it is in, or downstream of, a cycle
        for (pos, degree) in indegree {
            if degree != 0 {
                self.values.set(pos, Value::Err(ErrKind::Circ));
            }
        }
    }

    fn eval_one<'a>(&self, pos: Pos, lookup: &impl Fn(&str) -> Option<&'a Sheet>) -> Value {
        let Some(cell) = self.cells.get(&pos) else {
            return Value::Empty;
        };
        match &cell.ast {
            None => cell.literal.clone(),
            Some(ast) => {
                let mut src = WorkbookCellSource {
                    local: self,
                    lookup,
                };
                match formula::eval(ast, &mut src) {
                    Value::Err(ErrKind::Name | ErrKind::Parse) if cell.literal != Value::Empty => {
                        cell.literal.clone()
                    }
                    result => result,
                }
            }
        }
    }

    /// Recompute the whole sheet from scratch (after a load).
    pub fn recalc_all(&mut self) {
        let all: Vec<Pos> = self.cells.keys().copied().collect();
        self.values.clear();
        self.recalc(&all);
    }

    fn write_cell(&mut self, pos: Pos, cell: &Cell) {
        if cell.ast.is_some() {
            self.set_cell_raw(
                pos,
                &cell.input,
                cell.format.clone(),
                cell.hyperlink.clone(),
            );
            self.set_formula_cache(pos, cell.literal.clone());
        } else {
            self.set_literal_raw(
                pos,
                cell.input.clone(),
                cell.literal.clone(),
                cell.format.clone(),
            );
            self.set_hyperlink(pos, cell.hyperlink.clone());
        }
    }

    // -- snapshots for undo ------------------------------------------------

    fn snapshot(&self, positions: &[Pos]) -> Vec<(Pos, Option<Cell>)> {
        positions
            .iter()
            .map(|p| (*p, self.cells.get(p).cloned()))
            .collect()
    }

    fn restore(&mut self, snap: &[(Pos, Option<Cell>)]) {
        for (pos, cell) in snap {
            match cell {
                Some(c) => self.write_cell(*pos, c),
                None => {
                    self.write(*pos, "");
                    self.cells.remove(pos);
                }
            }
        }
    }

    // -- statistics --------------------------------------------------------

    /// SUM / COUNT / numeric-count over a set of cells, for the status bar.
    pub fn stats(&self, positions: impl Iterator<Item = Pos>) -> SelectionStats {
        let mut s = SelectionStats::default();
        for p in positions {
            let v = self.value(p);
            match v {
                Value::Empty => (),
                Value::Num(n) => {
                    s.count += 1;
                    s.numeric += 1;
                    s.sum += n;
                    s.min = Some(s.min.map_or(n, |m: f64| m.min(n)));
                    s.max = Some(s.max.map_or(n, |m: f64| m.max(n)));
                }
                _ => s.count += 1,
            }
        }
        s
    }
}

#[derive(Default, Debug, Clone, Copy, PartialEq)]
pub struct SelectionStats {
    /// Non-empty cells.
    pub count: usize,
    /// Cells holding a number.
    pub numeric: usize,
    pub sum: f64,
    pub min: Option<f64>,
    pub max: Option<f64>,
}

impl SelectionStats {
    pub fn average(&self) -> Option<f64> {
        (self.numeric > 0).then(|| self.sum / self.numeric as f64)
    }
}

// ---------------------------------------------------------------------------
// undo
// ---------------------------------------------------------------------------

struct WorkbookCellSource<'a, F> {
    local: &'a Sheet,
    lookup: &'a F,
}

impl<'a, 's: 'a, F: Fn(&str) -> Option<&'s Sheet>> formula::CellSource
    for WorkbookCellSource<'a, F>
{
    fn cell_value(&mut self, row: usize, col: usize) -> Value {
        self.local.value((row, col))
    }

    fn sheet_cell_value(&mut self, sheet: &str, row: usize, col: usize) -> Value {
        match self.cached_values(Some(sheet)) {
            Ok(Some(values)) => values.get((row, col)).cloned().unwrap_or_default(),
            _ => Value::Err(ErrKind::Ref),
        }
    }

    fn cached_values(&self, sheet: Option<&str>) -> Result<Option<&ValueCache>, ErrKind> {
        let sheet = match sheet {
            Some(name) if !formula::eq_ignore_case(name, &self.local.name) => {
                (self.lookup)(name).ok_or(ErrKind::Ref)?
            }
            _ => self.local,
        };
        Ok(Some(&sheet.values))
    }
}

struct UndoEntry {
    active_sheet: usize,
    slices: Vec<SheetUndoSlice>,
}

struct SheetUndoSlice {
    sheet: usize,
    before: Vec<(Pos, Option<Cell>)>,
    after: Vec<(Pos, Option<Cell>)>,
}

// ---------------------------------------------------------------------------
// workbook
// ---------------------------------------------------------------------------

pub struct Workbook {
    pub sheets: Vec<Sheet>,
    pub active: usize,
    undo: Vec<UndoEntry>,
    redo: Vec<UndoEntry>,
}

impl Default for Workbook {
    fn default() -> Self {
        Self {
            sheets: vec![Sheet::new("Sheet1")],
            active: 0,
            undo: Vec::new(),
            redo: Vec::new(),
        }
    }
}

impl Workbook {
    pub fn sheet_index(&self, name: &str) -> Option<usize> {
        self.sheets
            .iter()
            .position(|s| formula::eq_ignore_case(&s.name, name))
    }
    pub fn select_sheet_by_name(&mut self, name: &str) -> bool {
        if let Some(index) = self.sheet_index(name) {
            self.active = index;
            true
        } else {
            false
        }
    }

    pub fn sheet_by_name(&self, name: &str) -> Option<&Sheet> {
        self.sheets.get(self.sheet_index(name)?)
    }
    pub fn sheet_by_name_mut(&mut self, name: &str) -> Option<&mut Sheet> {
        let i = self.sheet_index(name)?;
        self.sheets.get_mut(i)
    }
    pub fn ensure_hidden_sheet(&mut self, name: &str) -> usize {
        let index = self.sheet_index(name).unwrap_or_else(|| {
            self.sheets.push(Sheet::new(name));
            self.recalc_all();
            self.sheets.len() - 1
        });
        self.sheets[index].hidden = true;
        index
    }
    pub fn recalc_all(&mut self) {
        let mut seeds = Vec::with_capacity(self.sheets.len());
        for sheet in &mut self.sheets {
            // Names and sheets can also be supplied directly by importers.
            // Rebind references that gained or lost a current-sheet qualifier.
            for pos in sheet.qualified.iter().copied().collect::<Vec<_>>() {
                let ast = sheet.cells[&pos].ast.clone().unwrap();
                sheet.remove_precedents(pos);
                sheet.add_precedents(pos, &ast);
            }
            sheet.values.clear();
            seeds.push(sheet.cells.keys().copied().collect());
        }
        self.recalc_workbook(seeds);
    }

    fn recalc_workbook(&mut self, mut seeds: Vec<Vec<Pos>>) {
        let count = self.sheets.len();
        let mut names = HashMap::with_capacity(count);
        for (i, sheet) in self.sheets.iter().enumerate() {
            names.entry(sheet.name.to_lowercase()).or_insert(i);
        }
        let mut downstream = vec![HashSet::new(); count];
        let mut upstream = vec![HashSet::new(); count];
        for (i, sheet) in self.sheets.iter().enumerate() {
            for pos in &sheet.qualified {
                sheet.cells[pos]
                    .ast
                    .as_ref()
                    .unwrap()
                    .each_sheet_ref(&mut |name| {
                        if let Some(&j) = names.get(&name.to_lowercase()) {
                            if i != j {
                                downstream[j].insert(i);
                                upstream[i].insert(j);
                            }
                        }
                    });
            }
        }

        // Finish a DFS from the edited sheets. Walking its reverse finish
        // order on the transposed graph gives the reachable strongly connected
        // components in dependency order, including diamonds and cycles.
        let mut reached = vec![false; count];
        let mut finish = Vec::new();
        let mut stack: Vec<_> = (0..count)
            .filter(|&i| !seeds[i].is_empty())
            .map(|i| (i, false))
            .collect();
        while let Some((i, leaving)) = stack.pop() {
            if leaving {
                finish.push(i);
            } else if !reached[i] {
                reached[i] = true;
                stack.push((i, true));
                stack.extend(downstream[i].iter().map(|&j| (j, false)));
            }
        }

        let mut component = vec![None; count];
        for root in finish.into_iter().rev() {
            if component[root].is_some() {
                continue;
            }
            component[root] = Some(root);
            let mut members = vec![root];
            let mut cursor = 0;
            while cursor < members.len() {
                let i = members[cursor];
                cursor += 1;
                for &j in &upstream[i] {
                    if reached[j] && component[j].is_none() {
                        component[j] = Some(root);
                        members.push(j);
                    }
                }
            }
            for &i in &members {
                let mut circular = HashSet::new();
                if upstream[i].iter().any(|&j| reached[j]) {
                    for &pos in &self.sheets[i].qualified {
                        seeds[i].push(pos);
                        if members.len() > 1 {
                            self.sheets[i].cells[&pos]
                                .ast
                                .as_ref()
                                .unwrap()
                                .each_sheet_ref(&mut |name| {
                                    if names
                                        .get(&name.to_lowercase())
                                        .is_some_and(|&j| j != i && component[j] == Some(root))
                                    {
                                        circular.insert(pos);
                                    }
                                });
                        }
                    }
                }
                self.recalc_sheet_with_workbook(i, &seeds[i], &names, &circular);
            }
        }
    }

    fn recalc_sheet_with_workbook(
        &mut self,
        i: usize,
        seeds: &[Pos],
        names: &HashMap<String, usize>,
        circular: &HashSet<Pos>,
    ) {
        let (left, rest) = self.sheets.split_at_mut(i);
        let (sheet, right) = rest.split_first_mut().unwrap();
        sheet.recalc_with(
            seeds,
            |name| {
                let &j = names.get(&name.to_lowercase())?;
                if j < i {
                    left.get(j)
                } else {
                    right.get(j.checked_sub(i + 1)?)
                }
            },
            circular,
        );
    }

    pub fn set_cell_with_link(
        &mut self,
        pos: Pos,
        input: &str,
        format: Option<CellFormat>,
        hyperlink: Option<CellHyperlink>,
    ) {
        self.transact(&[pos], |s, p| {
            s.set_cell_raw(
                p,
                input,
                format.clone().unwrap_or_else(|| s.format(p)),
                hyperlink.clone(),
            );
        });
    }

    /// A workbook holding the worked example, so a fresh window shows a real
    /// sheet rather than an empty void.
    pub fn with_demo() -> Self {
        Self {
            sheets: vec![demo_sheet()],
            ..Default::default()
        }
    }

    pub fn sheet(&self) -> &Sheet {
        &self.sheets[self.active]
    }

    pub fn sheet_mut(&mut self) -> &mut Sheet {
        let i = self.active;
        &mut self.sheets[i]
    }

    pub fn add_sheet(&mut self) -> usize {
        let mut n = self.sheets.len() + 1;
        while self.sheet_index(&format!("Sheet{n}")).is_some() {
            n += 1;
        }
        self.sheets.push(Sheet::new(format!("Sheet{n}")));
        self.active = self.sheets.len() - 1;
        self.recalc_all();
        self.active
    }

    pub fn rename_sheet(&mut self, index: usize, name: &str) {
        let name = name.trim();
        if name.is_empty() {
            return;
        }
        if let Some(s) = self.sheets.get_mut(index) {
            s.name = name.to_string();
            self.recalc_all();
        }
    }

    pub fn remove_sheet(&mut self, index: usize) {
        if self.sheets.len() <= 1 || index >= self.sheets.len() {
            return;
        }
        self.sheets.remove(index);
        self.active = self.active.min(self.sheets.len() - 1);
        // Undo history refers to sheet indices, which just shifted.
        self.undo.clear();
        self.redo.clear();
        self.recalc_all();
    }

    pub fn open_loaded_sheet(&mut self, sheet: Sheet) {
        self.sheets.push(sheet);
        self.active = self.sheets.len() - 1;
        self.undo.clear();
        self.redo.clear();
        self.recalc_all();
    }

    /// The one funnel every cell mutation goes through: snapshot, apply,
    /// recalculate, record undo.
    fn transact(&mut self, positions: &[Pos], mut f: impl FnMut(&mut Sheet, Pos)) {
        let active = self.active;
        self.transact_multi(&[(active, positions.to_vec())], |sheets| {
            for &pos in positions {
                f(&mut sheets[active], pos);
            }
        });
    }

    /// Apply cell edits across sheets as one undo step. Declare every edited
    /// position in `targets`; the closure uses the sheets' raw cell setters.
    pub fn transact_multi(
        &mut self,
        targets: &[(usize, Vec<Pos>)],
        apply: impl FnOnce(&mut [Sheet]),
    ) {
        let mut positions = vec![Vec::new(); self.sheets.len()];
        for (i, cells) in targets {
            positions[*i].extend_from_slice(cells);
        }
        let mut slices = Vec::new();
        for (i, cells) in positions.iter_mut().enumerate() {
            if !cells.is_empty() {
                cells.sort_unstable();
                cells.dedup();
                slices.push(SheetUndoSlice {
                    sheet: i,
                    before: self.sheets[i].snapshot(cells),
                    after: Vec::new(),
                });
            }
        }
        if slices.is_empty() {
            return;
        }
        apply(&mut self.sheets);
        for slice in &mut slices {
            slice.after = self.sheets[slice.sheet].snapshot(&positions[slice.sheet]);
        }
        self.recalc_workbook(positions);
        slices.retain(|slice| {
            slice
                .before
                .iter()
                .zip(&slice.after)
                .any(|(b, a)| !cells_equal(&b.1, &a.1))
        });
        if slices.is_empty() {
            return;
        }
        self.undo.push(UndoEntry {
            active_sheet: self.active,
            slices,
        });
        self.redo.clear();
        if self.undo.len() > 500 {
            self.undo.remove(0);
        }
    }

    pub fn set_input(&mut self, pos: Pos, input: &str) {
        let input = input.to_string();
        self.transact(&[pos], move |s, p| s.write(p, &input));
    }

    pub fn clear_cells(&mut self, positions: &[Pos]) {
        self.transact(positions, |s, p| {
            s.write(p, "");
            s.set_hyperlink(p, None);
        });
    }

    pub fn set_format(&mut self, positions: &[Pos], f: impl Fn(&mut CellFormat) + Copy) {
        self.transact(positions, move |s, p| s.write_format(p, f));
    }

    /// Write a rectangular block of raw text with its top-left at `origin`.
    pub fn paste_block(&mut self, origin: Pos, rows: &[Vec<String>]) {
        let mut positions = Vec::new();
        let mut texts = HashMap::new();
        for (dr, row) in rows.iter().enumerate() {
            for (dc, text) in row.iter().enumerate() {
                let p = (origin.0 + dr, origin.1 + dc);
                positions.push(p);
                texts.insert(p, text.clone());
            }
        }
        self.transact(&positions, move |s, p| {
            s.write(p, texts.get(&p).map(|t| t.as_str()).unwrap_or(""))
        });
    }

    /// Fill `dest` from the block `src`, translating relative references —
    /// the fill-handle rule. `src` and `dest` are inclusive rectangles.
    pub fn fill(&mut self, src: (Pos, Pos), dest: (Pos, Pos)) {
        let (s0, s1) = src;
        let (d0, d1) = dest;
        let src_rows = s1.0 - s0.0 + 1;
        let src_cols = s1.1 - s0.1 + 1;

        // Read the source block once, before anything is written.
        let mut template = Vec::new();
        for r in s0.0..=s1.0 {
            for c in s0.1..=s1.1 {
                template.push(self.sheet().cells.get(&(r, c)).cloned().unwrap_or_default());
            }
        }

        let mut positions = Vec::new();
        let mut plan = HashMap::new();
        for r in d0.0..=d1.0 {
            for c in d0.1..=d1.1 {
                // Cells inside the source block keep what they have.
                if r >= s0.0 && r <= s1.0 && c >= s0.1 && c <= s1.1 {
                    continue;
                }
                // Tile the source block over the destination. Signed maths so
                // that dragging the handle up or left works as well as down
                // or right.
                let sr = (r as isize - s0.0 as isize).rem_euclid(src_rows as isize) as usize;
                let sc = (c as isize - s0.1 as isize).rem_euclid(src_cols as isize) as usize;
                let mut cell = template[sr * src_cols + sc].clone();
                let drow = r as isize - (s0.0 + sr) as isize;
                let dcol = c as isize - (s0.1 + sc) as isize;
                if cell.ast.is_some() {
                    cell.input = translate_input(&cell.input, drow, dcol);
                    cell.literal = Value::Empty;
                }
                positions.push((r, c));
                plan.insert((r, c), cell);
            }
        }
        self.transact(&positions, move |s, p| {
            if let Some(cell) = plan.get(&p) {
                s.write_cell(p, cell);
            }
        });
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    fn restore_entry(&mut self, entry: &UndoEntry, redo: bool) {
        let mut seeds = vec![Vec::new(); self.sheets.len()];
        for slice in &entry.slices {
            let snap = if redo { &slice.after } else { &slice.before };
            self.sheets[slice.sheet].restore(snap);
            seeds[slice.sheet].extend(snap.iter().map(|(pos, _)| pos));
        }
        self.active = entry.active_sheet;
        self.recalc_workbook(seeds);
    }

    pub fn undo(&mut self) -> bool {
        let Some(entry) = self.undo.pop() else {
            return false;
        };
        self.restore_entry(&entry, false);
        self.redo.push(entry);
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(entry) = self.redo.pop() else {
            return false;
        };
        self.restore_entry(&entry, true);
        self.undo.push(entry);
        true
    }
}

fn cells_equal(a: &Option<Cell>, b: &Option<Cell>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => {
            x.input == y.input
                && x.format == y.format
                && x.hyperlink == y.hyperlink
                && x.literal == y.literal
                && x.ast.is_some() == y.ast.is_some()
        }
        _ => false,
    }
}

/// Shift the relative references in a cell's raw text. Non-formula text is
/// returned unchanged.
pub fn translate_input(input: &str, drow: isize, dcol: isize) -> String {
    let Some(src) = input.strip_prefix('=') else {
        return input.to_string();
    };
    match formula::parse(src) {
        Ok(e) => format!("={}", e.translate(drow, dcol).to_formula()),
        Err(_) => input.to_string(),
    }
}

// ---------------------------------------------------------------------------
// CSV
// ---------------------------------------------------------------------------

/// Export the used range. Cells export as what they *show*, which is what
/// every other program means by CSV.
pub fn to_csv(sheet: &Sheet) -> String {
    let Some(((r0, c0), (r1, c1))) = sheet.used_range() else {
        return String::new();
    };
    let mut out = String::new();
    for r in r0..=r1 {
        for c in c0..=c1 {
            if c > c0 {
                out.push(',');
            }
            let text = sheet.display((r, c));
            if text.contains([',', '"', '\n', '\r']) {
                out.push('"');
                out.push_str(&text.replace('"', "\"\""));
                out.push('"');
            } else {
                out.push_str(&text);
            }
        }
        out.push('\n');
    }
    out
}

/// Parse CSV into rows of fields (RFC 4180 quoting).
pub fn parse_csv(text: &str) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut chars = text.chars().peekable();
    let mut any = false;
    while let Some(c) = chars.next() {
        any = true;
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    field.push('"');
                    chars.next();
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(c);
            }
            continue;
        }
        match c {
            '"' if field.is_empty() => in_quotes = true,
            ',' => row.push(std::mem::take(&mut field)),
            '\r' => (),
            '\n' => {
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
            }
            _ => field.push(c),
        }
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        rows.push(row);
    }
    if !any {
        return Vec::new();
    }
    rows
}

/// Build a sheet from CSV text. Fields starting with `=` become live formulas.
pub fn sheet_from_csv(name: &str, text: &str) -> Sheet {
    let mut sheet = Sheet::new(name);
    for (r, row) in parse_csv(text).iter().enumerate() {
        for (c, field) in row.iter().enumerate() {
            if !field.is_empty() {
                sheet.write((r, c), field);
            }
        }
    }
    sheet.recalc_all();
    sheet
}

/// Tab-separated text for the clipboard.
pub fn to_tsv(sheet: &Sheet, from: Pos, to: Pos) -> String {
    let mut out = String::new();
    for r in from.0..=to.0 {
        for c in from.1..=to.1 {
            if c > from.1 {
                out.push('\t');
            }
            out.push_str(&sheet.display((r, c)));
        }
        out.push('\n');
    }
    out
}

/// Split clipboard text into a block. Tabs separate columns; a single cell
/// with no tabs or newlines stays one cell.
pub fn parse_tsv(text: &str) -> Vec<Vec<String>> {
    text.replace("\r\n", "\n")
        .trim_end_matches('\n')
        .split('\n')
        .map(|line| line.split('\t').map(|s| s.to_string()).collect())
        .collect()
}

/// A small worked example so a fresh window is not an empty void.
pub fn demo_sheet() -> Sheet {
    let mut s = Sheet::new("Budget");
    let mut set = |cell: &str, v: &str| {
        let r = formula::parse_a1(cell).unwrap();
        s.write((r.row, r.col), v);
    };
    set("A1", "Quarterly Budget");
    set("A3", "Month");
    set("B3", "Revenue");
    set("C3", "Costs");
    set("D3", "Profit");
    set("E3", "Margin");
    let months = ["Jan", "Feb", "Mar", "Apr", "May", "Jun"];
    let revenue = [120500, 132800, 128400, 145200, 158900, 171300];
    let costs = [88400, 91200, 91850, 91400, 94800, 98100];
    for i in 0..6 {
        let row = 4 + i;
        set(&format!("A{row}"), months[i]);
        set(&format!("B{row}"), &revenue[i].to_string());
        set(&format!("C{row}"), &costs[i].to_string());
        set(&format!("D{row}"), &format!("=B{row}-C{row}"));
        set(&format!("E{row}"), &format!("=D{row}/B{row}"));
    }
    set("A10", "TOTAL");
    set("B10", "=SUM(B4:B9)");
    set("C10", "=SUM(C4:C9)");
    set("D10", "=B10-C10");
    set("E10", "=D10/B10");
    set("A12", "Best month");
    set("B12", "=MAX(D4:D9)");
    set("A13", "Average profit");
    set("B13", "=ROUND(AVERAGE(D4:D9))");
    set("A14", "Months above 40k");
    set("B14", "=IF(B12>40000,\"yes\",\"no\")");

    for cell in [
        "A1", "A3", "B3", "C3", "D3", "E3", "A10", "B10", "C10", "D10", "E10",
    ] {
        let r = formula::parse_a1(cell).unwrap();
        s.write_format((r.row, r.col), |f| f.bold = true);
    }
    for cell in ["B4", "B5", "B6", "B7", "B8", "B9", "B10"] {
        let r = formula::parse_a1(cell).unwrap();
        s.write_format((r.row, r.col), |f| f.num = NumFormat::Thousands);
    }
    for cell in ["C4", "C5", "C6", "C7", "C8", "C9", "C10"] {
        let r = formula::parse_a1(cell).unwrap();
        s.write_format((r.row, r.col), |f| f.num = NumFormat::Thousands);
    }
    for cell in ["D4", "D5", "D6", "D7", "D8", "D9", "D10", "B12", "B13"] {
        let r = formula::parse_a1(cell).unwrap();
        s.write_format((r.row, r.col), |f| f.num = NumFormat::Thousands);
    }
    for cell in ["E4", "E5", "E6", "E7", "E8", "E9", "E10"] {
        let r = formula::parse_a1(cell).unwrap();
        s.write_format((r.row, r.col), |f| f.num = NumFormat::Percent);
    }
    for cell in ["A3", "B3", "C3", "D3", "E3"] {
        let r = formula::parse_a1(cell).unwrap();
        s.write_format((r.row, r.col), |f| f.align = HAlign::Center);
    }
    s.col_widths.insert(0, 130.0);
    s.recalc_all();
    s
}

/// `A1` for a position — re-exported for the UI's name box.
pub fn pos_name(pos: Pos) -> String {
    formula::ref_name(pos.0, pos.1)
}

/// Parse a name-box entry like `b7` into a position.
pub fn name_pos(text: &str) -> Option<Pos> {
    formula::parse_a1(text.trim()).map(|r: CellRef| (r.row, r.col))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(name: &str) -> Pos {
        let r = formula::parse_a1(name).unwrap();
        (r.row, r.col)
    }

    fn wb_with(cells: &[(&str, &str)]) -> Workbook {
        let mut wb = Workbook::default();
        for (name, text) in cells {
            wb.set_input(at(name), text);
        }
        wb
    }

    fn shown(wb: &Workbook, name: &str) -> String {
        wb.sheet().display(at(name))
    }

    // -- recalculation -----------------------------------------------------

    #[test]
    fn workbook_cross_sheet_recalc_and_multi_sheet_atomic_undo() {
        let mut wb = Workbook::default();
        wb.rename_sheet(0, "Quarterly VAT Summary");
        let bank = wb.add_sheet();
        wb.rename_sheet(bank, "Bank Transactions");
        let expenses = wb.add_sheet();
        wb.rename_sheet(expenses, "Money Out (Expenses)");
        let link = |id: &str| {
            Some(CellHyperlink {
                target: id.to_owned(),
                tooltip: Some(id.to_owned()),
            })
        };
        let p = at("A1");
        wb.set_cell_with_link(p, "2", None, link("old expense"));
        assert!(wb.select_sheet_by_name("bank transactions"));
        wb.set_cell_with_link(p, "1", None, link("old bank"));
        wb.set_input(at("B1"), "VAT");
        assert!(wb.select_sheet_by_name("Quarterly VAT Summary"));
        wb.set_input(p, r#"=SUMIFS('Bank Transactions'!A1:A2,'Bank Transactions'!B1:B2,"VAT")+'Money Out (Expenses)'!A1"#);
        wb.set_input(at("B1"), "=A1*2");
        let summary = |wb: &Workbook| wb.sheets[0].value(at("B1"));
        assert_eq!(summary(&wb), Value::Num(6.0));

        wb.transact_multi(
            &[(expenses, vec![p]), (bank, vec![p]), (bank, vec![p])],
            |sheets| {
                sheets[bank].set_cell_raw(p, "7", Default::default(), link("new bank"));
                sheets[expenses].set_cell_raw(p, "5", Default::default(), link("new expense"));
            },
        );
        assert_eq!(summary(&wb), Value::Num(24.0));
        assert!(wb.select_sheet_by_name("Money Out (Expenses)"));
        assert!(wb.undo());
        assert_eq!(wb.active, 0);
        for (i, input, target) in [(bank, "1", "old bank"), (expenses, "2", "old expense")] {
            assert_eq!(wb.sheets[i].input(p), input);
            assert_eq!(wb.sheets[i].hyperlink(p), link(target).as_ref());
        }
        assert_eq!(summary(&wb), Value::Num(6.0));
        assert!(wb.redo());
        assert_eq!(wb.active, 0);
        for (i, input, target) in [(bank, "7", "new bank"), (expenses, "5", "new expense")] {
            assert_eq!(wb.sheets[i].input(p), input);
            assert_eq!(wb.sheets[i].hyperlink(p), link(target).as_ref());
        }
        assert_eq!(summary(&wb), Value::Num(24.0));

        // A link-only edit is independently undoable.
        wb.transact_multi(&[(bank, vec![p])], |sheets| {
            sheets[bank].set_hyperlink(p, None)
        });
        assert!(wb.undo());
        assert_eq!(wb.sheets[bank].hyperlink(p), link("new bank").as_ref());
        assert!(!wb.select_sheet_by_name("missing"));
    }

    #[test]
    fn workbook_orders_diamonds_and_recovers_from_sheet_cycles() {
        let mut wb = Workbook::default();
        for name in ["Left", "Right", "Source"] {
            let i = wb.add_sheet();
            wb.rename_sheet(i, name);
        }
        let p = at("A1");
        wb.sheets[0].write(p, "=Left!A1+Right!A1");
        wb.sheets[0].write(at("B1"), "=IFERROR(Left!A1,42)");
        wb.sheets[1].write(p, "=Source!A1");
        wb.sheets[1].write(at("B1"), "=Left!A1*2");
        wb.sheets[2].write(p, "=Source!A1*3");
        wb.sheets[3].write(p, "5");
        wb.recalc_all();
        assert_eq!(wb.sheets[0].value(p), Value::Num(20.0));
        assert_eq!(wb.sheets[1].value(at("B1")), Value::Num(10.0));
        wb.set_input(p, "=Left!A1");
        assert_eq!(wb.sheets[1].value(p), Value::Err(ErrKind::Circ));
        assert_eq!(wb.sheets[3].value(p), Value::Err(ErrKind::Circ));
        assert_eq!(wb.sheets[0].value(p), Value::Err(ErrKind::Circ));
        assert_eq!(wb.sheets[0].value(at("B1")), Value::Num(42.0));
        wb.set_input(p, "6");
        assert_eq!(wb.sheets[0].value(p), Value::Num(24.0));
        assert_eq!(wb.sheets[1].value(at("B1")), Value::Num(12.0));
    }

    #[test]
    fn conditional_ranges_follow_sparse_edits_across_rows_and_columns() {
        let mut wb = Workbook::default();
        let data = wb.add_sheet();
        wb.rename_sheet(data, "Data");
        // Populate both sides of the column-block boundary out of order.
        for (addr, input) in [
            ("B66", "VAT"),
            ("D66", "12"),
            ("A64", "VAT"),
            ("C64", "7"),
            ("A65", "Private"),
            ("C65", "100"),
            ("A66", "VAT"),
            ("C66", "3"),
        ] {
            wb.sheets[data].write(at(addr), input);
        }
        wb.sheets[0].write(at("A1"), r#"=SUMIFS(Data!D70:C60,Data!B70:A60,"v?t")"#);
        wb.sheets[0].write(at("A2"), r#"=COUNTIFS(Missing!A1:A2,"*")"#);
        wb.recalc_all();
        assert_eq!(wb.sheets[0].value(at("A1")), Value::Num(22.0));
        assert_eq!(wb.sheets[0].value(at("A2")), Value::Err(ErrKind::Ref));
        wb.clear_cells(&[at("B66"), at("A65"), at("A64")]);
        assert_eq!(wb.sheets[0].value(at("A1")), Value::Num(3.0));
        assert!(wb.undo());
        assert_eq!(wb.sheets[0].value(at("A1")), Value::Num(22.0));
    }

    #[test]
    fn editing_an_input_updates_dependents() {
        let mut wb = wb_with(&[("A1", "1"), ("A2", "2"), ("A3", "3"), ("B1", "=SUM(A1:A3)")]);
        assert_eq!(shown(&wb, "B1"), "6");
        wb.set_input(at("A2"), "10");
        assert_eq!(shown(&wb, "B1"), "14", "the sum must follow its range");
        wb.set_input(at("A2"), "");
        assert_eq!(shown(&wb, "B1"), "4", "clearing a cell recalculates too");
    }

    #[test]
    fn chains_recalculate_in_order() {
        let mut wb = wb_with(&[
            ("A1", "1"),
            ("B1", "=A1*2"),
            ("C1", "=B1*2"),
            ("D1", "=C1*2"),
        ]);
        assert_eq!(shown(&wb, "D1"), "8");
        wb.set_input(at("A1"), "3");
        assert_eq!(shown(&wb, "B1"), "6");
        assert_eq!(shown(&wb, "C1"), "12");
        assert_eq!(shown(&wb, "D1"), "24");
    }

    #[test]
    fn diamond_dependency_computes_once_and_correctly() {
        let mut wb = wb_with(&[
            ("A1", "2"),
            ("B1", "=A1+1"),
            ("C1", "=A1*3"),
            ("D1", "=B1+C1"),
        ]);
        assert_eq!(shown(&wb, "D1"), "9");
        wb.set_input(at("A1"), "5");
        assert_eq!(shown(&wb, "D1"), "21");
    }

    #[test]
    fn a_formula_becoming_a_literal_drops_its_edges() {
        let mut wb = wb_with(&[("A1", "1"), ("B1", "=A1+1")]);
        assert_eq!(shown(&wb, "B1"), "2");
        wb.set_input(at("B1"), "99");
        wb.set_input(at("A1"), "50");
        assert_eq!(shown(&wb, "B1"), "99", "B1 no longer follows A1");
    }

    #[test]
    fn cycles_report_circ_and_recover() {
        let mut wb = wb_with(&[("A1", "=B1"), ("B1", "=A1")]);
        assert_eq!(shown(&wb, "A1"), "#CIRC!");
        assert_eq!(shown(&wb, "B1"), "#CIRC!");
        // breaking the cycle heals both cells
        wb.set_input(at("B1"), "7");
        assert_eq!(shown(&wb, "A1"), "7");
        assert_eq!(shown(&wb, "B1"), "7");
    }

    #[test]
    fn self_reference_is_a_cycle() {
        let wb = wb_with(&[("A1", "=A1+1")]);
        assert_eq!(shown(&wb, "A1"), "#CIRC!");
    }

    #[test]
    fn a_cell_downstream_of_a_cycle_is_also_circ() {
        let wb = wb_with(&[("A1", "=B1"), ("B1", "=A1"), ("C1", "=A1+1")]);
        assert_eq!(shown(&wb, "C1"), "#CIRC!");
    }

    #[test]
    fn long_cycle_is_detected() {
        let wb = wb_with(&[("A1", "=A2"), ("A2", "=A3"), ("A3", "=A1")]);
        assert_eq!(shown(&wb, "A1"), "#CIRC!");
        assert_eq!(shown(&wb, "A3"), "#CIRC!");
    }

    // -- literals and display ---------------------------------------------

    #[test]
    fn typed_text_is_coerced() {
        let wb = wb_with(&[
            ("A1", "42"),
            ("A2", "-3.5"),
            ("A3", "hello"),
            ("A4", "TRUE"),
            ("A5", "50%"),
            ("A6", "1e3"),
        ]);
        assert_eq!(wb.sheet().value(at("A1")), Value::Num(42.0));
        assert_eq!(wb.sheet().value(at("A2")), Value::Num(-3.5));
        assert_eq!(wb.sheet().value(at("A3")), Value::Text("hello".into()));
        assert_eq!(wb.sheet().value(at("A4")), Value::Bool(true));
        assert_eq!(wb.sheet().value(at("A5")), Value::Num(0.5));
        assert_eq!(wb.sheet().value(at("A6")), Value::Num(1000.0));
    }

    #[test]
    fn the_formula_bar_shows_raw_text() {
        let wb = wb_with(&[("A1", "2"), ("B1", "=A1*3")]);
        assert_eq!(wb.sheet().input(at("B1")), "=A1*3");
        assert_eq!(shown(&wb, "B1"), "6", "but the grid shows the value");
    }

    #[test]
    fn broken_formulas_stay_editable() {
        let wb = wb_with(&[("A1", "=1+")]);
        assert_eq!(shown(&wb, "A1"), "#ERROR!");
        assert_eq!(wb.sheet().input(at("A1")), "=1+");
    }

    #[test]
    fn number_formats() {
        let mut wb = wb_with(&[("A1", "1234.5"), ("A2", "0.256"), ("A3", "text")]);
        assert_eq!(shown(&wb, "A1"), "1234.5");
        wb.set_format(&[at("A1")], |f| f.num = NumFormat::Fixed2);
        assert_eq!(shown(&wb, "A1"), "1234.50");
        wb.set_format(&[at("A1")], |f| f.num = NumFormat::Thousands);
        assert_eq!(shown(&wb, "A1"), "1,234.50");
        wb.set_format(&[at("A2")], |f| f.num = NumFormat::Percent);
        assert_eq!(shown(&wb, "A2"), "25.6%");
        // a format never mangles text
        wb.set_format(&[at("A3")], |f| f.num = NumFormat::Fixed2);
        assert_eq!(shown(&wb, "A3"), "text");
    }

    #[test]
    fn thousands_grouping_edges() {
        assert_eq!(group_thousands("1"), "1");
        assert_eq!(group_thousands("100"), "100");
        assert_eq!(group_thousands("1000"), "1,000");
        assert_eq!(group_thousands("1234567"), "1,234,567");
        assert_eq!(group_thousands("-1234567"), "-1,234,567");
    }

    #[test]
    fn formats_survive_clearing_content() {
        let mut wb = wb_with(&[("A1", "5")]);
        wb.set_format(&[at("A1")], |f| f.bold = true);
        wb.clear_cells(&[at("A1")]);
        assert_eq!(shown(&wb, "A1"), "");
        assert!(wb.sheet().format(at("A1")).bold, "formatting is not content");
    }

    // -- undo / redo -------------------------------------------------------

    #[test]
    fn undo_and_redo_a_cell_edit() {
        let mut wb = wb_with(&[("A1", "1")]);
        wb.set_input(at("A1"), "2");
        assert_eq!(shown(&wb, "A1"), "2");
        assert!(wb.undo());
        assert_eq!(shown(&wb, "A1"), "1");
        assert!(wb.redo());
        assert_eq!(shown(&wb, "A1"), "2");
    }

    #[test]
    fn undo_recalculates_dependents() {
        let mut wb = wb_with(&[("A1", "1"), ("B1", "=A1*10")]);
        wb.set_input(at("A1"), "5");
        assert_eq!(shown(&wb, "B1"), "50");
        wb.undo();
        assert_eq!(shown(&wb, "B1"), "10", "undo must recalculate, not just restore");
    }

    #[test]
    fn undo_restores_a_deleted_cell() {
        let mut wb = wb_with(&[("A1", "hello")]);
        wb.clear_cells(&[at("A1")]);
        assert_eq!(shown(&wb, "A1"), "");
        wb.undo();
        assert_eq!(shown(&wb, "A1"), "hello");
    }

    #[test]
    fn undo_stack_unwinds_in_order() {
        let mut wb = Workbook::default();
        for v in ["1", "2", "3"] {
            wb.set_input(at("A1"), v);
        }
        assert_eq!(shown(&wb, "A1"), "3");
        wb.undo();
        assert_eq!(shown(&wb, "A1"), "2");
        wb.undo();
        assert_eq!(shown(&wb, "A1"), "1");
        wb.undo();
        assert_eq!(shown(&wb, "A1"), "", "the first write is undoable too");
        assert!(!wb.undo(), "nothing left to undo");
    }

    #[test]
    fn a_new_edit_clears_the_redo_stack() {
        let mut wb = wb_with(&[("A1", "1")]);
        wb.set_input(at("A1"), "2");
        wb.undo();
        assert!(wb.can_redo());
        wb.set_input(at("A1"), "9");
        assert!(!wb.can_redo());
    }

    #[test]
    fn opening_a_loaded_sheet_activates_it_and_clears_history() {
        let mut wb = Workbook::default();
        wb.set_input(at("A1"), "1");
        wb.set_input(at("A1"), "2");
        assert!(wb.undo());
        assert!(wb.can_undo());
        assert!(wb.can_redo());

        wb.open_loaded_sheet(Sheet::new("Loaded"));

        assert_eq!(wb.active, 1);
        assert_eq!(wb.sheet().name, "Loaded");
        assert!(!wb.can_undo());
        assert!(!wb.can_redo());
    }

    #[test]
    fn a_no_op_edit_is_not_recorded() {
        let mut wb = wb_with(&[("A1", "1")]);
        assert!(wb.can_undo());
        while wb.undo() {}
        wb.set_input(at("A1"), "");
        assert!(!wb.can_undo(), "writing empty over empty changes nothing");
    }

    #[test]
    fn undo_covers_formatting() {
        let mut wb = wb_with(&[("A1", "1")]);
        wb.set_format(&[at("A1")], |f| f.bold = true);
        assert!(wb.sheet().format(at("A1")).bold);
        wb.undo();
        assert!(!wb.sheet().format(at("A1")).bold);
    }

    // -- fill --------------------------------------------------------------

    #[test]
    fn fill_down_translates_relative_refs() {
        let mut wb = wb_with(&[
            ("A1", "1"),
            ("A2", "2"),
            ("A3", "3"),
            ("B1", "=A1*10"),
        ]);
        wb.fill((at("B1"), at("B1")), (at("B1"), at("B3")));
        assert_eq!(wb.sheet().input(at("B2")), "=A2*10");
        assert_eq!(wb.sheet().input(at("B3")), "=A3*10");
        assert_eq!(shown(&wb, "B2"), "20");
        assert_eq!(shown(&wb, "B3"), "30");
    }

    #[test]
    fn fill_right_translates_columns() {
        let mut wb = wb_with(&[("A1", "2"), ("B1", "3"), ("A2", "=A1*2")]);
        wb.fill((at("A2"), at("A2")), (at("A2"), at("B2")));
        assert_eq!(wb.sheet().input(at("B2")), "=B1*2");
        assert_eq!(shown(&wb, "B2"), "6");
    }

    #[test]
    fn fill_keeps_absolute_refs_pinned() {
        let mut wb = wb_with(&[("A1", "10"), ("C1", "=$A$1*2")]);
        wb.fill((at("C1"), at("C1")), (at("C1"), at("C3")));
        assert_eq!(wb.sheet().input(at("C3")), "=$A$1*2");
        assert_eq!(shown(&wb, "C3"), "20");
    }

    #[test]
    fn fill_copies_literals_and_formats() {
        let mut wb = wb_with(&[("A1", "hi")]);
        wb.set_format(&[at("A1")], |f| f.bold = true);
        wb.fill((at("A1"), at("A1")), (at("A1"), at("A3")));
        assert_eq!(shown(&wb, "A3"), "hi");
        assert!(wb.sheet().format(at("A3")).bold);
    }

    #[test]
    fn fill_repeats_a_multi_cell_source() {
        let mut wb = wb_with(&[("A1", "x"), ("A2", "y")]);
        wb.fill((at("A1"), at("A2")), (at("A1"), at("A6")));
        assert_eq!(shown(&wb, "A3"), "x");
        assert_eq!(shown(&wb, "A4"), "y");
        assert_eq!(shown(&wb, "A5"), "x");
    }

    #[test]
    fn fill_off_the_sheet_yields_ref_errors() {
        let mut wb = wb_with(&[("B2", "=A2")]);
        // filling left past column A must produce #REF!
        wb.fill((at("B2"), at("B2")), (at("A2"), at("B2")));
        assert_eq!(shown(&wb, "A2"), "#REF!");
    }

    #[test]
    fn fill_is_undoable_in_one_step() {
        let mut wb = wb_with(&[("A1", "1"), ("B1", "=A1*10")]);
        wb.fill((at("B1"), at("B1")), (at("B1"), at("B5")));
        assert_eq!(shown(&wb, "B5"), "0");
        wb.undo();
        assert_eq!(wb.sheet().input(at("B5")), "", "one fill, one undo");
    }

    // -- paste -------------------------------------------------------------

    #[test]
    fn paste_block_writes_a_rectangle() {
        let mut wb = Workbook::default();
        let rows = parse_tsv("1\t2\n3\t4\n");
        wb.paste_block(at("B2"), &rows);
        assert_eq!(shown(&wb, "B2"), "1");
        assert_eq!(shown(&wb, "C2"), "2");
        assert_eq!(shown(&wb, "B3"), "3");
        assert_eq!(shown(&wb, "C3"), "4");
    }

    #[test]
    fn paste_is_one_undo_step() {
        let mut wb = Workbook::default();
        wb.paste_block(at("A1"), &parse_tsv("1\t2\n3\t4"));
        wb.undo();
        assert_eq!(shown(&wb, "A1"), "");
        assert_eq!(shown(&wb, "B2"), "");
    }

    #[test]
    fn pasted_formulas_are_live() {
        let mut wb = wb_with(&[("A1", "5")]);
        wb.paste_block(at("B1"), &parse_tsv("=A1*2"));
        assert_eq!(shown(&wb, "B1"), "10");
    }

    #[test]
    fn tsv_round_trip() {
        let wb = wb_with(&[("A1", "1"), ("B1", "2"), ("A2", "3"), ("B2", "4")]);
        let tsv = to_tsv(wb.sheet(), at("A1"), at("B2"));
        assert_eq!(tsv, "1\t2\n3\t4\n");
        assert_eq!(parse_tsv(&tsv), vec![vec!["1", "2"], vec!["3", "4"]]);
    }

    // -- CSV ---------------------------------------------------------------

    #[test]
    fn csv_export_writes_values_not_formulas() {
        let wb = wb_with(&[("A1", "1"), ("B1", "2"), ("C1", "=A1+B1")]);
        assert_eq!(to_csv(wb.sheet()), "1,2,3\n");
    }

    #[test]
    fn csv_quotes_when_it_has_to() {
        let wb = wb_with(&[("A1", "a,b"), ("B1", "say \"hi\""), ("C1", "plain")]);
        assert_eq!(to_csv(wb.sheet()), "\"a,b\",\"say \"\"hi\"\"\",plain\n");
    }

    #[test]
    fn csv_import_round_trips() {
        let text = "name,qty\napple,3\npear,4\n";
        let sheet = sheet_from_csv("S", text);
        assert_eq!(sheet.display(at("A1")), "name");
        assert_eq!(sheet.display(at("B3")), "4");
        assert_eq!(to_csv(&sheet), text);
    }

    #[test]
    fn csv_import_keeps_formulas_live() {
        let sheet = sheet_from_csv("S", "1,2,=A1+B1\n");
        assert_eq!(sheet.display(at("C1")), "3");
    }

    #[test]
    fn csv_parsing_handles_quotes_and_blanks() {
        assert_eq!(
            parse_csv("a,\"b,c\",\n"),
            vec![vec!["a".to_string(), "b,c".to_string(), String::new()]]
        );
        assert_eq!(parse_csv(""), Vec::<Vec<String>>::new());
        assert_eq!(
            parse_csv("x\r\ny\r\n"),
            vec![vec!["x".to_string()], vec!["y".to_string()]]
        );
    }

    #[test]
    fn used_range_is_the_bounding_box() {
        let wb = wb_with(&[("B2", "x"), ("D5", "y")]);
        assert_eq!(wb.sheet().used_range(), Some(((1, 1), (4, 3))));
        assert_eq!(Sheet::new("empty").used_range(), None);
    }

    // -- statistics --------------------------------------------------------

    #[test]
    fn selection_stats_for_the_status_bar() {
        let wb = wb_with(&[("A1", "1"), ("A2", "2"), ("A3", "text"), ("A4", "3")]);
        let s = wb
            .sheet()
            .stats([at("A1"), at("A2"), at("A3"), at("A4"), at("A5")].into_iter());
        assert_eq!(s.sum, 6.0);
        assert_eq!(s.numeric, 3);
        assert_eq!(s.count, 4, "text counts as filled, blanks do not");
        assert_eq!(s.average(), Some(2.0));
        assert_eq!(s.min, Some(1.0));
        assert_eq!(s.max, Some(3.0));
    }

    // -- sheets ------------------------------------------------------------

    #[test]
    fn sheets_are_independent() {
        let mut wb = Workbook::default();
        wb.set_input(at("A1"), "first");
        wb.add_sheet();
        assert_eq!(wb.sheets.len(), 2);
        assert_eq!(shown(&wb, "A1"), "", "the new sheet starts blank");
        wb.set_input(at("A1"), "second");
        wb.active = 0;
        assert_eq!(shown(&wb, "A1"), "first");
    }

    #[test]
    fn sheets_can_be_renamed_and_removed() {
        let mut wb = Workbook::default();
        wb.add_sheet();
        wb.rename_sheet(1, "Data");
        assert_eq!(wb.sheets[1].name, "Data");
        wb.rename_sheet(1, "   ");
        assert_eq!(wb.sheets[1].name, "Data", "a blank name is refused");
        wb.remove_sheet(1);
        assert_eq!(wb.sheets.len(), 1);
        wb.remove_sheet(0);
        assert_eq!(wb.sheets.len(), 1, "the last sheet cannot be removed");
    }

    #[test]
    fn name_box_round_trip() {
        assert_eq!(pos_name((3, 1)), "B4");
        assert_eq!(name_pos("b4"), Some((3, 1)));
        assert_eq!(name_pos(" C10 "), Some((9, 2)));
        assert_eq!(name_pos("nonsense"), None);
    }

}
