use makepad_widgets::*;
use crate::{
    audio::Audio, detect::size_label, document::{Document, Ink}, picture::Picture,
    summary::Entry, thumbs::{ThumbKey, Thumbnail}, Content, PreviewKind,
};

script_mod! {
    use mod.prelude.widgets_internal.*
    mod.widgets.PreviewCanvasBase = #(PreviewCanvas::register_widget(vm))
    mod.widgets.PreviewCanvas = set_type_default() do mod.widgets.PreviewCanvasBase{
        width: Fill height: Fill
        mono +: {text_style: theme.font_code{font_size: 10.5} color: #e3e5eb}
        label +: {text_style: theme.font_regular{font_size: 11} color: #d7d9e4}
        heading +: {text_style: theme.font_bold{font_size: 13} color: #f7f8ff}
        image +: {}
        vector +: {}
        bar +: {color: #499fff}
        folder +: {
            pixel: fn() {
                let sdf = Sdf2d.viewport(self.pos * self.rect_size)
                sdf.box(0.0, 0.0, 26.0, 18.0, 3.0)
                sdf.fill(#5bb8ff)
                sdf.box(0.0, 6.0, 60.0, 40.0, 3.0)
                sdf.fill(#469fea)
                sdf.box(3.0, 10.0, 54.0, 26.0, 2.0)
                sdf.fill(#e3f6ff)
                sdf.box(0.0, 14.0, 60.0, 34.0, 3.0)
                sdf.fill(mix(#7cd6ff, #2e9df7, self.pos.y))
                return sdf.result
            }
        }
        grid +: {
            pixel: fn() {
                let p = floor(self.pos * self.rect_size / 10.0)
                return mix(#25252b, #303036, fract((p.x + p.y) * 0.5) * 2.0)
            }
        }
    }
    mod.widgets.PreviewThumb = mod.widgets.PreviewCanvas{
        width: 72 height: 56 thumbnail: true
        image +: {border_radius: 6.0}
    }
}

const ROW: f64 = 23.0;

#[derive(Script, ScriptHook, Widget)]
pub struct PreviewCanvas {
    #[uid] uid: WidgetUid,
    #[source] source: ScriptObjectRef,
    #[walk] walk: Walk,
    #[redraw] #[rust] area: Area,
    #[live] thumbnail: bool,
    #[live] mono: DrawText,
    #[live] label: DrawText,
    #[live] heading: DrawText,
    #[live] image: DrawImage,
    #[live] vector: DrawSvg,
    #[live] grid: DrawColor,
    #[live] folder: DrawColor,
    #[live] bar: DrawColor,
    #[rust] pub content: Option<Content>,
    #[rust] kind: Option<PreviewKind>,
    #[rust] image_size: Vec2d,
    #[rust] scale: f64,
    #[rust] offset: Vec2d,
    #[rust] drag: Option<(Vec2d, Vec2d)>,
    #[rust] pub raw: bool,
    #[rust] pub wrap: bool,
    #[rust] wrap_columns: usize,
    #[rust] rows: Vec<(usize, usize)>,
    #[rust] shown: Option<ThumbKey>,
    #[rust] pub progress: f64,
}

impl PreviewCanvas {
    pub fn clear(&mut self, cx: &mut Cx) {
        self.content = None;
        self.kind = None;
        self.shown = None;
        self.image.draw_vars.empty_texture(0);
        self.vector.shared_doc = None;
        self.image_size = dvec2(0., 0.);
        self.raw = false;
        self.wrap = false;
        self.wrap_columns = 0;
        self.rows.clear();
        self.drag = None;
        self.progress = 0.;
        self.reset(cx, false);
    }

    pub(crate) fn reset(&mut self, cx: &mut Cx, actual: bool) {
        self.scale = if actual { 1.0 / cx.get_dpi_factor_of(&self.area).max(1.0) } else { 0.0 };
        self.offset = dvec2(0., 0.);
        self.redraw(cx);
    }

    pub(crate) fn display(&mut self, cx: &mut Cx, kind: PreviewKind, content: Content) {
        self.clear(cx);
        self.kind = Some(kind);
        self.wrap = kind == PreviewKind::Markdown;
        match content {
            Content::Picture(Picture::Raster(pixels)) => {
                let size = dvec2(pixels.width as f64, pixels.height as f64);
                self.set_image(&Thumbnail::Raster { texture: pixels.into_texture(cx), size });
            }
            Content::Picture(Picture::Vector(doc)) => self.set_image(&Thumbnail::Vector(doc)),
            content => self.content = Some(content),
        }
    }

    /// Fill a PreviewThumb slot without dirtying the draw list on cache hits.
    pub fn show_thumbnail(&mut self, cx: &mut Cx, key: &ThumbKey, thumbnail: &Thumbnail) {
        if self.shown.as_ref() == Some(key) { return; }
        self.clear(cx);
        self.shown = Some(key.clone());
        self.set_image(thumbnail);
    }

    fn set_image(&mut self, image: &Thumbnail) {
        match image {
            Thumbnail::Raster { texture, size } => {
                self.image_size = *size;
                self.image.draw_vars.set_texture(0, texture);
            }
            Thumbnail::Vector(doc) => {
                let (w, h) = doc.logical_size();
                self.image_size = dvec2(w.max(1.) as f64, h.max(1.) as f64);
                self.vector.load_doc_with_bounds(doc.clone(), (0., 0., w, h), self.image_size);
            }
        }
    }

    fn fit(&self, rect: Rect) -> f64 {
        (rect.size.x / self.image_size.x).min(rect.size.y / self.image_size.y)
    }

    fn zoom(&mut self, cx: &mut Cx, point: Vec2d, factor: f64) {
        let rect = self.area.rect(cx);
        let old = if self.scale > 0. { self.scale } else { self.fit(rect) };
        let next = (old * factor).clamp(old.min(0.25), old.max(8.));
        let anchor = point - rect.pos - rect.size * 0.5;
        self.offset = anchor - (anchor - self.offset) * (next / old.max(f64::EPSILON));
        self.scale = next;
        self.redraw(cx);
    }

    fn draw_picture(&mut self, cx: &mut Cx2d, rect: Rect) {
        let scale = if self.scale > 0. { self.scale } else { self.fit(rect) };
        let size = self.image_size * scale;
        let delta = (rect.size - size) * 0.5;
        self.offset.x = self.offset.x.clamp(delta.x.min(0.), (-delta.x).max(0.));
        self.offset.y = self.offset.y.clamp(delta.y.min(0.), (-delta.y).max(0.));
        let placed = Rect { pos: rect.pos + delta + self.offset, size };
        if !self.thumbnail { self.grid.draw_abs(cx, placed); }
        if self.vector.has_doc() {
            self.vector.draw_abs(cx, placed);
        } else {
            self.image.draw_abs(cx, placed);
        }
    }

    fn draw_document(&mut self, cx: &mut Cx2d, rect: Rect) {
        let Some(Content::Text(doc)) = &self.content else { return };
        let markdown = self.kind == Some(PreviewKind::Markdown) && !self.raw;
        let numbered = !markdown && self.kind != Some(PreviewKind::BinaryHex);
        let cell = self.mono.prepare_single_line_run(cx, "0").map_or(8., |r| r.width_in_lpxs as f64).max(1.);
        let gutter = if numbered { cell * 8. } else { 16. };
        let visible = ((rect.size.x - gutter - 12.) / cell).max(1.) as usize;
        let wrap = if self.wrap { visible } else { 0 };
        if self.wrap_columns != wrap {
            self.wrap_columns = wrap;
            doc.reflow(wrap, &mut self.rows);
        }
        let count = if self.wrap { self.rows.len() } else { doc.lines.len() };
        let (first, last) = visible_rows(&mut self.offset.y, rect.size.y, count, ROW);
        let max_x = if self.wrap { 0. } else { doc.columns.saturating_sub(visible) as f64 * cell };
        self.offset.x = self.offset.x.clamp(0., max_x);
        let col = (self.offset.x / cell) as usize;
        for row in first..last {
            let (line_index, start) = if self.wrap { self.rows[row] } else { (row, doc.lines[row].chars.start + col) };
            let line = &doc.lines[line_index];
            let y = rect.pos.y + 12. + row as f64 * ROW - self.offset.y;
            if numbered && (!self.wrap || start == line.chars.start) {
                self.mono.color = vec4(0.53, 0.56, 0.62, 1.);
                self.mono.draw_abs(cx, dvec2(rect.pos.x + 5., y), &format!("{:>6}", line_index + 1));
            }
            if start >= line.chars.end { continue; }
            let from = doc.byte(start);
            let end = if self.wrap {
                self.rows.get(row + 1).map_or(line.chars.end, |&(_, at)| at.min(line.chars.end))
            } else {
                (start + visible).min(line.chars.end)
            };
            let to = doc.byte(end);
            let pos = dvec2(rect.pos.x + gutter, y);
            let s = &doc.source[from..to];
            if markdown && line.style == Ink::Heading {
                self.heading.draw_abs(cx, pos, s.trim_start_matches('#').trim_start());
            } else if markdown && line.style == Ink::Fence {
                self.bar.color = vec4(0.38, 0.46, 0.58, 0.6);
                self.bar.draw_abs(cx, Rect { pos: pos + dvec2(0., 7.), size: dvec2(rect.size.x - 32., 1.) });
            } else if markdown && line.style == Ink::List {
                self.label.draw_abs(cx, pos + dvec2(8., 0.), s);
            } else if markdown && line.style == Ink::Plain {
                self.label.draw_abs(cx, pos, s);
            } else {
                draw_tokens(&mut self.mono, cx, doc, pos, cell, from..to);
            }
        }
    }
}

fn visible_rows(scroll: &mut f64, height: f64, count: usize, step: f64) -> (usize, usize) {
    *scroll = scroll.clamp(0., (count as f64 * step + 24. - height).max(0.));
    let first = (scroll.max(0.) / step) as usize;
    (first, (first + (height / step).ceil() as usize + 1).min(count))
}

fn draw_tokens(draw: &mut DrawText, cx: &mut Cx2d, doc: &Document, mut pos: Vec2d, cell: f64, range: std::ops::Range<usize>) {
    let mut at = range.start;
    let mut token = doc.spans.partition_point(|span| span.bytes.end <= at);
    while at < range.end {
        let (ink, end) = match doc.spans.get(token) {
            Some(span) if span.bytes.start <= at => {
                token += 1;
                (span.ink, span.bytes.end.min(range.end))
            }
            Some(span) => (Ink::Plain, range.end.min(span.bytes.start)),
            None => (Ink::Plain, range.end),
        };
        draw.color = match ink {
            Ink::Keyword => vec4(0.91, 0.61, 0.98, 1.),
            Ink::String => vec4(0.69, 0.86, 0.62, 1.),
            Ink::Number => vec4(1., 0.76, 0.5, 1.),
            Ink::Comment => vec4(0.55, 0.66, 0.73, 1.),
            _ => vec4(0.88, 0.9, 0.94, 1.),
        };
        let part = &doc.source[at..end];
        draw.draw_abs(cx, pos, part);
        pos.x += part.chars().count() as f64 * cell;
        at = end;
    }
}

fn draw_entries(cx: &mut Cx2d, rect: Rect, label: &mut DrawText, title: &mut DrawText, scroll: &mut f64, entries: &[Entry], heading: &str) {
    title.draw_abs(cx, rect.pos + dvec2(18., 15.), heading);
    let right = rect.pos.x + rect.size.x - 104.;
    let sizes = rect.size.x >= 260.;
    if sizes { label.draw_abs(cx, dvec2(right, rect.pos.y + 17.), "Size"); }
    let body = (rect.size.y - 48.).max(0.);
    let count = (body / 26.).floor().max(1.) as usize;
    *scroll = scroll.clamp(0., entries.len().saturating_sub(count) as f64 * 26.);
    let first = (*scroll / 26.) as usize;
    let last = (first + count).min(entries.len());
    for (i, item) in entries.iter().enumerate().take(last).skip(first) {
        let y = rect.pos.y + 48. + (i - first) as f64 * 26.;
        let room = ((rect.size.x - if sizes { 140. } else { 42. }) / 10.).max(1.) as usize;
        let mut name: String = item.name.chars().take(room).map(|c| if c.is_control() { ' ' } else { c }).collect();
        if name.len() < item.name.len() { name.push('…'); }
        label.draw_abs(cx, dvec2(rect.pos.x + 18., y), &name);
        if sizes {
            label.draw_abs(cx, dvec2(right, y), &item.size.map(size_label).unwrap_or_else(|| "—".into()));
        }
    }
}

fn draw_wave(cx: &mut Cx2d, rect: Rect, bar: &mut DrawColor, audio: &Audio, progress: f64) {
    let width = (rect.size.x - 40.).max(1.) / audio.waveform.len() as f64;
    let peak = audio.waveform.iter().copied().fold(0.001f32, f32::max);
    for (i, level) in audio.waveform.iter().enumerate() {
        let height = (rect.size.y * 0.7).min(180.) * (*level / peak) as f64 + 2.;
        bar.color = if (i as f64) < progress * audio.waveform.len() as f64 {
            vec4(0.8, 0.9, 1., 1.)
        } else { vec4(0.15, 0.55, 1., 1.) };
        bar.draw_abs(cx, Rect {
            pos: rect.pos + dvec2(20. + width * i as f64, (rect.size.y - height) * 0.5),
            size: dvec2(width * 0.68, height),
        });
    }
}

impl Widget for PreviewCanvas {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, _scope: &mut Scope) {
        if self.thumbnail { return; }
        let image = self.image_size.x > 0.;
        match event.hits(cx, self.area) {
            Hit::FingerScroll(e) if image => {
                event.set_scroll_handled(Vec2Index::Y);
                self.zoom(cx, e.abs, (-e.scroll.y * 0.005).exp());
            }
            Hit::FingerPinch(e) if image => self.zoom(cx, e.abs, e.scale),
            Hit::FingerScroll(e) => {
                event.set_scroll_handled(Vec2Index::X);
                event.set_scroll_handled(Vec2Index::Y);
                self.offset += e.scroll;
                self.redraw(cx);
            }
            Hit::FingerDown(e) if e.is_primary_hit() => {
                cx.set_key_focus(self.area);
                self.drag = Some((e.abs, self.offset));
            }
            Hit::FingerMove(e) => {
                if let Some((origin, start)) = self.drag {
                    self.offset = start + (e.abs - origin) * if image { 1. } else { -1. };
                    self.redraw(cx);
                }
            }
            Hit::FingerUp(_) => self.drag = None,
            Hit::FingerHoverIn(_) if image => cx.set_cursor(MouseCursor::Grab),
            _ => {}
        }
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
        cx.begin_turtle(walk, Layout { clip_x: true, clip_y: true, ..Default::default() });
        let rect = cx.turtle().rect();
        if self.image_size.x > 0. {
            self.draw_picture(cx, rect);
        } else if let Some(content) = &self.content {
            match content {
                Content::Text(_) => self.draw_document(cx, rect),
                Content::Audio(audio) => draw_wave(cx, rect, &mut self.bar, audio, self.progress),
                Content::Archive(zip) => draw_entries(cx, rect, &mut self.label, &mut self.heading, &mut self.offset.y, &zip.entries, "Archive contents"),
                Content::Directory(dir) => {
                    let mut list = rect;
                    if rect.size.y > 160. && rect.size.x > 210. {
                        self.folder.draw_abs(cx, Rect { pos: rect.pos + dvec2(18., 15.), size: dvec2(60., 48.) });
                        self.heading.draw_abs(cx, rect.pos + dvec2(94., 17.), &size_label(dir.bytes));
                        let items = if dir.entries == 1 { "item" } else { "items" };
                        let count = format!("{} {items}", dir.entries);
                        self.label.draw_abs(cx, rect.pos + dvec2(94., 42.), &count);
                        list.pos.y += 78.;
                        list.size.y -= 78.;
                        self.bar.color = vec4(1., 1., 1., 0.1);
                        self.bar.draw_abs(cx, Rect { pos: list.pos + dvec2(18., 0.), size: dvec2(rect.size.x - 36., 1.) });
                    }
                    draw_entries(cx, list, &mut self.label, &mut self.heading, &mut self.offset.y, &dir.children, "Contents");
                }
                Content::Message(message) => self.label.draw_abs(cx, rect.pos + dvec2(18., 20.), message),
                Content::Picture(_) => {}
            }
        }
        cx.end_turtle_with_area(&mut self.area);
        DrawStep::done()
    }
}

impl PreviewCanvasRef {
    /// Returns true once the thumbnail is available. Redraw on Thumbs::drain.
    pub fn show_thumbnail(&self, cx: &mut Cx, key: &ThumbKey, cache: &mut crate::thumbs::Thumbs) -> bool {
        let Some(mut slot) = self.borrow_mut() else { return false };
        if let Some(image) = cache.get_or_request(key) {
            slot.show_thumbnail(cx, key, &image);
            true
        } else {
            if slot.shown.is_some() { slot.clear(cx); }
            false
        }
    }
}
