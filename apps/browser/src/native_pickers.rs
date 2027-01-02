#![forbid(unsafe_code)]
//! Native controls are anchored to the page, with one response per activation.
//! Only visible dropdown rows are drawn. A file dialog returns bytes, never paths.

use makepad_web_renderer::wt::WebA11yOptionSummary;
use makepad_web_runtime::embedded_navigation::FrameResponses;
use makepad_widgets::*;
use std::sync::Arc;

const ROW: f64 = 28.;
type Files = Vec<(String, String, Arc<[u8]>)>;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    mod.widgets.FormPopup = set_type_default() do #(FormPopup::register_widget(vm)){
        width: Fill height: Fit
        card +: {color: mod.browser_theme.menu_bg}
        highlight +: {color: mod.browser_theme.menu_hover}
        text +: {color: mod.browser_theme.tab_text text_style: theme.font_regular{font_size: 10.5}}
        muted: mod.browser_theme.toolbar_icon_muted
        accent: mod.browser_theme.omnibox_ring
    }
}

struct Picker {
    placement: (u64, u64),
    file_dialog: Option<LiveId>,
    reply: Box<dyn FnOnce(Option<usize>, Option<String>, Files) + Send>,
    step: Box<dyn Fn(&str, i32) -> Option<String> + Send>,
    anchor: Rect,
    viewport: Rect,
    kind: String,
    value: String,
    editing: bool,
    rows: Vec<WebA11yOptionSummary>,
    selected: Option<usize>,
    first: usize,
    hovered: Option<usize>,
}

impl Picker {
    fn move_by(&mut self, step: i32) {
        if self.kind != "select" {
            if let Some(value) = (self.step)(&self.value, step) {
                self.value = value;
                self.editing = false;
            }
            return;
        }
        let count = self.rows.len();
        if count == 0 { return; }
        let start = self.selected.map_or(if step < 0 { count - 1 } else { 0 },
            |at| at.saturating_add_signed(step as isize).min(count - 1));
        let next = if step < 0 {
            (0..=start).rev().find(|&i| !self.rows[i].disabled)
        } else {
            (start..count).find(|&i| !self.rows[i].disabled)
        };
        if let Some(i) = next { self.selected = Some(i); }
        self.hovered = None;
    }

    fn bounds(&self) -> Rect {
        let v = self.viewport;
        let width = self.anchor.size.x.max(260.).min(v.size.x);
        let x = self.anchor.pos.x.clamp(v.pos.x, (v.pos.x + v.size.x - width).max(v.pos.x));
        let bottom = self.anchor.pos.y + self.anchor.size.y;
        let below = (v.pos.y + v.size.y - bottom).max(0.);
        let above = (self.anchor.pos.y - v.pos.y).max(0.);
        let rows = if self.kind == "select" { self.rows.len() } else { 2 };
        let height = (rows as f64 * ROW).min((above.max(below) / ROW).floor().max(1.) * ROW);
        let y = if height <= below { bottom } else { self.anchor.pos.y - height };
        Rect { pos: dvec2(x, y.clamp(v.pos.y, (v.pos.y + v.size.y - height).max(v.pos.y))), size: dvec2(width, height) }
    }
}

#[derive(Script, ScriptHook, Widget)]
pub struct FormPopup {
    #[uid] uid: WidgetUid,
    #[source] source: ScriptObjectRef,
    #[walk] walk: Walk,
    #[redraw] #[rust] area: Area,
    #[live] card: DrawColor,
    #[live] highlight: DrawColor,
    #[live] text: DrawText,
    #[live] muted: Vec4f,
    #[live] accent: Vec4f,
    #[rust] picker: Option<Picker>,
}

impl FormPopup {
    fn finish(&mut self, cx: &mut Cx, commit: bool, files: Files) {
        let Some(p) = self.picker.take() else { return };
        let index = p.selected.filter(|&i| commit && !p.rows[i].disabled);
        let value = (commit && p.kind != "select" && p.kind != "file").then_some(p.value);
        (p.reply)(index, value, files);
        self.redraw(cx);
    }

    fn intercept(&mut self, cx: &mut Cx, event: &Event) -> bool {
        let Some(p) = &mut self.picker else { return false };
        if let Some(id) = p.file_dialog {
            if let Event::Actions(actions) = event {
                for action in actions {
                    let Some(result) = action.downcast_ref::<FileDialogAction>().filter(|d| d.id() == id) else { continue };
                    match result {
                        FileDialogAction::FileLoaded { files, .. } => self.finish(cx, true,
                            files.iter().map(|f| (f.name.clone(), f.mime.clone(), f.bytes.clone())).collect()),
                        FileDialogAction::FileOpened { files, .. } => {
                            // Locked applications receive descriptors instead of paths.
                            let files = files.clone();
                            let limits = cx.virtual_file_limits();
                            let job = cx.task_pool().submit(makepad_platform::thread::Class::Background, move || {
                                use std::io::Read;
                                let mut remaining = limits.max_total_size;
                                let loaded = files.into_iter().map(|file| {
                                    let limit = remaining.min(limits.max_file_size);
                                    let mut bytes = Vec::new();
                                    file.file.as_ref().take(limit.saturating_add(1)).read_to_end(&mut bytes).ok()?;
                                    let size = bytes.len() as u64;
                                    if size > limit { return None; }
                                    remaining -= size;
                                    Some(VirtualFile { name: file.name, size, bytes: bytes.into(), mime: String::new() })
                                }).collect::<Option<Vec<_>>>();
                                Cx::post_action(match loaded {
                                    Some(files) => FileDialogAction::FileLoaded { id, files },
                                    None => FileDialogAction::FileCancelled { id },
                                });
                            });
                            match job {
                                Ok(task) => task.detach(),
                                Err(e) => {
                                    log!("Cannot load selected files: {e}");
                                    self.finish(cx, false, Vec::new());
                                }
                            }
                        }
                        FileDialogAction::FileCancelled { .. } => self.finish(cx, false, Vec::new()),
                        _ => continue,
                    }
                    break;
                }
            }
            return false;
        }
        let rect = p.bounds();
        match event {
            Event::MouseDown(e) if !rect.contains(e.abs) => {
                self.finish(cx, false, Vec::new());
                return false;
            }
            Event::Scroll(e) if rect.contains(e.abs) => {
                let visible = (rect.size.y / ROW) as usize;
                let by = (e.scroll.y / ROW).abs().ceil() as isize * e.scroll.y.signum() as isize;
                p.first = p.first.saturating_add_signed(by).min(p.rows.len().saturating_sub(visible));
                p.hovered = None;
            }
            Event::KeyDown(e) => {
                let visible = (rect.size.y / ROW) as i32;
                match e.key_code {
                    KeyCode::Escape => self.finish(cx, false, Vec::new()),
                    KeyCode::ReturnKey | KeyCode::NumpadEnter => self.finish(cx, true, Vec::new()),
                    KeyCode::Tab => { self.finish(cx, false, Vec::new()); return false; }
                    KeyCode::ArrowDown => p.move_by(1),
                    KeyCode::ArrowUp => p.move_by(-1),
                    KeyCode::PageUp => p.move_by(-visible),
                    KeyCode::PageDown => p.move_by(visible),
                    KeyCode::Home if !p.rows.is_empty() => { p.selected = None; p.move_by(1); }
                    KeyCode::End if !p.rows.is_empty() => { p.selected = None; p.move_by(-1); }
                    KeyCode::Backspace => { p.editing = true; p.value.pop(); }
                    _ => {}
                }
                if let Some(p) = &mut self.picker {
                    if let Some(i) = p.selected {
                        p.first = p.first.min(i).max((i + 1).saturating_sub(visible as usize));
                    }
                }
            }
            Event::TextInput(e) if p.kind != "select" => {
                if !p.editing { p.value.clear(); p.editing = true; }
                p.value.extend(e.input.chars().filter(|c| !c.is_control()));
            }
            Event::KeyUp(_) | Event::TextInput(_) => return true,
            _ => return false,
        }
        self.redraw(cx);
        true
    }
}

impl Widget for FormPopup {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, _: &mut Scope) {
        let Some(p) = self.picker.as_mut().filter(|p| p.file_dialog.is_none()) else { return };
        let rect = p.bounds();
        let row = |abs: Vec2d| ((abs.y - rect.pos.y) / ROW) as usize;
        match event.hits(cx, self.area) {
            Hit::FingerDown(e) => cx.fingers.mark_press_as_keeping_key_focus(e.digit_id),
            Hit::FingerHoverIn(e) | Hit::FingerHoverOver(e) => {
                cx.set_cursor(MouseCursor::Hand);
                let hovered = Some(p.first + row(e.abs));
                if p.hovered != hovered { p.hovered = hovered; self.redraw(cx); }
            }
            Hit::FingerHoverOut(_) => { p.hovered = None; self.redraw(cx); }
            Hit::FingerUp(e) if e.is_over && e.was_tap() && row(e.abs_start) == row(e.abs) => {
                if p.kind == "select" {
                    let i = p.first + row(e.abs);
                    if p.rows.get(i).is_none_or(|o| o.disabled) { return; }
                    p.selected = Some(i);
                    self.finish(cx, true, Vec::new());
                } else if row(e.abs) == 1 {
                    let x = e.abs.x - rect.pos.x;
                    if x < 90. {
                        p.move_by(if x < 45. { -1 } else { 1 });
                        self.redraw(cx);
                    } else { self.finish(cx, true, Vec::new()); }
                }
            }
            _ => {}
        }
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, _: &mut Scope, _: Walk) -> DrawStep {
        let Some(p) = self.picker.as_ref().filter(|p| p.file_dialog.is_none()) else { return DrawStep::done() };
        let rect = p.bounds();
        cx.begin_turtle(Walk::abs_rect(rect), Layout { clip_x: true, clip_y: true, ..Default::default() });
        self.card.draw_abs(cx, rect);
        let plain = self.text.color;
        if p.kind == "select" {
            let count = (rect.size.y / ROW) as usize;
            for (i, option) in p.rows.iter().enumerate().skip(p.first).take(count) {
                let pos = rect.pos + dvec2(0., ROW * (i - p.first) as f64);
                if Some(i) == p.hovered.or(p.selected) {
                    self.highlight.draw_abs(cx, Rect { pos, size: dvec2(rect.size.x, ROW) });
                }
                self.text.color = if option.disabled { self.muted } else if option.selected { self.accent } else { plain };
                if option.selected { self.text.draw_abs(cx, pos + dvec2(7., 6.), "✓"); }
                self.text.draw_abs(cx, pos + dvec2(26., 6.), &option.label);
            }
        } else {
            self.text.draw_abs(cx, rect.pos + dvec2(12., 6.), &format!("{}   {}", p.kind, p.value));
            self.text.color = self.accent;
            for (x, label) in [(16., "−"), (61., "+"), (rect.size.x - 56., "Apply")] {
                self.text.draw_abs(cx, rect.pos + dvec2(x, ROW + 6.), label);
            }
        }
        self.text.color = plain;
        cx.end_turtle_with_area(&mut self.area);
        DrawStep::done()
    }
}

impl crate::App {
    pub(crate) fn form_picker_event(&mut self, cx: &mut Cx, event: &Event) -> bool {
        if matches!(event, Event::Startup) {
            FrameResponses::set_form_picker_waker(SignalToUI::set_ui_signal);
            return false;
        }
        if !matches!(event, Event::Signal | Event::Actions(_) | Event::MouseDown(_) | Event::Scroll(_)
            | Event::KeyDown(_) | Event::KeyUp(_) | Event::TextInput(_) | Event::WindowGeomChange(_)) {
            return false;
        }
        let widget = self.ui.widget(cx, ids!(form_picker));
        let (intercepted, needs_redraw) = {
            let Some(mut popup) = widget.borrow_mut::<FormPopup>() else { return false };
            let mut needs_redraw = false;
            if matches!(event, Event::Signal) || popup.picker.is_some() {
                let current = self.with_webview(cx, |cx, w| {
                    let native = w.native.as_ref()?;
                    let tab = native.tabs.get(&w.active_id()?)?;
                    let frame = tab.latest_frame.as_ref()?;
                    let area = w.native_surface.area();
                    if !area.is_valid(cx) { return None; }
                    Some(((tab.wire_id, frame.nav_epoch), tab.frame_responses.clone()?, area.rect(cx), f64::from(tab.zoom)))
                }).flatten();
                if popup.picker.as_ref().is_some_and(|p| current.as_ref().is_none_or(|c| c.0 != p.placement)
                    || p.file_dialog.is_none() && matches!(event, Event::WindowGeomChange(_))) {
                    popup.finish(cx, false, Vec::new());
                }
                if let Some((placement, owner, viewport, zoom)) = current {
                    if popup.picker.is_none() {
                        if let Some(request) = owner.take_form_picker() {
                            let selected = request.options.iter().position(|o| o.selected);
                            let file_dialog = (request.kind == "file").then(LiveId::unique);
                            if let Some(id) = file_dialog {
                                let mut dialog = FileDialog::new().set_id(id).set_multiple(request.multiple).want_bytes(true);
                                let extensions: Vec<_> = request.accept.split(',').filter_map(|s| s.trim().strip_prefix('.'))
                                    .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric())).map(str::to_owned).collect();
                                if !extensions.is_empty() { dialog = dialog.add_filter("Accepted files".into(), extensions); }
                                cx.open_select_file_dialog(dialog);
                            }
                            let rect = request.anchor;
                            let anchor = Rect {
                                pos: viewport.pos + dvec2(rect.x.into(), rect.y.into()) * zoom,
                                size: dvec2(rect.width.into(), rect.height.into()) * zoom,
                            };
                            popup.picker = Some(Picker {
                                placement, file_dialog, reply: request.reply, step: request.step, anchor, viewport,
                                kind: request.kind, value: request.value, editing: false, rows: request.options,
                                selected, first: 0, hovered: None,
                            });
                            if let Some(p) = &mut popup.picker {
                                let count = (p.bounds().size.y / ROW) as usize;
                                p.first = selected.unwrap_or(0).saturating_sub(count / 2).min(p.rows.len().saturating_sub(count));
                            }
                            // Before the first draw the popup has no area to invalidate.
                            needs_redraw = true;
                        }
                    }
                }
            }
            (popup.intercept(cx, event), needs_redraw)
        };
        if needs_redraw {
            self.ui.redraw(cx);
        }
        intercepted
    }
}

#[test]
fn keyboard_scrolls_to_the_last_enabled_option_and_commits_it_once() {
    let mut cx = Cx::new(Box::new(|_, _| {}));
    cx.init_cx_os();
    let app = cx.with_vm(|vm| crate::App::from_script_mod(vm, <crate::App as AppMain>::script_mod));
    let widget = app.ui.widget(&cx, ids!(form_picker));
    let mut popup = widget.borrow_mut::<FormPopup>().unwrap();
    let (send, answer) = std::sync::mpsc::sync_channel(1);
    popup.picker = Some(Picker {
        placement: (1, 1), file_dialog: None,
        reply: Box::new(move |index, _, _| send.try_send(index).unwrap()),
        step: Box::new(|_, _| None),
        anchor: Rect { pos: dvec2(260., 160.), size: dvec2(60., 28.) },
        viewport: Rect { pos: dvec2(0., 0.), size: dvec2(320., 196.) },
        kind: "select".into(), value: "0".into(), editing: false,
        rows: (0..137).map(|i| WebA11yOptionSummary {
            value: format_args!("{i}").into(), label: format_args!("Item {i}").into(), selected: i == 0, disabled: i == 136,
        }).collect(),
        selected: Some(0), first: 0, hovered: None,
    });
    let down = |key_code| Event::KeyDown(KeyEvent { key_code, ..Default::default() });
    assert!(popup.intercept(&mut cx, &down(KeyCode::End)));
    let p = popup.picker.as_ref().unwrap();
    assert_eq!(p.selected, Some(135));
    let rect = p.bounds();
    assert_eq!(rect.pos + rect.size, p.anchor.pos + dvec2(p.anchor.size.x, 0.));
    assert_eq!(p.first + (rect.size.y / ROW) as usize, 136);
    assert!(answer.try_recv().is_err());
    assert!(popup.intercept(&mut cx, &down(KeyCode::ReturnKey)));
    assert_eq!(answer.try_recv().unwrap(), Some(135));
    assert!(!popup.intercept(&mut cx, &down(KeyCode::ReturnKey)));
    drop(popup);
    app.ui.redraw(&mut cx);
}
