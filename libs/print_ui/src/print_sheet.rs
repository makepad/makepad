//! `PrintSheet{}`: a frosted modal with the page preview beside (or, in a
//! narrow window, above) the options.

use crate::controls::{is_narrow, paper_label, Phase, PrintBackend, PrintSettings, Session};
use crate::preview::{self, Done, Job, PagePixels};
use crate::{PrintRequest, SourceKind};
use makepad_print::{config, DuplexMode, Orientation, PaperSize, PrintError, PrintTicket, PrintWorker, ScaleMode};
use makepad_widgets::makepad_platform::thread::{ThreadOptions, ToUIReceiver};
use makepad_widgets::*;
use std::path::PathBuf;
use std::sync::{mpsc, Arc};

/// Register the sheet from inside an app's `script_mod!`:
/// `mod.widgets.PrintSheetRegistered = #(makepad_print_ui::register(vm))`.
pub fn register(vm: &mut ScriptVm) -> bool {
    script_mod(vm);
    true
}

const PILLS: &[&[LiveId]] = &[
    ids!(pill0), ids!(pill1), ids!(pill2), ids!(pill3), ids!(pill4), ids!(pill5), ids!(pill6), ids!(pill7),
];
const BAR_WIDTH: f64 = 30.0;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    let Text = Label{
        width: Fit height: Fit
        draw_text +: {color: theme.color_text text_style: theme.font_regular{font_size: 9.5}}
    }
    let Meta = Text{draw_text +: {color: theme.color_text_meta text_style: theme.font_regular{font_size: 8.5}}}
    let Row = View{width: Fill height: Fit flow: Right spacing: 8 align: Align{y: 0.5}}
    let Name = Text{width: 84}
    let Pick = DropDown{width: Fill height: 28 margin: 0}
    let Push = Button{height: 28 margin: 0 padding: Inset{left: 12 right: 12}}
    let Rule = SolidView{width: Fill height: 1 draw_bg +: {color: theme.color_bevel_outset_2}}

    let Pill = RoundedView{
        visible: false
        width: Fit height: 22 flow: Right spacing: 5 align: Align{y: 0.5}
        padding: Inset{left: 8 right: 8}
        draw_bg +: {color: theme.color_inset border_radius: 6.0}
        dot := RoundedView{
            width: 8 height: 8
            draw_bg +: {
                tint: instance(#888)
                pixel: fn() {
                    let sdf = Sdf2d.viewport(self.pos * self.rect_size)
                    sdf.circle(4.0, 4.0, 3.5)
                    sdf.fill_keep(self.tint)
                    sdf.stroke(vec4(0.6, 0.6, 0.6, 1.0), 1.0)
                    return sdf.result
                }
            }
        }
        name := Meta{padding: 0 draw_text +: {color: theme.color_text}}
        track := RoundedView{
            width: 30 height: 5 flow: Right
            draw_bg +: {color: theme.color_bevel_outset_2 border_radius: 2.0}
            fill := RoundedView{
                width: 0 height: 5
                draw_bg +: {
                    tint: instance(#888)
                    pixel: fn() {
                        let sdf = Sdf2d.viewport(self.pos * self.rect_size)
                        sdf.box(0.5, 0.5, self.rect_size.x - 1.0, self.rect_size.y - 1.0, 2.0)
                        sdf.fill_keep(self.tint)
                        sdf.stroke(vec4(0.6, 0.6, 0.6, 1.0), 1.0)
                        return sdf.result
                    }
                }
            }
        }
    }

    /** The toolbar's printer glyph, inked like the text beside it. */
    mod.widgets.PrintIcon = Icon{
        icon_walk: Walk{width: 15 height: 15}
        draw_icon +: {
            svg: crate_resource("self://resources/print.svg")
            color: theme.color_text
        }
    }

    mod.widgets.PrintSheetBase = #(PrintSheet::register_widget(vm))

    mod.widgets.PrintSheet = set_type_default() do mod.widgets.PrintSheetBase{
        // Takes no room in its parent: the modal draws over the window.
        width: 0 height: 0

        modal := BlurModal{
            content := View{
                width: Fit height: Fit
                card := RoundedShadowView{
                    width: 880 height: 620 flow: Down spacing: 0 padding: 0
                    draw_bg +: {
                        color: theme.color_bg_app
                        border_radius: 10.0
                        shadow_color: #x00000055
                        shadow_radius: 16.0
                        shadow_offset: vec2(0.0, 5.0)
                    }

                    head := View{
                        width: Fill height: 44 flow: Right spacing: 8 align: Align{y: 0.5}
                        padding: Inset{left: 16 right: 8}
                        title := Text{
                            width: Fill max_lines: 1 text_overflow: TextOverflow.Ellipsis
                            draw_text +: {text_style: theme.font_bold{font_size: 11}}
                        }
                        close_btn := ButtonFlatter{width: 28 height: 28 margin: 0 text: "×"}
                    }
                    Rule{}

                    body := ScrollYView{
                        width: Fill height: Fill flow: Right

                        preview_pane := View{
                            width: Fill height: Fill flow: Down spacing: 8 padding: 12
                            align: Align{x: 0.5}
                            well := RoundedView{
                                width: Fill height: Fill align: Align{x: 0.5 y: 0.5} padding: 10
                                draw_bg +: {color: theme.color_bg_container border_radius: 6.0}
                                page := Image{width: Fill height: Fill fit: ImageFit.Smallest}
                                preview_note := Meta{text: "Rendering…"}
                            }
                            pager := View{
                                width: Fill height: Fit flow: Right spacing: 10
                                align: Align{x: 0.5 y: 0.5}
                                prev_btn := Push{width: 30 height: 24 text: "‹"}
                                page_label := Text{text: "Page 1 of 1"}
                                next_btn := Push{width: 30 height: 24 text: "›"}
                            }
                            preview_info := Meta{}
                        }

                        controls := ScrollYView{
                            width: 360 height: Fill flow: Down spacing: 9
                            padding: Inset{left: 14 right: 16 top: 14 bottom: 14}

                            printer_row := Row{Name{text: "Printer"} printer := Pick{}}
                            supplies := View{
                                visible: false
                                width: Fill height: Fit flow: Right{wrap: true} spacing: 5 wrap_spacing: 5
                                align: Align{y: 0.5}
                                pill0 := Pill{} pill1 := Pill{} pill2 := Pill{} pill3 := Pill{}
                                pill4 := Pill{} pill5 := Pill{} pill6 := Pill{} pill7 := Pill{}
                                more_pills := Meta{visible: false}
                            }
                            certificate := Meta{visible: false width: Fill}

                            trust := RoundedView{
                                visible: false
                                width: Fill height: Fit flow: Down spacing: 8 padding: 10
                                draw_bg +: {
                                    color: theme.color_inset
                                    border_radius: 6.0
                                    border_size: 1.5
                                    border_color: theme.color_warning
                                }
                                Text{
                                    width: Fill text: "The printer's certificate changed"
                                    draw_text +: {text_style: theme.font_bold{font_size: 9.5}}
                                }
                                trust_detail := Meta{width: Fill draw_text +: {color: theme.color_text}}
                                Row{
                                    View{width: Fill height: 1}
                                    refuse_btn := Push{text: "Cancel"}
                                    trust_btn := ButtonPrimary{height: 28 margin: 0 text: "Trust & Print"}
                                }
                            }

                            copies_row := Row{
                                Name{text: "Copies"}
                                fewer_btn := Push{width: 30 text: "−"}
                                copies := Text{width: 28 align: Align{x: 0.5} text: "1"}
                                more_btn := Push{width: 30 text: "+"}
                            }
                            pages_row := Row{
                                Name{text: "Pages"}
                                pages_mode := Pick{width: 90 labels: ["All" "Range"]}
                                pages_input := TextInput{
                                    visible: false
                                    width: Fill height: 28 margin: 0 empty_text: "1-3, 5"
                                }
                            }
                            pages_error := Meta{visible: false width: Fill draw_text +: {color: theme.color_error}}
                            paper_row := Row{Name{text: "Paper size"} paper := Pick{}}
                            orientation_row := Row{
                                Name{text: "Orientation"}
                                orientation := Pick{labels: ["Portrait" "Landscape"]}
                            }
                            duplex_row := Row{
                                Name{text: "Two-sided"}
                                duplex := Pick{labels: ["Off" "Long edge" "Short edge"]}
                            }
                            color_row := Row{Name{text: "Color"} color := Pick{labels: ["Color" "Black & White"]}}
                            scale_row := Row{Name{text: "Scale"} scale := Pick{}}
                        }
                    }

                    Rule{}
                    footer := View{
                        width: Fill height: 52 flow: Right spacing: 8 align: Align{y: 0.5}
                        padding: Inset{left: 12 right: 12}
                        save_btn := Push{text: "Save as PDF…"}
                        status := Meta{width: Fill max_lines: 1 text_overflow: TextOverflow.Ellipsis}
                        progress := LoadingSpinner{visible: false width: 16 height: 16}
                        cancel_btn := Push{text: "Cancel"}
                        print_btn := ButtonPrimary{height: 28 margin: 0 padding: Inset{left: 18 right: 18} text: "Print"}
                    }
                }
            }
        }
    }
}

/// What the sheet tells its app.
#[derive(Clone, Debug, Default)]
pub enum PrintSheetAction {
    /// The printer accepted the job; the sheet has closed.
    Sent,
    /// Save as PDF finished; the sheet has closed.
    Saved(PathBuf),
    /// [`PrintRequest::host_saves`]: the app writes the PDF. The sheet has closed.
    SaveInHost,
    Closed,
    #[default]
    None,
}

struct Opening {
    kind: SourceKind,
    papers: Vec<PaperSize>,
    title: String,
    host_saves: bool,
    save_dir: Option<PathBuf>,
}

#[derive(Script, ScriptHook, Widget)]
pub struct PrintSheet {
    #[source]
    source: ScriptObjectRef,
    #[deref]
    view: View,

    #[rust]
    opening: Option<Opening>,
    #[rust]
    session: Session,
    #[rust]
    settings: PrintSettings,
    #[rust]
    worker: Option<mpsc::Sender<(u64, Job)>>,
    #[rust]
    results: ToUIReceiver<Done>,
    /// Counts openings, so work from an earlier one is dropped.
    #[rust]
    epoch: u64,
    #[rust]
    generation: u64,
    #[rust]
    index: u32,
    #[rust]
    selected_pages: u32,
    #[rust]
    total_pages: u32,
    #[rust]
    texture: Option<Texture>,
    #[rust]
    preview_error: Option<String>,
    #[rust]
    notice: Option<String>,
    #[rust]
    saving: bool,
    #[rust]
    dialog: Option<LiveId>,
    #[rust]
    narrow: Option<bool>,
}

impl PrintSheet {
    pub fn is_open(&self) -> bool {
        self.opening.is_some()
    }

    /// Replace the printer connection (tests and previews).
    pub fn set_backend(&mut self, backend: Box<dyn PrintBackend>) {
        self.session.set_backend(backend);
    }

    pub fn session(&self) -> &Session {
        &self.session
    }

    pub fn settings(&self) -> &PrintSettings {
        &self.settings
    }

    pub fn title(&self) -> Option<&str> {
        self.opening.as_ref().map(|o| o.title.as_str())
    }

    pub fn open(&mut self, cx: &mut Cx, request: PrintRequest) {
        if let Err(why) = self.start_worker(cx) {
            error!("print sheet: {why}");
            return;
        }
        if !self.session.has_backend() {
            match PrintWorker::start(config::config_dir(), Arc::new(SignalToUI::set_ui_signal)) {
                Ok(worker) => self.session.set_backend(Box::new(worker)),
                Err(error) => error!("print sheet: cannot start the print queue: {error}"),
            }
        }
        let kind = request.source.kind();
        let paper = if request.papers.contains(&request.paper) {
            request.paper
        } else {
            request.papers.first().copied().unwrap_or_default()
        };
        self.settings = PrintSettings { paper, orientation: request.orientation, ..PrintSettings::default() };
        self.opening = Some(Opening {
            kind, papers: request.papers, title: request.title, host_saves: request.host_saves,
            save_dir: request.save_dir,
        });
        self.epoch += 1;
        (self.index, self.selected_pages, self.total_pages) = (0, 0, 0);
        self.preview_error = None;
        self.notice = None;
        self.saving = false;
        self.dialog = None;
        self.texture = None;
        self.session.open();
        self.session.poll();
        self.post(Job::Open(request.source));

        let opening = self.opening.as_ref().unwrap();
        let title = format!("Print — {}", opening.title);
        let papers = opening.papers.iter().map(|p| paper_label(*p)).collect();
        let mut scales = vec!["Fit".to_string(), "Fill".into(), "100%".into()];
        if kind == SourceKind::Image {
            scales.push("Borderless".into());
        }
        self.view.label(cx, ids!(title)).set_text(cx, &title);
        self.view.drop_down(cx, ids!(paper)).set_labels(cx, papers);
        self.view.drop_down(cx, ids!(scale)).set_labels(cx, scales);
        let paper_index = self.opening.as_ref().unwrap().papers.iter().position(|p| *p == paper).unwrap_or(0);
        self.view.drop_down(cx, ids!(paper)).set_selected_item(cx, paper_index);
        self.view.drop_down(cx, ids!(scale)).set_selected_item(cx, 0);
        self.view.drop_down(cx, ids!(orientation))
            .set_selected_item(cx, (self.settings.orientation == Orientation::Landscape) as usize);
        self.view.drop_down(cx, ids!(duplex)).set_selected_item(cx, 0);
        self.view.drop_down(cx, ids!(color)).set_selected_item(cx, 0);
        self.view.drop_down(cx, ids!(pages_mode)).set_selected_item(cx, 0);
        self.view.text_input(cx, ids!(pages_input)).set_text(cx, "");
        self.view.image(cx, ids!(page)).set_texture(cx, None);
        self.view.modal(cx, ids!(modal)).open(cx);
        self.sync(cx);
        self.request_preview();
    }

    pub fn close(&mut self, cx: &mut Cx) {
        if self.opening.take().is_none() {
            return;
        }
        self.session.close();
        self.epoch += 1;
        self.post(Job::Close);
        self.texture = None;
        self.view.image(cx, ids!(page)).set_texture(cx, None);
        self.view.modal(cx, ids!(modal)).close(cx);
        self.view.redraw(cx);
    }

    fn start_worker(&mut self, cx: &mut Cx) -> Result<(), String> {
        if self.worker.is_some() {
            return Ok(());
        }
        let (sender, jobs) = mpsc::channel();
        let done = self.results.sender();
        let options = ThreadOptions { name: Some("print-preview".into()), ..Default::default() };
        cx.thread_spawner()
            .spawn_worker(options, move || preview::run(jobs, done))
            .map_err(|e| format!("cannot start the preview worker: {e:?}"))?
            .detach();
        self.worker = Some(sender);
        Ok(())
    }

    fn post(&mut self, job: Job) {
        if self.worker.as_ref().is_some_and(|w| w.send((self.epoch, job)).is_err()) {
            self.worker = None;
            self.notice = Some("The preview stopped; close and print again".into());
        }
    }

    /// The options that decide what is printed, for preview and Save as PDF.
    fn layout_ticket(&self) -> Result<PrintTicket, String> {
        let mut ticket = self.settings.ticket("", 0)?;
        if self.session.saving_as_pdf() {
            ticket.color_mode = makepad_print::ColorMode::Color;
            ticket.duplex = DuplexMode::OneSided;
            ticket.copies = 1;
        }
        Ok(ticket)
    }

    /// Save as PDF keeps a fixed PDF's own page sizes.
    fn own_paper(&self) -> bool {
        self.session.saving_as_pdf() && self.opening.as_ref().is_some_and(|o| o.kind == SourceKind::Pdf)
    }

    fn request_preview(&mut self) {
        if !self.is_open() {
            return;
        }
        // An unfinished page range keeps the last page on show.
        let Ok(ticket) = self.layout_ticket() else { return };
        self.generation += 1;
        let (open, generation, index, own_paper) = (self.epoch, self.generation, self.index, self.own_paper());
        self.post(Job::Preview { open, generation, ticket, index, own_paper });
    }

    fn show_page(&mut self, cx: &mut Cx, page: PagePixels) {
        let texture = Texture::new_with_format(cx, TextureFormat::VecBGRAu8_32 {
            width: page.width,
            height: page.height,
            data: Some(page.pixels),
            updated: TextureUpdated::Full,
        });
        self.view.image(cx, ids!(page)).set_texture(cx, Some(texture.clone()));
        self.texture = Some(texture);
    }

    fn drain(&mut self, cx: &mut Cx) {
        let mut changed = false;
        while let Ok(done) = self.results.try_recv() {
            match done {
                Done::Preview { open, generation, result } if open == self.epoch && generation == self.generation => {
                    match result {
                        Ok(preview) => {
                            (self.index, self.selected_pages, self.total_pages) =
                                (preview.index, preview.selected, preview.total);
                            self.preview_error = None;
                            self.show_page(cx, preview.page);
                        }
                        Err(why) => {
                            self.preview_error = Some(why);
                            self.texture = None;
                            self.view.image(cx, ids!(page)).set_texture(cx, None);
                        }
                    }
                    changed = true;
                }
                Done::Document { open, ticket, result } if open == self.epoch => {
                    // Cancel while preparing leaves nothing to send.
                    if self.session.phase == Phase::Preparing {
                        match (result, self.opening.as_ref()) {
                            (Ok(document), Some(opening)) => self.session.submit(&opening.title, ticket, document),
                            (Err(why), _) => self.session.phase = Phase::Failed(why),
                            _ => {}
                        }
                        changed = true;
                    }
                }
                Done::Saved { open, result } if open == self.epoch => {
                    self.saving = false;
                    match result {
                        Ok(path) => {
                            self.finish(cx, PrintSheetAction::Saved(path));
                            return;
                        }
                        Err(why) => self.notice = Some(why),
                    }
                    changed = true;
                }
                _ => {}
            }
        }
        if self.session.poll() {
            changed = true;
        }
        if self.is_open() && self.session.phase == Phase::Sent {
            self.finish(cx, PrintSheetAction::Sent);
        } else if changed && self.is_open() {
            self.sync(cx);
        }
    }

    fn finish(&mut self, cx: &mut Cx, action: PrintSheetAction) {
        self.close(cx);
        cx.widget_action(self.widget_uid(), action);
    }

    fn print(&mut self, cx: &mut Cx) {
        if self.session.saving_as_pdf() || !matches!(self.session.phase, Phase::Ready | Phase::Failed(_)) {
            return;
        }
        let Some(printer) = self.session.selected().map(|p| p.id.clone()) else { return };
        match self.settings.ticket(&printer, self.total_pages) {
            Ok(ticket) => {
                self.notice = None;
                self.session.phase = Phase::Preparing;
                let open = self.epoch;
                self.post(Job::Document { open, ticket });
            }
            Err(why) => self.notice = Some(why),
        }
        self.sync(cx);
    }

    fn save(&mut self, cx: &mut Cx) {
        if self.saving {
            return;
        }
        let Some(opening) = self.opening.as_ref() else { return };
        if opening.host_saves {
            self.finish(cx, PrintSheetAction::SaveInHost);
            return;
        }
        let stem = opening.title.rsplit_once('.').map_or(opening.title.as_str(), |(stem, _)| stem);
        let stem = stem.replace(['/', '\\', ':'], " ");
        let name = if stem.trim().is_empty() { "Document.pdf".into() } else { format!("{stem}.pdf") };
        let id = LiveId(self.widget_uid().0 ^ live_id!(print_sheet_save).0);
        let mut dialog = FileDialog::new().set_id(id).set_title("Save as PDF".to_string())
            .add_filter("PDF".into(), vec!["pdf".into()]).set_filename(name);
        if let Some(dir) = &opening.save_dir {
            dialog = dialog.set_location(dir.clone());
        }
        self.dialog = Some(id);
        cx.open_save_file_dialog(dialog);
    }

    /// Write the PDF to `path` on the worker.
    pub fn save_to(&mut self, cx: &mut Cx, mut path: PathBuf) {
        if !path.extension().is_some_and(|e| e.eq_ignore_ascii_case("pdf")) {
            path.set_extension("pdf");
        }
        match self.layout_ticket().and_then(|_| {
            let mut ticket = self.settings.ticket("", self.total_pages)?;
            ticket.color_mode = makepad_print::ColorMode::Color;
            Ok(ticket)
        }) {
            Ok(ticket) => {
                let own_paper = self.opening.as_ref().is_some_and(|o| o.kind == SourceKind::Pdf);
                self.saving = true;
                self.notice = None;
                let open = self.epoch;
                self.post(Job::Save { open, ticket, path, own_paper });
            }
            Err(why) => self.notice = Some(why),
        }
        self.sync(cx);
    }

    /// Bring every label and row in line with the state.
    fn sync(&mut self, cx: &mut Cx) {
        let Some(opening) = self.opening.as_ref() else { return };
        let kind = opening.kind;
        let save_mode = self.session.saving_as_pdf();

        let mut labels: Vec<String> = self.session.printers().map(|p| p.name.clone()).collect();
        labels.push("Save as PDF…".into());
        let printer = self.view.drop_down(cx, ids!(printer));
        printer.set_labels(cx, labels);
        printer.set_selected_item(cx, self.session.selected_index());

        let pills = self.session.pills();
        self.view.widget(cx, ids!(supplies)).set_visible(cx, !pills.is_empty());
        for (slot, id) in PILLS.iter().enumerate() {
            let view = self.view.view(cx, id);
            let Some(pill) = pills.get(slot) else {
                view.set_visible(cx, false);
                continue;
            };
            view.set_visible(cx, true);
            view.label(cx, ids!(name)).set_text(cx, &pill.label);
            let tint = pill.rgb.map(|v| v as f32 / 255.0);
            let tint = [tint[0], tint[1], tint[2], 1.0];
            for part in [ids!(dot), ids!(fill)] {
                if let Some(mut inner) = view.view(cx, part).borrow_mut() {
                    inner.draw_bg.draw_vars.set_dyn_instance(cx, live_id!(tint), &tint);
                    if part == ids!(fill) {
                        inner.walk.width = Size::Fixed(BAR_WIDTH * pill.level.unwrap_or(0) as f64 / 100.0);
                    }
                }
            }
            view.widget(cx, ids!(track)).set_visible(cx, pill.level.is_some());
        }
        let more = pills.len().saturating_sub(PILLS.len());
        let label = self.view.label(cx, ids!(more_pills));
        label.set_text(cx, &format!("+{more} more"));
        self.view.widget(cx, ids!(more_pills)).set_visible(cx, more > 0);

        let pin = self.session.selected().and_then(|p| p.pinned_cert_sha256.as_deref())
            .map(|pin| format!("Pinned certificate {}…", &pin[..pin.len().min(16)]));
        self.view.widget(cx, ids!(certificate)).set_visible(cx, pin.is_some());
        self.view.label(cx, ids!(certificate)).set_text(cx, pin.as_deref().unwrap_or(""));

        let change = match &self.session.phase {
            Phase::Trust(PrintError::CertChanged { host_port, old_hex, new_hex }) => Some(format!(
                "{host_port} now presents a different certificate. Nothing has been sent.\n\nWas {}\nNow {}",
                fingerprint(old_hex), fingerprint(new_hex))),
            _ => None,
        };
        self.view.widget(cx, ids!(trust)).set_visible(cx, change.is_some());
        self.view.label(cx, ids!(trust_detail)).set_text(cx, change.as_deref().unwrap_or(""));

        self.view.label(cx, ids!(copies)).set_text(cx, &self.settings.copies.to_string());
        self.view.widget(cx, ids!(pages_input)).set_visible(cx, !self.settings.all_pages);
        let range_error = self.settings.page_range(self.total_pages).err()
            .filter(|_| !self.settings.pages.is_empty());
        self.view.widget(cx, ids!(pages_error)).set_visible(cx, range_error.is_some());
        self.view.label(cx, ids!(pages_error)).set_text(cx, range_error.as_deref().unwrap_or(""));

        for (row, visible) in [
            (ids!(copies_row), !save_mode),
            (ids!(duplex_row), !save_mode),
            (ids!(color_row), !save_mode),
            (ids!(paper_row), !(save_mode && kind == SourceKind::Pdf)),
            (ids!(orientation_row), !(save_mode && kind == SourceKind::Pdf)),
            (ids!(scale_row), !save_mode || kind == SourceKind::Image),
        ] {
            self.view.widget(cx, row).set_visible(cx, visible);
        }

        self.view.widget(cx, ids!(pager)).set_visible(cx, self.selected_pages > 0);
        self.view.label(cx, ids!(page_label))
            .set_text(cx, &format!("Page {} of {}", self.index + 1, self.selected_pages.max(1)));
        self.view.button(cx, ids!(prev_btn)).set_enabled(cx, self.index > 0);
        self.view.button(cx, ids!(next_btn)).set_enabled(cx, self.index + 1 < self.selected_pages);
        let info = if self.own_paper() {
            "Original page size".to_string()
        } else {
            let orientation = match self.settings.orientation {
                Orientation::Portrait => "Portrait",
                Orientation::Landscape => "Landscape",
            };
            format!("{} · {orientation}", paper_label(self.settings.paper))
        };
        self.view.label(cx, ids!(preview_info)).set_text(cx, &info);
        let note = match (&self.preview_error, &self.texture) {
            (Some(why), _) => Some(why.as_str()),
            (None, None) => Some("Rendering…"),
            _ => None,
        };
        self.view.widget(cx, ids!(preview_note)).set_visible(cx, note.is_some());
        self.view.label(cx, ids!(preview_note)).set_text(cx, note.unwrap_or(""));
        self.view.widget(cx, ids!(page)).set_visible(cx, self.texture.is_some());

        let status = if self.saving {
            "Saving…".to_string()
        } else {
            self.notice.clone().unwrap_or_else(|| self.session.status())
        };
        self.view.label(cx, ids!(status)).set_text(cx, &status);
        let busy = self.saving || matches!(self.session.phase, Phase::Preparing | Phase::Sending { .. });
        self.view.widget(cx, ids!(progress)).set_visible(cx, busy);
        let can_print = !save_mode && !busy && matches!(self.session.phase, Phase::Ready | Phase::Failed(_));
        self.view.button(cx, ids!(print_btn)).set_enabled(cx, can_print);
        self.view.button(cx, ids!(save_btn)).set_enabled(cx, !busy);
        self.view.redraw(cx);
    }

    fn actions(&mut self, cx: &mut Cx, actions: &Actions) {
        if self.view.button(cx, ids!(close_btn)).clicked(actions)
            || self.view.button(cx, ids!(cancel_btn)).clicked(actions)
            || self.view.modal(cx, ids!(modal)).dismissed(actions)
        {
            self.session.cancel();
            self.finish(cx, PrintSheetAction::Closed);
            return;
        }
        let mut relayout = false;
        let mut changed = false;
        if let Some(index) = self.view.drop_down(cx, ids!(printer)).changed(actions) {
            self.session.select(index);
            self.notice = None;
            relayout = true;
        }
        if let Some(index) = self.view.drop_down(cx, ids!(paper)).changed(actions) {
            if let Some(paper) = self.opening.as_ref().and_then(|o| o.papers.get(index)) {
                self.settings.paper = *paper;
                relayout = true;
            }
        }
        if let Some(index) = self.view.drop_down(cx, ids!(orientation)).changed(actions) {
            self.settings.orientation = if index == 1 { Orientation::Landscape } else { Orientation::Portrait };
            relayout = true;
        }
        if let Some(index) = self.view.drop_down(cx, ids!(color)).changed(actions) {
            self.settings.color = index == 0;
            relayout = true;
        }
        if let Some(index) = self.view.drop_down(cx, ids!(scale)).changed(actions) {
            self.settings.scale = match index {
                1 => ScaleMode::FillPage,
                2 => ScaleMode::ActualSize,
                3 => ScaleMode::Borderless,
                _ => ScaleMode::FitToPage,
            };
            relayout = true;
        }
        if let Some(index) = self.view.drop_down(cx, ids!(duplex)).changed(actions) {
            self.settings.duplex = [DuplexMode::OneSided, DuplexMode::LongEdge, DuplexMode::ShortEdge][index.min(2)];
            changed = true;
        }
        if let Some(index) = self.view.drop_down(cx, ids!(pages_mode)).changed(actions) {
            self.settings.all_pages = index == 0;
            self.index = 0;
            relayout = true;
        }
        if let Some(text) = self.view.text_input(cx, ids!(pages_input)).changed(actions) {
            self.settings.pages = text;
            self.index = 0;
            relayout = true;
        }
        for (button, delta) in [(ids!(fewer_btn), -1), (ids!(more_btn), 1)] {
            if self.view.button(cx, button).clicked(actions) {
                self.settings.step_copies(delta);
                changed = true;
            }
        }
        for (button, delta) in [(ids!(prev_btn), -1i64), (ids!(next_btn), 1)] {
            if self.view.button(cx, button).clicked(actions) {
                self.index = (self.index as i64 + delta).clamp(0, self.selected_pages.max(1) as i64 - 1) as u32;
                relayout = true;
            }
        }
        if self.view.button(cx, ids!(refuse_btn)).clicked(actions) {
            self.session.refuse_trust();
            changed = true;
        }
        if self.view.button(cx, ids!(trust_btn)).clicked(actions) && self.session.trust() {
            self.print(cx);
        }
        if self.view.button(cx, ids!(print_btn)).clicked(actions) {
            self.print(cx);
        }
        if self.view.button(cx, ids!(save_btn)).clicked(actions) {
            self.save(cx);
        }
        if relayout {
            self.notice = None;
            self.request_preview();
        }
        if relayout || changed {
            self.sync(cx);
        }
    }

    /// Two columns in a wide window, one scrolling column in a narrow one.
    fn fit_window(&mut self, cx: &mut Cx, window: DVec2) {
        let narrow = is_narrow(window.x);
        let width = (window.x - 24.0).clamp(0.0, if narrow { 560.0 } else { 880.0 });
        let height = (window.y - 56.0).clamp(0.0, if narrow { 900.0 } else { 640.0 });
        if let Some(mut card) = self.view.view(cx, ids!(card)).borrow_mut() {
            card.walk.width = Size::Fixed(width);
            card.walk.height = Size::Fixed(height);
        }
        if self.narrow == Some(narrow) {
            return;
        }
        self.narrow = Some(narrow);
        if let Some(mut body) = self.view.view(cx, ids!(body)).borrow_mut() {
            body.layout.flow = if narrow { Flow::Down } else { Flow::right() };
        }
        if let Some(mut pane) = self.view.view(cx, ids!(preview_pane)).borrow_mut() {
            pane.walk.height = if narrow { Size::Fixed(340.0) } else { Size::fill() };
        }
        if let Some(mut pane) = self.view.view(cx, ids!(controls)).borrow_mut() {
            pane.walk.width = if narrow { Size::fill() } else { Size::Fixed(360.0) };
            pane.walk.height = if narrow { Size::fit() } else { Size::fill() };
        }
    }
}

/// `ab12 cd34 …`, so two certificates can be compared by eye.
fn fingerprint(hex: &str) -> String {
    hex.as_bytes().chunks(4).map(|c| String::from_utf8_lossy(c)).collect::<Vec<_>>().join(" ")
}

impl Widget for PrintSheet {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        if matches!(event, Event::Signal) {
            self.drain(cx);
        }
        if let Event::Actions(actions) = event {
            for action in actions {
                match action.downcast_ref::<FileDialogAction>() {
                    Some(FileDialogAction::SaveFileSelected { id, path }) if Some(*id) == self.dialog => {
                        self.dialog = None;
                        self.save_to(cx, path.clone());
                    }
                    Some(FileDialogAction::SaveFileCancelled { id }) if Some(*id) == self.dialog => self.dialog = None,
                    _ => {}
                }
            }
        }
        if !self.is_open() {
            return;
        }
        let actions = cx.capture_actions(|cx| self.view.handle_event(cx, event, scope));
        if !actions.is_empty() {
            self.actions(cx, &actions);
        }
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, _walk: Walk) -> DrawStep {
        if self.is_open() {
            let window = cx.current_pass_size();
            self.fit_window(cx, window);
        }
        // Only the modal: it draws on an overlay and takes no slot here.
        self.view.widget(cx, ids!(modal)).draw_all(cx, scope);
        DrawStep::done()
    }
}

/// The events an open sheet keeps from the app under it.
pub fn is_input(event: &Event) -> bool {
    matches!(
        event,
        Event::KeyDown(_) | Event::KeyUp(_) | Event::TextInput(_) | Event::TextCopy(_) | Event::TextCut(_)
            | Event::MouseDown(_) | Event::MouseMove(_) | Event::MouseUp(_) | Event::Scroll(_)
            | Event::TouchUpdate(_) | Event::LongPress(_) | Event::Drag(_) | Event::Drop(_) | Event::DragEnd
    )
}

/// Cmd+P on Apple platforms, Ctrl+P elsewhere.
pub fn is_print_shortcut(event: &KeyEvent) -> bool {
    event.key_code == KeyCode::KeyP && event.modifiers.is_primary() && !event.modifiers.shift && !event.is_repeat
}

impl PrintSheetRef {
    pub fn open(&self, cx: &mut Cx, request: PrintRequest) {
        if let Some(mut sheet) = self.borrow_mut() {
            sheet.open(cx, request);
        }
    }

    pub fn is_open(&self) -> bool {
        self.borrow().is_some_and(|sheet| sheet.is_open())
    }

    /// While the sheet is open, input goes to it alone. True when it took the
    /// event, so the app must not dispatch it further.
    pub fn intercept(&self, cx: &mut Cx, event: &Event) -> bool {
        if !is_input(event) {
            return false;
        }
        let Some(mut sheet) = self.borrow_mut() else { return false };
        if !sheet.is_open() {
            return false;
        }
        sheet.handle_event(cx, event, &mut Scope::empty());
        true
    }

    /// The sheet's report among `actions`, if it sent one.
    pub fn action(&self, actions: &Actions) -> Option<PrintSheetAction> {
        let uid = self.borrow()?.widget_uid();
        actions.find_widget_action(uid).map(|a| a.cast()).filter(|a| !matches!(a, PrintSheetAction::None))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controls::tests::{snapshot, Mock};
    use makepad_print::{PrintCommand, PrintDocument};
    use makepad_widgets::desktop_style::{find, install, StyleSheet};
    use makepad_widgets::makepad_draw::cx_draw::CxDraw;
    use makepad_widgets::makepad_platform::a11y_tree::{ActionArg, ActionRequest, Actions as Accessible, NodeId};
    use std::time::{Duration, Instant};

    struct Stage {
        cx: Cx,
        pass: DrawPass,
        list: DrawList2d,
        overlay: Overlay,
        widget: WidgetRef,
    }

    impl Stage {
        fn new(style: &str) -> Self {
            let mut cx = Cx::new(Box::new(|_, _| {}));
            cx.init_cx_os();
            let widget = cx.with_vm(|vm| {
                makepad_widgets::script_mod(vm);
                install(vm, StyleSheet::load(find(style).expect("style")));
                vm.capture_errors();
                vm.with_reload(|vm| {
                    makepad_widgets::script_mod(vm);
                    script_mod(vm);
                });
                let value = script_eval!(vm, {mod.widgets.PrintSheet{}});
                let widget = WidgetRef::script_from_value(vm, value);
                let errors = vm.take_errors();
                assert!(errors.is_empty(), "{style}: {errors:?}");
                widget
            });
            let pass = DrawPass::new(&mut cx);
            let list = DrawList2d::new(&mut cx);
            let overlay = cx.with_vm(Overlay::script_new);
            Self { cx, pass, list, overlay, widget }
        }

        fn draw(&mut self, width: f64, height: f64) {
            let size = dvec2(width, height);
            self.pass.set_size(&mut self.cx, size);
            let event = DrawEvent::default();
            let mut drawing = CxDraw::new(&mut self.cx, &event);
            let mut cx = Cx2d::new(&mut drawing);
            cx.begin_pass(&self.pass, None);
            self.list.begin_always(&mut cx);
            self.overlay.begin(&mut cx);
            cx.begin_root_turtle(size, Layout::flow_down());
            self.widget.draw_all(&mut cx, &mut Scope::empty());
            cx.end_pass_sized_turtle();
            self.overlay.end(&mut cx);
            self.list.end(&mut cx);
            cx.end_pass(&self.pass);
        }

        fn sheet(&self) -> std::cell::RefMut<'_, PrintSheet> {
            self.widget.borrow_mut::<PrintSheet>().unwrap()
        }

        fn rect(&self, path: &[LiveId]) -> Rect {
            self.sheet().view.widget(&self.cx, path).area().rect(&self.cx)
        }

        fn visible(&self, path: &[LiveId]) -> bool {
            self.sheet().view.widget(&self.cx, path).visible()
        }

        fn press(&mut self, path: &[LiveId]) {
            let mut sheet = self.widget.borrow_mut::<PrintSheet>().unwrap();
            let uid = sheet.view.widget(&self.cx, path).widget_uid().0;
            let event = Event::A11yAction(ActionRequest {
                req: 1, node: NodeId::widget(uid), action: Accessible::PRESS, arg: ActionArg::None,
            });
            sheet.handle_event(&mut self.cx, &event, &mut Scope::empty());
        }

        /// Deliver worker results until `done`.
        fn wait(&mut self, done: impl Fn(&PrintSheet) -> bool) {
            let started = Instant::now();
            loop {
                let mut sheet = self.widget.borrow_mut::<PrintSheet>().unwrap();
                sheet.drain(&mut self.cx);
                if done(&sheet) {
                    return;
                }
                assert!(started.elapsed() < Duration::from_secs(10), "the print worker did not answer");
                drop(sheet);
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    fn request() -> PrintRequest {
        PrintRequest::reflow("Report.html", |_| Ok(makepad_pdf_parse::generate_test_pdf(2)))
    }

    #[test]
    fn sheet_lays_out_both_ways_trusts_prints_and_saves() {
        drop(Stage::new("macos"));
        let mut stage = Stage::new("macos-dark");
        let mock = Mock::default();
        stage.sheet().set_backend(Box::new(mock.clone()));
        stage.widget.borrow_mut::<PrintSheet>().unwrap().open(&mut stage.cx, request());
        stage.draw(1000.0, 760.0);
        stage.wait(|s| s.total_pages == 2 && s.texture.is_some());
        stage.draw(1000.0, 760.0);
        assert!(stage.sheet().session.saving_as_pdf());
        assert!(!stage.visible(ids!(copies_row)) && !stage.visible(ids!(supplies)));
        let (preview, controls) = (stage.rect(ids!(preview_pane)), stage.rect(ids!(controls)));
        assert!(controls.pos.x >= preview.pos.x + preview.size.x - 0.5, "side by side: {preview:?} {controls:?}");
        for button in [ids!(save_btn), ids!(cancel_btn), ids!(print_btn)] {
            let rect = stage.rect(button);
            assert!(rect.size.x > 20.0 && rect.pos.y + rect.size.y <= 760.0, "{rect:?}");
        }

        stage.draw(640.0, 700.0);
        stage.draw(640.0, 700.0);
        let (preview, controls) = (stage.rect(ids!(preview_pane)), stage.rect(ids!(controls)));
        assert!(controls.pos.y >= preview.pos.y + preview.size.y - 0.5, "stacked: {preview:?} {controls:?}");
        assert!(preview.pos.x + preview.size.x <= 640.0);

        let change = PrintError::CertChanged {
            host_port: "127.0.0.1:631".into(), old_hex: "aa".repeat(32), new_hex: "bb".repeat(32),
        };
        mock.0.borrow_mut().snapshots.extend([snapshot(None, None), snapshot(Some(change.clone()), None)]);
        stage.wait(|s| matches!(s.session.phase, Phase::Trust(_)));
        stage.draw(1000.0, 760.0);
        assert!(stage.visible(ids!(trust)) && stage.visible(ids!(supplies)) && stage.visible(ids!(copies_row)));
        stage.press(ids!(trust_btn));
        stage.wait(|s| matches!(s.session.phase, Phase::Sending { .. }));
        {
            let sent = &mock.0.borrow().sent;
            assert!(sent.iter().any(|c| matches!(c, PrintCommand::TrustCertificate(t) if *t == change)));
            assert!(matches!(sent.last(), Some(PrintCommand::Submit { ticket, document: PrintDocument::PdfBytes(_), .. })
                if ticket.printer_id == "office"));
        }

        let dir = std::env::temp_dir().join(format!("print-ui-sheet-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        stage.widget.borrow_mut::<PrintSheet>().unwrap().save_to(&mut stage.cx, dir.join("out"));
        stage.wait(|s| !s.is_open());
        assert_eq!(std::fs::read(dir.join("out.pdf")).unwrap(), makepad_pdf_parse::generate_test_pdf(2));
        std::fs::remove_dir_all(dir).unwrap();
        assert!(matches!(mock.0.borrow().sent.last(), Some(PrintCommand::Discover(false))));
    }
}
