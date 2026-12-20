//! Measured canvas text as script sees it: `TextMetrics` and the `TextCluster`s cut from it,
//! `ShapedText` and its `GlyphRun`s. Each keeps the style it was measured with, so it answers
//! and draws the same whatever becomes of the context.
#![forbid(unsafe_code)]
use crate::canvas2d::{InkBounds, Piece, TextAlign, TextBaseline, TextStyle};
use crate::cssom_extra::geometry::dom_rect;
use crate::dom_bindings::require_args;
use crate::fetch_js::option;
use crate::js_host::{accessor, arg, method, host_parts, with_host, HostClass, WebHost};
use crate::text_runs::{self, TextRun};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue};
use makepad_web_types::Rect;
use std::cell::OnceCell;
use std::ops::Range;
use std::rc::Rc;

/// A string as it was measured.
pub(crate) struct Shape {
    style: TextStyle,
    text: String,
    /// Its length in UTF-16 units.
    length: usize,
    /// What is drawn for it, and its advance.
    pieces: Vec<Piece>,
    width: f32,
    /// Only actual bounding boxes need glyph outlines. The font and baseline are in the style.
    ink: OnceCell<InkBounds>,
    /// The runs of its line from left to right, laid out when first asked for.
    runs: OnceCell<Vec<TextRun>>,
}

/// The clusters `from..to` of a run of a shape.
#[derive(Clone, Copy)]
pub(crate) struct Span { run: usize, from: usize, to: usize }

/// What an object of one of the four interfaces stands for.
#[derive(Clone)]
pub(crate) enum TextObject {
    Whole(Rc<Shape>),
    /// A `TextCluster`: where it goes, by which point of it, from the point given when drawing.
    Cluster { shape: Rc<Shape>, span: Span, place: Place },
    Run { shape: Rc<Shape>, span: Span },
}

#[derive(Clone, Copy)]
pub(crate) struct Place { align: TextAlign, baseline: TextBaseline, x: f32, y: f32 }

impl Shape {
    fn new(style: TextStyle, text: String) -> Self {
        let (pieces, width) = style.pieces(&text);
        Self { length: text.encode_utf16().count(), style, text, pieces, width, ink: OnceCell::new(), runs: OnceCell::new() }
    }
    fn runs(&self) -> &[TextRun] { self.runs.get_or_init(|| self.style.line(&self.text)) }
    fn ink_bounds(&self) -> &InkBounds { self.ink.get_or_init(|| self.style.ink_bounds(&self.pieces, self.width)) }
    fn anchor(&self) -> f32 { self.style.anchor(self.width) }
    fn widths(&self, texts: &[String]) -> Vec<f32> { texts.iter().map(|t| self.style.width(t)).collect() }
    /// Left and right edge of a span, from the left end of the line.
    fn sides(&self, span: Span) -> (f32, f32) {
        let run = &self.runs()[span.run];
        let edges = run.edges(&[span.from, span.to], &mut |_, texts| self.widths(texts));
        (run.rect.x + edges[0].min(edges[1]), run.rect.x + edges[0].max(edges[1]))
    }
    /// The parts of the runs that show units `range` of the text, in reading order.
    fn spans(&self, range: Range<usize>) -> Vec<Span> {
        let mut spans: Vec<Span> = self.runs().iter().enumerate()
            .filter_map(|(run, r)| r.cover(range.start, range.end).map(|(from, to)| Span { run, from, to })).collect();
        spans.sort_by_key(|s| self.runs()[s.run].cuts[s.from].1);
        spans
    }
    fn units(&self, span: Span) -> Range<usize> {
        let cuts = &self.runs()[span.run].cuts;
        cuts[span.from].1..cuts[span.to].1
    }
    fn piece(&self, span: Span) -> Piece { (self.runs()[span.run].drawn(span.from, span.to), self.sides(span).0) }
    /// The unit nearest to `x`, from the point `textAlign` names.
    fn index_at(&self, x: f32) -> usize {
        let x = x + self.anchor();
        let Some(run) = self.runs().iter().find(|r| x < r.rect.right()).or(self.runs().last()) else { return 0 };
        run.nearest(x - run.rect.x, &mut |_, texts| self.widths(texts))
    }
    fn caret_x(&self, at: usize) -> f32 {
        text_runs::caret(self.runs(), at).map_or(0.0, |(run, k)| {
            run.rect.x + run.edges(&[k], &mut |_, texts| self.widths(texts))[0] - self.anchor()
        })
    }
    fn selection_rects(&self, start: usize, end: usize) -> Vec<Rect> {
        let (ascent, descent) = self.style.font_extent();
        text_runs::selection(self.runs(), start, end, &mut |_, texts| self.widths(texts)).into_iter()
            .map(|(_, r)| Rect::new(r.x - self.anchor(), -ascent, r.width, ascent + descent)).collect()
    }
    fn ink(&self, range: Range<usize>) -> Rect {
        if range.start == 0 && range.end == self.length {
            let b = self.ink_bounds();
            return Rect::new(-b.left, -b.ascent, b.left + b.right, b.ascent + b.descent);
        }
        let pieces: Vec<Piece> = self.spans(range).into_iter().map(|s| self.piece(s)).collect();
        let raise = self.style.height(self.style.baseline);
        self.style.ink(&pieces).map_or(Rect::default(), |[l, t, r, b]| Rect::new(l - self.anchor(), t + raise, r - l, b - t))
    }
    fn cluster(self: &Rc<Self>, span: Span, align: TextAlign, baseline: TextBaseline) -> TextObject {
        let (left, right) = self.sides(span);
        let x = left + (right - left) * align.fraction(self.style.rtl) - self.anchor();
        let y = self.style.height(self.style.baseline) - self.style.height(baseline);
        TextObject::Cluster { shape: self.clone(), span, place: Place { align, baseline, x, y } }
    }
}

/// The `TextMetrics` (or `ShapedText`) of `text` in `style`.
pub(crate) fn measured(vm: &mut Vm, h: &mut WebHost, style: TextStyle, text: &str, class: HostClass) -> JsValue {
    alloc(vm, h, class, TextObject::Whole(Rc::new(Shape::new(style, text.to_owned()))))
}

fn alloc(vm: &mut Vm, h: &mut WebHost, class: HostClass, object: TextObject) -> JsValue {
    let id = h.fresh_id();
    h.text_objects.insert(id, object);
    h.alloc(vm, class, id, vec![])
}

fn sequence(cx: &mut JsContext, class: HostClass, objects: Vec<TextObject>) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let mark = vm.temp_roots.len();
    let mut items = Vec::with_capacity(objects.len());
    for object in objects {
        let item = alloc(vm, h, class, object);
        vm.temp_roots.push(item);
        items.push(item);
    }
    let list = JsValue::from_obj(vm.new_array(items));
    vm.temp_roots.truncate(mark);
    Ok(list)
}

fn object(cx: &mut JsContext, v: JsValue, class: HostClass) -> JsResult<TextObject> {
    let (vm, h) = host_parts(cx)?;
    let id = h.receiver_id(vm, v, class)?;
    Ok(h.text_objects[&id].clone())
}

fn shape(cx: &mut JsContext, t: JsValue, class: HostClass) -> JsResult<Rc<Shape>> {
    Ok(match object(cx, t, class)? {
        TextObject::Whole(shape) | TextObject::Cluster { shape, .. } | TextObject::Run { shape, .. } => shape,
    })
}

/// WebIDL `[EnforceRange] unsigned long`.
fn index(cx: &mut JsContext, v: JsValue) -> JsResult<usize> {
    let n = cx.to_number(v)?.trunc();
    if !(0.0..=f64::from(u32::MAX)).contains(&n) { return Err(cx.vm.type_error("Value is outside the unsigned long range")); }
    Ok(n as usize)
}

/// WebIDL `double`.
fn finite(cx: &mut JsContext, v: JsValue) -> JsResult<f32> {
    let n = cx.to_number(v)?;
    if n.is_finite() { Ok(n as f32) } else { Err(cx.vm.type_error("The value is not a finite number")) }
}

fn index_error<T>(cx: &mut JsContext) -> JsResult<T> {
    with_host(cx, |vm, h| Err(h.dom_exception(vm, "IndexSizeError", "The index is not in the text")))
}

/// The range the first two arguments name, its start before the end of the text.
fn range(cx: &mut JsContext, shape: &Shape, a: &[JsValue]) -> JsResult<Range<usize>> {
    require_args(cx, a, 2)?;
    let (start, end) = (index(cx, a[0])?, index(cx, a[1])?);
    if start >= shape.length || end > shape.length { return index_error(cx); }
    Ok(start..end)
}

fn selection_rects(cx: &mut JsContext, t: JsValue, a: &[JsValue], class: HostClass) -> JsResult<JsValue> {
    let shape = shape(cx, t, class)?;
    require_args(cx, a, 2)?;
    let (start, end) = (index(cx, a[0])?, index(cx, a[1])?);
    if start > shape.length || end > shape.length { return index_error(cx); }
    let mark = cx.root_mark();
    let mut items = Vec::new();
    for rect in shape.selection_rects(start, end) {
        let rect = dom_rect(cx, rect)?;
        cx.root(rect);
        items.push(rect);
    }
    let list = JsValue::from_obj(cx.vm.new_array(items));
    cx.root_reset(mark);
    Ok(list)
}

fn bounding_box(cx: &mut JsContext, t: JsValue, a: &[JsValue], class: HostClass) -> JsResult<JsValue> {
    let shape = shape(cx, t, class)?;
    let range = range(cx, &shape, a)?;
    dom_rect(cx, shape.ink(range))
}

fn index_at(cx: &mut JsContext, t: JsValue, a: &[JsValue], class: HostClass) -> JsResult<JsValue> {
    let shape = shape(cx, t, class)?;
    require_args(cx, a, 1)?;
    let x = finite(cx, a[0])?;
    Ok(JsValue::number(shape.index_at(x) as f64))
}

/// The clusters of the text, or of the part the arguments name.
fn clusters(cx: &mut JsContext, shape: &Shape, a: &[JsValue]) -> JsResult<Vec<Span>> {
    let range = if a.is_empty() { 0..shape.length } else { range(cx, shape, a)? };
    Ok(shape.spans(range).into_iter().flat_map(|s| (s.from..s.to).map(move |k| Span { from: k, to: k + 1, ..s })).collect())
}

/// The `align` and `baseline` members of a dictionary.
fn place_options(cx: &mut JsContext, options: JsValue) -> JsResult<(Option<TextAlign>, Option<TextBaseline>)> {
    if !options.is_nullish() && !options.is_object() { return Err(cx.vm.type_error("Expected an options dictionary")); }
    let mut name = |key: &str| -> JsResult<Option<String>> {
        let v = option(cx, options, key)?;
        if v.is_undefined() { Ok(None) } else { Ok(Some(cx.to_string(v)?.to_string())) }
    };
    let (align, baseline) = (name("align")?, name("baseline")?);
    let unknown = |cx: &mut JsContext, v: &str| cx.vm.type_error(&format!("'{v}' is not a valid enum value"));
    let align = match align {
        Some(v) => match TextAlign::parse(&v) { Some(a) => Some(a), None => return Err(unknown(cx, &v)) },
        None => None,
    };
    let baseline = match baseline {
        Some(v) => match TextBaseline::parse(&v) { Some(b) => Some(b), None => return Err(unknown(cx, &v)) },
        None => None,
    };
    Ok((align, baseline))
}

fn text_clusters(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let shape = shape(cx, t, HostClass::TextMetrics)?;
    // `getTextClusters(options)` or `getTextClusters(start, end, options)`.
    let whole = a.len() < 2 && (arg(a, 0).is_nullish() || arg(a, 0).is_object());
    let spans = clusters(cx, &shape, if whole { &[] } else { a })?;
    let (align, baseline) = place_options(cx, arg(a, if whole { 0 } else { 2 }))?;
    let (align, baseline) = (align.unwrap_or(shape.style.align), baseline.unwrap_or(shape.style.baseline));
    sequence(cx, HostClass::TextCluster, spans.into_iter().map(|s| shape.cluster(s, align, baseline)).collect())
}

fn glyph_runs(cx: &mut JsContext, shape: &Rc<Shape>, spans: Vec<Span>) -> JsResult<JsValue> {
    sequence(cx, HostClass::GlyphRun, spans.into_iter().map(|span| TextObject::Run { shape: shape.clone(), span }).collect())
}

fn draw_cluster(cx: &mut JsContext, t: JsValue, a: &[JsValue], stroke: bool) -> JsResult<JsValue> {
    let n = with_host(cx, |vm, h| h.node(vm, t, HostClass::CanvasContext2d))?;
    require_args(cx, a, 3)?;
    let TextObject::Cluster { shape, span, mut place } = object(cx, a[0], HostClass::TextCluster)? else { return Ok(JsValue::UNDEFINED) };
    let (x, y) = (cx.to_number(a[1])? as f32, cx.to_number(a[2])? as f32);
    let options = arg(a, 3);
    let (align, baseline) = place_options(cx, options)?;
    (place.align, place.baseline) = (align.unwrap_or(place.align), baseline.unwrap_or(place.baseline));
    for (key, slot) in [("x", &mut place.x), ("y", &mut place.y)] {
        let v = option(cx, options, key)?;
        if !v.is_undefined() { *slot = finite(cx, v)?; }
    }
    if !x.is_finite() || !y.is_finite() { return Ok(JsValue::UNDEFINED); }
    let (left, right) = shape.sides(span);
    let at = (x + place.x - (right - left) * place.align.fraction(shape.style.rtl), y + place.y + shape.style.height(place.baseline));
    let piece = (shape.piece(span).0, 0.0);
    let (_, h) = host_parts(cx)?;
    if let Some(s) = h.canvases.get_mut(&n) { s.paint_text(&shape.style, &[piece], at, 1.0, stroke); }
    Ok(JsValue::UNDEFINED)
}

fn draw_runs(cx: &mut JsContext, t: JsValue, a: &[JsValue], list: bool, stroke: bool) -> JsResult<JsValue> {
    let n = with_host(cx, |vm, h| h.node(vm, t, HostClass::CanvasContext2d))?;
    require_args(cx, a, 3)?;
    let items = if list {
        cx.iterable_to_list(a[0])?.ok_or_else(|| cx.vm.type_error("Expected a sequence of GlyphRun"))?
    } else {
        vec![a[0]]
    };
    let mut runs: Vec<(Rc<Shape>, Vec<Piece>)> = Vec::new();
    for item in items {
        let TextObject::Run { shape, span } = object(cx, item, HostClass::GlyphRun)? else { continue };
        let piece = shape.piece(span);
        match runs.last_mut().filter(|(last, _)| Rc::ptr_eq(last, &shape)) {
            Some((_, pieces)) => pieces.push(piece),
            None => runs.push((shape, vec![piece])),
        }
    }
    let (x, y) = (cx.to_number(a[1])? as f32, cx.to_number(a[2])? as f32);
    if !x.is_finite() || !y.is_finite() { return Ok(JsValue::UNDEFINED); }
    let (_, h) = host_parts(cx)?;
    let Some(surface) = h.canvases.get_mut(&n) else { return Ok(JsValue::UNDEFINED) };
    for (shape, pieces) in runs {
        let at = (x - shape.anchor(), y + shape.style.height(shape.style.baseline));
        surface.paint_text(&shape.style, &pieces, at, 1.0, stroke);
    }
    Ok(JsValue::UNDEFINED)
}

/// A number of a `TextCluster` or a `GlyphRun`.
fn part_number(cx: &mut JsContext, t: JsValue, class: HostClass, key: &str) -> JsResult<JsValue> {
    let (shape, span, place) = match object(cx, t, class)? {
        TextObject::Cluster { shape, span, place } => (shape, span, Some(place)),
        TextObject::Run { shape, span } => (shape, span, None),
        TextObject::Whole(_) => return Ok(JsValue::UNDEFINED),
    };
    let units = shape.units(span);
    Ok(JsValue::number(match key {
        "start" => units.start as f64,
        "end" => units.end as f64,
        "width" => { let (left, right) = shape.sides(span); f64::from(right - left) }
        "x" => f64::from(place.map_or_else(|| shape.sides(span).0 - shape.anchor(), |p| p.x)),
        _ => f64::from(place.map_or(0.0, |p| p.y)),
    }))
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    let metrics = h.bootstrap_root_proto("TextMetrics");
    macro_rules! distances { ($s:ident, $($key:literal: $value:expr),+ $(,)?) => { $(accessor(vm, metrics, $key,
        Some(|cx, t, _| {
            let $s = shape(cx, t, HostClass::TextMetrics)?;
            Ok(JsValue::number(f64::from($value)))
        }), None));+ }; }
    distances!(s,
        "width": s.width,
        "actualBoundingBoxLeft": s.ink_bounds().left, "actualBoundingBoxRight": s.ink_bounds().right,
        "fontBoundingBoxAscent": s.style.font_extent().0, "fontBoundingBoxDescent": s.style.font_extent().1,
        "actualBoundingBoxAscent": s.ink_bounds().ascent, "actualBoundingBoxDescent": s.ink_bounds().descent,
        "emHeightAscent": s.style.em_extent().0, "emHeightDescent": s.style.em_extent().1,
        "hangingBaseline": s.style.baseline_offset(TextBaseline::Hanging),
        "alphabeticBaseline": s.style.baseline_offset(TextBaseline::Alphabetic),
        "ideographicBaseline": s.style.baseline_offset(TextBaseline::Ideographic));
    method(vm, metrics, "getSelectionRects", 2, |cx, t, a| selection_rects(cx, t, a, HostClass::TextMetrics));
    method(vm, metrics, "getActualBoundingBox", 2, |cx, t, a| bounding_box(cx, t, a, HostClass::TextMetrics));
    method(vm, metrics, "getIndexFromOffset", 1, |cx, t, a| index_at(cx, t, a, HostClass::TextMetrics));
    method(vm, metrics, "getTextClusters", 0, text_clusters);

    let shaped = h.bootstrap_root_proto("ShapedText");
    accessor(vm, shaped, "width",
        Some(|cx, t, _| Ok(JsValue::number(f64::from(shape(cx, t, HostClass::ShapedText)?.width)))), None);
    method(vm, shaped, "selectionRects", 2, |cx, t, a| selection_rects(cx, t, a, HostClass::ShapedText));
    method(vm, shaped, "actualBoundingBox", 2, |cx, t, a| bounding_box(cx, t, a, HostClass::ShapedText));
    method(vm, shaped, "advanceToPosition", 1, |cx, t, a| index_at(cx, t, a, HostClass::ShapedText));
    method(vm, shaped, "positionToAdvance", 1, |cx, t, a| {
        let shape = shape(cx, t, HostClass::ShapedText)?;
        require_args(cx, a, 1)?;
        let at = index(cx, a[0])?;
        if at > shape.length { return index_error(cx); }
        Ok(JsValue::number(f64::from(shape.caret_x(at))))
    });
    method(vm, shaped, "glyphClusters", 0, |cx, t, a| {
        let shape = shape(cx, t, HostClass::ShapedText)?;
        let spans = clusters(cx, &shape, a)?;
        glyph_runs(cx, &shape, spans)
    });
    method(vm, shaped, "glyphRuns", 0, |cx, t, _| {
        let shape = shape(cx, t, HostClass::ShapedText)?;
        let spans = shape.runs().iter().enumerate().filter(|(_, r)| r.clusters() > 0)
            .map(|(run, r)| Span { run, from: 0, to: r.clusters() }).collect();
        glyph_runs(cx, &shape, spans)
    });

    let (cluster, run) = (h.bootstrap_root_proto("TextCluster"), h.bootstrap_root_proto("GlyphRun"));
    macro_rules! numbers { ($proto:ident, $class:ident: $($key:literal),+) => { $(accessor(vm, $proto, $key,
        Some(|cx, t, _| part_number(cx, t, HostClass::$class, $key)), None));+ }; }
    numbers!(cluster, TextCluster: "x", "y", "start", "end");
    numbers!(run, GlyphRun: "start", "end", "x", "y", "width");
    macro_rules! names { ($($key:literal: $field:ident),+) => { $(accessor(vm, cluster, $key, Some(|cx, t, _| {
        let TextObject::Cluster { place, .. } = object(cx, t, HostClass::TextCluster)? else { return Ok(JsValue::UNDEFINED) };
        Ok(cx.vm.new_string(place.$field.name()))
    }), None));+ }; }
    names!("align": align, "baseline": baseline);
    method(vm, run, "textMetrics", 0, |cx, t, _| {
        let TextObject::Run { shape, span } = object(cx, t, HostClass::GlyphRun)? else { return Ok(JsValue::UNDEFINED) };
        let text = shape.runs()[span.run].shown(span.from, span.to).to_owned();
        with_host(cx, |vm, h| Ok(measured(vm, h, shape.style.clone(), &text, HostClass::TextMetrics)))
    });

    let context = h.bootstrap_root_proto("CanvasRenderingContext2D");
    method(vm, context, "fillTextCluster", 3, |cx, t, a| draw_cluster(cx, t, a, false));
    method(vm, context, "strokeTextCluster", 3, |cx, t, a| draw_cluster(cx, t, a, true));
    method(vm, context, "fillGlyphRun", 3, |cx, t, a| draw_runs(cx, t, a, false, false));
    method(vm, context, "strokeGlyphRun", 3, |cx, t, a| draw_runs(cx, t, a, false, true));
    method(vm, context, "fillGlyphRuns", 3, |cx, t, a| draw_runs(cx, t, a, true, false));
    method(vm, context, "strokeGlyphRuns", 3, |cx, t, a| draw_runs(cx, t, a, true, true));
}

#[test]
fn font_distances_do_not_calculate_glyph_ink() {
    use crate::{PageSession, RuntimeEvent};
    use makepad_web_net::MockTransport;
    use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
    let mut page = PageSession::with_transport(Size::new(300., 200.), Default::default(), MockTransport::default());
    page.handle_command(PageCommand::LoadHtml { base_url: "https://canvas.test/".into(), html: String::new() }, &mut FixedTextMeasurer);
    let eval = |page: &mut PageSession, source: &str| {
        let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
        assert!(events.iter().any(|e| matches!(e, RuntimeEvent::Page(PageEvent::EvalResult { ok: true, .. }))));
    };
    eval(&mut page, "globalThis.m = document.createElement('canvas').getContext('2d').measureText('Ag');
        [m.width, m.fontBoundingBoxAscent, m.fontBoundingBoxDescent, m.emHeightAscent, m.emHeightDescent,
         m.alphabeticBaseline, m.hangingBaseline, m.ideographicBaseline]");
    let shape = page.host.text_objects.values().find_map(|o| match o {
        TextObject::Whole(shape) => Some(shape.clone()),
        _ => None,
    }).unwrap();
    assert!(shape.ink.get().is_none());
    eval(&mut page, "m.actualBoundingBoxRight");
    assert!(shape.ink.get().is_some());
}
