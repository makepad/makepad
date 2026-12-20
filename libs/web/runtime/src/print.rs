#![forbid(unsafe_code)]
//! Printing: a document laid out in pages (CSS Paged Media 3), one display list for each.
//!
//! A printed document is another rendering of the live one. [`crate::PageSession::print`] styles it once
//! more under print media, breaks it into page areas (`print_flow.rs`), asks the `@page` rules
//! for the box of every page (`print_cascade.rs`, `print_page.rs`) and puts the pages together
//! with their margin boxes (`print_margin.rs`). The document on screen keeps its styles, layout
//! and animations: what printing needs of the page it borrows and gives back.
//!
//! Cost: nothing until a page is printed. Then one style pass, one layout for each size of page
//! area, and for every page a display list of the part of the document it shows.

#[path = "print_cascade.rs"]
mod cascade;
#[path = "print_flow.rs"]
mod flow;
#[path = "print_laid.rs"]
mod laid;
#[path = "print_margin.rs"]
mod margin;
#[path = "print_page.rs"]
mod page;

use super::RecordingMeasurer;
use crate::anim_runtime::AnimationEngine;
use crate::js_host::WebHost;
use crate::style_parallel::compute_styles_with_table_hints;
use crate::tree_build::{build_layout_input, BuildContext, ContainerBox, ImageState, Styles, TableHints};
use cascade::{PageKey, PageRules};
use flow::Flow;
use laid::Laid;
use margin::{Counters, MarginBoxes};
use makepad_web_css::{parse_inline_style, ComputedStyle, Declaration, PseudoState, SelectorElement, StyleEngine, ViewportCtx};
use makepad_web_layout::{compute_layout, LayoutInputNode};
use makepad_web_paint::build_display_list;
use makepad_web_types::{BorderRadii, Color, DisplayItem, DisplayList, EdgeSizes, Point, Size, TextMeasurer};
use page::Frame;

/// What the printer gives a page that says nothing about itself, in CSS pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PrintSettings {
    /// The size of the paper.
    pub page: Size,
    pub margins: EdgeSizes,
}

/// One printed page.
#[derive(Clone, Debug)]
pub struct PrintedPage {
    /// The size of the page, after it was turned as its `page-orientation` asks.
    pub size: Size,
    /// All that is on it, in page coordinates, on white paper.
    pub list: DisplayList,
}

/// A printed document.
#[derive(Clone, Debug, Default)]
pub struct Printout {
    pub pages: Vec<PrintedPage>,
    /// Whether pictures that only show in print are still loading. They are on the pages when
    /// the document is printed again after the session was polled.
    pub pending: bool,
}

/// An element no selector but `*` knows: what has no element takes its style from declarations.
#[derive(Clone, Copy)]
struct Nobody;

impl SelectorElement for Nobody {
    fn local_name(&self) -> &str { "" }
    fn id(&self) -> Option<&str> { None }
    fn has_class(self, _: &str) -> bool { false }
    fn attr(&self, _: &str) -> Option<&str> { None }
    fn parent_element(self) -> Option<Self> { None }
    fn prev_element_sibling(self) -> Option<Self> { None }
    fn next_element_sibling(self) -> Option<Self> { None }
    fn first_element_child(self) -> Option<Self> { None }
    fn is_empty(self) -> bool { true }
    fn is_root(self) -> bool { false }
    fn pseudo_state(self) -> PseudoState { PseudoState::default() }
}

/// Computes the styles of page boxes, margin boxes and the boxes pages are laid out with.
struct Boxes {
    engine: StyleEngine,
    /// Viewport units in `@page` are of the paper.
    vp: ViewportCtx,
    /// The style of the document's root element, which page contexts inherit from.
    root: Option<ComputedStyle>,
}

impl Boxes {
    fn cascade(&self, declarations: &[Declaration], parent: Option<&ComputedStyle>) -> ComputedStyle {
        self.engine.compute_style(Nobody, parent, declarations, self.vp)
    }

    fn style(&self, css: &str, parent: Option<&ComputedStyle>) -> ComputedStyle { self.cascade(&parse_inline_style(css), parent) }

    fn page(&self, declarations: &[Declaration]) -> ComputedStyle { self.cascade(declarations, self.root.as_ref()) }
}

/// The declarations of `css`, stronger than any a page has itself.
fn important(css: &str) -> impl Iterator<Item = Declaration> {
    parse_inline_style(css).into_iter().map(|d| Declaration { important: true, ..d })
}

/// A box of the size of a page with positioned `parts` on it.
fn sheet(boxes: &Boxes, size: Size, parts: Vec<LayoutInputNode>) -> LayoutInputNode {
    let css = format!("display: block; position: relative; width: {}px; height: {}px", size.width, size.height);
    LayoutInputNode::element(0, "div", boxes.style(&css, None), parts)
}

/// Adds the items of `from` to `list`, moved by `by`.
fn append(list: &mut DisplayList, from: &DisplayList, by: Point) {
    list.push(DisplayItem::PushTransform([1.0, 0.0, 0.0, 1.0, by.x, by.y]));
    crate::view_transitions_capture::append(list, &from.items, Some((&from.fonts, &from.text_arena)), false, &mut |_, _| {});
    list.push(DisplayItem::PopTransform);
}

/// Draws boxes that are positioned on the page.
fn draw(list: &mut DisplayList, boxes: &Boxes, size: Size, parts: Vec<LayoutInputNode>, measurer: &mut dyn TextMeasurer) {
    if parts.is_empty() { return; }
    let tree = compute_layout(&sheet(boxes, size, parts), size, measurer);
    append(list, &build_display_list(&tree, size), Point::ZERO);
}

/// A page of the list, before it is painted.
struct Planned {
    frame: Frame,
    /// The layout it shows, and which of the pages of that; `None` for a blank page.
    content: Option<(usize, usize)>,
}

impl crate::PageSession {
    /// The document in view on paper, as `window.print()` and a browser's print command show it.
    pub fn print(&mut self, settings: &PrintSettings, measurer: &mut dyn TextMeasurer) -> Printout {
        let mut events = Vec::new();
        self.fire(None, "beforeprint", "Event", false, false, Default::default(), &mut events);
        let out = self.host.print(settings, measurer);
        self.fire(None, "afterprint", "Event", false, false, Default::default(), &mut events);
        // What the listeners did is told with the next poll.
        events.append(&mut self.host.events_out);
        self.host.events_out = events;
        out
    }
}

impl WebHost {
    fn print(&mut self, settings: &PrintSettings, inner: &mut dyn TextMeasurer) -> Printout {
        self.flush_layout(inner);
        let mut cache = std::mem::take(&mut self.text_cache);
        let paper = ViewportCtx { width: settings.page.width, height: settings.page.height, dark_mode: false, ..self.media_ctx() };
        let area = ViewportCtx {
            width: (paper.width - settings.margins.horizontal()).max(1.0),
            height: (paper.height - settings.margins.vertical()).max(1.0),
            ..paper
        };
        let engine = self.print_engine(&area);
        let screen = (std::mem::replace(&mut self.engine, engine), std::mem::take(&mut self.styles), self.input.focus.take());
        let pages = self.print_pages(settings, paper, area, &mut RecordingMeasurer { cache: &mut cache, inner });
        (self.engine, self.styles, self.input.focus) = screen;
        self.sync_font_unit_table();
        self.text_cache = cache;
        let pictures = &self.page.pictures;
        let pending = pictures.background_urls.values().any(|&i| matches!(pictures.states[i], ImageState::Pending));
        Printout { pages, pending }
    }

    /// Styles the document for a page area of the size of `vp`. The engine is the print engine.
    fn style_for_print(&mut self, vp: ViewportCtx) {
        self.sync_font_unit_table();
        let (dom, doc) = (&self.page.dom, self.page.doc);
        let hints = self.page.table_hints.take().unwrap_or_else(|| TableHints::of(dom, doc));
        let base = compute_styles_with_table_hints(dom, doc, &self.engine, &self.shadow, vp, &self.styles.containers, &hints.rules, self.media.top_layer_set(), None);
        self.page.table_hints = Some(hints);
        // Animations show where they are on screen. A transition does not start because of a
        // change to print media, and one that runs on screen is over.
        let now = self.animations.last_sampled_ms.unwrap_or_else(|| self.clock.anim_now());
        let mut animations = AnimationEngine::default();
        animations.last_sampled_ms = Some(now);
        animations.js_animations = std::mem::take(&mut self.animations.js_animations);
        let mut unanimated = Styles::default();
        self.styles = Styles::default();
        crate::anim_patch::reconcile_styles(dom, &mut animations, &mut unanimated, &mut self.styles, base, &self.engine,
            &self.shadow.shadow_engines, vp, now, true, false, self.config.max_animations);
        for a in &mut animations.animations {
            let on_screen = |b: &&crate::anim_runtime::ActiveAnimation| b.node == a.node && b.target == a.target && b.spec.name == a.spec.name;
            if let Some(b) = self.animations.animations.iter().find(on_screen) {
                (a.start, a.paused_at, a.hold_time, a.playback_rate) = (b.start, b.paused_at, b.hold_time, b.playback_rate);
            }
        }
        if animations.has_effects() { animations.sample(dom, &unanimated, &mut self.styles, &self.engine, vp, now); }
        self.animations.js_animations = animations.js_animations;
        // Keyframes of scripts were resolved against the print styles: the next frame does it anew.
        self.dirty.style |= !self.animations.js_animations.is_empty();
        self.register_background_images();
        self.sync_document_fonts();
    }

    /// The boxes of the document as it is styled now.
    fn print_tree(&mut self, measurer: &mut dyn TextMeasurer) -> Option<LayoutInputNode> {
        crate::paint_worklet::enter(self);
        self.with_tagged_filters(|h| build_layout_input(h.page.doc, BuildContext {
            dom: &h.page.dom, styles: &h.styles, url: h.active_doc_url(), pictures: &h.page.pictures, shadow: &h.shadow,
            selected: &h.attrs.option_selected, focus: None, caret: 0, measurer: &mut *measurer,
        }, None)).root
    }

    fn print_pages(&mut self, settings: &PrintSettings, paper: ViewportCtx, default_area: ViewportCtx, measurer: &mut dyn TextMeasurer) -> Vec<PrintedPage> {
        let rules = PageRules::collect(self, &default_area);
        let mut engine = StyleEngine::new();
        engine.adopt_registry(self.engine.registry(), false);
        let mut boxes = Boxes { engine, vp: paper, root: None };
        let m = settings.margins;
        let margins = parse_inline_style(&format!("margin: {}px {}px {}px {}px", m.top, m.right, m.bottom, m.left));
        let defaults = (settings.page, &margins[..]);

        // The area of the first page is the viewport of the document: the first pass finds its
        // size, and more follow while query containers change theirs.
        let (mut area, mut size) = (Size::new(default_area.width, default_area.height), settings.page);
        let mut passes = 0;
        let (mut flow, laid) = loop {
            self.style_for_print(ViewportCtx { width: area.width, height: area.height, ..default_area });
            boxes.root = self.page.dom.document_element(self.page.doc).and_then(|root| self.styles.elements.get(&root)).cloned();
            let Some(tree) = self.print_tree(measurer) else {
                // No root box, no page context either (CSS Paged Media 3 §3).
                let list = DisplayList::new(settings.page, settings.page, Color::WHITE);
                return vec![PrintedPage { size: settings.page, list }];
            };
            let mut flow = Flow::new(tree, &boxes, area, size);
            let first = Frame::new(&rules, &PageKey { index: 0, name: flow.first_name(), blank: false, left: flow.rtl }, defaults, &boxes);
            let known = (area, size) == (first.area_size(), first.size);
            (area, size) = (first.area_size(), first.size);
            passes += 1;
            if !known && passes == 1 { continue; }
            flow.viewport = area;
            let laid = flow.lay_out(&boxes, area, size, None, measurer);
            let mut changed = false;
            for (&node, previous) in &mut self.styles.containers {
                let container = ContainerBox::of(&laid.tree, node);
                changed |= container != *previous;
                *previous = container;
            }
            if !changed || passes > self.styles.max_container_depth + 2 { break (flow, laid); }
        };

        let (pages, mut layouts) = plan(&mut flow, laid, &rules, defaults, &boxes, measurer);
        for laid in &mut layouts {
            for laid in std::iter::once(&mut laid.tree).chain(laid.layers.iter_mut().map(|l| &mut l.1.tree)) {
                laid.subframes.clone_from(&self.paint_tree.subframes);
                laid.embedded_surfaces.clone_from(&self.paint_tree.embedded_surfaces);
            }
        }
        let mut counters = Counters::new(boxes.root.as_ref(), pages.len());
        let length = |frame: &Frame| if flow.vertical() { frame.area.width } else { frame.area.height };
        let total: f32 = pages.iter().filter(|p| p.content.is_some()).map(|p| length(&p.frame)).sum();
        let mut flowed = 0.0;
        let mut out = Vec::new();
        for Planned { frame, content } in &pages {
            self.request_page_pictures(frame, &boxes);
            let pictures = &self.page.pictures;
            let values = counters.next_page(&frame.style);
            let margin_boxes = MarginBoxes { frame, boxes: &boxes, pictures, values: &values }.build(measurer);
            let (under, over): (Vec<_>, Vec<_>) = margin_boxes.into_iter().partition(|b| b.0 < 0);
            let parts = |boxes: Vec<(i32, LayoutInputNode)>| boxes.into_iter().map(|b| b.1).collect::<Vec<_>>();
            let mut list = DisplayList::new(frame.size, frame.size, Color::WHITE);
            let own = frame.background(&boxes, pictures).into_iter().chain(frame.border(&boxes, pictures)).collect();
            draw(&mut list, &boxes, frame.size, own, measurer);
            draw(&mut list, &boxes, frame.size, parts(under), measurer);
            if let Some((laid, page)) = *content {
                let laid = &mut layouts[laid];
                frame.canvas(&mut list, &boxes, &flow, laid, flowed, total, measurer);
                flowed += length(frame);
                let at = Point::new(frame.area.x, frame.area.y);
                list.push(DisplayItem::PushClip { rect: frame.area, radii: BorderRadii::default() });
                laid.paint(page, frame.size, &mut |shown| append(&mut list, shown, at));
                list.push(DisplayItem::PopClip);
            }
            draw(&mut list, &boxes, frame.size, parts(over), measurer);
            let list = frame.turned(list);
            out.push(PrintedPage { size: list.viewport, list });
        }
        out
    }

    /// Asks for the pictures the page box and its margin boxes show.
    fn request_page_pictures(&mut self, frame: &Frame, boxes: &Boxes) {
        let margin_boxes = frame.margin_boxes.iter().map(|(_, own)| boxes.cascade(own, Some(&frame.style)));
        let styles: Vec<_> = margin_boxes.chain([frame.style.clone()]).collect();
        let wanted = super::wanted_images(&self.page, styles.iter());
        self.request_background_images(wanted);
    }
}

/// The list of pages (§4.1-4.4) and the layouts their content is in.
fn plan(flow: &mut Flow, laid: Laid, rules: &PageRules, defaults: (Size, &[Declaration]), boxes: &Boxes, measurer: &mut dyn TextMeasurer) -> (Vec<Planned>, Vec<Laid>) {
    let mut layouts = vec![laid];
    let mut pages: Vec<Planned> = Vec::new();
    let (mut current, mut page) = (0, 0);
    while page < layouts[current].length() {
        let laid = &layouts[current];
        let name = flow.name(laid, laid.column(page)).map(str::to_owned);
        let frame = |index: usize, blank: bool| {
            let key = PageKey { index, name: name.as_deref(), blank, left: (index % 2 == 1) != flow.rtl };
            Frame::new(rules, &key, defaults, boxes)
        };
        let start = laid.start(page);
        let left = (pages.len() % 2 == 1) != flow.rtl;
        if start.and_then(|column| flow.wants_left(laid, column)).is_some_and(|wanted| wanted != left) {
            pages.push(Planned { frame: frame(pages.len(), true), content: None });
        }
        let frame = frame(pages.len(), false);
        let area = frame.area_size();
        if let Some(column) = start.filter(|_| area != laid.page) {
            // Pages of another size go on from here, in a layout of their own.
            if let Some((other, column)) = laid.in_another(column, area, &layouts) {
                (current, page) = (other, layouts[other].page_of(column));
            } else {
                let (next, column) = flow.resume(laid, column, boxes, area, frame.size, measurer);
                (current, page) = (layouts.len(), next.page_of(column));
                layouts.push(next);
            }
        }
        pages.push(Planned { frame, content: Some((current, page)) });
        page += 1;
    }
    (pages, layouts)
}
