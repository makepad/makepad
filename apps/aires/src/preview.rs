//! The design previews' window: the `.splash` mockups agents send (`devhub preview`), each run in
//! a sandbox the person can click through, with the person's verdict under it.
//!
//! The sandbox is a [`Splash`] isolate of its own per preview and revision: no host grants (no
//! network, files, clipboard or links), no prompts, the untrusted VM policy (fuel, heap and frame
//! limits, a failing script stops), the stock dark theme. Only the preview on screen is evaluated;
//! another one's isolate is retired as the person leaves it, and all of it when the window closes.
//! Everything around the canvas is drawn by this app, in a window of its own, so a mockup can
//! never be taken for one of the inbox's cards; its widgets are looked up by no host name and its
//! actions are no host actions. A verdict is the person's press: injected input gives none, and the
//! master judges this process besides.

use crate::source::{PreviewResult, PreviewSnapshot, Verdict};
use crate::view::when;
use makepad_devhub::preview::{PreviewRecord, PreviewStatus};
use makepad_widgets::makepad_platform::shader_error;
use makepad_widgets::makepad_script::ScriptVmPolicy;
use makepad_widgets::widget_async::{HostGrants, SplashTheme};
use makepad_widgets::*;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

/// What a preview's pill says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pill {
    NeedsReview,
    Approved,
    Rejected,
    Feedback,
    /// Not decided, and its source has errors
    Error,
    /// AI is actively revising this preview
    Revising,
}

impl Pill {
    fn of(r: &PreviewRecord) -> Self {
        if r.working_note.is_some() || r.working_thought.is_some() || r.working_stream.is_some() {
            return Self::Revising;
        }
        match r.status {
            PreviewStatus::Pending if r.compile_ok == Some(false) => Self::Error,
            PreviewStatus::Pending => Self::NeedsReview,
            PreviewStatus::Approved => Self::Approved,
            PreviewStatus::Rejected => Self::Rejected,
            PreviewStatus::Feedback => Self::Feedback,
        }
    }
}

/// The size the canvas gives a mockup.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Viewport {
    /// Its author's suggestion, else the whole canvas
    #[default]
    Auto,
    Phone,
    Dropdown,
    Desktop,
    Fill,
}

impl Viewport {
    /// None: the whole canvas.
    fn size(self, suggested: Option<(u32, u32)>) -> Option<(u32, u32)> {
        match self {
            Self::Auto => suggested,
            Self::Phone => Some((390, 844)),
            Self::Dropdown => Some((460, 720)),
            Self::Desktop => Some((1024, 768)),
            Self::Fill => None,
        }
    }
}

/// What the window shows, kept while it is closed.
#[derive(Default)]
pub struct PreviewModel {
    /// Newest first, without their sources
    pub previews: Vec<PreviewRecord>,
    /// Why the list may be old: no master, or one without previews
    pub status: Option<String>,
    pub loaded: bool,
    pub selected: Option<String>,
    /// The window is on screen: only then is anything fetched or evaluated
    pub visible: bool,
    /// The records with their sources, by id
    sources: HashMap<String, PreviewRecord>,
    /// The revisions asked for, so each is asked once
    requested: HashSet<(String, u32)>,
    /// Why a source did not arrive
    fetch_errors: HashMap<(String, u32), String>,
    pub drafts: HashMap<String, String>,
    /// The verdicts on their way to the master
    pub pending: HashMap<String, Verdict>,
    /// Why a verdict was not sent, on which revision
    pub errors: HashMap<String, (u32, String)>,
    /// Decided revisions whose buttons the person asked back
    revising: HashSet<(String, u32)>,
}

impl PreviewModel {
    pub fn record(&self, id: &str) -> Option<&PreviewRecord> {
        self.previews.iter().find(|r| r.id == id)
    }

    pub fn selected_record(&self) -> Option<&PreviewRecord> {
        self.record(self.selected.as_deref()?)
    }

    /// The previews that wait for the person.
    pub fn waiting(&self) -> usize {
        self.previews.iter().filter(|r| r.status == PreviewStatus::Pending).count()
    }

    pub fn select(&mut self, id: &str) {
        if self.record(id).is_some() { self.selected = Some(id.into()); }
    }

    /// The newest that waits, else the newest, when nothing that is there is selected.
    pub fn select_default(&mut self) {
        if self.selected_record().is_some() { return; }
        self.selected = self.previews.iter().find(|r| r.status == PreviewStatus::Pending).or_else(|| self.previews.first()).map(|r| r.id.clone());
    }

    /// The selected preview's source, once it is here for the revision the list shows.
    pub fn source(&self) -> Option<&PreviewRecord> {
        let listed = self.selected_record()?;
        self.sources.get(&listed.id).filter(|r| r.rev == listed.rev)
    }

    /// The source to ask the master for now: the selected preview's, once per revision, while the
    /// window is on screen.
    pub fn wanted_fetch(&mut self) -> Option<(String, u32)> {
        if !self.visible || self.source().is_some() { return None; }
        let wanted = self.selected_record().map(|r| (r.id.clone(), r.rev))?;
        self.requested.insert(wanted.clone()).then_some(wanted)
    }

    pub fn fetch_failed(&mut self, id: String, rev: u32, error: String) {
        self.fetch_errors.insert((id, rev), error);
    }

    /// A source that did not arrive is asked for again.
    pub fn retry_fetches(&mut self) {
        for failed in std::mem::take(&mut self.fetch_errors).into_keys() { self.requested.remove(&failed); }
    }

    pub fn update(&mut self, snapshot: Option<PreviewSnapshot>, results: Vec<PreviewResult>) {
        if let Some(snapshot) = snapshot {
            if let Some(previews) = snapshot.previews {
                self.previews = previews;
                self.loaded = true;
                let revs: HashMap<&str, u32> = self.previews.iter().map(|r| (r.id.as_str(), r.rev)).collect();
                self.sources.retain(|id, r| revs.get(id.as_str()).is_some_and(|&rev| r.rev >= rev));
                self.drafts.retain(|id, _| revs.contains_key(id.as_str()));
                self.errors.retain(|id, (rev, _)| revs.get(id.as_str()) == Some(rev));
                self.retry_fetches();
                self.select_default();
            }
            self.status = snapshot.status;
        }
        for result in results {
            match result {
                PreviewResult::Fetched { id, rev, result } => match result {
                    Ok(record) => { self.sources.insert(id, record); }
                    Err(error) => self.fetch_failed(id, rev, error),
                },
                PreviewResult::Verdict { verdict, result } => {
                    self.pending.remove(&verdict.id);
                    match result {
                        Ok(()) => {
                            self.revising.remove(&(verdict.id.clone(), verdict.rev));
                            // (words typed while it was on its way belong to the next one)
                            if self.drafts.get(&verdict.id).is_some_and(|d| d.trim() == verdict.text) { self.drafts.remove(&verdict.id); }
                        }
                        Err(error) => { self.errors.insert(verdict.id, (verdict.rev, error)); }
                    }
                }
            }
        }
    }
}

/// One revision of a preview in its own isolate.
pub struct Stage {
    pub id: String,
    pub rev: u32,
    pub splash: WidgetRef,
    source: String,
    /// What evaluating it, drawing it or using it reported
    pub errors: Vec<String>,
    stopped: bool,
}

impl Stage {
    /// A fresh isolate for `record`, nothing evaluated: no host grants, no prompts, the widget
    /// library, the stock dark theme.
    pub fn prepare(cx: &mut Cx, record: &PreviewRecord) -> Self {
        let splash = cx.with_vm(|vm| {
            let value = vm.eval(script! {
                use mod.prelude.widgets.*
                use mod.widgets.*
                Splash{width: Fill height: Fit}
            });
            WidgetRef::script_from_value(vm, value)
        });
        if let Some(mut inner) = splash.borrow_mut::<Splash>() {
            inner.set_debug_name(&format!("preview-{}", record.id));
            inner.set_grants(HostGrants::NONE);
            inner.set_host_prompts(cx, false);
            inner.set_isolate_widgets(IsolateWidgets::Library);
            inner.set_theme(cx, Some(SplashTheme::Dark));
            inner.prepare_isolate(cx);
        }
        Self { id: record.id.clone(), rev: record.rev, splash, source: record.source.clone(), errors: Vec::new(), stopped: false }
    }

    /// One unit of the isolate's widget registration; true while more remain.
    pub fn step(&self, cx: &mut Cx) -> bool {
        self.splash.borrow_mut::<Splash>().is_some_and(|mut s| s.step_isolate_ui(cx))
    }

    /// The untrusted policy, then the source.
    pub fn evaluate(&mut self, cx: &mut Cx) {
        let limited = match self.splash.borrow_mut::<Splash>() {
            Some(mut splash) => splash.set_vm_policy(cx, ScriptVmPolicy::untrusted()).map_err(|reason| format!("the preview's sandbox could not be limited: {reason}")),
            None => Err("the preview's sandbox could not be made".into()),
        };
        // (a mockup never runs without its limits)
        if let Err(error) = limited {
            self.errors = vec![error];
            return;
        }
        // a shader's compile error is no script error: it is noted apart
        let _ = shader_error::take();
        let splash = self.splash.as_splash();
        splash.set_text(cx, &self.source);
        let messages = splash.last_errors();
        let records: Vec<(u32, u32, String)> = splash.last_error_records().iter().filter_map(|record| {
            let v = record.view();
            v.has_loc.then(|| (v.line, v.col, v.message.to_string()))
        }).collect();
        self.errors = error_lines(&records, &messages);
        self.errors.extend(shader_error::take().map(|e| format!("shader {e}")));
        self.stopped = messages.first().is_some_and(|m| m == STOPPED);
    }

    /// A handler or a draw that stopped the isolate since the last look: true once.
    fn stopped_since(&mut self) -> bool {
        if self.stopped { return false; }
        let messages = self.splash.as_splash().last_errors();
        if messages.first().map(String::as_str) != Some(STOPPED) { return false; }
        self.stopped = true;
        self.errors = messages;
        true
    }

    fn retire(self, cx: &mut Cx) {
        self.splash.as_splash().retire(cx);
    }
}

/// What a stopped isolate says first.
const STOPPED: &str = "this app stopped";

/// The errors as the strip and the author read them: `line:col message` where the script says
/// where, else its own words.
fn error_lines(records: &[(u32, u32, String)], messages: &[String]) -> Vec<String> {
    if records.is_empty() { return messages.to_vec(); }
    records.iter().map(|(line, col, message)| format!("{line}:{} {message}", col + 1)).collect()
}

#[derive(Clone, Debug, Default)]
pub enum PreviewAction {
    /// The person's own press
    Verdict(Verdict),
    /// What evaluating or using a revision found
    Report { id: String, rev: u32, errors: Vec<String> },
    /// Another preview is selected, or one is to be run again: its source may be wanted
    Wanted,
    #[default]
    None,
}

/// Where the sandboxed mockup draws: the one place of the window that is not this app's.
#[derive(Script, ScriptHook, WidgetRef, WidgetRegister)]
pub struct GuestSlot {
    #[uid]
    uid: WidgetUid,
    #[source]
    source: ScriptObjectRef,
    #[walk]
    walk: Walk,
    #[rust]
    area: Area,
    #[rust]
    guest: WidgetRef,
}

impl GuestSlot {
    fn set_guest(&mut self, cx: &mut Cx, guest: WidgetRef) {
        self.guest = guest;
        cx.widget_tree_mark_dirty(self.uid);
        cx.redraw_all();
    }
}

impl WidgetNode for GuestSlot {
    fn widget_uid(&self) -> WidgetUid { self.uid }
    fn walk(&mut self, _cx: &mut Cx) -> Walk { self.walk }
    fn area(&self) -> Area { self.area }
    fn redraw(&mut self, cx: &mut Cx) { self.area.redraw(cx); }
    fn children(&self, visit: &mut dyn FnMut(LiveId, WidgetRef)) {
        if !self.guest.is_empty() { visit(live_id!(splash), self.guest.clone()); }
    }
}

impl Widget for GuestSlot {
    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        cx.begin_turtle(walk, Layout::flow_down());
        if !self.guest.is_empty() {
            let walk = self.guest.walk(cx);
            self.guest.draw_walk_all(cx, scope, walk);
        }
        cx.end_turtle_with_area(&mut self.area);
        DrawStep::done()
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        self.guest.handle_event(cx, event, scope);
    }
}

/// The mockup's frame, at the viewport's size.
#[derive(Script, ScriptHook, Widget)]
pub struct PreviewFrame {
    #[deref]
    view: View,
    /// None: the whole canvas
    #[rust]
    size: Option<(u32, u32)>,
}

impl Widget for PreviewFrame {
    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, mut walk: Walk) -> DrawStep {
        // (the hairline around the viewport is a point on each side)
        (walk.width, walk.height) = match self.size {
            Some((w, h)) => (Size::Fixed(w as f64 + 2.0), Size::Fixed(h as f64 + 2.0)),
            None => (Size::fill(), Size::fill()),
        };
        self.view.draw_walk(cx, scope, walk)
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        self.view.handle_event(cx, event, scope);
    }
}

script_mod! {
    use mod.prelude.widgets.*
    use mod.widgets.*

    let c = mod.studio

    let Chip = mod.widgets.StudioChip
    let ChipText = mod.widgets.StudioChipText
    let Words = Label{
        width: Fill height: Fit flow: Right{wrap: true}
        padding: Inset{}
        draw_text +: {color: c.muted text_style: theme.font_regular{font_size: 9}}
    }
    // A preview's status, one of which shows.
    let Pills = View{
        width: Fit height: Fit flow: Right align: Align{y: 0.5}
        needs := Chip{draw_bg +: {color: c.warn_bg border_color: c.warn_line} ChipText{text: "Needs review" draw_text +: {color: c.warn}}}
        approved := Chip{draw_bg +: {color: c.good_bg border_color: c.good_line} ChipText{text: "Approved" draw_text +: {color: c.good}}}
        rejected := Chip{draw_bg +: {color: c.danger_bg border_color: c.danger_line} ChipText{text: "Changes requested" draw_text +: {color: c.danger}}}
        feedback := Chip{draw_bg +: {color: c.sel border_color: c.accent_line} ChipText{text: "Feedback" draw_text +: {color: c.accent}}}
        error := Chip{draw_bg +: {color: c.danger_bg border_color: c.danger_line} ChipText{text: "Error" draw_text +: {color: c.danger}}}
        revising := Chip{draw_bg +: {color: c.sel border_color: c.accent} ChipText{text: "Revising\u{2026}" draw_text +: {color: c.accent_soft}}}
    }
    let RailRow = RoundedView{
        width: Fill height: Fit flow: Down spacing: 6
        margin: Inset{left: 8 right: 8 bottom: 4}
        padding: Inset{left: 10 right: 10 top: 9 bottom: 9}
        cursor: MouseCursor.Hand
        draw_bg +: {color: c.chrome border_color: c.chrome border_size: 1.0 border_radius: 4.0}
        title := Words{draw_text +: {color: c.text text_style: theme.font_bold{font_size: 9.5}}}
        View{
            width: Fill height: Fit flow: Right{wrap: true} spacing: 5 align: Align{y: 0.5}
            Chip{from := ChipText{}}
            rev := Label{padding: Inset{} draw_text +: {color: c.faint text_style: theme.font_regular{font_size: 8}}}
            pills := Pills{}
        }
    }
    let Preset = mod.widgets.StudioButton{
        align: Align{x: 0.5 y: 0.5}
        padding: Inset{left: 9 right: 9 top: 5 bottom: 5}
        draw_text +: {text_style: theme.font_regular{font_size: 8.5}}
    }
    // Saying no is as plain to find as saying yes, in the colour of what it does.
    let Refuse = mod.widgets.StudioButton{
        draw_text +: {color: c.danger color_hover: c.danger color_down: c.danger color_focus: c.danger text_style: theme.font_bold{font_size: 9.5}}
        draw_bg +: {color: c.danger_bg color_default: c.danger_bg color_hover: c.danger_bg color_down: c.danger_bg color_focus: c.danger_bg border_color: c.danger_line border_color_hover: c.danger border_color_down: c.danger border_color_focus: c.danger}
    }
    let Rule = SolidView{width: Fill height: 1 draw_bg +: {color: c.line}}

    mod.widgets.GuestSlotBase = #(GuestSlot::register_widget(vm))
    mod.widgets.GuestSlot = set_type_default() do mod.widgets.GuestSlotBase{width: Fill height: Fit}
    mod.widgets.PreviewFrameBase = #(PreviewFrame::register_widget(vm))
    mod.widgets.PreviewPanelBase = #(PreviewPanel::register_widget(vm))
    mod.widgets.PreviewPanel = set_type_default() do mod.widgets.PreviewPanelBase{
        width: Fill height: Fill flow: Right
        show_bg: true
        draw_bg +: {color: c.bg}
        SolidView{
            width: 240 height: Fill flow: Down
            draw_bg +: {color: c.chrome}
            View{
                width: Fill height: Fit flow: Down spacing: 6
                padding: Inset{left: 18 right: 14 top: 16 bottom: 10}
                Label{text: "DESIGN PREVIEWS" padding: Inset{} draw_text +: {color: c.faint text_style: theme.font_bold{font_size: 7.5}}}
                rail_status := Words{draw_text +: {color: c.warn text_style: theme.font_regular{font_size: 8.5}}}
            }
            list := PortalList{
                width: Fill height: Fill
                scroll_bar: ScrollBar{}
                scan: [@Row, @RowOn]
                Row := RailRow{}
                RowOn := RailRow{draw_bg +: {color: c.sel border_color: c.accent_line}}
            }
        }
        SolidView{width: 1 height: Fill draw_bg +: {color: c.line}}
        View{
            width: Fill height: Fill flow: Down
            top := View{
                width: Fill height: Fit flow: Down
                SolidView{
                    width: Fill height: Fit flow: Down spacing: 9
                    padding: Inset{left: 18 right: 18 top: 12 bottom: 12}
                    draw_bg +: {color: c.chrome}
                    View{
                        width: Fill height: Fit flow: Right spacing: 9 align: Align{y: 0.5}
                        Chip{
                            draw_bg +: {color: c.sel border_color: c.accent_line}
                            badge := ChipText{draw_text +: {color: c.accent}}
                        }
                        title := Words{draw_text +: {color: c.text text_style: theme.font_bold{font_size: 12}}}
                    }
                    View{
                        width: Fill height: Fit flow: Right{wrap: true} spacing: 6 align: Align{y: 0.5}
                        vp_auto := Preset{text: "Auto"}
                        vp_phone := Preset{text: "Phone 390\u{d7}844"}
                        vp_dropdown := Preset{text: "Dropdown 460\u{d7}720"}
                        vp_desktop := Preset{text: "Desktop 1024\u{d7}768"}
                        vp_fill := Preset{text: "Fill"}
                        View{width: 12 height: 1}
                        restart := Preset{text: "Restart"}
                    }
                }
                Rule{}
            }
            live_strip := View{
                width: Fill height: Fit flow: Down
                SolidView{
                    width: Fill height: Fit flow: Right spacing: 9 align: Align{y: 0.5}
                    padding: Inset{left: 18 right: 18 top: 7 bottom: 7}
                    draw_bg +: {color: c.sel}
                    Chip{
                        draw_bg +: {color: c.card border_color: c.accent_line}
                        live_step := ChipText{draw_text +: {color: c.accent_soft}}
                    }
                    live_headline := Label{padding: Inset{} draw_text +: {color: c.text text_style: theme.font_bold{font_size: 9}}}
                    live_note := Words{draw_text +: {color: c.body text_style: theme.font_regular{font_size: 9}}}
                }
                Rule{}
            }
            problems := View{
                width: Fill height: Fit
                padding: Inset{left: 14 right: 14 top: 12}
                RoundedView{
                    width: Fill height: Fit flow: Down spacing: 5
                    padding: Inset{left: 12 right: 12 top: 9 bottom: 10}
                    draw_bg +: {color: c.danger_bg border_color: c.danger_line border_size: 1.0 border_radius: 4.0}
                    problem_text := Words{draw_text +: {color: c.danger text_style: theme.font_code{font_size: 8.5}}}
                    problem_note := Words{}
                }
            }
            canvas := ScrollXYView{
                width: Fill height: Fill flow: Down
                padding: Inset{left: 18 right: 18 top: 14 bottom: 14}
                align: Align{x: 0.5}
                frame := mod.widgets.PreviewFrameBase{
                    width: Fill height: Fill
                    padding: Inset{left: 1 right: 1 top: 1 bottom: 1}
                    show_bg: true
                    draw_bg +: {color: c.line}
                    SolidView{
                        width: Fill height: Fill
                        draw_bg +: {color: c.well}
                        ScrollYView{
                            width: Fill height: Fill
                            guest := mod.widgets.GuestSlot{}
                        }
                    }
                }
            }
            empty := View{
                width: Fill height: Fill flow: Down spacing: 6 align: Align{x: 0.5 y: 0.5}
                empty_title := Label{draw_text +: {color: c.text text_style: theme.font_bold{font_size: 12}}}
                empty_text := Label{draw_text +: {color: c.muted text_style: theme.font_regular{font_size: 9}}}
            }
            review := View{
                width: Fill height: Fit flow: Down
                Rule{}
                SolidView{
                    width: Fill height: Fit flow: Down spacing: 9
                    padding: Inset{left: 18 right: 18 top: 12 bottom: 14}
                    draw_bg +: {color: c.chrome}
                    question := Words{draw_text +: {color: c.text text_style: theme.font_bold{font_size: 10.5}}}
                    not_sent := Words{draw_text +: {color: c.danger text_style: theme.font_regular{font_size: 8.5}}}
                    choices := View{
                        width: Fill height: Fit flow: Right spacing: 8 align: Align{y: 0.5}
                        approve := mod.widgets.StudioPrimary{text: "Approve"}
                        draft := mod.widgets.StudioInput{
                            width: Fill height: Fit
                            empty_text: "Optional note or requested changes\u{2026}"
                        }
                        reject := Refuse{text: "Request changes"}
                    }
                    decided := View{
                        width: Fill height: Fit flow: Right spacing: 9 align: Align{y: 0.5}
                        verdict := Pills{}
                        decided_text := Words{}
                        change := mod.widgets.StudioButton{text: "Change verdict"}
                    }
                }
            }
        }
    }
}

#[derive(Script, ScriptHook, Widget)]
pub struct PreviewPanel {
    #[deref]
    view: View,
    #[rust]
    pub model: Rc<RefCell<PreviewModel>>,
    /// The preview on screen
    #[rust]
    shown: Option<Stage>,
    /// A revision whose isolate is being registered, over frames
    #[rust]
    building: Option<Stage>,
    /// A revision that did not evaluate while an earlier one of it works and stays on screen:
    /// its id, revision and errors
    #[rust]
    failed: Option<(String, u32, Vec<String>)>,
    /// Frames left to look for a shader the shown preview's draw failed to compile
    #[rust]
    shader_frames: u8,
    #[rust]
    viewport: Viewport,
    /// The preset drawn as chosen
    #[rust]
    marked: Option<Viewport>,
    /// The revision the review bar was last drawn for: what a press is about
    #[rust]
    bound: Option<(String, u32)>,
    /// The rail's rows by the widget that showed them
    #[rust]
    drawn: HashMap<WidgetUid, String>,
    #[rust]
    next_frame: NextFrame,
}

/// How long a frame spends on an isolate's registration, in seconds.
const BUILD_SLICE: f64 = 0.004;

impl PreviewPanel {
    fn report(&self, cx: &mut Cx, id: &str, rev: u32, errors: &[String]) {
        cx.widget_action(self.widget_uid(), PreviewAction::Report { id: id.into(), rev, errors: errors.to_vec() });
    }

    fn set_guest(&mut self, cx: &mut Cx, guest: WidgetRef) {
        if let Some(mut slot) = self.view.widget(cx, ids!(guest)).borrow_mut::<GuestSlot>() { slot.set_guest(cx, guest); }
    }

    /// Retires every isolate: the canvas is empty.
    fn clear_stage(&mut self, cx: &mut Cx) {
        self.failed = None;
        self.shader_frames = 0;
        if let Some(stage) = self.building.take() { stage.retire(cx); }
        if let Some(stage) = self.shown.take() {
            self.set_guest(cx, WidgetRef::empty());
            stage.retire(cx);
        }
    }

    /// Brings the isolates to what the model selects: nothing while the window is closed, else the
    /// selected preview's current revision. Not for a draw: it evaluates.
    pub fn sync(&mut self, cx: &mut Cx) {
        let model_ref = self.model.clone();
        let model = model_ref.borrow();
        let selected = model.selected_record().filter(|_| model.visible).map(|r| (r.id.clone(), r.rev));
        let Some((id, rev)) = selected else {
            if self.shown.is_some() || self.building.is_some() {
                self.clear_stage(cx);
                self.view.redraw(cx);
            }
            return;
        };
        // another preview's isolate goes as the person leaves it
        let other = |stage: &Option<Stage>| stage.as_ref().is_some_and(|s| s.id != id);
        if other(&self.shown) || other(&self.building) {
            self.clear_stage(cx);
            self.view.redraw(cx);
        }
        let Some(record) = model.source() else { return };
        let at = |stage: &Option<Stage>| stage.as_ref().is_some_and(|s| s.rev == rev);
        if at(&self.building) || at(&self.shown) || self.failed.as_ref().is_some_and(|(f, r, _)| *f == id && *r == rev) { return; }
        if let Some(stage) = self.building.take() { stage.retire(cx); }
        self.building = Some(Stage::prepare(cx, record));
        self.next_frame = cx.new_next_frame();
        self.view.redraw(cx);
    }

    /// The person's Restart: the preview on screen starts over from its source.
    fn restart(&mut self, cx: &mut Cx) {
        self.clear_stage(cx);
        self.model.borrow_mut().retry_fetches();
    }

    fn build(&mut self, cx: &mut Cx) {
        let Some(stage) = &self.building else { return };
        let start = cx.seconds_since_app_start();
        while stage.step(cx) {
            if cx.seconds_since_app_start() - start >= BUILD_SLICE {
                self.next_frame = cx.new_next_frame();
                return;
            }
        }
        let Some(mut stage) = self.building.take() else { return };
        stage.evaluate(cx);
        self.report(cx, &stage.id, stage.rev, &stage.errors);
        let working = self.shown.as_ref().is_some_and(|s| s.id == stage.id && s.errors.is_empty());
        if working && !stage.errors.is_empty() {
            self.failed = Some((stage.id.clone(), stage.rev, stage.errors.clone()));
            stage.retire(cx);
        } else {
            self.failed = None;
            self.set_guest(cx, stage.splash.clone());
            if let Some(old) = self.shown.replace(stage) { old.retire(cx); }
            self.shader_frames = 3;
            self.next_frame = cx.new_next_frame();
        }
        self.view.redraw(cx);
    }

    /// A shader the shown preview's first draws could not compile.
    fn watch_shaders(&mut self, cx: &mut Cx) {
        if self.shader_frames == 0 { return; }
        self.shader_frames -= 1;
        if self.shader_frames > 0 { self.next_frame = cx.new_next_frame(); }
        let Some(error) = shader_error::take() else { return };
        let Some(stage) = &mut self.shown else { return };
        let error = format!("shader {error}");
        if stage.errors.contains(&error) { return; }
        stage.errors.push(error);
        let (id, rev, errors) = (stage.id.clone(), stage.rev, stage.errors.clone());
        self.report(cx, &id, rev, &errors);
        self.view.redraw(cx);
    }

    /// The shown revision can be approved: it is the one the list has, and it works.
    fn approvable(&self, id: &str, rev: u32) -> bool {
        self.building.is_none() && self.shown.as_ref().is_some_and(|s| s.id == id && s.rev == rev && s.errors.is_empty())
    }

    /// A press on the review bar: the person's alone, on the revision the bar was drawn for.
    fn press(&mut self, cx: &mut Cx, status: PreviewStatus) {
        let Some((id, rev)) = self.bound.clone() else { return };
        let model_ref = self.model.clone();
        let mut model = model_ref.borrow_mut();
        if let Some(by) = cx.injected_by() {
            let error = format!("not sent: injected input ({by})");
            log!("aires: preview {id}: {error}");
            model.errors.insert(id, (rev, error));
            return;
        }
        if model.pending.contains_key(&id) { return; }
        let text = model.drafts.get(&id).map_or(String::new(), |d| d.trim().to_string());
        if status == PreviewStatus::Feedback && text.is_empty() { return; }
        if status == PreviewStatus::Approved && !self.approvable(&id, rev) { return; }
        cx.widget_action(self.widget_uid(), PreviewAction::Verdict(Verdict { id, rev, status, text }));
    }

    fn show_pill(cx: &mut Cx, pills: &WidgetRef, pill: Pill) {
        for (path, p) in [
            (ids!(needs), Pill::NeedsReview), (ids!(approved), Pill::Approved), (ids!(rejected), Pill::Rejected),
            (ids!(feedback), Pill::Feedback), (ids!(error), Pill::Error), (ids!(revising), Pill::Revising),
        ] {
            pills.view(cx, path).set_visible(cx, p == pill);
        }
    }

    fn mark_viewport(&mut self, cx: &mut Cx) {
        if self.marked == Some(self.viewport) { return; }
        self.marked = Some(self.viewport);
        for (path, viewport) in [
            (ids!(vp_auto), Viewport::Auto), (ids!(vp_phone), Viewport::Phone), (ids!(vp_dropdown), Viewport::Dropdown),
            (ids!(vp_desktop), Viewport::Desktop), (ids!(vp_fill), Viewport::Fill),
        ] {
            let mut button = self.view.widget(cx, path);
            let on = viewport == self.viewport;
            let (ground, line) = if on { (Vec4f::from_u32(0x222933ff), Vec4f::from_u32(0x8fb0c6ff)) } else { (Vec4f::from_u32(0x20252dff), Vec4f::from_u32(0x2c333eff)) };
            script_apply_eval!(cx, button, {draw_bg +: {color: #(ground) color_default: #(ground) color_focus: #(ground) border_color: #(line) border_color_focus: #(line)}});
        }
    }

    /// What the widgets around the canvas say now.
    fn fill(&mut self, cx: &mut Cx) {
        self.mark_viewport(cx);
        let model_ref = self.model.clone();
        let model = model_ref.borrow();
        let status = self.view.label(cx, ids!(rail_status));
        status.set_visible(cx, model.status.is_some());
        status.set_text(cx, model.status.as_deref().unwrap_or(""));
        let record = model.selected_record();
        for path in [ids!(top), ids!(canvas), ids!(review)] {
            self.view.view(cx, path).set_visible(cx, record.is_some());
        }
        self.view.view(cx, ids!(empty)).set_visible(cx, record.is_none());
        let Some(record) = record else {
            self.bound = None;
            self.view.view(cx, ids!(live_strip)).set_visible(cx, false);
            self.view.view(cx, ids!(problems)).set_visible(cx, false);
            let (title, text) = match (&model.status, model.loaded) {
                (Some(status), false) => ("No previews to show", status.as_str()),
                (_, false) => ("Connecting\u{2026}", ""),
                _ => ("No design previews", "An agent sends one with devhub preview add."),
            };
            self.view.label(cx, ids!(empty_title)).set_text(cx, title);
            self.view.label(cx, ids!(empty_text)).set_text(cx, text);
            return;
        };
        let (id, rev) = (record.id.clone(), record.rev);
        self.view.label(cx, ids!(badge)).set_text(cx, &format!("Design preview from {}", record.from));
        self.view.label(cx, ids!(title)).set_text(cx, &format!("{} \u{b7} v{rev}", record.title));
        let working_note = record.working_note.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let working_active = working_note.is_some()
            || record.working_thought.as_deref().is_some_and(|s| !s.trim().is_empty())
            || record.working_stream.as_deref().is_some_and(|s| !s.trim().is_empty());
        self.view.view(cx, ids!(live_strip)).set_visible(cx, working_active);
        if working_active {
            let step = record.working_step.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_uppercase).unwrap_or_else(|| "REVISING".into());
            self.view.label(cx, ids!(live_step)).set_text(cx, &step);
            self.view.label(cx, ids!(live_headline)).set_text(cx, &format!("{} is updating this preview\u{2026}", record.from));
            self.view.label(cx, ids!(live_note)).set_text(cx, working_note.unwrap_or("Streaming live updates\u{2026}"));
        }
        if let Some(mut frame) = self.view.widget(cx, ids!(frame)).borrow_mut::<PreviewFrame>() {
            frame.size = self.viewport.size(record.size);
        }
        let shown = self.shown.as_ref().filter(|s| s.id == id);
        let mut problems = Vec::new();
        let mut note = String::new();
        if let Some(error) = model.fetch_errors.get(&(id.clone(), rev)) {
            problems.push(format!("the source did not arrive: {error}"));
            note = "Restart asks for it again.".into();
        } else if let Some((_, _, errors)) = self.failed.as_ref().filter(|(f, r, _)| *f == id && *r == rev) {
            problems = errors.clone();
            if let Some(shown) = shown { note = format!("Showing the last working rev, v{}.", shown.rev); }
        } else if let Some(stage) = shown.filter(|s| s.rev == rev) {
            problems = stage.errors.clone();
            if stage.stopped { note = "The preview stopped. Restart runs it again.".into(); }
        }
        if problems.is_empty() && record.compile_ok == Some(false) {
            problems = record.compile_errors.clone();
            if problems.is_empty() { problems.push("This revision could not be rendered.".into()); }
        }
        self.view.view(cx, ids!(problems)).set_visible(cx, !problems.is_empty());
        self.view.label(cx, ids!(problem_text)).set_text(cx, &problems.join("\n"));
        let note_line = self.view.label(cx, ids!(problem_note));
        note_line.set_visible(cx, !note.is_empty());
        note_line.set_text(cx, &note);

        self.view.label(cx, ids!(question)).set_text(cx, &record.question);
        let not_sent = model.errors.get(&id).filter(|(r, _)| *r == rev);
        let line = self.view.label(cx, ids!(not_sent));
        line.set_visible(cx, not_sent.is_some());
        line.set_text(cx, &not_sent.map_or(String::new(), |(_, e)| format!("Not sent: {}", e.trim_start_matches("not sent: "))));
        let decided = record.status != PreviewStatus::Pending && !model.revising.contains(&(id.clone(), rev));
        self.view.view(cx, ids!(choices)).set_visible(cx, !decided);
        self.view.view(cx, ids!(decided)).set_visible(cx, decided);
        if decided {
            let pills = self.view.widget(cx, ids!(verdict));
            Self::show_pill(cx, &pills, Pill::of(record));
            let at = record.verdict_ms.map_or(String::new(), |at| when(at, makepad_devhub::proto::wall_ms()));
            let via = record.verdict_source.as_deref().filter(|s| *s != "aires").map_or(String::new(), |s| format!(" \u{b7} via {s}"));
            let rev_tag = record.verdict_rev.filter(|&vr| vr != record.rev).map_or(String::new(), |vr| format!(" on v{vr}"));
            let words = match (&record.verdict_text, record.annotations.len()) {
                (Some(t), 0) => format!(" \u{2014} {t}"),
                (Some(t), n) => format!(" \u{2014} {t} ({n} pin{})", if n == 1 { "" } else { "s" }),
                (None, 0) => String::new(),
                (None, n) => format!(" \u{2014} {n} annotation{}", if n == 1 { "" } else { "s" }),
            };
            self.view.label(cx, ids!(decided_text)).set_text(cx, &format!("{at}{via}{rev_tag}{words}"));
        }
        let pending = model.pending.get(&id);
        let draft = model.drafts.get(&id).map_or("", String::as_str);
        let input = self.view.text_input(cx, ids!(draft));
        if input.text() != draft { input.set_text(cx, draft); }
        let approvable = self.approvable(&id, rev) && record.compile_ok != Some(false);
        for (path, status, enabled) in [
            (ids!(approve), PreviewStatus::Approved, approvable),
            (ids!(reject), PreviewStatus::Rejected, true),
        ] {
            let button = self.view.button(cx, path);
            button.set_disabled(cx, pending.is_some() || !enabled);
            button.set_loading(cx, pending.is_some_and(|v| v.status == status));
        }
        self.bound = Some((id, rev));
    }
}

impl Widget for PreviewPanel {
    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        self.fill(cx);
        let model_ref = self.model.clone();
        while let Some(step) = self.view.draw_walk(cx, scope, walk).step() {
            if let Some(mut list) = step.as_portal_list().borrow_mut() {
                let model = model_ref.borrow();
                self.drawn.clear();
                list.set_item_range(cx, 0, model.previews.len());
                while let Some(index) = list.next_visible_item(cx) {
                    let Some(record) = model.previews.get(index) else { continue };
                    let on = model.selected.as_deref() == Some(record.id.as_str());
                    let item = list.item(cx, index, if on { id!(RowOn) } else { id!(Row) });
                    item.label(cx, ids!(title)).set_text(cx, &record.title);
                    item.label(cx, ids!(from)).set_text(cx, &record.from);
                    item.label(cx, ids!(rev)).set_text(cx, &format!("v{}", record.rev));
                    let pills = item.widget(cx, ids!(pills));
                    Self::show_pill(cx, &pills, Pill::of(record));
                    self.drawn.insert(item.widget_uid(), record.id.clone());
                    item.draw_all_unscoped(cx);
                }
            }
        }
        DrawStep::done()
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        if self.next_frame.is_event(event).is_some() {
            self.watch_shaders(cx);
            self.build(cx);
        }
        // Handle actions while the input's provenance is still on Cx.
        let actions = cx.capture_actions(|cx| self.view.handle_event(cx, event, scope));
        if self.shown.as_mut().is_some_and(Stage::stopped_since) {
            if let Some(stage) = &self.shown {
                let (id, rev, errors) = (stage.id.clone(), stage.rev, stage.errors.clone());
                self.report(cx, &id, rev, &errors);
            }
            self.view.redraw(cx);
        }
        // Only the buttons this app made are asked: a lookup by name stops at the Splash, so a
        // mockup's widgets answer to none of these.
        let mut changed = false;
        let list = self.view.portal_list(cx, ids!(list));
        for (_, item) in list.items_with_actions(&actions) {
            let tapped = item.as_view().finger_up(&actions).is_some_and(|f| f.is_over && f.was_tap());
            let Some(id) = self.drawn.get(&item.widget_uid()).filter(|_| tapped) else { continue };
            self.model.borrow_mut().select(id);
            cx.widget_action(self.widget_uid(), PreviewAction::Wanted);
            changed = true;
        }
        for (path, viewport) in [
            (ids!(vp_auto), Viewport::Auto), (ids!(vp_phone), Viewport::Phone), (ids!(vp_dropdown), Viewport::Dropdown),
            (ids!(vp_desktop), Viewport::Desktop), (ids!(vp_fill), Viewport::Fill),
        ] {
            if self.view.button(cx, path).clicked(&actions) {
                self.viewport = viewport;
                changed = true;
            }
        }
        if self.view.button(cx, ids!(restart)).clicked(&actions) {
            self.restart(cx);
            cx.widget_action(self.widget_uid(), PreviewAction::Wanted);
            changed = true;
        }
        let input = self.view.text_input(cx, ids!(draft));
        if let Some(text) = input.changed(&actions) {
            if let Some((id, _)) = self.bound.clone() { self.model.borrow_mut().drafts.insert(id, text); }
            changed = true;
        }
        if input.returned(&actions).is_some() {
            self.press(cx, PreviewStatus::Rejected);
            changed = true;
        }
        for (path, status) in [(ids!(approve), PreviewStatus::Approved), (ids!(reject), PreviewStatus::Rejected)] {
            if self.view.button(cx, path).clicked(&actions) {
                self.press(cx, status);
                changed = true;
            }
        }
        if self.view.button(cx, ids!(change)).clicked(&actions) {
            if let Some(bound) = self.bound.clone() { self.model.borrow_mut().revising.insert(bound); }
            changed = true;
        }
        // (the mockup's own widgets go on hearing of each other)
        cx.extend_actions(actions);
        self.sync(cx);
        if changed { self.view.redraw(cx); }
    }
}

/// The demo's working mockup: tabs, buttons and switches to click through.
pub const DEMO_MOCKUP: &str = r##"// AI Hub, redrawn: three tabs, a model that loads, a share switch.
let Card = RoundedView{
    width: Fill height: Fit flow: Down spacing: 8 padding: 14
    show_bg: true
    draw_bg +: {color: #x1c2026 border_color: #x2c333e border_size: 1.0 border_radius: 4.5}
}
let Eyebrow = Label{draw_text +: {color: #x6b7482 text_style: theme.font_bold{font_size: 7.5}}}
let Name = Label{draw_text +: {color: #xeef1f6 text_style: theme.font_bold{font_size: 10.5}}}
let Note = Label{draw_text +: {color: #x8e98a6 text_style: theme.font_regular{font_size: 9}}}
let Quiet = ButtonFlat{
    padding: Inset{left: 12 right: 12 top: 7 bottom: 7}
    draw_text +: {color: #xeef1f6 color_hover: #xeef1f6 color_down: #xeef1f6 color_focus: #xeef1f6}
    draw_bg +: {color: #x20252d color_hover: #x262c36 color_down: #x222933 color_focus: #x20252d border_radius: 4.0 border_size: 1.0 border_color: #x2c333e}
}
let Call = Quiet{
    draw_text +: {color: #x0e141a color_hover: #x0e141a color_down: #x0e141a color_focus: #x0e141a}
    draw_bg +: {color: #x8fb0c6 color_hover: #xa6c3d6 color_down: #x8fb0c6 color_focus: #x8fb0c6 border_color: #x8fb0c6}
}
fn show_tab(name) {
    ui.models.set_visible(name == "models")
    ui.fleet.set_visible(name == "fleet")
    ui.usage.set_visible(name == "usage")
    ui.tab_name.set_text("Showing " + name)
}
let loaded = false
View{
    width: Fill height: Fit flow: Down spacing: 10 padding: 14
    View{width: Fill height: Fit flow: Right spacing: 8 align: Align{y: 0.5}
        Label{text: "AI Hub" draw_text +: {color: #xeef1f6 text_style: theme.font_bold{font_size: 14}}}
        View{width: Fill height: 1}
        status := Label{text: "Serving" draw_text +: {color: #x8fb59a text_style: theme.font_bold{font_size: 9}}}
    }
    View{width: Fill height: Fit flow: Right spacing: 6
        Quiet{text: "Models" on_click: || show_tab("models")}
        Quiet{text: "Fleet" on_click: || show_tab("fleet")}
        Quiet{text: "Usage" on_click: || show_tab("usage")}
    }
    tab_name := Note{text: "Showing models"}
    models := View{width: Fill height: Fit flow: Down spacing: 10
        Card{
            Eyebrow{text: "LOCAL MODELS"}
            Name{text: "Reasoning model"}
            model_state := Note{text: "Downloaded, not loaded"}
            View{width: Fill height: Fit flow: Right spacing: 8
                Call{text: "Load / unload" on_click: || {
                    loaded = !loaded
                    if loaded { ui.model_state.set_text("Loaded, 18 GB in use") }
                    else { ui.model_state.set_text("Downloaded, not loaded") }
                }}
            }
        }
        Card{
            Name{text: "Speech to text"}
            Note{text: "Ready"}
        }
    }
    fleet := View{visible: false width: Fill height: Fit flow: Down spacing: 10
        Card{
            Eyebrow{text: "OFFERED TO THE FLEET"}
            Toggle{text: "Share this computer" draw_text +: {color: #xeef1f6}}
            Note{text: "Off after 1 hour without work"}
        }
    }
    usage := View{visible: false width: Fill height: Fit flow: Down spacing: 10
        Card{
            Eyebrow{text: "USAGE"}
            Name{text: "42% of this week"}
            Slider{width: Fill text: "Warn at"}
        }
    }
}
"##;

/// The demo's broken mockup: it calls a function nobody wrote.
pub const DEMO_BROKEN: &str = r##"// A machine card whose author forgot to write fleet_load.
let load = fleet_load("node-a")
View{
    width: Fill height: Fit flow: Down padding: 14
    Label{text: "node-a"}
}
"##;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::{demo_previews, PreviewJob};
    use makepad_strict_json::parse;

    /// The demo store's answer to a request line, as the window's worker gets it.
    fn call(store: &makepad_devhub::preview::Previews, line: &str) -> Vec<PreviewRecord> {
        let tray = || makepad_devhub::askpeer::Judged { source: makepad_devhub::askpeer::Source::Tray, chain: "test".into(), why: String::new() };
        let mut out = Vec::new();
        store.serve(line, &tray, &mut out);
        assert!(out.iter().all(|l| !l.contains("\"err\"")), "{line}: {out:?}");
        out.iter().filter_map(|l| PreviewRecord::from_value(&parse(l.as_bytes()).unwrap())).collect()
    }

    /// The list the follow publishes, newest first.
    fn list(store: &makepad_devhub::preview::Previews) -> Option<PreviewSnapshot> {
        Some(PreviewSnapshot { previews: Some(call(store, "list {}")), status: None })
    }

    /// What the window fetches, shows and keeps as the list changes under it.
    #[test]
    fn only_the_selected_revision_is_fetched_and_only_while_the_window_shows() {
        let store = demo_previews();
        let mut model = PreviewModel::default();
        model.update(list(&store), Vec::new());
        assert_eq!((model.selected.as_deref(), model.waiting()), (Some("P2"), 2), "the newest that waits is selected");
        assert_eq!(model.wanted_fetch(), None, "a closed window fetches and runs nothing");
        model.visible = true;
        assert_eq!(model.wanted_fetch(), Some(("P2".into(), 1)));
        assert_eq!(model.wanted_fetch(), None, "once per revision");
        assert!(model.source().is_none());
        let record = call(&store, &PreviewJob::Fetch { id: "P2".into(), rev: 1 }.line()).remove(0);
        model.update(None, vec![PreviewResult::Fetched { id: "P2".into(), rev: 1, result: Ok(record) }]);
        assert_eq!(model.source().map(|r| r.source.as_str()), Some(DEMO_MOCKUP));
        model.fetch_failed("P1".into(), 1, "link lost".into());
        model.select("P1");
        model.requested.insert(("P1".into(), 1));
        assert_eq!(model.wanted_fetch(), None, "a failed fetch is not hammered");
        model.update(list(&store), Vec::new());
        let again = model.wanted_fetch();
        assert_eq!((model.selected.as_deref(), again), (Some("P1"), Some(("P1".into(), 1))), "the next list asks for it again, and the selection stays");

        // an update drops the old revision's source and what was said about it
        model.select("P2");
        model.errors.insert("P2".into(), (1, "not sent".into()));
        model.drafts.insert("P2".into(), "Tighter tabs".into());
        call(&store, r#"update {"id":"P2","source":"View{}"}"#);
        model.update(list(&store), Vec::new());
        assert!(model.source().is_none() && model.errors.is_empty(), "the new revision's source is not here yet");
        assert_eq!(model.drafts.get("P2").map(String::as_str), Some("Tighter tabs"), "the words stay");
        assert_eq!(model.wanted_fetch(), Some(("P2".into(), 2)));

        // the pills, and a verdict on its way
        call(&store, &PreviewJob::Report { id: "P1".into(), rev: 1, errors: vec!["2:12 not found".into()] }.line());
        let verdict = Verdict { id: "P2".into(), rev: 2, status: PreviewStatus::Feedback, text: "Tighter tabs".into() };
        model.pending.insert("P2".into(), verdict.clone());
        call(&store, &PreviewJob::Verdict(verdict.clone()).line());
        model.update(list(&store), vec![PreviewResult::Verdict { verdict, result: Ok(()) }]);
        assert!(model.pending.is_empty() && model.drafts.is_empty(), "a sent verdict takes its words");
        assert_eq!(model.previews.iter().map(|r| (r.id.as_str(), Pill::of(r))).collect::<Vec<_>>(), [("P2", Pill::Feedback), ("P1", Pill::Error)]);
        let refused = Verdict { id: "P1".into(), rev: 1, status: PreviewStatus::Rejected, text: String::new() };
        model.update(None, vec![PreviewResult::Verdict { verdict: refused, result: Err("refused: an agent".into()) }]);
        assert!(model.errors.get("P1").is_some_and(|(_, e)| e.contains("refused")), "a refused verdict is said");
        assert_eq!(model.waiting(), 1);
        // an older master is said calmly and asked again rarely; a lost one soon
        let (said, wait) = crate::source::preview_trouble("the master is older than this client (it has no `preview` service): run `devhub master restart`");
        assert_eq!((said.as_str(), wait.as_secs()), (crate::source::NO_PREVIEWS, 30));
        let (said, wait) = crate::source::preview_trouble("link lost");
        assert_eq!((said.as_str(), wait.as_secs()), ("master not reachable: link lost", 2));
        assert_eq!(Viewport::Auto.size(Some((460, 640))), Some((460, 640)));
        assert_eq!((Viewport::Auto.size(None), Viewport::Fill.size(Some((1, 1))), Viewport::Phone.size(None)), (None, None, Some((390, 844))));
    }

    /// The sandbox as the window runs it: the demo's mockup works, a mistake is reported at its
    /// line, a script that never ends is stopped, and none of them reaches the host's grants.
    #[test]
    fn mockups_run_sandboxed_and_report_their_errors_by_line() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| { makepad_widgets::script_mod(vm); });
        let run = |cx: &mut Cx, source: &str| {
            let record = PreviewRecord { id: "P1".into(), rev: 1, source: source.into(), ..PreviewRecord::default() };
            let mut stage = Stage::prepare(cx, &record);
            while stage.step(cx) {}
            stage.evaluate(cx);
            let limited = stage.splash.borrow::<Splash>().and_then(|s| s.vm_policy(cx).map(|p| (p.fuel.is_some(), p.bail_on_uncaught_error)));
            assert_eq!(limited, Some((true, true)), "the untrusted policy is on the isolate that ran the source");
            let (errors, stopped) = (stage.errors.clone(), stage.stopped);
            stage.retire(cx);
            (errors, stopped)
        };
        let (errors, stopped) = run(&mut cx, DEMO_MOCKUP);
        assert_eq!((errors, stopped), (Vec::<String>::new(), false), "the demo mockup works");
        let (errors, _) = run(&mut cx, DEMO_BROKEN);
        assert!(errors.first().is_some_and(|e| e.starts_with("2:")), "the broken one says its line: {errors:?}");
        let (errors, stopped) = run(&mut cx, "let n = 0\nloop { n += 1 }\nView{}");
        assert!(stopped && !errors.is_empty(), "a script that never ends is stopped: {errors:?}");
        let (errors, _) = run(&mut cx, "use mod.net\nlet r = net.HttpRequest{url: \"http://192.0.2.1/\"}\nnet.http_request(r, {})\nView{}");
        assert!(!errors.is_empty(), "no network: {errors:?}");
        // a mockup that works until something is pressed: the failure is said once, and kept
        let record = PreviewRecord { id: "P1".into(), rev: 1, source: "fn press() { nobody_wrote_this() }\nView{}".into(), ..PreviewRecord::default() };
        let mut stage = Stage::prepare(&mut cx, &record);
        while stage.step(&mut cx) {}
        stage.evaluate(&mut cx);
        assert!(stage.errors.is_empty() && !stage.stopped_since(), "it evaluates: {:?}", stage.errors);
        stage.splash.as_splash().call_script_fn(&mut cx, id!(press), &[]);
        stage.splash.handle_event(&mut cx, &Event::Signal, &mut Scope::empty());
        assert!(stage.stopped_since(), "a failing handler stops the preview");
        assert!(stage.errors.iter().any(|e| e.contains("nobody_wrote_this")), "and says why: {:?}", stage.errors);
        assert!(!stage.stopped_since(), "once");
        stage.retire(&mut cx);
        assert_eq!(error_lines(&[(3, 0, "no such field".into())], &[]), ["3:1 no such field"]);
        assert_eq!(error_lines(&[], &["this app stopped".into(), "out of fuel".into()]).len(), 2);
    }
}
