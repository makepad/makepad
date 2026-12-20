//! Printers & Scanners: the default printer, the printers the desktop knows
//! or has found, adding one by address, and the print queue. The window
//! manager owns the queue; this page shows its status and sends actions.

use super::hardware::{BLUE, GRAY, GREEN, ORANGE};
use super::{Model, Out};
use makepad_wm_api::os_settings::*;
use makepad_widgets::*;

/// One row of the page's list.
#[derive(Clone, Debug, PartialEq)]
pub enum Row {
    Default,
    /// The add-by-address form; it stays at one place so what is typed stays.
    Add,
    Note(String),
    Certificate,
    Heading(&'static str),
    Printer(String),
    Job(u64),
    ClearFinished,
}

/// What the page keeps between snapshots.
#[derive(Default)]
pub struct PageState {
    address: String,
    raw: bool,
    /// The rows as last drawn: an action is read against these.
    rows: Vec<Row>,
}

pub fn rows(status: &PrintStatus) -> Vec<Row> {
    let mut rows = vec![Row::Default, Row::Add];
    if !status.message.is_empty() {
        rows.push(Row::Note(status.message.clone()));
    }
    if status.certificate.is_some() {
        rows.push(Row::Certificate);
    }
    rows.push(Row::Heading("Printers"));
    if status.printers.is_empty() {
        rows.push(Row::Note(
            if !status.loaded {
                "Reading the printer list\u{2026}"
            } else if status.discovering {
                "Looking for printers on this network\u{2026}"
            } else {
                "No printers yet. Add one by its address above."
            }
            .into(),
        ));
    }
    // the person's own first, then what was found
    rows.extend(status.printers.iter().filter(|p| p.saved).map(|p| Row::Printer(p.id.clone())));
    rows.extend(status.printers.iter().filter(|p| !p.saved).map(|p| Row::Printer(p.id.clone())));
    rows.push(Row::Heading("Print Queue"));
    if status.jobs.is_empty() {
        rows.push(Row::Note("Nothing is waiting to print.".into()));
    }
    rows.extend(status.jobs.iter().map(|j| Row::Job(j.id)));
    if status.jobs.iter().any(|j| !j.active) {
        rows.push(Row::ClearFinished);
    }
    rows
}

/// The status badge of a printer.
pub fn badge(printer: &PrinterRow) -> (String, u32) {
    let (text, color) = match printer.condition {
        PrinterCondition::Idle => ("Ready", GREEN),
        PrinterCondition::Printing => ("Printing", BLUE),
        PrinterCondition::Stopped => ("Stopped", ORANGE),
        PrinterCondition::Attention => ("Needs attention", ORANGE),
        PrinterCondition::Unknown if printer.saved => ("Not checked", GRAY),
        PrinterCondition::Unknown => ("Found", GRAY),
    };
    (text.into(), color)
}

pub fn ink_pill(ink: &InkLevel) -> (String, u32) {
    let text = match ink.percent {
        p if p < 0 => ink.name.clone(),
        p if ink.low => format!("{} {p}% \u{00b7} low", ink.name),
        p => format!("{} {p}%", ink.name),
    };
    (text, ink.color)
}

fn link_name(link: PrinterLink) -> &'static str {
    match link {
        PrinterLink::Network => "IPP",
        PrinterLink::Raw => "Raw 9100",
        PrinterLink::Usb => "USB",
    }
}

fn detail_line(printer: &PrinterRow) -> String {
    let mut line = link_name(printer.link).to_string();
    if printer.secure {
        line.push_str(" over TLS");
    }
    for part in [&printer.detail, &printer.status, &printer.uri] {
        if !part.is_empty() {
            line.push_str(" \u{00b7} ");
            line.push_str(part);
        }
    }
    line
}

/// A fingerprint as people compare them.
fn short_hex(hex: &str) -> String {
    let pairs: Vec<&str> = (0..hex.len() / 2).filter_map(|i| hex.get(i * 2..i * 2 + 2)).collect();
    pairs.join(":")
}

fn color(rgb: u32) -> Vec4f {
    let part = |shift: u32| ((rgb >> shift) & 0xff) as f32 / 255.0;
    vec4(part(16), part(8), part(0), 1.0)
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawPill {
    #[deref]
    draw_super: DrawQuad,
    #[live]
    color: Vec4f,
    #[live]
    radius: f32,
}

const PILL_HEIGHT: f64 = 20.0;
const PILL_GAP: f64 = 6.0;
const PILL_PAD: f64 = 8.0;
const DOT: f64 = 8.0;

/// Coloured-dot pills (ink levels, a printer's state), as many as there are,
/// wrapping onto further lines.
#[derive(Script, ScriptHook, Widget)]
pub struct Pills {
    #[uid]
    uid: WidgetUid,
    #[source]
    source: ScriptObjectRef,
    #[walk]
    walk: Walk,
    #[redraw]
    #[live]
    draw: DrawPill,
    #[live]
    draw_text: DrawText,
    #[live]
    fill: Vec4f,
    #[rust]
    pills: Vec<(String, u32)>,
}

impl Pills {
    pub fn set_pills(&mut self, pills: Vec<(String, u32)>) {
        self.pills = pills;
    }

    fn quad(&mut self, cx: &mut Cx2d, rect: Rect, color: Vec4f, radius: f64) {
        self.draw.color = color;
        self.draw.radius = radius as f32;
        self.draw.draw_abs(cx, rect);
    }
}

impl Widget for Pills {
    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
        let width = cx.peek_walk_turtle(walk).size.x;
        let width = if width.is_finite() && width > 0.0 { width } else { 320.0 };
        // where each pill goes, to know the height before drawing
        let mut places = Vec::with_capacity(self.pills.len());
        let (mut x, mut y) = (0.0, 0.0);
        for (text, _) in &self.pills {
            let text_width = self.draw_text.prepare_single_line_run(cx, text).map_or(0.0, |r| r.width_in_lpxs as f64);
            let w = (text_width + DOT + PILL_PAD * 2.0 + 5.0).min(width);
            if x > 0.0 && x + w > width {
                x = 0.0;
                y += PILL_HEIGHT + PILL_GAP;
            }
            places.push((x, y, w));
            x += w + PILL_GAP;
        }
        let height = if places.is_empty() { 0.0 } else { y + PILL_HEIGHT };
        let rect = cx.walk_turtle(Walk { height: Size::Fixed(height), ..walk });
        let pills = std::mem::take(&mut self.pills);
        for ((text, rgb), (x, y, w)) in pills.iter().zip(places) {
            let pos = rect.pos + dvec2(x, y);
            self.quad(cx, Rect { pos, size: dvec2(w, PILL_HEIGHT) }, self.fill, PILL_HEIGHT * 0.5);
            let dot = Rect { pos: pos + dvec2(PILL_PAD, (PILL_HEIGHT - DOT) * 0.5), size: dvec2(DOT, DOT) };
            // a ring keeps black ink visible on a dark pill, yellow on a light one
            let ring = Rect { pos: dot.pos - dvec2(1.0, 1.0), size: dot.size + dvec2(2.0, 2.0) };
            let mut edge = self.draw_text.color;
            edge.w = 0.35;
            self.quad(cx, ring, edge, DOT * 0.5 + 1.0);
            self.quad(cx, dot, color(*rgb), DOT * 0.5);
            // centred on the ink, as a label beside a dot reads
            let line = self.draw_text.layout(cx, 0.0, 0.0, None, false, Align::default(), text);
            let top = (PILL_HEIGHT - line.size_in_lpxs.height as f64) * 0.5 + line.ink_center_offset_in_lpxs() as f64;
            self.draw_text.draw_abs(cx, pos + dvec2(PILL_PAD + DOT + 5.0, top), text);
        }
        self.pills = pills;
        DrawStep::done()
    }
}

fn set_button(item: &WidgetRef, cx: &mut Cx, id: &[LiveId], shown: bool) {
    item.widget(cx, id).set_visible(cx, shown);
}

/// Fills the page's list.
pub fn draw_list(cx: &mut Cx2d, scope: &mut Scope, list: &mut PortalList, model: &Model, state: &mut PageState) {
    let status = &model.print;
    state.rows = rows(status);
    list.set_item_range(cx, 0, state.rows.len());
    while let Some(at) = list.next_visible_item(cx) {
        let Some(row) = state.rows.get(at) else { continue };
        let item = match row {
            Row::Default => {
                let item = list.item(cx, at, id!(DefaultRow));
                let saved: Vec<&PrinterRow> = status.printers.iter().filter(|p| p.saved).collect();
                let labels: Vec<String> = if saved.is_empty() {
                    vec!["None".into()]
                } else {
                    saved.iter().map(|p| p.name.clone()).collect()
                };
                let choice = item.drop_down(cx, ids!(choice));
                choice.set_labels(cx, labels);
                choice.set_selected_item(cx, saved.iter().position(|p| p.is_default).unwrap_or(0));
                item
            }
            Row::Add => {
                let item = list.item(cx, at, id!(AddRow));
                let input = item.text_input(cx, ids!(address));
                if input.text() != state.address {
                    input.set_text(cx, &state.address);
                }
                item.check_box(cx, ids!(raw)).set_active(cx, state.raw, Animate::No);
                item
            }
            Row::Note(text) => {
                let item = list.item(cx, at, id!(NoteRow));
                item.label(cx, ids!(text)).set_text(cx, text);
                item
            }
            Row::Heading(text) => {
                let item = list.item(cx, at, id!(HeadingRow));
                item.label(cx, ids!(text)).set_text(cx, text);
                item
            }
            Row::Certificate => {
                let item = list.item(cx, at, id!(CertificateRow));
                if let Some(warning) = &status.certificate {
                    let text = format!(
                        "{} showed a different certificate than before. Trust it only if you replaced or reset that printer.\nWas {}\nNow {}",
                        warning.host_port,
                        short_hex(&warning.old_hex),
                        short_hex(&warning.new_hex),
                    );
                    item.label(cx, ids!(text)).set_text(cx, &text);
                }
                item
            }
            Row::Printer(id) => {
                let item = list.item(cx, at, id!(PrinterCard));
                if let Some(printer) = status.printers.iter().find(|p| &p.id == id) {
                    let name = if printer.is_default { format!("{} (default)", printer.name) } else { printer.name.clone() };
                    item.label(cx, ids!(name)).set_text(cx, &name);
                    item.label(cx, ids!(detail)).set_text(cx, &detail_line(printer));
                    if let Some(mut pills) = item.widget(cx, ids!(state)).borrow_mut::<Pills>() {
                        pills.set_pills(vec![badge(printer)]);
                    }
                    item.widget(cx, ids!(ink_box)).set_visible(cx, !printer.inks.is_empty());
                    if let Some(mut pills) = item.widget(cx, ids!(inks)).borrow_mut::<Pills>() {
                        pills.set_pills(printer.inks.iter().map(ink_pill).collect());
                    }
                    item.widget(cx, ids!(pin_box)).set_visible(cx, !printer.pin.is_empty());
                    let pin = format!("Pinned certificate (SHA-256) {}", short_hex(&printer.pin));
                    item.label(cx, ids!(pin)).set_text(cx, &pin);
                    set_button(&item, cx, ids!(keep), !printer.saved);
                    set_button(&item, cx, ids!(set_default), printer.saved && !printer.is_default);
                    set_button(&item, cx, ids!(test), printer.saved);
                    set_button(&item, cx, ids!(remove), printer.saved);
                }
                item
            }
            Row::Job(id) => {
                let item = list.item(cx, at, id!(JobCard));
                if let Some(job) = status.jobs.iter().find(|j| j.id == *id) {
                    item.label(cx, ids!(name)).set_text(cx, &job.title);
                    let mut line = job.state.clone();
                    for part in [&job.printer, &job.detail] {
                        if !part.is_empty() {
                            line.push_str(" \u{00b7} ");
                            line.push_str(part);
                        }
                    }
                    item.label(cx, ids!(detail)).set_text(cx, &line);
                    set_button(&item, cx, ids!(cancel), job.active);
                }
                item
            }
            Row::ClearFinished => list.item(cx, at, id!(ClearRow)),
        };
        item.draw_all(cx, scope);
    }
}

pub fn actions(view: &View, cx: &mut Cx, actions: &Actions, model: &Model, state: &mut PageState) -> Vec<Out> {
    let mut out = Vec::new();
    let list = view.portal_list(cx, ids!(printer_list));
    for (at, item) in list.items_with_actions(actions).iter() {
        let Some(row) = state.rows.get(*at).cloned() else { continue };
        let clicked = |cx: &mut Cx, id: &[LiveId]| item.button(cx, id).clicked(actions);
        match row {
            Row::Default => {
                if let Some(choice) = item.drop_down(cx, ids!(choice)).changed(actions) {
                    if let Some(printer) = model.print.printers.iter().filter(|p| p.saved).nth(choice) {
                        out.push(PrintAction::SetDefault { printer: printer.id.clone() });
                    }
                }
            }
            Row::Add => {
                let input = item.text_input(cx, ids!(address));
                if let Some(text) = input.changed(actions) {
                    state.address = text;
                }
                if let Some(raw) = item.check_box(cx, ids!(raw)).changed(actions) {
                    state.raw = raw;
                }
                let entered = input.returned(actions).is_some();
                if (entered || clicked(cx, ids!(add))) && !state.address.trim().is_empty() {
                    let address = std::mem::take(&mut state.address).trim().to_string();
                    input.set_text(cx, "");
                    out.push(PrintAction::AddPrinter { address, raw: state.raw });
                }
            }
            Row::Certificate => {
                if clicked(cx, ids!(trust)) {
                    if let Some(warning) = &model.print.certificate {
                        out.push(PrintAction::TrustCertificate {
                            host_port: warning.host_port.clone(),
                            new_hex: warning.new_hex.clone(),
                        });
                    }
                }
            }
            Row::Printer(id) => {
                if clicked(cx, ids!(keep)) {
                    out.push(PrintAction::Keep { printer: id.clone() });
                }
                if clicked(cx, ids!(set_default)) {
                    out.push(PrintAction::SetDefault { printer: id.clone() });
                }
                if clicked(cx, ids!(test)) {
                    out.push(PrintAction::TestPage { printer: id.clone() });
                }
                if clicked(cx, ids!(remove)) {
                    out.push(PrintAction::Remove { printer: id });
                }
            }
            Row::Job(job) => {
                if clicked(cx, ids!(cancel)) {
                    out.push(PrintAction::Cancel { job });
                }
            }
            Row::ClearFinished => {
                if clicked(cx, ids!(clear)) {
                    out.push(PrintAction::ClearFinished);
                }
            }
            Row::Note(_) | Row::Heading(_) => {}
        }
    }
    out.into_iter().map(Out::Print).collect()
}

script_mod! {
    use mod.prelude.widgets.*
    use mod.widgets.*

    set_type_default() do #(DrawPill::script_shader(vm)){
        ..mod.draw.DrawQuad
        color: #000
        radius: 0.0
        pixel: fn(){
            let sdf = Sdf2d.viewport(self.pos * self.rect_size)
            sdf.box(0.0, 0.0, self.rect_size.x, self.rect_size.y, max(self.radius * 0.5, 0.25))
            sdf.fill(self.color)
            return sdf.result
        }
    }
    mod.widgets.PillsBase = #(Pills::register_widget(vm))
    mod.widgets.Pills = set_type_default() do mod.widgets.PillsBase{
        width: Fill height: Fit
        fill: theme.color_surface_container_high
        draw_text +: {color: theme.color_text text_style: theme.font_regular{font_size: 9}}
    }

    // a row of the list, with the room under it
    let Item = View{
        width: Fill height: Fit
        flow: Down
        // the right side keeps clear of the scroll bar
        padding: Inset{right: 14 bottom: 8}
    }

    mod.widgets.PrintersList = PortalList{
        width: Fill height: Fill
        DefaultRow := Item{
            SettingsCard{
                SettingsRow{
                    SettingsText{text: "Default printer"}
                    choice := DropDown{width: 220 labels: ["None"]}
                }
            }
        }
        AddRow := Item{
            SettingsCard{
                SettingsRow{
                    View{
                        width: Fill height: Fit flow: Down spacing: 4
                        SettingsText{text: "Add Printer by IP / Raw 9100\u{2026}"}
                        address := TextInput{width: Fill empty_text: "192.0.2.20, host:port or ipp:// address"}
                    }
                }
                SettingsRow{
                    raw := CheckBox{text: "Raw 9100 (no status)"}
                    View{width: Fill height: 1}
                    add := Button{text: "Add"}
                }
            }
        }
        NoteRow := Item{
            padding: Inset{left: 4 right: 18 bottom: 8}
            text := SettingsNote{}
        }
        HeadingRow := Item{
            padding: Inset{right: 14 bottom: 4}
            text := SettingsHeading{}
        }
        CertificateRow := Item{
            SettingsCard{
                SettingsRow{text := SettingsText{}}
                SettingsRow{
                    View{width: Fill height: 1}
                    trust := Button{text: "Trust New Certificate"}
                }
            }
        }
        PrinterCard := Item{
            SettingsCard{
                SettingsRow{
                    View{
                        width: Fill height: Fit flow: Down spacing: 2
                        name := SettingsText{}
                        detail := SettingsNote{}
                    }
                    state := Pills{width: 130}
                }
                ink_box := SettingsRow{inks := Pills{}}
                pin_box := SettingsRow{pin := SettingsNote{}}
                SettingsRow{
                    flow: Right{wrap: true} spacing: 8 wrap_spacing: 6
                    keep := Button{text: "Add"}
                    set_default := ButtonFlat{text: "Set as Default"}
                    test := ButtonFlat{text: "Print Test Page"}
                    remove := ButtonFlat{text: "Remove"}
                }
            }
        }
        JobCard := Item{
            SettingsCard{
                SettingsRow{
                    View{
                        width: Fill height: Fit flow: Down spacing: 2
                        name := SettingsText{}
                        detail := SettingsNote{}
                    }
                    cancel := Button{text: "Cancel"}
                }
            }
        }
        ClearRow := Item{
            View{
                width: Fill height: Fit flow: Right align: Align{y: 0.5}
                View{width: Fill height: 1}
                clear := ButtonFlat{text: "Clear Finished"}
            }
        }
    }
}
