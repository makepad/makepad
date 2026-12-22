//! `StaticHtmlView`: a static HTML and CSS document drawn by the web renderer's `WebSurface`
//! (the box shader, the GPU glyph atlas and picture textures), with nothing that runs, loads or
//! navigates. It scrolls, selects and copies text, and reports links: the hovered one as
//! [`StaticHtmlAction::HoverUrl`], a clicked one as [`StaticHtmlAction::LinkClicked`]. Following
//! a link is always the host's decision.
//!
//! With `height: Fit` the view is as tall as its document and scrolls only across (when the
//! document is wider than the view), leaving vertical scrolling to whatever holds it; with any
//! other height it scrolls both ways by itself, with the surface's scroll bars.
//!
//! Sanitizing and layout run on the task pool, never on the UI thread: one layout at a time,
//! the latest request (a new document or a new width) waiting behind it and older ones dropped.
//! The text measurer goes to the task and comes back with the result, so no lock is shared.
//! Per event: a pointer move over the document costs one hit test, a scroll one copy of the
//! shown display list with its root offset patched, a selection change one repaint of the list.

use crate::pipeline::{PreparedHtml, StaticHtmlDocument, TextPos};
use crate::policy::{ColorSchemeMode, InlineResources, StaticHtmlPolicy};
use makepad_web_renderer::{wt, FontCatalog, SiteTextMeasurer, WebFonts, WebSurface, WebSurfaceAction};
use makepad_widgets::makepad_platform::thread::{Class, TaskHandle};
use makepad_widgets::*;
use std::rc::Rc;
use std::sync::Arc;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    mod.widgets.StaticHtmlViewBase = #(StaticHtmlView::register_widget(vm))
    mod.widgets.StaticHtmlView = set_type_default() do mod.widgets.StaticHtmlViewBase{
        width: Fill
        height: Fit
        surface: WebSurface{width: Fill height: Fill}
    }
}

/// The viewport height a `height: Fit` view lays its document out against (what `vh` and a
/// root `height: 100%` see); the view itself takes the document's height.
const FIT_LAYOUT_HEIGHT: f32 = 800.0;
/// How far a press may move before it is a drag (selecting) rather than a click.
const DRAG_SLOP: f32 = 3.0;

#[derive(Clone, Debug, Default)]
pub enum StaticHtmlAction {
    #[default]
    None,
    /// The link under the pointer changed: its whole validated address, or `None` off links.
    HoverUrl(Option<String>),
    /// A link was clicked: its whole validated `http:`, `https:` or `mailto:` address.
    LinkClicked(String),
    /// The requested document or colour scheme is installed and ready to draw.
    Loaded { blocked_remote_resources: usize, truncated: bool },
}

/// The process' font catalog for static documents, made on first use.
struct SharedFontCatalog(Arc<FontCatalog>);

fn shared_catalog(cx: &mut Cx) -> Arc<FontCatalog> {
    if !cx.has_global::<SharedFontCatalog>() {
        let fonts = WebFonts::new(cx);
        let catalog = FontCatalog::from_web_fonts(cx, &fonts);
        // A system family a document names is looked up on the UI thread: wake it for that.
        catalog.set_lookup_hook(Arc::new(|_, _, _| SignalToUI::set_ui_signal()));
        cx.set_global(SharedFontCatalog(catalog));
    }
    cx.get_global::<SharedFontCatalog>().0.clone()
}

fn mouse_cursor(cursor: wt::CursorKind) -> MouseCursor {
    match cursor {
        wt::CursorKind::Pointer => MouseCursor::Hand,
        wt::CursorKind::Text => MouseCursor::Text,
        _ => MouseCursor::Default,
    }
}

enum Source {
    Html { html: String, base_css: String, inline: InlineResources, policy: StaticHtmlPolicy },
    Prepared(Arc<PreparedHtml>),
}

struct Done {
    generation: u64,
    dpi: f32,
    fit: bool,
    doc: StaticHtmlDocument,
    measurer: SiteTextMeasurer,
    catalog_generation: u64,
}

struct Shown {
    doc: StaticHtmlDocument,
    catalog_generation: u64,
}

struct Press {
    at: wt::Point,
    link: Option<String>,
    anchor: Option<TextPos>,
    dragged: bool,
}

#[derive(Default)]
struct State {
    catalog: Option<Arc<FontCatalog>>,
    /// The layout measurer, here between layouts and with the running task during one.
    measurer: Option<SiteTextMeasurer>,
    /// Counts documents: a result of an earlier one is dropped.
    generation: u64,
    pending: Option<Source>,
    running: Option<TaskHandle<Done>>,
    shown: Option<Shown>,
    color_scheme: ColorSchemeMode,
    /// Reserve the previous layout's space during replacement, without its pixels or links.
    fit_height: f64,
    /// The size and density the view was last drawn at, and whether its height fits its
    /// document.
    width: f32,
    view_height: f32,
    dpi: f32,
    fit: bool,
    hover: Option<String>,
    press: Option<Press>,
    selection: Option<(TextPos, TextPos)>,
}

#[derive(Script, ScriptHook, Widget)]
pub struct StaticHtmlView {
    #[uid]
    uid: WidgetUid,
    #[source]
    source: ScriptObjectRef,
    #[walk]
    walk: Walk,
    #[redraw]
    #[rust]
    area: Area,
    #[live]
    surface: WebSurface,
    #[rust]
    state: State,
}

impl StaticHtmlView {
    /// Shows `html` from when it is sanitized and laid out (until then, nothing): `base_css`
    /// gives the host's paper and type below the document's own styles, `inline` the pictures
    /// its `cid:` references may name, `policy` its bounds.
    pub fn set_document(&mut self, cx: &mut Cx, html: &str, base_css: &str, inline: &InlineResources, policy: &StaticHtmlPolicy) {
        self.forget(cx);
        self.state.color_scheme = policy.color_scheme;
        let source = Source::Html { html: html.to_string(), base_css: base_css.to_string(), inline: inline.clone(), policy: policy.clone() };
        self.state.pending = Some(source);
        self.dispatch(cx);
    }

    /// Restyle the same sanitized document. Its current frame and images stay in use
    /// until the new cascade and layout are ready.
    pub fn set_color_scheme(&mut self, cx: &mut Cx, mode: ColorSchemeMode) {
        if self.state.color_scheme != mode {
            self.state.color_scheme = mode;
            self.relayout(cx);
        }
    }

    /// Shows nothing.
    pub fn clear(&mut self, cx: &mut Cx) {
        self.forget(cx);
        self.state.fit_height = 0.0;
    }

    /// Remote or disallowed resources the shown document had taken out.
    pub fn blocked_remote_resources(&self) -> usize {
        self.document().map_or(0, StaticHtmlDocument::blocked_remote_resources)
    }

    /// A bound of the policy cut the shown document short.
    pub fn truncated(&self) -> bool {
        self.document().is_some_and(StaticHtmlDocument::truncated)
    }

    /// The whole address of the link under the pointer.
    pub fn hovered_url(&self) -> Option<&str> {
        self.state.hover.as_deref()
    }

    /// The document as laid out and shown.
    pub fn document(&self) -> Option<&StaticHtmlDocument> {
        self.state.shown.as_ref().map(|s| &s.doc)
    }

    /// The selected text, empty with none.
    pub fn selected_text(&self) -> String {
        match (self.document(), self.state.selection) {
            (Some(doc), Some((a, b))) => doc.selected_text(a, b),
            _ => String::new(),
        }
    }

    /// Drops the document, shown or on its way, and what the pointer had on it.
    fn forget(&mut self, cx: &mut Cx) {
        self.state.generation += 1;
        self.state.pending = None;
        self.state.shown = None;
        self.state.press = None;
        self.state.selection = None;
        self.update_hover(cx, None);
        self.surface.clear_with_cx(cx);
        self.redraw(cx);
    }

    /// Takes the size the view is drawn at: a new width (or density, or fit) lays the document
    /// out again; a new height of a scrolling view only repaints it.
    fn resize(&mut self, cx: &mut Cx, width: f32, view_height: f32, dpi: f32, fit: bool) {
        if width < 1.0 {
            return;
        }
        let s = &mut self.state;
        let relayout = (width - s.width).abs() > 0.5 || dpi != s.dpi || fit != s.fit;
        let reframe = !fit && (view_height - s.view_height).abs() > 0.5;
        (s.width, s.view_height, s.dpi, s.fit) = (width, view_height, dpi, fit);
        if relayout {
            self.relayout(cx);
        } else if reframe {
            self.reframe(cx);
        }
    }

    /// Lays out the current document again at the current size.
    fn relayout(&mut self, cx: &mut Cx) {
        if self.state.pending.is_none() && self.state.running.is_none() {
            let Some(doc) = self.document() else { return };
            self.state.pending = Some(Source::Prepared(doc.prepared.clone()));
        }
        self.dispatch(cx);
    }

    /// A scrolling view's new height: the shown tree takes it as its viewport.
    fn reframe(&mut self, cx: &mut Cx) {
        let height = self.state.view_height.max(1.0);
        let Some(shown) = &mut self.state.shown else { return };
        shown.doc.tree.viewport.height = height;
        let mut list = shown.doc.repaint();
        let scroll = shown.doc.tree.viewport_scroll;
        shown.doc.scroll_to(&mut list, scroll);
        self.surface.set_display_list(cx, Rc::new(list));
    }

    /// Starts the waiting layout when none runs and the view has a width.
    fn dispatch(&mut self, cx: &mut Cx) {
        if self.state.running.is_some() || self.state.width < 1.0 {
            return;
        }
        let Some(source) = self.state.pending.take() else { return };
        let (fit, dpi) = (self.state.fit, self.state.dpi.max(1.0));
        let height = if fit { FIT_LAYOUT_HEIGHT } else { self.state.view_height.max(1.0) };
        let viewport = wt::Size::new(self.state.width, height);
        let scheme = self.state.color_scheme;
        let generation = self.state.generation;
        let catalog = self.state.catalog.get_or_insert_with(|| shared_catalog(cx));
        let mut measurer = self.state.measurer.take().unwrap_or_else(|| SiteTextMeasurer::new(catalog.clone()));
        let catalog_generation = catalog.generation();
        let task = cx.task_pool().submit_named(Class::Interactive, "static-html-layout", move || {
            measurer.sync_generation();
            let prepared = match source {
                Source::Html { html, base_css, inline, policy } => Arc::new(PreparedHtml::new(&html, &base_css, &inline, &policy)),
                Source::Prepared(prepared) => prepared,
            };
            let doc = prepared.into_document(viewport, dpi, fit, &mut measurer, scheme);
            Done { generation, dpi, fit, doc, measurer, catalog_generation }
        });
        match task {
            Ok(task) => self.state.running = Some(task),
            Err(err) => log!("static html: the layout task could not start: {err}"),
        }
    }

    /// Takes a finished layout, then starts the next one.
    fn poll(&mut self, cx: &mut Cx) {
        let Some(result) = self.state.running.as_mut().and_then(|task| task.try_take()) else { return };
        self.state.running = None;
        match result {
            Ok(done) => self.install(cx, done),
            Err(err) => log!("static html: a layout failed: {err:?}"),
        }
        self.dispatch(cx);
    }

    fn install(&mut self, cx: &mut Cx, done: Done) {
        let Done { generation, dpi, fit, mut doc, measurer, catalog_generation } = done;
        self.state.measurer = Some(measurer);
        if generation != self.state.generation {
            return;
        }
        // A resize or scheme change during the task must not expose an intermediate frame.
        if doc.color_scheme != self.state.color_scheme || (doc.tree.viewport.width - self.state.width).abs() > 0.5
            || fit != self.state.fit || dpi != self.state.dpi.max(1.0) {
            self.state.pending = Some(Source::Prepared(doc.prepared));
            return;
        }
        let fresh = self.state.shown.is_none();
        let changed = self.document().is_some_and(|shown| shown.color_scheme != doc.color_scheme);
        if fresh {
            let store = self.surface.resources();
            for (i, image) in doc.prepared.doc().images().iter().enumerate() {
                if let Err(err) = store.put_image_rgba(cx, wt::ImageHandle(i as u64 + 1), image.width, image.height, &image.rgba) {
                    log!("static html: an inline picture could not be uploaded: {err}");
                }
            }
        }
        let scroll = self.document().map(|shown| shown.tree.viewport_scroll);
        let mut list = std::mem::take(&mut doc.display_list);
        if !self.state.fit && (doc.tree.viewport.height - self.state.view_height.max(1.0)).abs() > 0.5 {
            doc.tree.viewport.height = self.state.view_height.max(1.0);
            list = doc.repaint();
        }
        if let Some(scroll) = scroll {
            doc.scroll_to(&mut list, scroll);
        }
        // A new layout moves the text: a selection of the old one no longer names it.
        self.state.selection = None;
        self.state.press = None;
        if fit {
            self.state.fit_height = doc.tree.viewport.height as f64;
        }
        self.surface.set_display_list(cx, Rc::new(list));
        self.state.shown = Some(Shown { doc, catalog_generation });
        if fresh || changed {
            cx.widget_action(self.uid, StaticHtmlAction::Loaded {
                blocked_remote_resources: self.blocked_remote_resources(), truncated: self.truncated(),
            });
        }
        self.redraw(cx);
    }

    /// A system font a document asked for may have arrived: lay out again with it.
    fn check_fonts(&mut self, cx: &mut Cx) {
        let Some(catalog) = &self.state.catalog else { return };
        catalog.sync_from_cx(cx);
        let stale = self.state.shown.as_ref().is_some_and(|s| s.catalog_generation != catalog.generation());
        if stale && self.state.running.is_none() && self.state.pending.is_none() {
            self.relayout(cx);
        }
    }

    /// Moving off the document clears the link without changing the new target's cursor.
    fn update_hover(&mut self, cx: &mut Cx, point: Option<wt::Point>) {
        let link = if let Some(point) = point {
            let hit = self.state.shown.as_ref().map(|shown| shown.doc.hover_at(point));
            let (link, cursor) = hit.unwrap_or((None, wt::CursorKind::Default));
            self.surface.set_cursor(cursor);
            cx.set_cursor(mouse_cursor(cursor));
            link
        } else {
            None
        };
        if self.state.hover.as_deref() != link {
            self.state.hover = link.map(str::to_string);
            cx.widget_action(self.uid, StaticHtmlAction::HoverUrl(self.state.hover.clone()));
        }
    }

    fn scroll_to(&mut self, cx: &mut Cx, target: wt::Point) {
        let Some(shown) = &mut self.state.shown else { return };
        let Some(current) = self.surface.display_list() else { return };
        let max = shown.doc.max_scroll();
        let target = wt::Point::new(target.x.clamp(0.0, max.x), target.y.clamp(0.0, max.y));
        if shown.doc.tree.viewport_scroll == target {
            return;
        }
        // The surface holds the shown list too: one copy, its root offset patched.
        let mut list = wt::DisplayList::clone(current);
        shown.doc.scroll_to(&mut list, target);
        self.surface.set_display_list(cx, Rc::new(list));
    }

    /// The text place under `point`, measured with the layout's own measurer when it is home.
    fn text_position(&mut self, cx: &mut Cx, point: wt::Point) -> Option<TextPos> {
        let Self { surface, state, .. } = self;
        let shown = state.shown.as_ref()?;
        match state.measurer.as_mut() {
            Some(measurer) => shown.doc.text_position(point, measurer),
            None => shown.doc.text_position(point, &mut surface.text_measurer(cx)),
        }
    }

    fn select(&mut self, cx: &mut Cx, range: Option<(TextPos, TextPos)>) {
        if self.state.selection == range {
            return;
        }
        self.state.selection = range;
        let Self { surface, state, .. } = self;
        let Some(shown) = state.shown.as_mut() else { return };
        match state.measurer.as_mut() {
            Some(measurer) => shown.doc.set_selection(range, measurer),
            None => shown.doc.set_selection(range, &mut surface.text_measurer(cx)),
        }
        let list = shown.doc.repaint();
        surface.set_display_list(cx, Rc::new(list));
    }

    fn copy(&mut self, cx: &mut Cx) {
        let text = self.selected_text();
        if !text.is_empty() {
            cx.copy_to_clipboard(&text);
        }
    }

    fn input(&mut self, cx: &mut Cx, input: wt::WebInputEvent) {
        use wt::WebInputEvent as In;
        match input {
            In::MouseMove { x, y } => self.pointer_move(cx, wt::Point::new(x, y)),
            In::MouseLeave => self.update_hover(cx, None),
            In::MouseDown { x, y, button: 0, clicks } => self.press(cx, wt::Point::new(x, y), clicks),
            In::MouseUp { x, y, button: 0 } => self.release(cx, wt::Point::new(x, y)),
            In::Wheel { dx, dy, .. } if !self.state.fit => {
                if let Some(at) = self.document().map(|doc| doc.tree.viewport_scroll) {
                    self.scroll_to(cx, wt::Point::new(at.x + dx, at.y + dy));
                }
            }
            In::Copy => self.copy(cx),
            In::KeyDown { key, ctrl, meta, .. } if (ctrl || meta) && key.eq_ignore_ascii_case("a") => {
                let all = self.document().and_then(StaticHtmlDocument::whole_text);
                self.select(cx, all);
            }
            _ => {}
        }
    }

    fn pointer_move(&mut self, cx: &mut Cx, point: wt::Point) {
        if let Some(press) = &mut self.state.press {
            let (dx, dy) = (point.x - press.at.x, point.y - press.at.y);
            press.dragged |= dx * dx + dy * dy > DRAG_SLOP * DRAG_SLOP;
            let (dragged, anchor) = (press.dragged, press.anchor);
            if let (true, Some(anchor)) = (dragged, anchor) {
                if let Some(focus) = self.text_position(cx, point) {
                    self.select(cx, Some((anchor, focus)));
                }
            }
            return;
        }
        self.update_hover(cx, Some(point));
    }

    fn press(&mut self, cx: &mut Cx, point: wt::Point, clicks: u8) {
        let link = self.document().and_then(|doc| doc.link_at(point)).map(str::to_string);
        let anchor = self.text_position(cx, point);
        let word = match (clicks, anchor, self.document()) {
            (2.., Some(pos), Some(doc)) => Some(doc.word_at(pos)),
            _ => None,
        };
        self.select(cx, word);
        self.state.press = Some(Press { at: point, link, anchor, dragged: false });
    }

    fn release(&mut self, cx: &mut Cx, point: wt::Point) {
        let Some(press) = self.state.press.take() else { return };
        if press.dragged {
            return;
        }
        let Some(link) = press.link else { return };
        if self.document().and_then(|doc| doc.link_at(point)) == Some(link.as_str()) {
            cx.widget_action(self.uid, StaticHtmlAction::LinkClicked(link));
        }
    }

    /// A scroll over a view as tall as its document: it takes the across part when the
    /// document is wider than the view, and leaves the rest to what holds it.
    fn fit_scroll(&mut self, cx: &mut Cx, event: &Event) {
        let Some(shown) = &self.state.shown else { return };
        let at = shown.doc.tree.viewport_scroll;
        if shown.doc.max_scroll().x <= 0.0 {
            return;
        }
        let Event::Scroll(scroll) = event else { return };
        if let Hit::FingerScroll(e) = event.hits(cx, self.surface.area()) {
            if e.scroll.x != 0.0 && !scroll.handled_x.get() {
                scroll.handled_x.set(true);
                self.scroll_to(cx, wt::Point::new(at.x + e.scroll.x as f32, at.y));
            }
        }
    }
}

impl Widget for StaticHtmlView {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        if let Event::Signal = event {
            self.check_fonts(cx);
            self.poll(cx);
        }
        if self.state.shown.is_none() {
            return;
        }
        if self.state.fit && matches!(event, Event::Scroll(_)) {
            return self.fit_scroll(cx, event);
        }
        let uid = self.surface.widget_uid();
        let surface = &mut self.surface;
        let actions = cx.capture_actions(|cx| surface.handle_event(cx, event, scope));
        for action in actions.filter_widget_actions(uid) {
            match action.cast::<WebSurfaceAction>() {
                WebSurfaceAction::Input(input) => self.input(cx, input),
                WebSurfaceAction::ScrollTo { x, y } => self.scroll_to(cx, wt::Point::new(x, y)),
                _ => {}
            }
        }
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        let fit = walk.height.is_fit();
        let rect = cx.peek_walk_turtle(walk);
        let dpi = cx.current_dpi_factor() as f32;
        let view_height = if fit { 0.0 } else { rect.size.y.max(0.0) as f32 };
        self.resize(cx, rect.size.x.max(0.0) as f32, view_height, dpi, fit);
        let walk = if fit {
            Walk { height: Size::Fixed(self.state.fit_height), ..walk }
        } else {
            walk
        };
        if self.state.shown.is_none() {
            // Keep a redraw target for the first install, without painting the bare surface.
            cx.walk_turtle_with_area(&mut self.area, walk);
            return DrawStep::done();
        }
        let step = self.surface.draw_walk(cx, scope, walk);
        self.area = self.surface.area();
        step
    }
}

impl StaticHtmlViewRef {
    pub fn set_color_scheme(&self, cx: &mut Cx, mode: ColorSchemeMode) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.set_color_scheme(cx, mode);
        }
    }

    /// The scheme of the installed frame, or none while a new document is pending.
    pub fn color_scheme(&self) -> Option<ColorSchemeMode> {
        self.borrow().and_then(|inner| inner.document().map(|doc| doc.color_scheme))
    }

    pub fn set_document(&self, cx: &mut Cx, html: &str, base_css: &str, inline: &InlineResources, policy: &StaticHtmlPolicy) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.set_document(cx, html, base_css, inline, policy);
        }
    }

    pub fn clear(&self, cx: &mut Cx) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.clear(cx);
        }
    }

    pub fn blocked_remote_resources(&self) -> usize {
        self.borrow().map_or(0, |inner| inner.blocked_remote_resources())
    }

    pub fn hovered_url(&self) -> Option<String> {
        self.borrow().and_then(|inner| inner.hovered_url().map(str::to_string))
    }

    /// The last hover change among `actions`: `Some(None)` when the pointer left every link.
    pub fn hover_url(&self, actions: &Actions) -> Option<Option<String>> {
        self.actions(actions).filter_map(|a| match a { StaticHtmlAction::HoverUrl(url) => Some(url), _ => None }).last()
    }

    /// The link clicked among `actions`.
    pub fn link_clicked(&self, actions: &Actions) -> Option<String> {
        self.actions(actions).find_map(|a| match a { StaticHtmlAction::LinkClicked(url) => Some(url), _ => None })
    }

    /// `(blocked_remote_resources, truncated)` when the document was shown among `actions`.
    pub fn loaded(&self, actions: &Actions) -> Option<(usize, bool)> {
        self.actions(actions).find_map(|a| match a {
            StaticHtmlAction::Loaded { blocked_remote_resources, truncated } => Some((blocked_remote_resources, truncated)),
            _ => None,
        })
    }

    fn actions<'a>(&self, actions: &'a Actions) -> impl Iterator<Item = StaticHtmlAction> + 'a {
        actions.filter_widget_actions(self.widget_uid()).map(|action| action.cast::<StaticHtmlAction>())
    }
}
