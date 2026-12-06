//! The spreadsheet surface: the grid, the formula bar, the toolbar, the sheet
//! tabs and the status bar, plus every gesture that ties them together.
//!
//! The stock `DataGrid` widget already owns cell drawing, scrolling, selection,
//! arrow/Tab/Enter navigation, resizing and clipboard *copy*. What lives here
//! is everything above that: which text a cell shows, the in-cell editor, the
//! fill handle, paste, undo/redo, formatting and the chrome.

use crate::docs;
use crate::formula::{Value, FUNCTIONS};
use crate::sheet::{self, HAlign, NumFormat, Pos, Workbook};
use crate::theme;
use makepad_widgets::makepad_platform::storage::{StorageHandle, StorageRequestId, StorageResponse, StorageResult};
use makepad_widgets::*;

const ROWS: usize = 1000;
const COLS: usize = 64;
/// Fixed sheet-tab slots in the splash; sheets beyond this are not shown.
const MAX_TABS: usize = 8;
/// A bulk operation (select-all, then bold) is capped so the UI cannot stall.
const MAX_BULK: usize = 20_000;
/// Must match `default_col_width` in the splash below.
const DEFAULT_COL_WIDTH: f64 = 96.0;

script_mod! {
    use mod.prelude.widgets.*
    use mod.widgets.*

    // SolidView, not View: a plain View's draw_bg is a bare DrawQuad with no
    // colour, so `show_bg` alone paints nothing.
    let Sep = SolidView{
        width: 1 height: 16
        margin: Inset{left: 3 right: 3}
        draw_bg +: {color: mod.theme.color_bevel_outset_2}
    }

    // Compact toolbar controls inherit the active Splash style.
    let TBtn = Button{
        height: 24 width: Fit
        margin: 0
        padding: Inset{left: 7 right: 7 top: 3 bottom: 3}
        align: Align{x: 0.5 y: 0.5}
        draw_text +: {
            color: mod.theme.color_text
            color_hover: mod.theme.color_text_hover
            text_style: theme.font_regular{font_size: 8.5}
        }
    }

    let SheetTabBtn = TBtn{
        height: 20
        padding: Inset{left: 10 right: 10 top: 2 bottom: 2}
    }

    let FieldInput = TextInput{
        height: 22
        margin: 0
        padding: Inset{left: 6 right: 5 top: 3 bottom: 2}
        draw_text +: {
            text_style: TextStyle{
                font_family: FontFamily{
                    latin := FontMember{
                        res: crate_resource("self:../../widgets/resources/jetbrains_mono_variable.ttf")
                        asc: 0.0 desc: 0.0 weight: 400.0
                    }
                }
                font_size: 9.0
                line_spacing: 1.2
            }
            color: mod.theme.color_text_hover
            color_hover: mod.theme.color_text_hover
            color_focus: mod.theme.color_text_hover
            color_down: mod.theme.color_text_hover
            color_empty: mod.theme.color_text_disabled
        }
    }

    mod.widgets.MpSheetsBase = #(MpSheets::register_widget(vm))
    mod.widgets.MpSheets = set_type_default() do mod.widgets.MpSheetsBase{
        width: Fill height: Fill
        flow: Down

        toolbar := ScrollXView{
            width: Fill height: Fit
            min_height: 44
            show_bg: true
            flow: Right spacing: 3
            padding: Inset{left: 6 right: 6 top: 4 bottom: 4}
            align: Align{y: 0.5}
            draw_bg +: {color: mod.theme.color_bg_container}

            new_btn := TBtn{text: "New"}
            disk_controls := View{
                width: Fit height: Fit
                flow: Right spacing: 3
                open_btn := TBtn{text: "Open"}
                save_btn := TBtn{text: "Save"}
                path_input := FieldInput{
                    width: 190
                    empty_text: "name.xlsx or .csv"
                }
            }
            demo_pick := View{
                width: Fit height: Fit
                visible: false
                demo_picker := DropDown{
                    width: 180 height: 24
                    labels: ["Open demo..."]
                }
            }
            sep1 := Sep{}
            undo_btn := TBtn{text: "Undo"}
            redo_btn := TBtn{text: "Redo"}
            sep2 := Sep{}
            bold_btn := TBtn{
                text: "B"
                draw_text +: {text_style: theme.font_bold{font_size: 9.5}}
            }
            italic_btn := TBtn{
                text: "I"
                draw_text +: {text_style: theme.font_italic{font_size: 9.5}}
            }
            sep3 := Sep{}
            align_l := TBtn{text: "L"}
            align_c := TBtn{text: "C"}
            align_r := TBtn{text: "R"}
            sep4 := Sep{}
            fmt_gen := TBtn{text: "Gen"}
            fmt_dec := TBtn{text: "0.00"}
            fmt_thou := TBtn{text: "1,000"}
            fmt_pct := TBtn{text: "%"}
            sep5 := Sep{}
            // DropDown and TextInput have no `visible` of their own, so
            // the phone hides them through a wrapper.
            fx_wrap := View{
                width: Fit height: Fit
                fx_menu := DropDown{
                    width: 108 height: 24
                    labels: ["fx"]
                            draw_text +: {
                        text_style: theme.font_regular{font_size: 8.5}
                        color: mod.theme.color_text
                    }
                }
            }
            // The phone's overflow: opens `more_panel` in place of the grid.
            more_btn := TBtn{visible: false text: "More"}
        }

        formula_bar := SolidView{
            width: Fill height: Fit
            min_height: 44
            flow: Right spacing: 6
            padding: Inset{left: 6 right: 6 top: 3 bottom: 3}
            align: Align{y: 0.5}
            draw_bg +: {color: mod.theme.color_bg_app}

            name_box := FieldInput{width: 76 empty_text: ""}
            fx_label := Label{
                text: "fx"
                align: Align{x: 0.5 y: 0.5}
                draw_text +: {
                    color: mod.theme.color_text_disabled
                    text_style: theme.font_italic{font_size: 9.5}
                }
            }
            formula_input := FieldInput{
                width: Fill
                empty_text: "Enter a value, or = to start a formula"
            }
        }

        // The grid, and the phone's command sheet over it: a scrolling
        // list of 48 pt rows (commands, then the functions) that stays
        // reachable in the 332 pt landscape where a popup menu would not.
        body := View{
            width: Fill height: Fill
            flow: Overlay
            grid_wrap := View{
                width: Fill height: Fill
                grid := DataGrid{
                    width: Fill height: Fill
                    rows: 1000
                    cols: 64
                    default_col_width: 96.0
                    default_row_height: 22.0
                    col_header_height: 22.0
                    row_header_width: 48.0
                    cell_pad_x: 6.0
                    zebra_stripes: false

                    color_bg: mod.theme.color_bg_app
                    color_cell: mod.theme.color_bg_app
                    color_cell_alt: mod.theme.color_bg_app
                    color_text: mod.theme.color_text
                    color_header: mod.theme.color_fg_app
                    color_header_active: mod.theme.color_bevel_outset_2
                    color_header_text: mod.theme.color_text_hover
                    color_selection: mod.sheets.sel_fill
                    color_selection_border: mod.theme.color_focus
                    color_drag_marker: mod.theme.color_focus
                    color_resize_guide: mod.sheets.accent_ghost

                    draw_cell +: {
                        border_color: uniform(mod.theme.color_bevel_outset_2)
                        border_size: uniform(1.0)
                    }
                    draw_text +: {
                        text_style: TextStyle{
                            font_family: FontFamily{
                                latin := FontMember{
                                    res: crate_resource("self:../../widgets/resources/jetbrains_mono_variable.ttf")
                                    asc: 0.0 desc: 0.0 weight: 400.0
                                }
                            }
                            font_size: 9.0
                            line_spacing: 1.2
                        }
                        color: mod.theme.color_text
                    }
                    draw_text_bold +: {
                        text_style: TextStyle{
                            font_family: FontFamily{
                                latin := FontMember{
                                    res: crate_resource("self:../../widgets/resources/jetbrains_mono_variable.ttf")
                                    asc: 0.0 desc: 0.0 weight: 700.0
                                }
                            }
                            font_size: 9.0
                            line_spacing: 1.2
                        }
                        color: mod.theme.color_text_hover
                    }

                    Editor := TextInput{
                        width: Fill height: Fill
                        margin: 0
                        padding: Inset{left: 5 right: 4 top: 3 bottom: 2}
                                draw_text +: {
                            text_style: TextStyle{
                                font_family: FontFamily{
                                    latin := FontMember{
                                        res: crate_resource("self:../../widgets/resources/jetbrains_mono_variable.ttf")
                                        asc: 0.0 desc: 0.0 weight: 400.0
                                    }
                                }
                                font_size: 9.0
                                line_spacing: 1.2
                            }
                            color: mod.theme.color_text_hover
                            color_hover: mod.theme.color_text_hover
                            color_focus: mod.theme.color_text_hover
                            color_down: mod.theme.color_text_hover
                        }
                    }

                    // Italic cells cannot go through the grid's two-font fast path,
                    // so they are drawn as hosted labels instead.
                    ItalicCell := Label{
                        width: Fill height: Fill
                        padding: Inset{left: 6 right: 6 top: 4 bottom: 2}
                        draw_text +: {
                            text_style: theme.font_italic{font_size: 9.0}
                            color: mod.theme.color_text
                        }
                    }
                    BoldItalicCell := Label{
                        width: Fill height: Fill
                        padding: Inset{left: 6 right: 6 top: 4 bottom: 2}
                        draw_text +: {
                            text_style: theme.font_bold_italic{font_size: 9.0}
                            color: mod.theme.color_text_hover
                        }
                    }
                }
            }
            more_panel := SolidView{
                visible: false
                width: Fill height: Fill
                draw_bg +: {color: mod.theme.color_bg_app}
                more_list := PortalList{
                    width: Fill height: Fill
                    Row := ButtonFlat{
                        width: Fill height: 48 margin: 0
                        padding: Inset{left: 16 right: 16}
                        align: Align{x: 0.0 y: 0.5}
                        draw_bg +: {color: #0000 color_hover: mod.theme.color_fg_app color_down: mod.theme.color_fg_app border_size: 0.0 border_radius: 0.0}
                        draw_text +: {
                            color: mod.theme.color_text color_hover: mod.theme.color_text_hover color_down: mod.theme.color_text_hover
                            text_style: theme.font_regular{font_size: 10.5}
                        }
                    }
                    Header := Label{
                        width: Fill height: 40 padding: Inset{left: 8 top: 8}
                        draw_text +: {color: mod.theme.color_text_disabled text_style: theme.font_bold{font_size: 9}}
                    }
                }
            }
        }

        tabbar := SolidView{
            width: Fill height: 26
            flow: Right spacing: 3
            padding: Inset{left: 6 right: 6 top: 3 bottom: 3}
            align: Align{y: 0.5}
            draw_bg +: {color: mod.theme.color_bg_container}

            // The tabs scroll sideways; "+" and Rename's field sit outside
            // the strip, so any number of long names keeps them on screen.
            tab_strip := ScrollXView{
                width: Fill height: Fill
                flow: Right spacing: 3
                align: Align{y: 0.5}
                tab0 := SheetTabBtn{text: "Sheet1"}
                tab1 := SheetTabBtn{text: "" visible: false}
                tab2 := SheetTabBtn{text: "" visible: false}
                tab3 := SheetTabBtn{text: "" visible: false}
                tab4 := SheetTabBtn{text: "" visible: false}
                tab5 := SheetTabBtn{text: "" visible: false}
                tab6 := SheetTabBtn{text: "" visible: false}
                tab7 := SheetTabBtn{text: "" visible: false}
            }
            add_tab := SheetTabBtn{text: "+"}
            tab_sep := Sep{}
            rename_wrap := View{
                width: Fit height: Fit
                rename_input := FieldInput{width: 118 height: 20 empty_text: "rename sheet"}
            }
            del_tab := SheetTabBtn{text: "Delete"}
        }

        statusbar := SolidView{
            width: Fill height: 22
            flow: Right spacing: 12
            padding: Inset{left: 8 right: 8}
            align: Align{y: 0.5}
            draw_bg +: {color: mod.theme.color_fg_app}

            status_msg := Label{
                width: Fill
                draw_text +: {
                    color: mod.theme.color_text_disabled
                    text_style: theme.font_regular{font_size: 8.5}
                }
            }
            status_stats := Label{
                width: Fit
                draw_text +: {
                    color: mod.theme.color_text
                    text_style: TextStyle{
                        font_family: FontFamily{
                            latin := FontMember{
                                res: crate_resource("self:../../widgets/resources/jetbrains_mono_variable.ttf")
                                asc: 0.0 desc: 0.0 weight: 400.0
                            }
                        }
                        font_size: 8.5
                        line_spacing: 1.2
                    }
                }
            }
        }
    }
}

/// One visible cell's absolute rectangle, recorded while drawing so that the
/// fill handle can be hit-tested against the same geometry the user sees.
#[derive(Clone, Copy)]
pub struct CellRect {
    row: usize,
    display_col: usize,
    rect: Rect,
}

/// An in-progress fill-handle drag.
#[derive(Clone, Copy)]
pub struct FillDrag {
    s0: Pos,
    s1: Pos,
    cur: Pos,
}

fn initial_workbook() -> Workbook {
    docs::docs().initial()
}

#[derive(Clone, Debug, Default)]
pub enum MpSheetsAction {
    #[default]
    None,
    CellClicked {
        sheet: String,
        pos: Pos,
        hyperlink: Option<String>,
    },
    WorkbookModified,
}

#[derive(Script, ScriptHook, Widget)]
pub struct MpSheets {
    #[deref]
    view: View,
    #[live]
    draw_fill: DrawColor,

    #[rust(initial_workbook())]
    wb: Workbook,
    #[rust]
    meta: crate::xlsx::WorkbookMeta,
    #[rust]
    embedded: bool,
    #[rust]
    read_only: bool,
    #[rust]
    editing: Option<Pos>,
    /// Some(text): the in-cell editor needs seeding and focus on the next draw.
    #[rust]
    edit_seed: Option<String>,
    #[rust]
    fill: Option<FillDrag>,
    #[rust]
    cell_rects: Vec<CellRect>,
    #[rust]
    handle_rect: Option<Rect>,
    #[rust]
    status: String,
    #[rust]
    chrome_synced: bool,
    #[rust]
    widths_applied: bool,
    /// The instance's storage jail, when a host gave it one (the module
    /// contract): Open and Save read and write CSV there — the browser's
    /// store on the web, files under the makepad home natively — and the
    /// answers come back on `Event::Storage`.
    #[rust]
    storage: Option<StorageHandle>,
    /// An Open in flight: the request and the key it was for.
    #[rust]
    storage_load: Option<(StorageRequestId, String)>,
    /// A Save in flight: the request, the key, and the tab it saved.
    #[rust]
    storage_save: Option<(StorageRequestId, String, usize)>,
    /// A Save's existence check in the jail, before anything is written.
    #[rust]
    storage_stat: Option<(StorageRequestId, String)>,
    /// A Save that needs a second press (it would replace a file that is
    /// not this sheet's own, or write an empty sheet): the path it was for.
    /// Any model change disarms it.
    #[rust]
    save_armed: Option<String>,
    /// The chrome layout last applied (desktop or a phone orientation) and
    /// the width it was sized for.
    #[rust]
    chrome_mode: Option<(ChromeMode, i64)>,
    /// The phone's "Rename sheet": the rename field shows until it returns.
    #[rust]
    renaming: bool,
    /// The phone's command sheet is showing in place of the grid.
    #[rust]
    more_open: bool,
}

/// Desktop keeps the dense 24 pt chrome. The phone (narrower than 700 pt,
/// or shorter than 420 pt in landscape) gets 48 pt targets in 56 pt rows,
/// with the file and format commands behind "More" in portrait.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChromeMode {
    Desktop,
    PhonePortrait,
    PhoneLandscape,
}

impl ChromeMode {
    fn for_size(size: Vec2d) -> Self {
        if size.x < 700.0 {
            Self::PhonePortrait
        } else if size.y < 420.0 {
            Self::PhoneLandscape
        } else {
            Self::Desktop
        }
    }
    fn phone(self) -> bool {
        self != Self::Desktop
    }
}

/// The phone's command sheet, in order; the functions follow under a header.
const MORE_COMMANDS: [&str; 15] = [
    "New", "Open", "Save", "Redo", "Bold", "Italic", "Align left", "Align center", "Align right",
    "General", "Two decimals", "Thousands", "Percent", "Rename sheet", "Delete sheet",
];

/// One row of the command sheet.
#[derive(Clone, Copy)]
enum MoreRow {
    Command(&'static str),
    Header,
    Function(usize),
}

fn more_rows(embedded: bool) -> Vec<MoreRow> {
    let mut rows: Vec<MoreRow> = MORE_COMMANDS
        .iter()
        .copied()
        .filter(|c| !embedded || !matches!(*c, "New" | "Open" | "Save"))
        .map(|c| MoreRow::Command(c))
        .collect();
    rows.push(MoreRow::Header);
    rows.extend((0..FUNCTIONS.len()).map(MoreRow::Function));
    rows
}

impl MpSheets {
    pub fn workbook(&self) -> &Workbook {
        &self.wb
    }
    pub fn workbook_mut(&mut self) -> &mut Workbook {
        &mut self.wb
    }

    pub fn set_embedded_mode(&mut self, cx: &mut Cx, embedded: bool) {
        self.embedded = embedded;
        let phone = self.chrome_mode.is_some_and(|(m, _)| m.phone());
        self.view
            .widget(cx, ids!(new_btn))
            .set_visible(cx, !embedded && !phone);
        self.view
            .widget(cx, ids!(disk_controls))
            .set_visible(cx, !embedded && self.can_save());
        self.view
            .widget(cx, ids!(demo_pick))
            .set_visible(cx, !embedded && !docs::docs().demos().is_empty());
        if embedded && self.wb.sheet().hidden {
            self.wb.active = self.wb.sheets.iter().position(|s| !s.hidden).unwrap_or(0);
            self.reset_loaded_sheet_view(cx);
        }
        self.after_model_change(cx);
    }

    pub fn set_read_only(&mut self, cx: &mut Cx, read_only: bool) {
        self.read_only = read_only;
        self.fill = None;
        self.storage_stat = None;
        self.storage_load = None;
        for id in [ids!(formula_input), ids!(rename_input)] {
            self.view.text_input(cx, id).set_is_read_only(cx, read_only);
        }
        for id in [
            ids!(undo_btn),
            ids!(redo_btn),
            ids!(add_tab),
            ids!(del_tab),
            ids!(bold_btn),
            ids!(italic_btn),
            ids!(align_l),
            ids!(align_c),
            ids!(align_r),
            ids!(fmt_gen),
            ids!(fmt_dec),
            ids!(fmt_thou),
            ids!(fmt_pct),
            ids!(fx_menu),
        ] {
            self.view.widget(cx, id).set_disabled(cx, read_only);
        }
        let mut grid = self.view.widget(cx, ids!(grid));
        let resizable = !read_only;
        script_apply_eval!(cx, grid, { allow_col_resize: #(resizable) allow_row_resize: #(resizable) });
        self.after_model_change(cx);
    }

    pub fn set_workbook(&mut self, cx: &mut Cx, mut wb: Workbook) {
        if wb.sheets.is_empty() {
            wb = Workbook::default();
        }
        wb.active = wb.sheets.iter().position(|s| !s.hidden).unwrap_or(0);
        self.wb = wb;
        self.meta = Default::default();
        self.fill = None;
        self.storage_load = None;
        self.storage_save = None;
        self.storage_stat = None;
        self.status.clear();
        self.reset_loaded_sheet_view(cx);
        self.after_model_change(cx);
    }

    pub fn notify_workbook_changed(&mut self, cx: &mut Cx) {
        self.widths_applied = false;
        self.save_armed = None;
        self.sync_chrome(cx);
        self.view.redraw(cx);
    }

    fn grid_rows(&self) -> usize {
        self.wb.sheet().used_range().map_or(ROWS, |(_, (r, _))| {
            r.saturating_add(100).clamp(ROWS, 100_000)
        })
    }

    fn visible_sheet_indices(&self) -> Vec<usize> {
        self.wb
            .sheets
            .iter()
            .enumerate()
            .filter(|(_, s)| !self.embedded || !s.hidden)
            .map(|(i, _)| i)
            .collect()
    }

    pub fn select_sheet_by_name(&mut self, cx: &mut Cx, name: &str) -> bool {
        let Some(index) = self.wb.sheet_index(name) else {
            return false;
        };
        if self.embedded && self.wb.sheets[index].hidden {
            return false;
        }
        self.select_sheet(cx, index);
        true
    }

    fn select_sheet(&mut self, cx: &mut Cx, index: usize) {
        if index != self.wb.active {
            self.grid(cx).rows_moved(cx);
        }
        self.wb.active = index;
        self.widths_applied = false;
        self.status = format!("Sheet {}", self.wb.sheet().name);
        self.after_model_change(cx);
    }

    fn modified(&mut self, cx: &mut Cx) {
        self.save_armed = None;
        cx.widget_action(self.widget_uid(), MpSheetsAction::WorkbookModified);
    }

    fn grid(&self, cx: &Cx) -> DataGridRef {
        self.view.data_grid(cx, ids!(grid))
    }

    fn grid_area(&self, cx: &mut Cx) -> Area {
        self.view.widget(cx, ids!(grid)).area()
    }

    fn active(&self, cx: &Cx) -> Pos {
        self.grid(cx).active_cell().unwrap_or((0, 0))
    }

    // -- editing -----------------------------------------------------------

    fn start_edit(&mut self, cx: &mut Cx, pos: Pos, replace: Option<String>) {
        if self.read_only {
            return;
        }
        if self.editing.is_some() {
            self.commit_live_editor(cx);
        }
        self.editing = Some(pos);
        self.edit_seed = Some(match replace {
            Some(text) => text,
            None => self.wb.sheet().input(pos).to_string(),
        });
        let grid = self.grid(cx);
        grid.set_selection(cx, Some(GridSelection::single(pos.0, pos.1)));
        grid.scroll_cell_into_view(cx, pos.0, pos.1);
        grid.redraw(cx);
    }

    /// Commit whatever the live editor holds right now (a click elsewhere).
    fn commit_live_editor(&mut self, cx: &mut Cx) {
        if let Some(pos) = self.editing {
            if let Some((_, widget)) = self.grid(cx).get_item(pos.0, pos.1) {
                let text = widget.as_text_input().text();
                if self.wb.sheet().input(pos) != text {
                    self.wb.set_input(pos, &text);
                    self.modified(cx);
                }
            }
        }
        self.editing = None;
        self.edit_seed = None;
        self.sync_chrome(cx);
        self.grid(cx).redraw(cx);
    }

    fn commit_edit(&mut self, cx: &mut Cx, pos: Pos, text: &str, step: (isize, isize)) {
        if self.read_only {
            return;
        }
        if self.wb.sheet().input(pos) != text {
            self.wb.set_input(pos, text);
            self.modified(cx);
        }
        self.editing = None;
        self.edit_seed = None;
        if step != (0, 0) {
            let row = (pos.0 as isize + step.0).clamp(0, self.grid_rows() as isize - 1) as usize;
            let col = (pos.1 as isize + step.1).clamp(0, COLS as isize - 1) as usize;
            let grid = self.grid(cx);
            grid.set_selection(cx, Some(GridSelection::single(row, col)));
            grid.scroll_cell_into_view(cx, row, col);
        }
        self.status = format!("{} = {}", sheet::pos_name(pos), self.wb.sheet().display(pos));
        self.sync_chrome(cx);
        self.grid(cx).redraw(cx);
    }

    fn cancel_edit(&mut self, cx: &mut Cx) {
        self.editing = None;
        self.edit_seed = None;
        self.grid(cx).redraw(cx);
    }

    // -- selection ---------------------------------------------------------

    /// Every cell in the current selection, clamped so a select-all cannot
    /// turn a formatting click into a million writes.
    fn selection_cells(&self, cx: &Cx) -> Vec<Pos> {
        let Some(sel) = self.grid(cx).selection() else {
            return Vec::new();
        };
        let (mut r0, mut r1) = sel.row_range();
        let (mut c0, mut c1) = sel.col_range();
        match sel.kind {
            GridSelectKind::All => {
                r0 = 0;
                c0 = 0;
                r1 = self.grid_rows() - 1;
                c1 = COLS - 1;
            }
            GridSelectKind::Rows => {
                c0 = 0;
                c1 = COLS - 1;
            }
            GridSelectKind::Cols => {
                r0 = 0;
                r1 = self.grid_rows() - 1;
            }
            GridSelectKind::Cells => (),
        }
        // For whole-row/column/sheet selections, only the used range can
        // meaningfully be touched.
        if !matches!(sel.kind, GridSelectKind::Cells) {
            if let Some(((ur0, uc0), (ur1, uc1))) = self.wb.sheet().used_range() {
                r0 = r0.max(ur0.min(r1));
                c0 = c0.max(uc0.min(c1));
                r1 = r1.min(ur1.max(r0));
                c1 = c1.min(uc1.max(c0));
            } else {
                return Vec::new();
            }
        }
        let mut out = Vec::new();
        'outer: for r in r0..=r1 {
            for c in c0..=c1 {
                out.push((r, c));
                if out.len() >= MAX_BULK {
                    break 'outer;
                }
            }
        }
        out
    }

    /// What the assistant is told about the sheet on screen (`sheets.summary`):
    /// its name, its used range, the header row and the selection.
    pub fn ai_summary(&self, cx: &Cx) -> String {
        let sheet = self.wb.sheet();
        let mut out = format!(
            "Sheet \"{}\" ({} of {})",
            sheet.name,
            self.wb.active + 1,
            self.wb.sheets.len()
        );
        match sheet.used_range() {
            Some(((r0, c0), (r1, c1))) => {
                out.push_str(&format!(
                    ", used {}:{} ({} rows × {} columns).",
                    sheet::pos_name((r0, c0)),
                    sheet::pos_name((r1, c1)),
                    r1 - r0 + 1,
                    c1 - c0 + 1
                ));
                let header: Vec<String> = (c0..=c1).take(26).map(|c| sheet.display((r0, c))).collect();
                out.push_str(&format!(" Header row: {}.", header.join(" | ")));
            }
            None => out.push_str(", empty."),
        }
        let ((sr0, sc0), (sr1, sc1)) = self.selection_rect(cx);
        out.push_str(&format!(
            " Selection: {}:{}.",
            sheet::pos_name((sr0, sc0)),
            sheet::pos_name((sr1, sc1))
        ));
        out
    }

    /// Run one assistant tool against this live workbook. Writes use the
    /// workbook's normal transaction funnel, then the same post-model refresh
    /// as paste, undo and direct edits so chrome, copy state and the grid all
    /// observe the recalculated values.
    pub fn ai_answer(
        &mut self,
        cx: &mut Cx,
        call: &makepad_ai_services::wire::ServiceCall,
    ) -> makepad_ai_services::wire::ToolResult {
        let summary = self.ai_summary(cx);
        let writes = matches!(call.tool.as_str(), "write_cell" | "set_range");
        if writes && self.read_only {
            return makepad_ai_services::wire::ToolResult::failed(
                &call.call_id,
                "Workbook is read-only",
            );
        }
        let result = crate::ai::answer(call, || summary, &mut self.wb);
        if writes && result.outcome.is_ok() {
            self.status = result.note.clone();
            self.after_model_change(cx);
        }
        result
    }

    fn selection_rect(&self, cx: &Cx) -> (Pos, Pos) {
        match self.grid(cx).selection() {
            Some(sel) => {
                let (r0, r1) = sel.row_range();
                let (c0, c1) = sel.col_range();
                ((r0, c0), (r1, c1))
            }
            None => ((0, 0), (0, 0)),
        }
    }

    // -- chrome ------------------------------------------------------------

    fn apply_chrome_mode(&mut self, cx: &mut Cx, mode: ChromeMode, width: f64) {
        let phone = mode.phone();
        let portrait = mode == ChromeMode::PhonePortrait;
        let (target_h, font, side) = if phone { (48.0, 10.5, 16.0) } else { (24.0, 8.5, 6.0) };
        let mut toolbar = self.view.widget(cx, ids!(toolbar));
        if phone {
            script_apply_eval!(cx, toolbar, {height: 56 padding.left: #(side) padding.right: #(side) padding.top: 4 padding.bottom: 4 spacing: 4});
        } else {
            script_apply_eval!(cx, toolbar, {height: mod.prelude.widgets_internal.Fit padding.left: 6 padding.right: 6 padding.top: 4 padding.bottom: 4 spacing: 3});
        }
        for id in [
            ids!(new_btn), ids!(open_btn), ids!(save_btn), ids!(undo_btn), ids!(redo_btn),
            ids!(bold_btn), ids!(italic_btn), ids!(align_l), ids!(align_c), ids!(align_r),
            ids!(fmt_gen), ids!(fmt_dec), ids!(fmt_thou), ids!(fmt_pct), ids!(more_btn),
        ] {
            let mut w = self.view.widget(cx, id);
            let pad = if phone { 12.0 } else { 7.0 };
            script_apply_eval!(cx, w, {height: #(target_h) padding.left: #(pad) padding.right: #(pad) padding.top: 3 padding.bottom: 3});
            let size = if id == ids!(bold_btn) || id == ids!(italic_btn) { font + 1.0 } else { font };
            script_apply_eval!(cx, w, {draw_text +: {text_style +: {font_size: #(size)}}});
        }
        // Portrait keeps the document name, Undo and More; landscape keeps
        // the wide command row; New/Open/Save move to More on every phone.
        for id in [ids!(new_btn), ids!(open_btn), ids!(save_btn)] {
            self.view
                .widget(cx, id)
                .set_visible(cx, !phone && !self.embedded);
        }
        for id in [
            ids!(redo_btn), ids!(bold_btn), ids!(italic_btn), ids!(align_l), ids!(align_c),
            ids!(align_r), ids!(fmt_gen), ids!(fmt_dec), ids!(fmt_thou), ids!(fmt_pct), ids!(fx_wrap),
            ids!(sep1), ids!(sep2), ids!(sep3), ids!(sep4), ids!(sep5),
        ] {
            self.view.widget(cx, id).set_visible(cx, !portrait);
        }
        // The number formats live in More on every phone, which leaves the
        // landscape row room for fx and More itself.
        for id in [ids!(fmt_gen), ids!(fmt_dec), ids!(fmt_thou), ids!(fmt_pct), ids!(sep4)] {
            self.view.widget(cx, id).set_visible(cx, !phone);
        }
        self.view.widget(cx, ids!(more_btn)).set_visible(cx, phone);
        if !phone && self.more_open {
            self.set_more_open(cx, false);
        }
        // Single-letter commands still get a 48 pt square target.
        for id in [ids!(bold_btn), ids!(italic_btn), ids!(align_l), ids!(align_c), ids!(align_r)] {
            let mut w = self.view.widget(cx, id);
            if phone {
                script_apply_eval!(cx, w, {width: 48 padding.left: 0 padding.right: 0});
            } else {
                script_apply_eval!(cx, w, {width: mod.prelude.widgets_internal.Fit});
            }
        }
        let mut fx_menu = self.view.widget(cx, ids!(fx_menu));
        script_apply_eval!(cx, fx_menu, {height: #(target_h) draw_text +: {text_style +: {font_size: #(font)}}});
        // The name field takes what portrait leaves: 16 + name + 4 + Undo
        // (≈64) + 4 + More (80) + 16.
        let path_w = if portrait { (width - 16.0 - 4.0 - 64.0 - 4.0 - 80.0 - 16.0).max(96.0) } else { 190.0 };
        let mut path = self.view.widget(cx, ids!(path_input));
        script_apply_eval!(cx, path, {width: #(path_w) height: #(if phone { 48.0 } else { 22.0 })});

        // Formula row: 56 pt; name box 64×48, fx 24, 8 pt gaps.
        let mut bar = self.view.widget(cx, ids!(formula_bar));
        if phone {
            script_apply_eval!(cx, bar, {height: 56 padding.left: 16 padding.right: 16 padding.top: 4 padding.bottom: 4 spacing: 8});
        } else {
            script_apply_eval!(cx, bar, {height: mod.prelude.widgets_internal.Fit padding.left: 6 padding.right: 6 padding.top: 3 padding.bottom: 3 spacing: 6});
        }
        let mut name = self.view.widget(cx, ids!(name_box));
        script_apply_eval!(cx, name, {width: #(if phone { 64.0 } else { 76.0 }) height: #(if phone { 48.0 } else { 22.0 })});
        let mut fx = self.view.widget(cx, ids!(fx_label));
        script_apply_eval!(cx, fx, {width: #(if phone { 24.0 } else { 16.0 })});
        // A placeholder that doesn't fit its field ends in "…", so the
        // phone gets a shorter one that fits.
        if let Some(mut field) = self.view.text_input(cx, ids!(formula_input)).borrow_mut() {
            let hint = if portrait { "Value or =formula" } else { "Enter a value, or = to start a formula" };
            field.set_empty_text(cx, hint.to_string());
        }
        let mut formula = self.view.widget(cx, ids!(formula_input));
        script_apply_eval!(cx, formula, {height: #(if phone { 48.0 } else { 22.0 })});
        let field_font = if phone { 10.5 } else { 9.0 };
        for id in [ids!(name_box), ids!(formula_input), ids!(path_input), ids!(rename_input)] {
            let mut w = self.view.widget(cx, id);
            script_apply_eval!(cx, w, {draw_text +: {text_style +: {font_size: #(field_font)}}});
        }

        // Sheet tabs: a reserved 56 pt bar of 48 pt tabs; Rename/Delete move
        // into More on the phone.
        let mut tabbar = self.view.widget(cx, ids!(tabbar));
        let (tabbar_h, tabbar_v, tabbar_gap) = if phone { (56.0, 4.0, 8.0) } else { (26.0, 3.0, 3.0) };
        script_apply_eval!(cx, tabbar, {
            height: #(tabbar_h)
            padding.left: #(side) padding.right: #(side) padding.top: #(tabbar_v) padding.bottom: #(tabbar_v)
            spacing: #(tabbar_gap)
        });
        // The phone's strip takes the row (and scrolls); the desktop's hugs
        // its tabs so "+" stays beside them.
        let mut strip = self.view.widget(cx, ids!(tab_strip));
        if phone {
            script_apply_eval!(cx, strip, {spacing: #(tabbar_gap) width: mod.prelude.widgets_internal.Fill});
        } else {
            script_apply_eval!(cx, strip, {spacing: #(tabbar_gap) width: mod.prelude.widgets_internal.Fit});
        }
        let tab_h = if phone { 48.0 } else { 20.0 };
        let tab_pad = if phone { 16.0 } else { 10.0 };
        for i in 0..MAX_TABS {
            let mut w = self.tab_id(cx, i);
            script_apply_eval!(cx, w, {height: #(tab_h) padding.left: #(tab_pad) padding.right: #(tab_pad) padding.top: 2 padding.bottom: 2});
            script_apply_eval!(cx, w, {draw_text +: {text_style +: {font_size: #(font)}}});
        }
        let mut add = self.view.widget(cx, ids!(add_tab));
        script_apply_eval!(cx, add, {draw_text +: {text_style +: {font_size: #(font + 2.0)}}});
        if phone {
            script_apply_eval!(cx, add, {height: #(tab_h) width: 48});
        } else {
            script_apply_eval!(cx, add, {height: #(tab_h) width: mod.prelude.widgets_internal.Fit});
        }
        let mut rename = self.view.widget(cx, ids!(rename_input));
        script_apply_eval!(cx, rename, {height: #(if phone { 48.0 } else { 20.0 }) width: #(if phone { 160.0 } else { 118.0 })});
        self.view.widget(cx, ids!(tab_sep)).set_visible(cx, !phone);
        self.view.widget(cx, ids!(del_tab)).set_visible(cx, !phone);
        self.view.widget(cx, ids!(rename_wrap)).set_visible(cx, !phone || self.renaming);

        // Status: a reserved 24 pt row.
        let mut status = self.view.widget(cx, ids!(statusbar));
        let (status_h, status_side) = if phone { (24.0, 16.0) } else { (22.0, 8.0) };
        script_apply_eval!(cx, status, {
            height: #(status_h) padding.left: #(status_side) padding.right: #(status_side)
        });
        for id in [ids!(status_msg), ids!(status_stats)] {
            if let Some(mut l) = self.view.label(cx, id).borrow_mut() {
                l.draw_text.text_style.font_size = if phone { 9.0 } else { 8.5 };
            }
        }
    }

    fn set_more_open(&mut self, cx: &mut Cx, open: bool) {
        self.more_open = open;
        self.view.widget(cx, ids!(more_panel)).set_visible(cx, open);
        // The sheet gets the tab and status rows too: in the 332 pt
        // landscape that is five rows of commands instead of three.
        for id in [ids!(grid_wrap), ids!(tabbar), ids!(statusbar)] {
            self.view.widget(cx, id).set_visible(cx, !open);
        }
        self.view.button(cx, ids!(more_btn)).set_text(cx, if open { "Done" } else { "More" });
        self.view.redraw(cx);
    }

    /// Drop the chosen function into the formula bar (the fx menu's action).
    fn insert_function(&mut self, cx: &mut Cx, index: usize) {
        if self.read_only {
            return;
        }
        let Some((name, help)) = FUNCTIONS.get(index) else {
            return;
        };
        let pos = self.active(cx);
        let existing = self.wb.sheet().input(pos).to_string();
        let text = if existing.starts_with('=') {
            format!("{existing}{name}(")
        } else {
            format!("={name}(")
        };
        self.status = help.to_string();
        // sync_chrome rewrites the formula bar from the active cell, so seed
        // the field after it, not before.
        self.sync_chrome(cx);
        let fi = self.view.text_input(cx, ids!(formula_input));
        fi.set_text(cx, &text);
        fi.take_key_focus(cx);
    }

    fn delete_sheet(&mut self, cx: &mut Cx) {
        if self.read_only || self.visible_sheet_indices().len() <= 1 {
            return;
        }
        self.wb.remove_sheet(self.wb.active);
        if self.embedded && self.wb.sheet().hidden {
            self.wb.active = self.wb.sheets.iter().position(|s| !s.hidden).unwrap_or(0);
        }
        self.modified(cx);
        self.reset_loaded_sheet_view(cx);
        self.status = "Sheet removed".into();
        self.after_model_change(cx);
    }

    fn run_more(&mut self, cx: &mut Cx, command: &str) {
        match Some(command) {
            Some("New") => self.new_sheet_doc(cx),
            Some("Open") => self.open_csv(cx),
            Some("Save") => self.save_csv(cx),
            Some("Redo") => self.redo(cx),
            Some("Bold") => {
                let on = !self.wb.sheet().format(self.active(cx)).bold;
                self.apply_format(cx, move |f| f.bold = on);
            }
            Some("Italic") => {
                let on = !self.wb.sheet().format(self.active(cx)).italic;
                self.apply_format(cx, move |f| f.italic = on);
            }
            Some("Align left") => self.apply_format(cx, |f| f.align = HAlign::Left),
            Some("Align center") => self.apply_format(cx, |f| f.align = HAlign::Center),
            Some("Align right") => self.apply_format(cx, |f| f.align = HAlign::Right),
            Some("General") => self.apply_format(cx, |f| f.num = NumFormat::General),
            Some("Two decimals") => self.apply_format(cx, |f| f.num = NumFormat::Fixed2),
            Some("Thousands") => self.apply_format(cx, |f| f.num = NumFormat::Thousands),
            Some("Percent") => self.apply_format(cx, |f| f.num = NumFormat::Percent),
            Some("Rename sheet") if !self.read_only => {
                self.renaming = true;
                let field = self.view.text_input(cx, ids!(rename_input));
                field.set_text(cx, &self.wb.sheet().name.clone());
                self.view.widget(cx, ids!(rename_wrap)).set_visible(cx, true);
                field.take_key_focus(cx);
                self.view.redraw(cx);
            }
            Some("Delete sheet") => self.delete_sheet(cx),
            _ => {}
        }
    }

    /// The status row only: a layout change (rotation, a resized window)
    /// refreshes this and never the name box or formula field, which may
    /// hold an unfinished edit.
    fn sync_status(&mut self, cx: &mut Cx) {
        let pos = self.active(cx);
        // status: selection statistics
        let cells = self.selection_cells(cx);
        let stats = self.wb.sheet().stats(cells.iter().copied());
        let mut line = String::new();
        if stats.numeric > 0 {
            line.push_str(&format!(
                "Sum {}   Avg {}   ",
                crate::formula::format_general(stats.sum),
                crate::formula::format_general(stats.average().unwrap_or(0.0))
            ));
        }
        line.push_str(&format!("Count {}", stats.count));
        self.view
            .label(cx, ids!(status_stats))
            .set_text(cx, &line);

        let phone = self.chrome_mode.is_some_and(|(m, _)| m.phone());
        let msg = if self.status.is_empty() && self.read_only {
            format!("{} · Read-only", self.wb.sheet().name)
        } else if self.status.is_empty() && phone {
            // No keyboard on the phone: say where the selection is instead.
            format!(
                "{} · {} · {} cell{}",
                self.wb.sheet().name,
                sheet::pos_name(pos),
                cells.len(),
                if cells.len() == 1 { "" } else { "s" }
            )
        } else if self.status.is_empty() {
            format!(
                "{} | {} cell{} selected | Cmd/Ctrl+C copy | Cmd/Ctrl+V paste | Cmd/Ctrl+Z undo | drag the corner handle to fill",
                self.wb.sheet().name,
                cells.len(),
                if cells.len() == 1 { "" } else { "s" }
            )
        } else {
            self.status.clone()
        };
        self.view.label(cx, ids!(status_msg)).set_text(cx, &msg);
    }

    fn sync_chrome(&mut self, cx: &mut Cx) {
        let pos = self.active(cx);
        self.view
            .text_input(cx, ids!(name_box))
            .set_text(cx, &sheet::pos_name(pos));
        self.view
            .text_input(cx, ids!(formula_input))
            .set_text(cx, self.wb.sheet().input(pos));
        self.sync_status(cx);

        // Undo/Redo read as available only when they are.
        let c = theme::colors(cx);
        for (id, live) in [
            (ids!(undo_btn), self.wb.can_undo()),
            (ids!(redo_btn), self.wb.can_redo()),
        ] {
            let col = if live { c.fg } else { c.fg_dark };
            let mut w = self.view.widget(cx, id);
            script_apply_eval!(cx, w, {
                draw_text +: {color: #(col)}
            });
        }

        self.sync_tabs(cx);
        self.refresh_copy_provider(cx);
    }

    fn tab_id(&self, cx: &Cx, i: usize) -> WidgetRef {
        match i {
            0 => self.view.widget(cx, ids!(tab0)),
            1 => self.view.widget(cx, ids!(tab1)),
            2 => self.view.widget(cx, ids!(tab2)),
            3 => self.view.widget(cx, ids!(tab3)),
            4 => self.view.widget(cx, ids!(tab4)),
            5 => self.view.widget(cx, ids!(tab5)),
            6 => self.view.widget(cx, ids!(tab6)),
            _ => self.view.widget(cx, ids!(tab7)),
        }
    }

    fn tab_button(&self, cx: &Cx, i: usize) -> ButtonRef {
        match i {
            0 => self.view.button(cx, ids!(tab0)),
            1 => self.view.button(cx, ids!(tab1)),
            2 => self.view.button(cx, ids!(tab2)),
            3 => self.view.button(cx, ids!(tab3)),
            4 => self.view.button(cx, ids!(tab4)),
            5 => self.view.button(cx, ids!(tab5)),
            6 => self.view.button(cx, ids!(tab6)),
            _ => self.view.button(cx, ids!(tab7)),
        }
    }

    fn sync_tabs(&mut self, cx: &mut Cx) {
        let active = self.wb.active;
        let visible = self.visible_sheet_indices();
        let c = theme::colors(cx);
        for i in 0..MAX_TABS {
            let w = self.tab_id(cx, i);
            match visible.get(i) {
                Some(&index) => {
                    let name = &self.wb.sheets[index].name;
                    w.set_visible(cx, true);
                    self.tab_button(cx, i).set_text(cx, name);
                    let (bg, fg) = if index == active {
                        (c.accent, c.bg)
                    } else {
                        (c.bg_light, c.fg)
                    };
                    let mut item = self.tab_id(cx, i);
                    script_apply_eval!(cx, item, {
                        draw_bg +: {color: #(bg)}
                        draw_text +: {color: #(fg)}
                    });
                }
                None => w.set_visible(cx, false),
            }
        }
    }

    fn refresh_copy_provider(&mut self, cx: &mut Cx) {
        let ((r0, c0), (r1, c1)) = self.selection_rect(cx);
        let r1 = r1.min(r0 + 500);
        let c1 = c1.min(c0 + 200);
        let tsv = sheet::to_tsv(self.wb.sheet(), (r0, c0), (r1, c1));
        self.grid(cx)
            .set_copy_provider(Box::new(move |_sel| tsv.clone()));
    }

    // -- commands ----------------------------------------------------------

    fn apply_format(&mut self, cx: &mut Cx, f: impl Fn(&mut sheet::CellFormat) + Copy) {
        if self.read_only {
            return;
        }
        let cells = self.selection_cells(cx);
        self.wb.set_format(&cells, f);
        self.modified(cx);
        self.sync_chrome(cx);
        self.grid(cx).redraw(cx);
    }

    fn undo(&mut self, cx: &mut Cx) {
        if self.read_only {
            return;
        }
        let active = self.wb.active;
        self.status = if self.wb.undo() {
            self.modified(cx);
            "Undo".into()
        } else {
            "Nothing to undo".into()
        };
        if self.wb.active != active {
            self.widths_applied = false;
            self.grid(cx).rows_moved(cx);
        }
        self.after_model_change(cx);
    }

    fn redo(&mut self, cx: &mut Cx) {
        if self.read_only {
            return;
        }
        let active = self.wb.active;
        self.status = if self.wb.redo() {
            self.modified(cx);
            "Redo".into()
        } else {
            "Nothing to redo".into()
        };
        if self.wb.active != active {
            self.widths_applied = false;
            self.grid(cx).rows_moved(cx);
        }
        self.after_model_change(cx);
    }

    fn after_model_change(&mut self, cx: &mut Cx) {
        self.save_armed = None;
        self.editing = None;
        self.edit_seed = None;
        self.sync_chrome(cx);
        self.grid(cx).redraw(cx);
        self.view.redraw(cx);
    }

    fn reset_loaded_sheet_view(&mut self, cx: &mut Cx) {
        self.widths_applied = false;
        let grid = self.grid(cx);
        grid.set_selection(cx, Some(GridSelection::single(0, 0)));
        grid.scroll_cell_into_view(cx, 0, 0);
        grid.rows_moved(cx);
    }

    fn paste_clipboard(&mut self, cx: &mut Cx, text: &str) {
        if self.read_only {
            return;
        }
        let rows = sheet::parse_tsv(text);
        if rows.is_empty() {
            return;
        }
        let ((r0, c0), _) = self.selection_rect(cx);
        self.wb.paste_block((r0, c0), &rows);
        self.modified(cx);
        let h = rows.len().saturating_sub(1);
        let w = rows.iter().map(|r| r.len()).max().unwrap_or(1).saturating_sub(1);
        self.grid(cx).set_selection(
            cx,
            Some(GridSelection {
                kind: GridSelectKind::Cells,
                anchor: (r0, c0),
                head: ((r0 + h).min(self.grid_rows() - 1), (c0 + w).min(COLS - 1)),
            }),
        );
        self.status = format!("Pasted {} x {}", rows.len(), w + 1);
        self.after_model_change(cx);
    }

    fn copy_selection(&mut self, cx: &mut Cx) {
        let ((r0, c0), (r1, c1)) = self.selection_rect(cx);
        let tsv = sheet::to_tsv(
            self.wb.sheet(),
            (r0, c0),
            (r1.min(r0 + 500), c1.min(c0 + 200)),
        );
        docs::copy_text(cx, &tsv);
        self.status = format!("Copied {}:{}", sheet::pos_name((r0, c0)), sheet::pos_name((r1, c1)));
        self.sync_chrome(cx);
    }

    /// The path field, trimmed. Empty means "no file named": Open and Save
    /// refuse it instead of guessing a file in the current folder.
    fn csv_path(&self, cx: &mut Cx) -> String {
        self.view.text_input(cx, ids!(path_input)).text().trim().to_string()
    }

    /// Why this Save needs a second press, if it does: it would replace an
    /// existing file that this sheet was not opened from or saved to, or
    /// it would write an empty file for a blank sheet.
    fn save_warning(&self, path: &str, exists: bool) -> Option<String> {
        let sheet = self.wb.sheet();
        let mut reasons = Vec::new();
        if exists && sheet.file.as_deref() != Some(path) {
            reasons.push(format!("{path} already exists"));
        }
        if sheet.used_range().is_none()
            && (!docs::is_xlsx(path) || self.wb.sheets.iter().all(|s| s.used_range().is_none()))
        {
            reasons.push("the sheet is empty".to_string());
        }
        if reasons.is_empty() {
            None
        } else {
            Some(format!("{}: press Save again to write it", reasons.join(" and ")))
        }
    }

    /// The status after a successful save. CSV holds what cells show, so a
    /// sheet's formulas are written as their current values; say so.
    fn saved_status(path: &str, formulas: usize) -> String {
        if docs::is_xlsx(path) {
            return format!("Saved {path}");
        }
        match formulas {
            0 => format!("Saved {path}"),
            1 => format!("Saved {path} (CSV: 1 formula saved as its value)"),
            n => format!("Saved {path} (CSV: {n} formulas saved as their values)"),
        }
    }

    /// Write the active sheet to the jail (the existence check is done).
    fn storage_write(&mut self, cx: &mut Cx, path: String) {
        let Some(storage) = &self.storage else { return };
        let bytes = if docs::is_xlsx(&path) {
            match crate::xlsx::write_workbook_bytes(&self.wb, &self.meta) {
                Ok(data) => data,
                Err(e) => {
                    self.status = format!("Save failed: {e}");
                    self.sync_chrome(cx);
                    return;
                }
            }
        } else {
            sheet::to_csv(self.wb.sheet()).into_bytes()
        };
        let id = storage.set(cx, &path, bytes);
        self.storage_save = Some((id, path.clone(), self.wb.active));
        self.status = format!("Saving {path}…");
        self.sync_chrome(cx);
    }

    /// A host handed this instance its storage jail: Open and Save go there
    /// from now on, and the disk controls show whatever the platform has.
    pub fn set_storage(&mut self, storage: StorageHandle) {
        self.storage = Some(storage);
        self.chrome_synced = false;
    }

    /// Whether Save can go anywhere: the jail when a host gave one, else
    /// the platform's own disk.
    fn can_save(&self) -> bool {
        self.storage.is_some() || docs::docs().can_save()
    }

    /// The sheet name a stored key gets: the last path segment, without
    /// its extension — `sheets/budget.csv` opens as `budget`.
    fn name_for_key(key: &str) -> String {
        let last = key.rsplit('/').next().unwrap_or(key);
        let stem = last.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(last);
        if stem.is_empty() { "Imported".to_string() } else { stem.to_string() }
    }

    /// The jail answered an Open or a Save.
    fn on_storage(&mut self, cx: &mut Cx, responses: &[StorageResponse]) {
        for response in responses {
            if self.storage_load.as_ref().map(|(id, _)| *id == response.request_id).unwrap_or(false) {
                let (_, key) = self.storage_load.take().unwrap();
                match &response.result {
                    Ok(StorageResult::Value(Some(bytes))) if docs::is_xlsx(&key) => {
                        match crate::xlsx::read_workbook_bytes(bytes) {
                            Ok((book, meta)) => self.install_document(
                                cx,
                                docs::Document::Workbook(book, meta),
                                &key,
                            ),
                            Err(e) => self.status = format!("Open failed: {e}"),
                        }
                    }
                    Ok(StorageResult::Value(Some(bytes))) => {
                        let text = String::from_utf8_lossy(bytes);
                        let mut loaded = sheet::sheet_from_csv(&Self::name_for_key(&key), &text);
                        loaded.file = Some(key.clone());
                        self.wb.open_loaded_sheet(loaded);
                        self.reset_loaded_sheet_view(cx);
                        self.status = format!("Opened {key}");
                    }
                    Ok(_) => self.status = format!("Nothing is saved as {key} yet"),
                    Err(e) => self.status = format!("Open failed: {e}"),
                }
                self.after_model_change(cx);
            } else if self.storage_stat.as_ref().map(|(id, _)| *id == response.request_id).unwrap_or(false) {
                let (_, key) = self.storage_stat.take().unwrap();
                match &response.result {
                    Ok(StorageResult::Stat(stat)) => {
                        if let Some(warning) = self.save_warning(&key, stat.is_some()) {
                            self.save_armed = Some(key);
                            self.status = warning;
                            self.sync_chrome(cx);
                        } else {
                            self.storage_write(cx, key);
                        }
                    }
                    Ok(_) => {
                        self.status = "Save failed: unexpected storage answer".to_string();
                        self.sync_chrome(cx);
                    }
                    Err(e) => {
                        self.status = format!("Save failed: {e}");
                        self.sync_chrome(cx);
                    }
                }
            } else if self.storage_save.as_ref().map(|(id, _, _)| *id == response.request_id).unwrap_or(false) {
                let (_, key, index) = self.storage_save.take().unwrap();
                self.status = match &response.result {
                    Ok(_) => {
                        // The tab that was saved (if it is still open) now
                        // belongs to this key.
                        match self.wb.sheets.get_mut(index) {
                            Some(sheet) => {
                                sheet.file = Some(key.clone());
                                Self::saved_status(&key, sheet.formula_count())
                            }
                            None => format!("Saved {key}"),
                        }
                    }
                    Err(e) => format!("Save failed: {e}"),
                };
                self.sync_chrome(cx);
            }
        }
    }

    fn open_csv(&mut self, cx: &mut Cx) {
        if self.embedded || self.read_only {
            return;
        }
        let path = self.csv_path(cx);
        if path.is_empty() {
            self.status = "Type a file name to open".to_string();
            self.sync_chrome(cx);
            return;
        }
        if let Some(storage) = &self.storage {
            // Asynchronous: the sheet lands in `on_storage`.
            let id = storage.get(cx, &path);
            self.storage_load = Some((id, path.clone()));
            self.status = format!("Opening {path}…");
            self.sync_chrome(cx);
            return;
        }
        match docs::docs().load_document(&path) {
            Ok(document) => self.install_document(cx, document, &path),
            Err(e) => self.status = format!("Open failed: {e}"),
        }
        self.after_model_change(cx);
    }

    fn install_document(&mut self, cx: &mut Cx, document: docs::Document, path: &str) {
        match document {
            docs::Document::Sheet(mut sheet) => {
                sheet.file = Some(path.to_owned());
                self.wb.open_loaded_sheet(sheet);
                self.reset_loaded_sheet_view(cx);
            }
            docs::Document::Workbook(mut wb, meta) => {
                for sheet in &mut wb.sheets {
                    sheet.file = Some(path.to_owned());
                }
                self.set_workbook(cx, wb);
                self.meta = meta;
            }
        }
        self.status = format!("Opened {path}");
    }

    /// Save the active sheet as CSV. Never guesses a path, and asks (a
    /// second press on the same path) before replacing a file that is not
    /// this sheet's own or writing an empty sheet.
    fn save_csv(&mut self, cx: &mut Cx) {
        if self.embedded || self.read_only {
            return;
        }
        let path = self.csv_path(cx);
        if path.is_empty() {
            self.save_armed = None;
            self.status = "Type a file name to save to".to_string();
            self.sync_chrome(cx);
            return;
        }
        // The second press on the path the warning was for.
        let confirmed = self.save_armed.take().as_deref() == Some(path.as_str());
        if let Some(storage) = &self.storage {
            if confirmed {
                self.storage_write(cx, path);
            } else {
                // Asynchronous: the check lands in `on_storage`.
                let id = storage.stat(cx, &path);
                self.storage_stat = Some((id, path.clone()));
                self.status = format!("Checking {path}…");
                self.sync_chrome(cx);
            }
            return;
        }
        let docs = docs::docs();
        if !confirmed {
            if let Some(warning) = self.save_warning(&path, docs.exists(&path)) {
                self.save_armed = Some(path);
                self.status = warning;
                self.sync_chrome(cx);
                return;
            }
        }
        self.status = match docs.save_document(&path, &self.wb, &self.meta) {
            Ok(()) => {
                let sheet = self.wb.sheet_mut();
                sheet.file = Some(path.clone());
                Self::saved_status(&path, sheet.formula_count())
            }
            Err(e) => format!("Save failed: {e}"),
        };
        self.sync_chrome(cx);
    }

    fn open_demo(&mut self, cx: &mut Cx, index: usize) {
        if self.embedded || self.read_only {
            return;
        }
        if self.wb.sheets.len() >= MAX_TABS {
            self.status = format!("At most {MAX_TABS} sheets");
            self.sync_chrome(cx);
            return;
        }
        let source = docs::docs();
        let Some(demo) = source.demos().get(index).copied() else {
            return;
        };
        match source.load(demo.id) {
            Ok(sheet) => {
                self.wb.open_loaded_sheet(sheet);
                self.reset_loaded_sheet_view(cx);
                self.status = format!("Loaded {} demo", demo.title);
            }
            Err(e) => self.status = format!("Demo unavailable: {e}"),
        }
        self.after_model_change(cx);
    }

    fn new_sheet_doc(&mut self, cx: &mut Cx) {
        if self.embedded || self.read_only {
            return;
        }
        self.set_workbook(cx, Workbook::default());
        self.status = "New workbook".into();
        self.sync_status(cx);
    }

    // -- fill handle -------------------------------------------------------

    fn cell_at(&self, abs: Vec2d) -> Option<Pos> {
        self.cell_rects
            .iter()
            .find(|c| c.rect.contains(abs))
            .map(|c| (c.row, c.display_col))
    }

    /// The fill gesture runs *before* the grid sees the mouse, so dragging the
    /// handle does not start a selection drag instead.
    fn handle_fill_gesture(&mut self, cx: &mut Cx, event: &Event) -> bool {
        match event {
            Event::MouseDown(e) => {
                if self.fill.is_some() || self.editing.is_some() {
                    return false;
                }
                let Some(hr) = self.handle_rect else {
                    return false;
                };
                if !hr.contains(e.abs) {
                    return false;
                }
                let ((r0, c0), (r1, c1)) = self.selection_rect(cx);
                self.fill = Some(FillDrag {
                    s0: (r0, c0),
                    s1: (r1, c1),
                    cur: (r1, c1),
                });
                true
            }
            Event::MouseMove(e) if self.fill.is_some() => {
                if let Some(pos) = self.cell_at(e.abs) {
                    if let Some(f) = &mut self.fill {
                        if f.cur != pos {
                            f.cur = pos;
                            self.view.redraw(cx);
                        }
                    }
                }
                true
            }
            // The mouse press itself taken away fills nothing; not consumed.
            Event::FingerCancel(c) if c.device.is_mouse() && cx.fingers.press_taken_away(c.digit_id) && self.fill.is_some() => {
                self.fill = None;
                false
            }
            Event::MouseUp(_) if self.fill.is_some() => {
                if let Some(f) = self.fill.take() {
                    self.commit_fill(cx, f);
                }
                true
            }
            _ => false,
        }
    }

    /// The destination a drag to `cur` means: Excel extends along whichever
    /// axis the pointer moved furthest.
    fn fill_dest(f: &FillDrag) -> (Pos, Pos) {
        // How far the pointer reaches beyond each edge of the source block.
        let down = f.cur.0 as isize - f.s1.0 as isize;
        let up = f.s0.0 as isize - f.cur.0 as isize;
        let right = f.cur.1 as isize - f.s1.1 as isize;
        let left = f.s0.1 as isize - f.cur.1 as isize;
        let vertical = down.max(up).max(0);
        let horizontal = right.max(left).max(0);
        if vertical == 0 && horizontal == 0 {
            return (f.s0, f.s1);
        }
        if vertical >= horizontal {
            if down > 0 {
                (f.s0, (f.cur.0, f.s1.1))
            } else {
                ((f.cur.0, f.s0.1), f.s1)
            }
        } else if right > 0 {
            (f.s0, (f.s1.0, f.cur.1))
        } else {
            ((f.s0.0, f.cur.1), f.s1)
        }
    }

    fn commit_fill(&mut self, cx: &mut Cx, f: FillDrag) {
        if self.read_only {
            return;
        }
        let dest = Self::fill_dest(&f);
        if dest == (f.s0, f.s1) {
            self.view.redraw(cx);
            return;
        }
        self.wb.fill((f.s0, f.s1), dest);
        self.modified(cx);
        self.grid(cx).set_selection(
            cx,
            Some(GridSelection {
                kind: GridSelectKind::Cells,
                anchor: dest.0,
                head: dest.1,
            }),
        );
        self.status = format!(
            "Filled {}:{}",
            sheet::pos_name(dest.0),
            sheet::pos_name(dest.1)
        );
        self.after_model_change(cx);
    }

    // -- keyboard ----------------------------------------------------------

    fn handle_global_keys(&mut self, cx: &mut Cx, event: &Event) {
        match event {
            Event::TextInput(te) if te.was_paste => {
                if self.editing.is_some() {
                    return;
                }
                let area = self.grid_area(cx);
                if cx.has_key_focus(area) {
                    let text = te.input.clone();
                    self.paste_clipboard(cx, &text);
                }
            }
            Event::KeyDown(ke) => {
                let cmd = ke.modifiers.logo || ke.modifiers.control;
                if !cmd {
                    return;
                }
                match ke.key_code {
                    KeyCode::KeyZ if ke.modifiers.shift => self.redo(cx),
                    KeyCode::KeyZ => self.undo(cx),
                    KeyCode::KeyY => self.redo(cx),
                    KeyCode::KeyB => {
                        let pos = self.active(cx);
                        let on = !self.wb.sheet().format(pos).bold;
                        self.apply_format(cx, move |f| f.bold = on);
                    }
                    KeyCode::KeyI => {
                        let pos = self.active(cx);
                        let on = !self.wb.sheet().format(pos).italic;
                        self.apply_format(cx, move |f| f.italic = on);
                    }
                    KeyCode::KeyC => {
                        // The grid answers the platform copy request through
                        // its provider; this is the belt-and-braces path for
                        // platforms that do not raise Hit::TextCopy.
                        if self.editing.is_none() {
                            self.copy_selection(cx);
                        }
                    }
                    _ => (),
                }
            }
            _ => (),
        }
    }
}

impl Widget for MpSheets {
    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        let size = cx.peek_walk_turtle(walk).size;
        let mode = ChromeMode::for_size(size);
        let key = (mode, size.x.round() as i64);
        if size.x > 0.0 && self.chrome_mode != Some(key) {
            self.chrome_mode = Some(key);
            self.apply_chrome_mode(cx, mode, size.x);
            self.sync_status(cx);
        }
        let c = theme::colors(cx);
        self.cell_rects.clear();
        let mut handle = None;
        let editing = self.editing;
        let fill = self.fill;

        while let Some(step) = self.view.draw_walk(cx, scope, walk).step() {
            if let Some(mut list) = step.as_portal_list().borrow_mut() {
                let rows = more_rows(self.embedded);
                list.set_item_range(cx, 0, rows.len());
                while let Some(index) = list.next_visible_item(cx) {
                    let Some(row) = rows.get(index) else {
                        continue;
                    };
                    let (template, text) = match *row {
                        MoreRow::Command(command) => (live_id!(Row), command.to_string()),
                        MoreRow::Header => (live_id!(Header), "Insert function".to_string()),
                        MoreRow::Function(f) => (live_id!(Row), format!("{}( )", FUNCTIONS[f].0)),
                    };
                    let item = list.item(cx, index, template);
                    item.set_text(cx, &text);
                    item.draw_all(cx, &mut Scope::empty());
                }
                continue;
            }
            let grid_ref = step.as_data_grid();
            let Some(mut grid) = grid_ref.borrow_mut() else {
                continue;
            };
            grid.set_grid_size(self.grid_rows(), COLS);
            if !self.widths_applied {
                self.widths_applied = true;
                // Every column is written, not just the overridden ones: the
                // grid keeps its own width table, so switching sheets has to
                // clear the previous sheet's columns as well as set this one's.
                let widths: Vec<f64> = (0..COLS)
                    .map(|c| {
                        self.wb
                            .sheet()
                            .col_widths
                            .get(&c)
                            .copied()
                            .unwrap_or(DEFAULT_COL_WIDTH)
                    })
                    .collect();
                for (col, w) in widths.into_iter().enumerate() {
                    grid.set_col_width(col, w);
                }
            }
            let sel = grid.selection();

            while let Some(cell) = grid.next_cell(cx) {
                let pos = (cell.row, cell.col);
                self.cell_rects.push(CellRect {
                    row: cell.row,
                    display_col: cell.display_col,
                    rect: cell.rect,
                });

                if Some(pos) == editing {
                    if let Some(item) = grid.item(cx, cell.row, cell.col, id!(Editor)) {
                        let seed = self.edit_seed.take();
                        if let Some(seed) = &seed {
                            item.as_text_input().set_text(cx, seed);
                        }
                        grid.draw_item(cx, &cell, &item, None);
                        if seed.is_some() {
                            item.as_text_input().take_key_focus(cx);
                        }
                    }
                    continue;
                }

                let value = self.wb.sheet().value(pos);
                let fmt = self.wb.sheet().format(pos);
                if matches!(value, Value::Empty) {
                    grid.cell_text_styled(cx, &cell, "", CellStyle::default());
                    continue;
                }
                let text = self.wb.sheet().display(pos);
                let align = fmt.align.factor(value.is_num());
                let color = match &value {
                    _ if self.wb.sheet().hyperlink(pos).is_some() => Some(c.accent),
                    Value::Err(_) => Some(c.red),
                    Value::Bool(_) => Some(c.green),
                    _ => None,
                };

                if fmt.italic {
                    // Hosted-label path: the grid's fast path has no italic.
                    let template = if fmt.bold {
                        id!(BoldItalicCell)
                    } else {
                        id!(ItalicCell)
                    };
                    if let Some(mut item) = grid.item(cx, cell.row, cell.col, template) {
                        let label = item.as_label();
                        label.set_text(cx, &text);
                        let col = color.unwrap_or(if fmt.bold { c.fg } else { c.fg });
                        let ax = align;
                        // Dotted paths only: `Align` is not in scope inside a
                        // script_apply_eval.
                        script_apply_eval!(cx, item, {
                            align.x: #(ax)
                            draw_text +: {color: #(col)}
                        });
                        grid.draw_item(cx, &cell, &item, None);
                        continue;
                    }
                }

                grid.cell_text_styled(
                    cx,
                    &cell,
                    &text,
                    CellStyle {
                        bg: None,
                        color,
                        align,
                        bold: fmt.bold,
                        font_scale: 1.0,
                    },
                );
            }

            // The fill handle sits on the selection's bottom-right corner.
            if let Some(sel) = sel {
                if !self.read_only && sel.kind == GridSelectKind::Cells && editing.is_none() {
                    let (_, r1) = sel.row_range();
                    let (_, c1) = sel.col_range();
                    if let Some(cr) = self
                        .cell_rects
                        .iter()
                        .find(|cr| cr.row == r1 && cr.display_col == c1)
                    {
                        let s = 8.0;
                        handle = Some(Rect {
                            pos: dvec2(
                                cr.rect.pos.x + cr.rect.size.x - s * 0.5 - 1.0,
                                cr.rect.pos.y + cr.rect.size.y - s * 0.5 - 1.0,
                            ),
                            size: dvec2(s, s),
                        });
                    }
                }
            }
        }

        // Painted after the grid so the selection overlay cannot cover them.
        if let Some(f) = fill {
            let dest = Self::fill_dest(&f);
            let a = self
                .cell_rects
                .iter()
                .find(|cr| cr.row == dest.0 .0 && cr.display_col == dest.0 .1)
                .map(|cr| cr.rect);
            let b = self
                .cell_rects
                .iter()
                .find(|cr| cr.row == dest.1 .0 && cr.display_col == dest.1 .1)
                .map(|cr| cr.rect);
            if let (Some(a), Some(b)) = (a, b) {
                let r = Rect {
                    pos: a.pos,
                    size: dvec2(
                        b.pos.x + b.size.x - a.pos.x,
                        b.pos.y + b.size.y - a.pos.y,
                    ),
                };
                self.draw_fill.color = c.accent;
                for edge in [
                    Rect { pos: r.pos, size: dvec2(r.size.x, 1.0) },
                    Rect {
                        pos: dvec2(r.pos.x, r.pos.y + r.size.y - 1.0),
                        size: dvec2(r.size.x, 1.0),
                    },
                    Rect { pos: r.pos, size: dvec2(1.0, r.size.y) },
                    Rect {
                        pos: dvec2(r.pos.x + r.size.x - 1.0, r.pos.y),
                        size: dvec2(1.0, r.size.y),
                    },
                ] {
                    self.draw_fill.draw_abs(cx, edge);
                }
            }
        }
        if let Some(r) = handle {
            self.draw_fill.color = c.accent;
            self.draw_fill.draw_abs(cx, r);
        }
        self.handle_rect = handle;

        DrawStep::done()
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        if let Event::Storage(responses) = event {
            self.on_storage(cx, responses);
        }
        if !self.read_only && self.handle_fill_gesture(cx, event) {
            return;
        }
        self.handle_global_keys(cx, event);
        self.view.handle_event(cx, event, scope);

        if !self.chrome_synced {
            self.chrome_synced = true;
            let grid = self.grid(cx);
            if grid.selection().is_none() {
                grid.set_selection(cx, Some(GridSelection::single(0, 0)));
            }
            // Entry 0 is the menu's own title; the rest are the functions, in
            // the same order `FUNCTIONS` lists them.
            let mut labels = Vec::with_capacity(FUNCTIONS.len() + 1);
            labels.push("fx".to_string());
            labels.extend(FUNCTIONS.iter().map(|(name, _)| name.to_string()));
            self.view.drop_down(cx, ids!(fx_menu)).set_labels(cx, labels);
            let source = docs::docs();
            let can_save = self.can_save();
            let has_demos = !source.demos().is_empty();
            self.view
                .widget(cx, ids!(disk_controls))
                .set_visible(cx, can_save && !self.embedded);
            self.view
                .widget(cx, ids!(demo_pick))
                .set_visible(cx, has_demos && !self.embedded);
            let mut demo_labels = Vec::with_capacity(source.demos().len() + 1);
            demo_labels.push("Open demo...".to_string());
            demo_labels.extend(source.demos().iter().map(|demo| demo.title.to_string()));
            self.view.drop_down(cx, ids!(demo_picker)).set_labels(cx, demo_labels);
            // The disk controls' visibility above is the desktop's; the
            // phone chrome hides its own share again.
            if let Some((mode, width)) = self.chrome_mode {
                self.apply_chrome_mode(cx, mode, width as f64);
            }
            self.sync_chrome(cx);
        }
        let Event::Actions(actions) = event else {
            return;
        };
        let grid = self.grid(cx);

        for action in grid.actions(actions) {
            match action {
                DataGridAction::EditCell { row, col, replace } => {
                    self.start_edit(cx, (row, col), replace);
                }
                DataGridAction::CellClicked { row, col, .. } => {
                    let pos = (row, col);
                    cx.widget_action(
                        self.widget_uid(),
                        MpSheetsAction::CellClicked {
                            sheet: self.wb.sheet().name.clone(),
                            pos,
                            hyperlink: self.wb.sheet().hyperlink(pos).map(|h| h.target.clone()),
                        },
                    );
                    if self.editing.is_some() {
                        self.commit_live_editor(cx);
                    }
                }
                DataGridAction::SelectionChanged { .. } => {
                    self.status.clear();
                    self.sync_chrome(cx);
                }
                DataGridAction::ClearCells if !self.read_only => {
                    let cells = self.selection_cells(cx);
                    self.wb.clear_cells(&cells);
                    self.modified(cx);
                    self.status = format!("Cleared {} cells", cells.len());
                    self.after_model_change(cx);
                }
                DataGridAction::ColumnResized {
                    display_col, width, ..
                } if !self.read_only => {
                    self.wb.sheet_mut().col_widths.insert(display_col, width);
                    self.modified(cx);
                }
                _ => (),
            }
        }

        // in-cell editor: Enter commits and steps down, Escape cancels
        for (row, col, widget) in grid.cell_widgets_with_actions(actions) {
            let ti = widget.as_text_input();
            if let Some((text, mods)) = ti.returned(actions) {
                let step = if mods.shift { (-1, 0) } else { (1, 0) };
                self.commit_edit(cx, (row, col), &text, step);
                let area = self.grid_area(cx);
                cx.set_key_focus(area);
            } else if ti.escaped(actions) {
                self.cancel_edit(cx);
                let area = self.grid_area(cx);
                cx.set_key_focus(area);
            }
        }

        // formula bar
        if let Some((text, _)) = self
            .view
            .text_input(cx, ids!(formula_input))
            .returned(actions)
        {
            let pos = self.active(cx);
            self.commit_edit(cx, pos, &text, (1, 0));
            let area = self.grid_area(cx);
            cx.set_key_focus(area);
        }

        // name box: jump to a cell
        if let Some((text, _)) = self.view.text_input(cx, ids!(name_box)).returned(actions) {
            if let Some(pos) = sheet::name_pos(&text) {
                let pos = (pos.0.min(self.grid_rows() - 1), pos.1.min(COLS - 1));
                let grid = self.grid(cx);
                grid.set_selection(cx, Some(GridSelection::single(pos.0, pos.1)));
                grid.scroll_cell_into_view(cx, pos.0, pos.1);
                self.sync_chrome(cx);
                let area = self.grid_area(cx);
                cx.set_key_focus(area);
            }
        }

        // file
        if self.view.button(cx, ids!(new_btn)).clicked(actions) {
            self.new_sheet_doc(cx);
        }
        if self.view.button(cx, ids!(open_btn)).clicked(actions) {
            self.open_csv(cx);
        }
        if self.view.button(cx, ids!(save_btn)).clicked(actions) {
            self.save_csv(cx);
        }
        if let Some(i) = self.view.drop_down(cx, ids!(demo_picker)).selected(actions) {
            if i > 0 {
                self.open_demo(cx, i - 1);
            }
            self.view.drop_down(cx, ids!(demo_picker)).set_selected_item(cx, 0);
        }
        if self.view.button(cx, ids!(undo_btn)).clicked(actions) {
            self.undo(cx);
        }
        if self.view.button(cx, ids!(redo_btn)).clicked(actions) {
            self.redo(cx);
        }

        // formatting
        if self.view.button(cx, ids!(bold_btn)).clicked(actions) {
            let pos = self.active(cx);
            let on = !self.wb.sheet().format(pos).bold;
            self.apply_format(cx, move |f| f.bold = on);
        }
        if self.view.button(cx, ids!(italic_btn)).clicked(actions) {
            let pos = self.active(cx);
            let on = !self.wb.sheet().format(pos).italic;
            self.apply_format(cx, move |f| f.italic = on);
        }
        for (id, a) in [
            (ids!(align_l), HAlign::Left),
            (ids!(align_c), HAlign::Center),
            (ids!(align_r), HAlign::Right),
        ] {
            if self.view.button(cx, id).clicked(actions) {
                self.apply_format(cx, move |f| f.align = a);
            }
        }
        for (id, n) in [
            (ids!(fmt_gen), NumFormat::General),
            (ids!(fmt_dec), NumFormat::Fixed2),
            (ids!(fmt_thou), NumFormat::Thousands),
            (ids!(fmt_pct), NumFormat::Percent),
        ] {
            if self.view.button(cx, id).clicked(actions) {
                self.apply_format(cx, move |f| f.num = n);
            }
        }

        // fx menu: drop the chosen function into the formula bar
        if let Some(i) = self.view.drop_down(cx, ids!(fx_menu)).selected(actions) {
            if i > 0 {
                self.insert_function(cx, i - 1);
                self.view.drop_down(cx, ids!(fx_menu)).set_selected_item(cx, 0);
            }
        }

        // sheet tabs
        for i in 0..MAX_TABS {
            if self.tab_button(cx, i).clicked(actions) {
                if let Some(&index) = self.visible_sheet_indices().get(i) {
                    self.select_sheet(cx, index);
                }
            }
        }
        if !self.read_only && self.view.button(cx, ids!(add_tab)).clicked(actions) {
            if self.visible_sheet_indices().len() < MAX_TABS {
                self.wb.add_sheet();
                self.modified(cx);
                self.grid(cx).rows_moved(cx);
                self.widths_applied = false;
                self.status = "New sheet".into();
                self.after_model_change(cx);
            } else {
                self.status = format!("At most {MAX_TABS} sheets");
                self.sync_chrome(cx);
            }
        }
        if self.view.button(cx, ids!(del_tab)).clicked(actions) {
            self.delete_sheet(cx);
        }
        if self.view.button(cx, ids!(more_btn)).clicked(actions) {
            let open = !self.more_open;
            self.set_more_open(cx, open);
        }
        let rows = more_rows(self.embedded);
        let list = self.view.portal_list(cx, ids!(more_list));
        for (index, item) in list.items_with_actions(actions) {
            if !item.as_button().clicked(actions) {
                continue;
            }
            self.set_more_open(cx, false);
            match rows.get(index).copied() {
                Some(MoreRow::Command(command)) => self.run_more(cx, command),
                Some(MoreRow::Function(f)) => self.insert_function(cx, f),
                _ => {}
            }
        }
        if let Some((text, _)) = self
            .view
            .text_input(cx, ids!(rename_input))
            .returned(actions)
        {
            if self.read_only {
                return;
            }
            let i = self.wb.active;
            if !text.trim().is_empty() && self.wb.sheets[i].name != text.trim() {
                self.wb.rename_sheet(i, &text);
                self.modified(cx);
            }
            self.view.text_input(cx, ids!(rename_input)).set_text(cx, "");
            if self.renaming {
                self.renaming = false;
                let phone = self.chrome_mode.is_some_and(|(m, _)| m.phone());
                self.view.widget(cx, ids!(rename_wrap)).set_visible(cx, !phone);
            }
            self.status = format!("Renamed to {text}");
            self.after_model_change(cx);
        }
    }
}

impl MpSheetsRef {
    pub fn select_sheet_by_name(&self, cx: &mut Cx, name: &str) -> bool {
        self.borrow_mut()
            .is_some_and(|mut inner| inner.select_sheet_by_name(cx, name))
    }

    pub fn set_embedded_mode(&self, cx: &mut Cx, embedded: bool) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.set_embedded_mode(cx, embedded);
        }
    }

    pub fn set_read_only(&self, cx: &mut Cx, read_only: bool) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.set_read_only(cx, read_only);
        }
    }

    pub fn set_workbook(&self, cx: &mut Cx, wb: Workbook) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.set_workbook(cx, wb);
        }
    }

    pub fn workbook(&self) -> Option<std::cell::Ref<'_, Workbook>> {
        self.borrow()
            .map(|inner| std::cell::Ref::map(inner, |s| s.workbook()))
    }

    /// Drop the guard before calling [`Self::notify_workbook_changed`].
    pub fn workbook_mut(&self) -> Option<std::cell::RefMut<'_, Workbook>> {
        self.borrow_mut()
            .map(|inner| std::cell::RefMut::map(inner, |s| s.workbook_mut()))
    }

    pub fn notify_workbook_changed(&self, cx: &mut Cx) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.notify_workbook_changed(cx);
        }
    }

    pub fn actions(&self, actions: &Actions) -> Vec<MpSheetsAction> {
        actions
            .filter_widget_actions_cast::<MpSheetsAction>(self.widget_uid())
            .filter(|a| !matches!(a, MpSheetsAction::None))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draw_at(cx: &mut Cx, view: &mut MpSheets, size: Vec2d) {
        let pass = DrawPass::new(cx);
        pass.set_size(cx, size);
        let mut root = DrawList2d::new(cx);
        let overlay = Overlay { draw_list: DrawList::new(cx) };
        cx.redraw_all();
        let event = std::mem::take(&mut cx.new_draw_event);
        let mut draw = CxDraw::new(cx, &event);
        let mut cx2d = Cx2d::new(&mut draw);
        cx2d.begin_pass(&pass, Some(1.0));
        root.begin_always(&mut cx2d);
        overlay.begin(&mut cx2d);
        cx2d.begin_root_turtle(size, Layout::default());
        let _ = view.draw_walk(&mut cx2d, &mut Scope::empty(), Walk::fill());
        cx2d.end_pass_sized_turtle();
        overlay.end(&mut cx2d);
        root.end(&mut cx2d);
        cx2d.end_pass(&pass);
    }

    #[test]
    fn embedded_mode_hides_hidden_sheets_and_emits_cell_clicked() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.init_cx_os();
        let widget = cx.with_vm(|vm| {
            makepad_widgets::script_mod(vm);
            crate::theme::install(vm);
            script_mod(vm);
            let value = script_eval!(vm, { use mod.widgets.* MpSheets {} });
            WidgetRef::script_from_value(vm, value)
        });
        let sheets = widget.as_mp_sheets();
        let mut wb = Workbook::default();
        wb.ensure_hidden_sheet("Sheet1");
        wb.sheets[0].name = "_MailLinks".into();
        wb.add_sheet();
        wb.rename_sheet(1, "Invoices");
        wb.set_cell_with_link(
            (1250, 0),
            "Email",
            None,
            Some(sheet::CellHyperlink {
                target: "https://example.test/mail/42".into(),
                tooltip: None,
            }),
        );
        wb.ensure_hidden_sheet("Import Metadata");
        let summary = wb.add_sheet();
        wb.rename_sheet(summary, "Summary");
        sheets.set_embedded_mode(&mut cx, true);
        sheets.set_workbook(&mut cx, wb);
        sheets.set_read_only(&mut cx, true);
        assert!(!sheets.select_sheet_by_name(&mut cx, "_MailLinks"));
        let mut inner = sheets.borrow_mut().unwrap();
        assert_eq!(inner.wb.active, 1);
        assert!(inner.grid_rows() > 1250);
        assert_eq!(inner.tab_button(&cx, 0).text(), "Invoices");
        assert_eq!(inner.tab_button(&cx, 1).text(), "Summary");
        assert!(!inner.tab_id(&cx, 2).visible());
        let tab = inner.tab_button(&cx, 1).widget_uid();
        let click = cx
            .capture_actions(|cx| cx.widget_action(tab, ButtonAction::Clicked(Default::default())));
        inner.handle_event(&mut cx, &Event::Actions(click), &mut Scope::empty());
        assert_eq!(inner.wb.active, summary);
        assert!(inner.select_sheet_by_name(&mut cx, "invoices"));
        assert!(!inner.view.widget(&cx, ids!(disk_controls)).visible());
        inner.paste_clipboard(&mut cx, "blocked");
        assert_eq!(inner.wb.sheet().input((0, 0)), "");
        let uid = inner.grid(&cx).widget_uid();
        let event = cx.capture_actions(|cx| {
            cx.widget_action(
                uid,
                DataGridAction::CellClicked {
                    row: 1250,
                    col: 0,
                    modifiers: Default::default(),
                },
            )
        });
        let actions = cx.capture_actions(|cx| {
            inner.handle_event(cx, &Event::Actions(event), &mut Scope::empty())
        });
        drop(inner);
        assert!(
            matches!(sheets.actions(&actions).as_slice(), [MpSheetsAction::CellClicked {
            sheet, pos: (1250, 0), hyperlink: Some(link),
        }] if sheet == "Invoices" && link == "https://example.test/mail/42")
        );
        sheets.workbook_mut().unwrap().set_input((1, 1), "42");
        sheets.notify_workbook_changed(&mut cx);
        assert_eq!(sheets.workbook().unwrap().sheet().input((1, 1)), "42");
        sheets.set_read_only(&mut cx, false);
        let actions =
            cx.capture_actions(|cx| sheets.borrow_mut().unwrap().paste_clipboard(cx, "editable"));
        assert!(matches!(
            sheets.actions(&actions).as_slice(),
            [MpSheetsAction::WorkbookModified]
        ));
        assert_eq!(sheets.workbook().unwrap().sheet().input((0, 0)), "editable");
        for redo in [false, true] {
            let actions = cx.capture_actions(|cx| {
                let mut inner = sheets.borrow_mut().unwrap();
                if redo {
                    inner.redo(cx);
                } else {
                    inner.undo(cx);
                }
            });
            assert!(matches!(
                sheets.actions(&actions).as_slice(),
                [MpSheetsAction::WorkbookModified]
            ));
            assert_eq!(
                sheets.workbook().unwrap().sheet().input((0, 0)),
                if redo { "editable" } else { "" }
            );
        }
    }

    #[test]
    fn a_new_workbook_retires_the_grid_parts() {
        use a11y_tree::{mirror::Tree, Node, NodeId, Role};
        use makepad_platform::a11y::{semantic_rect, snapshot_rect};

        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.init_cx_os();
        let mut view = cx.with_vm(|vm| {
            makepad_widgets::script_mod(vm);
            crate::theme::install(vm);
            script_mod(vm);
            MpSheets::script_new_with_default(vm)
        });
        cx.a11y.set_consumers(a11y_tree::consumer::TEST);
        let window = WindowHandle::new(&mut cx);
        let window_uid = WidgetUid::new();
        let mut tree = Tree::new();
        let mut draw_a1 = |cx: &mut Cx, view: &mut MpSheets| {
            cx.a11y.begin_frame();
            let token = cx.a11y.begin_node(window_uid.0, None);
            cx.a11y.begin_window(window.window_id());
            draw_at(cx, view, dvec2(402.0, 794.0));
            cx.a11y.end_window();
            cx.a11y.end_node(token, Node { role: Role::Window, ..Default::default() }, Area::Empty);
            let mut a11y = std::mem::take(&mut cx.a11y);
            a11y.finish_frame(Area::Empty, |_| None, |area| snapshot_rect(&area, cx).map(semantic_rect),
                |_| None, |_, bytes| { tree.apply(a11y_tree::wire::decode_update(&bytes).unwrap()); });
            cx.a11y = a11y;

            let grid = NodeId::widget(view.grid(cx).widget_uid().0);
            tree.children(grid)
                .flat_map(|row| tree.children(row.id))
                .find(|node| node.role == Role::Cell && node.table.is_some_and(|t| (t.row, t.col) == (0, 0)))
                .expect("the grid publishes cell A1").id
        };

        let old = draw_a1(&mut cx, &mut view);
        assert!(cx.a11y.action_part_key(old).is_some(), "the original A1 accepts part actions");
        view.new_sheet_doc(&mut cx);
        assert_eq!(cx.a11y.action_part_key(old), None, "a new workbook retires A1 before redraw");
        let fresh = draw_a1(&mut cx, &mut view);
        assert_ne!(fresh, old, "the new workbook publishes a different id for A1");
        view.paste_clipboard(&mut cx, "edited");
        assert_eq!(view.wb.sheet().display((0, 0)), "edited", "the paste edits A1");
        assert_eq!(draw_a1(&mut cx, &mut view), fresh, "editing A1 preserves its published id");
    }

    /// Rotating the phone (or resizing the window) re-dimensions the chrome
    /// but never rewrites the formula field: an unfinished formula survives.
    #[test]
    fn layout_change_keeps_an_unfinished_formula() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.init_cx_os();
        let mut view = cx.with_vm(|vm| {
            makepad_widgets::script_mod(vm);
            crate::theme::install(vm);
            script_mod(vm);
            MpSheets::script_new_with_default(vm)
        });
        draw_at(&mut cx, &mut view, dvec2(402.0, 794.0));
        view.view.text_input(&mut cx, ids!(formula_input)).set_text(&mut cx, "=SUM(B4:B9");
        for size in [dvec2(892.0, 332.0), dvec2(1240.0, 800.0), dvec2(402.0, 794.0)] {
            draw_at(&mut cx, &mut view, size);
            assert_eq!(view.view.text_input(&mut cx, ids!(formula_input)).text(), "=SUM(B4:B9", "{size:?}");
        }
        assert!(view.chrome_mode.is_some_and(|(m, _)| m == ChromeMode::PhonePortrait));
    }

    fn drag(s0: Pos, s1: Pos, cur: Pos) -> (Pos, Pos) {
        MpSheets::fill_dest(&FillDrag { s0, s1, cur })
    }

    #[test]
    fn fill_down_extends_the_rows() {
        assert_eq!(drag((0, 0), (0, 0), (4, 0)), ((0, 0), (4, 0)));
        assert_eq!(drag((0, 1), (2, 1), (6, 1)), ((0, 1), (6, 1)));
    }

    #[test]
    fn fill_right_extends_the_columns() {
        assert_eq!(drag((0, 0), (0, 0), (0, 3)), ((0, 0), (0, 3)));
        assert_eq!(drag((1, 0), (1, 2), (1, 5)), ((1, 0), (1, 5)));
    }

    #[test]
    fn fill_picks_the_dominant_axis() {
        // five rows down, one column across: vertical wins
        assert_eq!(drag((0, 0), (0, 0), (5, 1)), ((0, 0), (5, 0)));
        // one row down, five columns across: horizontal wins
        assert_eq!(drag((0, 0), (0, 0), (1, 5)), ((0, 0), (0, 5)));
    }

    #[test]
    fn dragging_back_onto_the_source_is_a_no_op() {
        assert_eq!(drag((2, 2), (2, 2), (2, 2)), ((2, 2), (2, 2)));
    }

    #[test]
    fn fill_upwards_extends_above_the_source() {
        assert_eq!(drag((5, 0), (5, 0), (2, 0)), ((2, 0), (5, 0)));
    }
}
