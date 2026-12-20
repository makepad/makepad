//! The Downloads button and its overlay. List rows are bound only inside the viewport.
#![forbid(unsafe_code)]

use super::{quarantine, DownloadItem, DownloadManager, DownloadState, Progress};
use makepad_file_preview::{detect::size_label, QuickLookAction, QuickLookSheetWidgetRefExt};
use makepad_widgets::event::TouchState;
use makepad_widgets::*;
use makepad_wm_api::WmRequest;
use std::{path::Path, time::Instant};

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    let Caption = Label{
        width: Fill height: 16 padding: Inset{} margin: Inset{}
        align: Align{y: 0.5}
        max_lines: 1 text_overflow: TextOverflow.Ellipsis
        draw_text +: {color: mod.browser_theme.tab_text_inactive text_style: theme.font_regular{font_size: 9.0}}
    }
    let Tool = ButtonFlatterIcon{
        width: 28 height: 28 margin: Inset{} padding: Inset{}
        align: Align{x: 0.5 y: 0.5}
        icon_walk: Walk{width: 18 height: 18}
        draw_icon +: {color: mod.browser_theme.toolbar_icon}
        draw_bg +: {
            border_radius: 7.0 border_size: 0.0 color: #0000
            color_hover: mod.browser_theme.btn_hover color_down: mod.browser_theme.btn_down
            color_focus: mod.browser_theme.dt_pill_active
        }
    }
    let Transfer = View{
        width: Fill height: 72 flow: Right align: Align{y: 0.5}
        spacing: 9 padding: Inset{left: 10 right: 7}
        show_bg: true
        draw_bg +: {
            hover: instance(0.0)
            down: instance(0.0)
            highlight: uniform(mod.browser_theme.menu_hover)
            pixel: fn() {
                let sdf = Sdf2d.viewport(self.pos * self.rect_size)
                sdf.box(0.0, 1.0, self.rect_size.x, self.rect_size.y - 2.0, 4.0)
                sdf.fill(vec4(self.highlight.rgb, self.highlight.a * (self.hover + self.down)))
                return sdf.result
            }
        }
        animator: Animator{
            hover: {
                default: @off
                off: AnimatorState{from: {all: Forward{duration: 0.12}} apply: {draw_bg: {hover: 0.0}}}
                on: AnimatorState{from: {all: Forward{duration: 0.05}} apply: {draw_bg: {hover: 1.0}}}
            }
            down: {
                default: @off
                off: AnimatorState{from: {all: Forward{duration: 0.1}} apply: {draw_bg: {down: 0.0}}}
                on: AnimatorState{from: {all: Forward{duration: 0.0}} apply: {draw_bg: {down: 0.5}}}
            }
        }
        badge := RoundedView{
            width: 38 height: 42 align: Align{x: 0.5 y: 0.5}
            draw_bg +: {color: mod.browser_theme.dt_pill_active border_radius: 5.0}
            kind := Caption{
                width: Fit
                draw_text +: {color: mod.browser_theme.dt_accent_text text_style: theme.font_bold{font_size: 8.5}}
            }
        }
        View{width: Fill height: Fit flow: Down spacing: 1
            filename := Caption{height: 19
                draw_text +: {color: mod.browser_theme.tab_text text_style: theme.font_bold{font_size: 10.5}}
            }
            source_host := Caption{}
            progress := View{width: Fill height: 4 margin: Inset{top: 2 bottom: 1}
                transfer_bar := ProgressBarFlat{width: Fill height: 4 ease_secs: 0.1
                    draw_bg +: {thickness: 4.0 color_primary: mod.browser_theme.omnibox_ring track_color: mod.browser_theme.dt_badge_bg}
                }
            }
            details := Caption{}
        }
        controls := View{
            width: Fit height: Fit flow: Right spacing: 2 align: Align{y: 0.5}
            quick := Tool{a11y_name: "Quick Look" draw_icon.svg: crate_resource("self:resources/icons/quick_look.svg")}
            reveal := Tool{a11y_name: "Reveal in Files" draw_icon.svg: crate_resource("self:resources/icons/search.svg")}
            pause := ButtonFlatter{
                text: "Pause" width: Fit height: 28 margin: Inset{} padding: Inset{left: 5 right: 5}
                align: Align{x: 0.5 y: 0.5}
                draw_text +: {
                    color: mod.browser_theme.dt_accent_text color_hover: mod.browser_theme.omnibox_ring
                    text_style: theme.font_regular{font_size: 9.5}
                }
                draw_bg +: {border_radius: 6.0 color_hover: mod.browser_theme.btn_hover}
            }
            cancel := Tool{a11y_name: "Cancel download" icon_walk: Walk{width: 14 height: 14}
                draw_icon.svg: crate_resource("self:resources/icons/close.svg")
            }
        }
    }
    mod.widgets.DownloadPanel = set_type_default() do #(DownloadPanel::register_widget(vm)){
        width: Fill height: Fill flow: Overlay
        align: Align{x: 1.0 y: 0.0}
        padding: Inset{top: 48 right: 12 left: 12 bottom: 16}
        download_card := GaussRoundedView{
            width: 376 height: 136 flow: Down
            padding: Inset{left: 6 right: 6 bottom: 6 top: 4}
            draw_bg +: {
                corner_radius: 12.0
                border_width: 1.0 border_alpha: 0.14 border_color: mod.browser_theme.tab_text
                tint_color: mod.browser_theme.menu_bg tint_alpha: 0.86 fallback_color: mod.browser_theme.menu_bg
                shadow_color: mod.browser_theme.menu_shadow shadow_radius: 18.0 shadow_offset: vec2(0.0, 5.0)
                rim_width: 1.0 specular_strength: 0.04 inner_shadow_alpha: 0.035
            }
            View{width: Fill height: 40 flow: Right align: Align{y: 0.5} spacing: 3
                padding: Inset{left: 10 right: 3}
                Caption{
                    text: "Downloads" height: 24
                    draw_text +: {color: mod.browser_theme.tab_text text_style: theme.font_bold{font_size: 12.5}}
                }
                download_clear := ButtonFlatter{
                    text: "Clear Completed" height: 26 margin: Inset{} padding: Inset{left: 7 right: 7}
                    align: Align{x: 0.5 y: 0.5}
                    draw_text +: {
                        color: mod.browser_theme.dt_accent_text color_hover: mod.browser_theme.omnibox_ring
                        text_style: theme.font_regular{font_size: 9.5}
                    }
                    draw_bg +: {border_radius: 6.0 color_hover: mod.browser_theme.btn_hover}
                }
                download_dismiss := Tool{a11y_name: "Dismiss downloads" icon_walk: Walk{width: 13 height: 13}
                    draw_icon.svg: crate_resource("self:resources/icons/close.svg")
                }
            }
            SolidView{width: Fill height: 1 margin: Inset{left: 9 right: 9} draw_bg +: {color: mod.browser_theme.dt_hairline}}
            download_notice := Caption{visible: false align: Align{x: 0.5 y: 0.5} height: 24}
            download_empty := Caption{
                visible: false height: Fill align: Align{x: 0.5 y: 0.5}
                text: "No downloads yet" draw_text +: {text_style: theme.font_regular{font_size: 10.5}}
            }
            download_list := View{width: Fill height: Fill
                download_rows := PortalList{width: Fill height: Fill flow: Down
                    Row := Transfer{}
                }
            }
        }
    }
    mod.widgets.DownloadLayer = View{
        width: Fill height: Fill flow: Overlay
        download_panel := View{visible: false width: Fill height: Fill
            download_content := mod.widgets.DownloadPanel{}
        }
        preview_layer := View{visible: false width: Fill height: Fill
            download_sheet := QuickLookSheet{
                pane +: {
                    enable_playback: false
                    glass +: {header +: {open_file +: {visible: false}}}
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Operation { SetPaused(bool), Cancel, QuickLook, Reveal }

#[derive(Clone, Copy, Debug, PartialEq)]
struct RowAction {
    index: usize,
    id: u64,
    operation: Operation,
}

impl RowAction {
    fn file(self, downloads: &DownloadManager) -> Option<&DownloadItem> {
        downloads.items().get(self.index).filter(|d| d.id == self.id)
    }
}

impl DownloadItem {
    fn completed_path(&self) -> Option<&str> {
        if self.state != DownloadState::Completed || self.saved_path.as_os_str().is_empty() { return None; }
        self.saved_path.to_str()
    }

    fn reveal_request(&self) -> Option<WmRequest> {
        Some(WmRequest::Reveal { path: self.completed_path()?.to_owned() })
    }

    fn drag_item(&self) -> Option<DragItem> {
        if self.requires_confirmation() { return None; }
        Some(DragItem::FilePath { path: self.completed_path()?.to_owned(), internal_id: None })
    }

    fn detail(&self, speed: u64, paused: bool) -> String {
        match self.state {
            DownloadState::Completed if self.requires_confirmation() => "Potentially dangerous file".into(),
            DownloadState::Completed => size_label(self.received_bytes),
            DownloadState::Failed => format!("Failed · {}", self.error.as_deref().unwrap_or("Download error")),
            DownloadState::Canceled => "Canceled".into(),
            DownloadState::InProgress => {
                let mut bytes = size_label(self.received_bytes);
                if let Some(total) = self.total_bytes { bytes.push_str(&format!(" of {}", size_label(total))); }
                if paused { format!("{bytes} · Paused") } else { format!("{bytes} · {}/s", size_label(speed)) }
            }
        }
    }

    fn bind(&self, cx: &mut Cx, row: &WidgetRef, index: usize, transfer: Option<&Progress>) {
        let kind = Path::new(&self.filename).extension().and_then(|s| s.to_str())
            .filter(|s| s.len() <= 4 && s.bytes().all(|c| c.is_ascii_alphanumeric())).unwrap_or("file");
        row.label(cx, ids!(kind)).set_text(cx, &kind.to_ascii_uppercase());
        row.label(cx, ids!(filename)).set_text(cx, &self.filename);
        row.label(cx, ids!(source_host)).set_text(cx, &quarantine::host(&self.url));
        let active = self.state == DownloadState::InProgress;
        let pausable = active && transfer.is_some_and(|p| p.control.can_pause());
        let paused = transfer.is_some_and(|p| p.control.is_paused());
        let speed = transfer.map_or(0, |p| p.bytes_per_sec.load(std::sync::atomic::Ordering::Relaxed));
        row.label(cx, ids!(details)).set_text(cx, &self.detail(speed, paused));
        if pausable { row.button(cx, ids!(pause)).set_text(cx, if paused { "Resume" } else { "Pause" }); }
        let done = self.completed_path().is_some();
        if let Some(mut view) = row.as_view().borrow_mut() {
            view.cursor = done.then_some(MouseCursor::Hand);
        }
        let progress = row.view(cx, ids!(progress));
        progress.set_visible(cx, active);
        if active {
            let frac = self.total_bytes.filter(|&n| n > 0)
                .map_or(if paused { 0. } else { -1. }, |total| (self.received_bytes as f64 / total as f64).min(1.));
            let bar = row.progress_bar(cx, ids!(transfer_bar));
            if bar.value() != frac { bar.set_value(cx, frac); }
        }
        // Button presses snapshot the download id even if inserting a new row
        // changes which file is under the pointer before release.
        for (path, show, operation) in [
            (ids!(pause), pausable, Operation::SetPaused(!paused)),
            (ids!(cancel), active, Operation::Cancel),
            (ids!(quick), done, Operation::QuickLook),
            (ids!(reveal), done, Operation::Reveal),
        ] {
            let button = row.button(cx, path);
            button.set_visible(cx, show);
            button.set_action_data(RowAction { index, id: self.id, operation });
        }
    }
}

#[derive(Script, ScriptHook, Widget)]
pub struct DownloadPanel {
    #[source] source: ScriptObjectRef,
    #[deref] view: View,
    #[rust] popup: Option<DrawList2d>,
}

impl Widget for DownloadPanel {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        self.view.handle_event(cx, event, scope);
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        let size = cx.peek_walk_turtle(walk).size;
        let count = scope.data.get::<DownloadManager>().map_or(0, |d| d.items().len());
        let notice = self.view.label(cx, ids!(download_notice)).visible();
        let card = self.view.gauss_rounded_view(cx, ids!(download_card));
        if let Some(mut glass) = card.borrow_mut() {
            // The height limits the viewport, never the number of transfers.
            let rows = count.clamp(1, 5) as f64 * 72.;
            let height = 51. + rows + if notice { 24. } else { 0. };
            glass.walk.width = Size::Fixed((size.x - 24.).clamp(0., 376.));
            glass.walk.height = Size::Fixed((size.y - 64.).clamp(0., height));
        }
        // Keep the list's yielded rows in the same overlay as the glass.
        // Otherwise they become part of the background it samples.
        let popup = self.popup.get_or_insert_with(|| DrawList2d::new(cx));
        popup.begin_popup_overlay(cx);
        while let Some(step) = self.view.draw_walk(cx, scope, walk).step() {
            let Some(mut list) = step.borrow_mut::<PortalList>() else { continue };
            let Some(downloads) = scope.data.get::<DownloadManager>() else { continue };
            list.set_item_range(cx, 0, count);
            while let Some(i) = list.next_visible_item(cx) {
                if i >= count { continue; }
                let index = count - 1 - i;
                let file = &downloads.items()[index];
                let row = list.item(cx, i, id!(Row));
                file.bind(cx, &row, index, downloads.progress(file.id));
                row.draw_all(cx, &mut Scope::empty());
            }
        }
        popup.end(cx);
        DrawStep::done()
    }
}

#[derive(Default)]
pub(crate) struct Popover {
    open: bool,
    preview: bool,
    confirm_preview: Option<u64>,
    pressed: bool,
    drag: Option<(Vec2d, DragItem, String)>,
    latest: Option<String>,
    active: Vec<(usize, u64)>,
    fraction: Option<f32>,
    spinning: bool,
    bounce: Option<Instant>,
    next: NextFrame,
}

impl Popover {
    pub(crate) fn latest(&self) -> Option<&str> {
        self.latest.as_deref()
    }

    fn ring(&mut self, cx: &mut Cx, toolbar: ButtonRef) {
        let Some(mut button) = toolbar.borrow_mut() else { return };
        let mut bounce = 0.;
        if let Some(start) = self.bounce {
            let t = start.elapsed().as_secs_f32() / 0.4;
            if t < 1. {
                bounce = (t * std::f32::consts::TAU).sin() * (1. - t) * 3.;
            } else {
                self.bounce = None;
            }
        }
        let turn = if self.spinning { (cx.seconds_since_app_start() * 0.8).fract() as f32 } else { 0. };
        let vars = &mut button.draw_bg.draw_vars;
        vars.set_dyn_instance(cx, id!(sweep), &[self.fraction.unwrap_or(0.)]);
        vars.set_dyn_instance(cx, id!(turn), &[turn]);
        vars.set_dyn_instance(cx, id!(bounce), &[bounce]);
        vars.set_dyn_instance(cx, id!(opened), &[if self.open { 1. } else { 0. }]);
        button.redraw(cx);
        if (self.spinning || self.bounce.is_some()) && !cx.next_frame_is_pending(self.next) {
            self.next = cx.new_next_frame();
        }
    }
}

impl crate::App {
    pub(crate) fn sync_download_bar(&mut self, cx: &mut Cx) {
        let pop = &mut self.download_popover;
        let items = self.downloads.items();
        let mut toolbar = self.ui.button(cx, ids!(toolbar_downloads));
        let latest = items.last().map(|d| d.filename.as_str());
        let changed = latest != pop.latest();
        if changed {
            pop.latest = latest.map(str::to_owned);
            let name = latest.map_or_else(|| "Downloads".to_owned(), |file| format!("Downloads · {file}"));
            script_apply_eval!(cx, toolbar, {a11y_name: #(name)});
        }
        // Progress updates only visit active transfers, including any that
        // just completed. Never walk or clone the full profile history.
        let completed = |item: &DownloadItem| item.state == DownloadState::Completed;
        if (changed && items.last().is_some_and(completed))
            || pop.active.iter().any(|&(i, id)| items.get(i).is_some_and(|d| d.id == id && completed(d))) {
            pop.bounce = Some(Instant::now());
        }
        pop.active.clear();
        let (mut received, mut total) = (0f64, 0f64);
        let mut indeterminate = false;
        pop.spinning = false;
        for (i, progress) in self.downloads.active.values() {
            let d = &items[*i];
            pop.active.push((*i, d.id));
            received += d.received_bytes as f64;
            total += d.total_bytes.unwrap_or_default() as f64;
            indeterminate |= d.total_bytes.is_none();
            pop.spinning |= d.total_bytes.is_none() && !progress.control.is_paused();
        }
        pop.fraction = if pop.active.is_empty() { None }
            else if indeterminate { Some(0.28) }
            else { Some(((received / total.max(1.)) as f32).clamp(0.02, 1.)) };
        pop.ring(cx, toolbar);
        let empty = items.is_empty();
        self.ui.label(cx, ids!(download_empty)).set_visible(cx, empty);
        self.ui.view(cx, ids!(download_list)).set_visible(cx, !empty);
        self.ui.button(cx, ids!(download_clear)).set_visible(cx, items.len() > pop.active.len());
        if pop.open { self.ui.widget(cx, ids!(download_panel)).redraw(cx); }
    }

    fn set_downloads_open(&mut self, cx: &mut Cx, open: bool) {
        let pop = &mut self.download_popover;
        pop.open = open;
        pop.confirm_preview = None;
        pop.drag = None;
        pop.pressed = false;
        self.ui.label(cx, ids!(download_notice)).set_visible(cx, false);
        self.ui.view(cx, ids!(download_panel)).set_visible(cx, open);
        if open {
            self.set_menu_open(cx, false);
            self.ui.portal_list(cx, ids!(download_rows)).set_first_id_and_scroll(0, 0.);
        }
        self.sync_download_bar(cx);
    }

    pub(crate) fn download_event(&mut self, cx: &mut Cx, event: &Event) -> bool {
        let pop = &mut self.download_popover;
        if pop.next.is_event(event).is_some() {
            pop.next = NextFrame::default();
            pop.ring(cx, self.ui.button(cx, ids!(toolbar_downloads)));
        }
        if !pop.open && !pop.preview { return false; }
        // Route the whole gesture to the overlay, including a release past
        // its edge. Web content underneath must never receive these clicks.
        let card = self.ui.widget(cx, ids!(download_card)).area();
        let rect = card.is_valid(cx).then(|| card.rect(cx));
        let inside = |point| pop.preview || rect.is_some_and(|r| r.contains(point));
        let take = match event {
            Event::KeyDown(e) if pop.open && e.key_code == KeyCode::Escape => {
                self.set_downloads_open(cx, false);
                return true;
            }
            Event::MouseDown(e) => {
                pop.pressed = inside(e.abs);
                if !pop.pressed {
                    let toolbar = self.ui.button(cx, ids!(toolbar_downloads)).area();
                    if !toolbar.is_valid(cx) || !toolbar.rect(cx).contains(e.abs) {
                        self.set_downloads_open(cx, false);
                    }
                    return false;
                }
                true
            }
            Event::TouchUpdate(e) => {
                if e.touches.iter().any(|t| t.state == TouchState::Start && !inside(t.abs)) {
                    self.set_downloads_open(cx, false);
                    return false;
                }
                true
            }
            Event::MouseMove(e) => {
                if pop.drag.as_ref().is_some_and(|(start, ..)| (e.abs - *start).length() >= makepad_platform::event::TAP_COUNT_DISTANCE) {
                    if let Some((_, item, name)) = pop.drag.take() {
                        let chip = cx.with_vm(|vm| {
                            let value = script_eval!(vm, { use mod.widgets.* DragChip{} });
                            WidgetRef::script_from_value(vm, value)
                        });
                        chip.label(cx, ids!(label)).set_text(cx, &name);
                        cx.start_dragging_with(vec![item], chip, dvec2(14., 10.));
                        self.set_downloads_open(cx, false);
                        return true;
                    }
                }
                pop.pressed || inside(e.abs)
            }
            Event::MouseUp(e) => {
                pop.drag = None;
                std::mem::take(&mut pop.pressed) || inside(e.abs)
            }
            Event::Scroll(e) => inside(e.abs),
            Event::Pinch(e) => inside(e.abs),
            Event::KeyDown(_) | Event::KeyUp(_) | Event::TextInput(_) | Event::TextRangeReplace(_)
                | Event::TextCopy(_) | Event::TextCut(_) => pop.preview,
            Event::WindowLostFocus(_) if pop.open => {
                self.set_downloads_open(cx, false);
                false
            }
            _ => false,
        };
        if take {
            self.ui.widget(cx, ids!(download_layer)).handle_event(cx, event, &mut Scope::with_data(&mut self.downloads));
        }
        take
    }

    pub(crate) fn download_actions(&mut self, cx: &mut Cx, actions: &Actions) {
        let sheet = self.ui.quick_look_sheet(cx, ids!(download_sheet));
        if self.download_popover.preview {
            if sheet.action(actions) == QuickLookAction::Closed {
                self.download_popover.preview = false;
                self.ui.view(cx, ids!(preview_layer)).set_visible(cx, false);
                self.set_downloads_open(cx, true);
            }
            return;
        }
        if self.ui.button(cx, ids!(toolbar_downloads)).clicked(actions) {
            return self.set_downloads_open(cx, !self.download_popover.open);
        }
        if !self.download_popover.open { return; }
        if self.ui.button(cx, ids!(download_dismiss)).clicked(actions) {
            return self.set_downloads_open(cx, false);
        }
        if self.ui.button(cx, ids!(download_clear)).clicked(actions) {
            self.downloads.clear_finished();
            if self.shown_url == crate::history_store::DOWNLOADS {
                self.navigate_from_omnibox(cx, crate::history_store::DOWNLOADS);
            }
            return self.set_downloads_open(cx, !self.downloads.items().is_empty());
        }
        for (_, row) in self.ui.portal_list(cx, ids!(download_rows)).items_with_actions(actions) {
            let Some(down) = row.as_view().finger_down(actions) else { continue };
            if !down.device.is_primary_hit() || down.device.is_touch() { continue; }
            let Some(data) = row.button(cx, ids!(quick)).action_data() else { continue };
            if let Some(d) = data.downcast_ref::<RowAction>().and_then(|a| a.file(&self.downloads)) {
                self.download_popover.drag = d.drag_item().map(|file| (down.abs, file, d.filename.clone()));
            }
        }
        for action in actions.iter().filter_map(|a| a.as_widget_action()) {
            let Some(&command) = action.data.as_ref().and_then(|d| d.downcast_ref::<RowAction>()) else { continue };
            if !matches!(action.cast::<ButtonAction>(), ButtonAction::Clicked(_)) { continue; }
            let Some(file) = command.file(&self.downloads) else { continue };
            match command.operation {
                Operation::SetPaused(paused) => {
                    self.downloads.set_paused(command.id, paused);
                    self.sync_download_bar(cx);
                }
                Operation::Cancel => self.downloads.cancel(command.id),
                Operation::QuickLook => {
                    let Some(path) = file.completed_path() else { continue };
                    if file.requires_confirmation() && self.download_popover.confirm_preview != Some(file.id) {
                        self.download_popover.confirm_preview = Some(file.id);
                        let notice = self.ui.label(cx, ids!(download_notice));
                        notice.set_text(cx, "This file may run code. Click preview again to confirm.");
                        notice.set_visible(cx, true);
                        self.ui.widget(cx, ids!(download_panel)).redraw(cx);
                        continue;
                    }
                    sheet.set_path(cx, path);
                    self.set_downloads_open(cx, false);
                    self.download_popover.preview = true;
                    self.ui.view(cx, ids!(preview_layer)).set_visible(cx, true);
                }
                Operation::Reveal => {
                    let Some(req) = file.reveal_request() else { continue };
                    if makepad_wm_api::send(cx, &req) {
                        self.set_downloads_open(cx, false);
                    } else {
                        let notice = self.ui.label(cx, ids!(download_notice));
                        notice.set_text(cx, "Reveal in Files needs a window manager.");
                        notice.set_visible(cx, true);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::App;
    use std::fs;

    #[test]
    fn download_reveal_and_drag_use_only_the_published_file() {
        let mut manager = DownloadManager::default();
        let mut file = manager.item("https://example.test/a", "a.pdf", "application/pdf", None, 1);
        assert!(file.drag_item().is_none() && file.reveal_request().is_none());
        let path = "Downloads/a (1).pdf".to_owned();
        file.finish(Ok(path.clone().into()));
        let request = file.reveal_request().unwrap();
        assert_eq!(WmRequest::parse(&request.to_json()), Some(WmRequest::Reveal { path: path.clone() }));
        assert_eq!(file.drag_item(), Some(DragItem::FilePath { path, internal_id: None }));
        file.state = DownloadState::Canceled;
        assert!(file.drag_item().is_none() && file.reveal_request().is_none());
    }

    #[test]
    fn downloads_popover_dismisses_and_clear_keeps_the_files() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.init_cx_os();
        let mut app = cx.with_vm(|vm| App::from_script_mod(vm, <App as AppMain>::script_mod));
        let dir = std::env::temp_dir().join(format!("browser-download-panel-{}", std::process::id()));
        app.downloads = DownloadManager::load(dir.clone(), None);
        let panel = app.ui.widget(&cx, ids!(download_panel));
        let click = |cx: &mut Cx, app: &mut App, path: &[LiveId]| {
            let uid = app.ui.button(cx, path).widget_uid();
            let actions = cx.capture_actions(|cx| cx.widget_action(uid, ButtonAction::Clicked(KeyModifiers::default())));
            app.handle_actions(cx, &actions);
        };
        app.sync_download_bar(&mut cx);
        assert!(!panel.visible());
        click(&mut cx, &mut app, ids!(toolbar_downloads));
        assert!(panel.visible() && app.ui.label(&cx, ids!(download_empty)).visible());
        app.downloads.save_completed("https://example.test/first", "first.txt", "text/plain", b"x", 1);
        app.sync_download_bar(&mut cx);
        assert!(panel.visible() && !app.ui.label(&cx, ids!(download_empty)).visible());
        let size = dvec2(460., 360.);
        let pass = DrawPass::new(&mut cx);
        let mut root = DrawList2d::new(&mut cx);
        let overlay = Overlay { draw_list: DrawList::new(&mut cx) };
        pass.set_size(&mut cx, size);
        {
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(&mut cx, &event);
            let mut cx = Cx2d::new(&mut draw);
            cx.begin_pass(&pass, None);
            root.begin_always(&mut cx);
            overlay.begin(&mut cx);
            cx.begin_root_turtle(size, Layout::flow_overlay());
            panel.draw_all(&mut cx, &mut Scope::with_data(&mut app.downloads));
            cx.end_pass_sized_turtle();
            overlay.end(&mut cx);
            root.end(&mut cx);
            cx.end_pass(&pass);
        }
        let (_, row) = app.ui.portal_list(&cx, ids!(download_rows)).get_item(0).expect("first download");
        assert_eq!(row.label(&cx, ids!(filename)).text(), "first.txt");
        assert_eq!(row.label(&cx, ids!(source_host)).text(), "example.test");
        assert!(row.button(&cx, ids!(quick)).visible() && row.button(&cx, ids!(reveal)).visible());
        assert!(!row.button(&cx, ids!(cancel)).visible());
        assert!(!row.button(&cx, ids!(pause)).visible());
        let data = row.button(&cx, ids!(reveal)).action_data().unwrap();
        let action = *data.downcast_ref::<RowAction>().unwrap();
        assert_eq!(action.operation, Operation::Reveal);
        assert_eq!(action.file(&app.downloads).unwrap().reveal_request(),
            Some(WmRequest::Reveal { path: dir.join("first.txt").to_string_lossy().into_owned() }));
        let sheet = app.ui.quick_look_sheet(&cx, ids!(download_sheet));
        assert!(!sheet.button(&cx, ids!(open_file)).visible());
        click(&mut cx, &mut app, ids!(download_dismiss));
        assert!(!panel.visible());
        app.downloads.save_completed("", "second.txt", "text/plain", b"y", 2);
        app.sync_download_bar(&mut cx);
        click(&mut cx, &mut app, ids!(toolbar_downloads));
        assert!(panel.visible() && app.download_popover.latest() == Some("second.txt"));
        click(&mut cx, &mut app, ids!(download_clear));
        assert!(app.downloads.items().is_empty() && !panel.visible());
        assert_eq!(fs::read(dir.join("first.txt")).unwrap(), b"x");
        fs::remove_dir_all(dir).unwrap();
    }
}
