//! Translate one PDF page to device coordinates once. Only the intersecting
//! portions of paths, glyphs and images are composited into each output band.
use crate::{document::{frame, SANS}, PrintError, PrintTicket, Result};
use ab_glyph_rasterizer::{point, Point, Rasterizer};
use makepad_pdf_parse::{
    char_width, content::{mat_y_scale, tj_adjustment_advance, tm_advance, tm_pre_translate},
    decode_inline_image, extract_image, font::decode_codes, parse_content_stream,
    ObjRef, PdfDict, PdfDocument, PdfImage, PdfObj, PdfOp::{self, *}, PdfPage, TextArrayItem,
};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use ttf_parser::{Face, GlyphId, OutlineBuilder};

type Matrix = [f64; 6];
type Color = [u8; 3];
const IDENTITY: Matrix = [1., 0., 0., 1., 0., 0.];

fn concat([a, b, c, d, x, y]: Matrix, [e, f, g, h, u, v]: Matrix) -> Matrix {
    [a*e+c*f, b*e+d*f, a*g+c*h, b*g+d*h, a*u+c*v+x, b*u+d*v+y]
}

fn position([a, b, c, d, u, v]: Matrix, x: f64, y: f64) -> Point {
    point((a*x+c*y+u) as f32, (b*x+d*y+v) as f32)
}

fn color(values: &[f64]) -> Color {
    let rgb = match *values {
        [v] => [v; 3],
        [r, g, b] => [r, g, b],
        [c, m, y, k] => [1. - c - k, 1. - m - k, 1. - y - k],
        _ => [0.; 3],
    };
    rgb.map(|c| (c * 255.).round() as u8)
}

#[derive(Clone, Copy)]
struct Bounds { left: usize, top: usize, right: usize, bottom: usize }

impl Bounds {
    fn around(points: impl Iterator<Item = Point>) -> Self {
        let mut b = Self { left: usize::MAX, top: usize::MAX, right: 0, bottom: 0 };
        for p in points {
            b.left = b.left.min(p.x as usize);
            b.top = b.top.min(p.y as usize);
            b.right = b.right.max(p.x.ceil() as usize);
            b.bottom = b.bottom.max(p.y.ceil() as usize);
        }
        b
    }

    fn intersect(self, b: Self) -> Self {
        Self {
            left: self.left.max(b.left), top: self.top.max(b.top),
            right: self.right.min(b.right), bottom: self.bottom.min(b.bottom),
        }
    }
}

#[derive(Default)]
struct Path {
    contours: Vec<Vec<Point>>,
}

impl Path {
    fn bounds(&self) -> Bounds {
        Bounds::around(self.contours.iter().flatten().copied())
    }

    fn line(&mut self, p: Point) {
        if let Some(c) = self.contours.last_mut() { c.push(p); }
    }

    fn close(&mut self) {
        if let Some(c) = self.contours.last_mut() {
            if let Some(&first) = c.first() { c.push(first); }
        }
    }

    fn current(&self) -> Point {
        self.contours.last().and_then(|c| c.last()).copied().unwrap_or_default()
    }

    fn cubic(&mut self, b: Point, c: Point, d: Point, depth: u8) {
        let a = self.current();
        let mid = |p: Point, q: Point| point((p.x + q.x) * 0.5, (p.y + q.y) * 0.5);
        let flat = |p: Point| p.x.abs().max(p.y.abs()) < 0.25;
        if depth == 0 || (flat((a - b) + (c - b)) && flat((b - c) + (d - c))) {
            self.line(d);
            return;
        }
        let (e, f, g) = (mid(a, b), mid(b, c), mid(c, d));
        let (h, i) = (mid(e, f), mid(f, g));
        self.cubic(e, h, mid(h, i), depth - 1);
        self.cubic(i, g, d, depth - 1);
    }

    fn stroke(&self, width: f32) -> Self {
        let mut outline = Self::default();
        for edge in self.contours.iter().flat_map(|c| c.windows(2)) {
            let (a, b) = (edge[0], edge[1]);
            let delta = b - a;
            let len = delta.x.hypot(delta.y);
            if len > 0. {
                let r = 0.5 * width.max(1.) / len;
                let n = point(-delta.y * r, delta.x * r);
                outline.contours.push(vec![a+n, b+n, b-n, a-n]);
            }
        }
        outline
    }
}

struct Outline(Matrix, Path);

impl Outline {
    fn at(&self, x: f32, y: f32) -> Point { position(self.0, x as f64, y as f64) }
}

impl OutlineBuilder for Outline {
    fn move_to(&mut self, x: f32, y: f32) {
        let p = self.at(x, y);
        self.1.contours.push(vec![p]);
    }
    fn line_to(&mut self, x: f32, y: f32) { self.1.line(self.at(x, y)); }
    fn quad_to(&mut self, u: f32, v: f32, x: f32, y: f32) {
        let (b, d) = (self.at(u, v), self.at(x, y));
        let middle = |p: Point| point((p.x + 2. * b.x) / 3., (p.y + 2. * b.y) / 3.);
        self.1.cubic(middle(self.1.current()), middle(d), d, 12);
    }
    fn curve_to(&mut self, u: f32, v: f32, s: f32, t: f32, x: f32, y: f32) {
        self.1.cubic(self.at(u, v), self.at(s, t), self.at(x, y), 12);
    }
    fn close(&mut self) { self.1.close(); }
}

enum Content {
    Fill(Path, Color),
    Image(Arc<PdfImage>, Matrix),
}

struct Item {
    bounds: Bounds,
    alpha: f32,
    content: Content,
}

#[derive(Clone)]
struct State {
    ctm: Matrix,
    clip: Bounds,
    fill: Color,
    stroke: Color,
    fill_alpha: f32,
    stroke_alpha: f32,
    width: f64,
    font: String,
    size: f64,
    tm: Matrix,
    line: Matrix,
    leading: f64,
    rise: f64,
    spacing: f64,
    word: f64,
    scaling: f64,
    mode: i32,
}

impl State {
    fn move_text(&mut self, x: f64, y: f64) {
        tm_pre_translate(&mut self.line, x, y);
        self.tm = self.line;
    }

    fn width_px(&self) -> f32 { (self.width * mat_y_scale(&self.ctm)) as f32 }
}

fn resources(doc: &mut PdfDocument, mut obj: PdfObj) -> Result<PdfDict> {
    let mut seen = HashSet::new();
    while let Some(d) = obj.as_dict() {
        if let Some(r) = d.get("Resources") { return Ok(doc.resolve_dict(r)?); }
        let Some(parent) = d.get_ref("Parent") else { break };
        if !seen.insert(parent) { return Err(PrintError::Invalid("Circular PDF page tree".into())); }
        obj = doc.resolve_ref(parent)?;
    }
    Ok(PdfDict::new())
}

struct Embedded {
    bytes: Vec<u8>,
    cid_to_gid: Option<Vec<u8>>,
}

fn embedded(doc: &mut PdfDocument, font: &PdfObj) -> Option<Embedded> {
    let mut dict = doc.resolve_dict(font).ok()?;
    if let Some(descendants) = dict.get("DescendantFonts") {
        let array = doc.resolve(descendants).ok()?;
        dict = doc.resolve_dict(array.as_array()?.first()?).ok()?;
    }
    let descriptor = doc.resolve_dict(dict.get("FontDescriptor")?).ok()?;
    let program = descriptor.get("FontFile2").or_else(|| descriptor.get("FontFile3"))?;
    Some(Embedded {
        bytes: doc.resolve_stream(program).ok()?,
        cid_to_gid: dict.get("CIDToGIDMap").and_then(|v| doc.resolve_stream(v).ok()),
    })
}

struct Fonts<'a> {
    fallback: Face<'a>,
    faces: HashMap<&'a str, (Face<'a>, Option<&'a [u8]>)>,
}

struct CompileState {
    state: State,
    stack: Vec<State>,
    images: HashMap<ObjRef, Arc<PdfImage>>,
    path: Path,
    clip: bool,
}

pub(crate) struct Scene {
    width: usize,
    items: Vec<Item>,
}

impl Scene {
    pub fn build(doc: &mut PdfDocument, index: u32, ticket: &PrintTicket, width: u32, height: u32, dpi: u32) -> Result<Self> {
        let page = doc.page(index as usize)?;
        let (w, h) = (page.width(), page.height());
        if w <= 0. || h <= 0. || !w.is_finite() || !h.is_finite() {
            return Err(PrintError::Invalid("Empty PDF crop box".into()));
        }
        let [x0, y0, x1, y1] = page.crop_box;
        let (size, turn) = match page.rotate.rem_euclid(360) {
            90 => ((h, w), [0., 1., 1., 0., -y0, -x0]),
            180 => ((w, h), [-1., 0., 0., 1., x1, -y0]),
            270 => ((h, w), [0., -1., -1., 0., y1, x1]),
            _ => ((w, h), [1., 0., 0., -1., -x0, y1]),
        };
        let rect = frame((size.0 as f32, size.1 as f32), ticket.points(), ticket.scale);
        let s = dpi as f64 / 72.;
        let ctm = concat([s * rect.w as f64 / size.0, 0., 0., s * rect.h as f64 / size.1,
            rect.x as f64 * s, rect.y as f64 * s], turn);
        let clip = Bounds::around([position(ctm, x0, y0), position(ctm, x1, y1)].into_iter())
            .intersect(Bounds { left: 0, top: 0, right: width as usize, bottom: height as usize });
        let state = State {
            ctm, clip, fill: [0; 3], stroke: [0; 3], fill_alpha: 1., stroke_alpha: 1.,
            width: 1., font: String::new(), size: 12., tm: IDENTITY, line: IDENTITY,
            leading: 0., rise: 0., spacing: 0., word: 0., scaling: 100., mode: 0,
        };
        let number = doc.page_object_number(index as usize).ok_or_else(|| PrintError::Invalid("Missing page".into()))?;
        let root = doc.resolve_obj_num(number)?;
        let res = resources(doc, root)?;
        let mut scene = Self { width: width as usize, items: Vec::new() };
        scene.compile(doc, &page, &res, state, &mut Vec::new())?;
        Ok(scene)
    }

    fn path(&mut self, path: Path, state: &State, fill: bool, stroke: bool) {
        let outline = stroke.then(|| path.stroke(state.width_px()));
        if fill {
            self.items.push(Item { bounds: path.bounds().intersect(state.clip), alpha: state.fill_alpha,
                content: Content::Fill(path, state.fill) });
        }
        if let Some(path) = outline {
            self.items.push(Item { bounds: path.bounds().intersect(state.clip), alpha: state.stroke_alpha,
                content: Content::Fill(path, state.stroke) });
        }
    }

    fn text(&mut self, bytes: &[u8], s: &mut State, page: &PdfPage, fonts: &Fonts<'_>) -> Result<()> {
        let font = page.fonts.get(&s.font).ok_or_else(|| PrintError::Invalid(format!("Missing PDF font {}", s.font)))?;
        let embedded = fonts.faces.get(s.font.as_str());
        let face = embedded.map_or(&fonts.fallback, |(face, _)| face);
        let em = s.size / f64::from(face.units_per_em());
        let scale = s.scaling / 100.;
        for (code, text) in decode_codes(font, bytes) {
            let glyph = if font.subtype == "Type0" && embedded.is_some() {
                let i = code as usize * 2;
                let gid = embedded.and_then(|(_, map)| map.as_ref()?.get(i..i + 2))
                    .map_or(code as u16, |p| u16::from_be_bytes([p[0], p[1]]));
                Some(GlyphId(gid))
            } else {
                text.chars().next().and_then(|c| face.glyph_index(c))
                    .or_else(|| font.glyph_name(code).and_then(|name| face.glyph_index_by_name(name)))
            };
            if s.mode % 4 != 3 {
                let matrix = concat(concat(s.ctm, s.tm), [em * scale, 0., 0., em, 0., s.rise]);
                let mut outline = Outline(matrix, Path::default());
                if face.outline_glyph(glyph.unwrap_or(GlyphId(0)), &mut outline).is_some() {
                    self.path(outline.1, s, s.mode % 4 != 1, s.mode % 4 != 0);
                }
            }
            let word = if code == 32 && font.subtype != "Type0" { s.word } else { 0. };
            tm_advance(&mut s.tm, (char_width(font, code) * s.size / 1000. + s.spacing + word) * scale);
        }
        Ok(())
    }

    fn image(&mut self, image: Arc<PdfImage>, state: &State) {
        let [a, b, c, d, x, y] = state.ctm;
        let det = a*d - b*c;
        if det == 0. { return; }
        let inverse = [d/det, -b/det, -c/det, a/det, (c*y-d*x)/det, (b*x-a*y)/det];
        let bounds = Bounds::around([(0., 0.), (0., 1.), (1., 0.), (1., 1.)].into_iter()
            .map(|(x, y)| position(state.ctm, x, y))).intersect(state.clip);
        self.items.push(Item { bounds, alpha: state.fill_alpha, content: Content::Image(image, inverse) });
    }

    #[inline(never)]
    fn compile_op(
        &mut self,
        op: PdfOp,
        doc: &mut PdfDocument,
        page: &PdfPage,
        res: &PdfDict,
        fonts: &Fonts<'_>,
        cx: &mut CompileState,
        forms: &[ObjRef],
    ) -> Result<Option<(ObjRef, PdfPage, PdfDict, State)>> {
        let s = &mut cx.state;
        let at = |x, y| position(s.ctm, x, y);
        match op {
            SaveState => cx.stack.push(s.clone()),
            RestoreState => if let Some(old) = cx.stack.pop() { *s = old; },
            ConcatMatrix(matrix) => s.ctm = concat(s.ctm, matrix),
            SetLineWidth(w) => s.width = w,
            SetExtGState(name) => if let Some(gs) = page.ext_gstate.get(&name) {
                if let Some(a) = gs.ca_lower { s.fill_alpha = a.clamp(0., 1.) as f32; }
                if let Some(a) = gs.ca { s.stroke_alpha = a.clamp(0., 1.) as f32; }
            },
            SetFillGray(v) => s.fill = color(&[v]),
            SetStrokeGray(v) => s.stroke = color(&[v]),
            SetFillRgb(r, g, b) => s.fill = color(&[r, g, b]),
            SetStrokeRgb(r, g, b) => s.stroke = color(&[r, g, b]),
            SetFillCmyk(c, m, y, k) => s.fill = color(&[c, m, y, k]),
            SetStrokeCmyk(c, m, y, k) => s.stroke = color(&[c, m, y, k]),
            SetFillColor(v) => s.fill = color(&v),
            SetStrokeColor(v) => s.stroke = color(&v),
            MoveTo(x, y) => cx.path.contours.push(vec![at(x, y)]),
            LineTo(x, y) => cx.path.line(at(x, y)),
            CurveTo(a, b, c, d, x, y) => cx.path.cubic(at(a, b), at(c, d), at(x, y), 12),
            CurveToV(c, d, x, y) => cx.path.cubic(cx.path.current(), at(c, d), at(x, y), 12),
            CurveToY(a, b, x, y) => cx.path.cubic(at(a, b), at(x, y), at(x, y), 12),
            ClosePath => cx.path.close(),
            Rectangle(x, y, w, h) => cx.path.contours.push(vec![at(x, y), at(x+w, y), at(x+w, y+h), at(x, y+h), at(x, y)]),
            Clip | ClipEvenOdd => cx.clip = true,
            Fill | FillEvenOdd | Stroke | CloseStroke | FillStroke | FillStrokeEvenOdd |
            CloseFillStroke | CloseFillStrokeEvenOdd | EndPath => {
                if matches!(op, CloseStroke | CloseFillStroke | CloseFillStrokeEvenOdd) { cx.path.close(); }
                let bounds = cx.path.bounds();
                self.path(std::mem::take(&mut cx.path), s,
                    !matches!(op, Stroke | CloseStroke | EndPath), !matches!(op, Fill | FillEvenOdd | EndPath));
                if cx.clip { s.clip = s.clip.intersect(bounds); cx.clip = false; }
            }
            BeginText => { s.tm = IDENTITY; s.line = IDENTITY; }
            SetFont(name, size) => { s.font = name; s.size = size; }
            MoveText(x, y) => s.move_text(x, y),
            MoveTextSetLeading(x, y) => { s.leading = -y; s.move_text(x, y); }
            SetTextMatrix(m) => { s.tm = m; s.line = m; }
            NextLine => s.move_text(0., -s.leading),
            SetTextLeading(v) => s.leading = v,
            SetTextRise(v) => s.rise = v,
            SetCharSpacing(v) => s.spacing = v,
            SetWordSpacing(v) => s.word = v,
            SetHorizScaling(v) => s.scaling = v,
            SetTextRenderMode(mode) => s.mode = mode,
            ShowText(bytes) => self.text(&bytes, s, page, fonts)?,
            ShowTextNextLine(bytes) => {
                s.move_text(0., -s.leading);
                self.text(&bytes, s, page, fonts)?;
            }
            ShowTextNextLineSpacing(w, c, bytes) => {
                s.word = w;
                s.spacing = c;
                s.move_text(0., -s.leading);
                self.text(&bytes, s, page, fonts)?;
            }
            ShowTextArray(items) => for item in items {
                match item {
                    TextArrayItem::Text(bytes) => self.text(&bytes, s, page, fonts)?,
                    TextArrayItem::Adjustment(n) => tm_advance(&mut s.tm, tj_adjustment_advance(n, s.size, s.scaling)),
                }
            },
            InlineImage { dict, data } => {
                check_image(&dict)?;
                self.image(Arc::new(decoded(decode_inline_image(&dict, &data)?)?), s);
            }
            PaintXObject(name) => {
                let Some(obj) = page.xobjects.get(&name) else { return Ok(None); };
                let r = obj.obj_ref;
                if obj.subtype == "Image" {
                    if let std::collections::hash_map::Entry::Vacant(slot) = cx.images.entry(r) {
                        let dict = doc.resolve_dict(&PdfObj::Ref(r))?;
                        check_image(&dict)?;
                        let mut image = decoded(extract_image(doc, r)?)?;
                        if let Some(mask) = dict.get_ref("SMask") {
                            check_image(&doc.resolve_dict(&PdfObj::Ref(mask))?)?;
                            let mask = decoded(extract_image(doc, mask)?)?;
                            for (i, dst) in image.rgba.chunks_exact_mut(4).enumerate() {
                                let x = (i % image.width) * mask.width / image.width;
                                let y = (i / image.width) * mask.height / image.height;
                                dst[3] = mask.rgba[4 * (y * mask.width + x)];
                            }
                        }
                        slot.insert(Arc::new(image));
                    }
                    self.image(Arc::clone(&cx.images[&r]), s);
                } else if obj.subtype == "Form" {
                    if forms.contains(&r) || forms.len() >= 32 {
                        return Err(PrintError::Invalid("Recursive PDF form".into()));
                    }
                    let form = doc.resolve_dict(&PdfObj::Ref(r))?;
                    let mut nested = s.clone();
                    if let Some(m) = form.get("Matrix").and_then(PdfObj::as_number_array).and_then(|v| v.try_into().ok()) {
                        nested.ctm = concat(s.ctm, m);
                    }
                    let mut dict = PdfDict::new();
                    if let Some(bbox) = form.get("BBox") {
                        dict.map.insert("MediaBox".into(), bbox.clone());
                    }
                    let resources = match form.get("Resources") {
                        Some(r) => doc.resolve_dict(r)?,
                        None => res.clone(),
                    };
                    dict.map.insert("Resources".into(), PdfObj::Dict(resources.clone()));
                    dict.map.insert("Contents".into(), PdfObj::Ref(r));
                    let child = PdfPage::from_obj(doc, &PdfObj::Dict(dict))?;
                    let [x0, y0, x1, y1] = child.media_box;
                    nested.clip = nested.clip.intersect(Bounds::around(
                        [(x0, y0), (x0, y1), (x1, y0), (x1, y1)].into_iter().map(|(x, y)| position(nested.ctm, x, y))
                    ));
                    return Ok(Some((r, child, resources, nested)));
                }
            }
            _ => {}
        }
        Ok(None)
    }

    // Keep the recursive shell's stack frame small by dispatching content ops in a non-recursive helper.
    fn compile(&mut self, doc: &mut PdfDocument, page: &PdfPage, res: &PdfDict, state: State, forms: &mut Vec<ObjRef>) -> Result<()> {
        let mut files = HashMap::new();
        if let Some(fonts) = res.get("Font") {
            for (name, obj) in doc.resolve_dict(fonts)?.map {
                if let Some(file) = embedded(doc, &obj) { files.insert(name, file); }
            }
        }
        let fonts = Fonts {
            fallback: Face::parse(SANS, 0).map_err(|_| PrintError::Invalid("Missing print font".into()))?,
            faces: files.iter().filter_map(|(name, f)| {
                Some((name.as_str(), (Face::parse(&f.bytes, 0).ok()?, f.cid_to_gid.as_deref())))
            }).collect(),
        };
        let mut cx = CompileState { state, stack: Vec::new(), images: HashMap::new(), path: Path::default(), clip: false };
        for op in parse_content_stream(&page.content_data)? {
            if let Some((r, child, resources, nested)) = self.compile_op(op, doc, page, res, &fonts, &mut cx, forms)? {
                forms.push(r);
                self.compile(doc, &child, &resources, nested, forms)?;
                forms.pop();
            }
        }
        Ok(())
    }

    pub fn paint(&self, first: u32, band: &mut [u8]) {
        let top = first as usize;
        let area = Bounds { top, bottom: top + band.len() / 3 / self.width, left: 0, right: self.width };
        let mut mask = Rasterizer::new(0, 0);
        for item in &self.items {
            let b = area.intersect(item.bounds);
            if b.left >= b.right || b.top >= b.bottom { continue; }
            let width = b.right - b.left;
            let mut blend = |x: usize, y: usize, rgb: Color, coverage: f32| {
                let alpha = coverage * item.alpha;
                let start = 3 * ((y - top) * self.width + x);
                for (d, v) in band[start..start + 3].iter_mut().zip(rgb) {
                    *d = (*d as f32 + alpha * (v as f32 - *d as f32)).round() as u8;
                }
            };
            match &item.content {
                Content::Fill(path, rgb) => {
                    mask.reset(width, b.bottom - b.top);
                    let local = |p: Point| point((p.x - b.left as f32).clamp(-1e8, 1e8), p.y - b.top as f32);
                    for c in &path.contours {
                        if let Some(&first) = c.first() {
                            let mut last = local(first);
                            for &next in c.iter().skip(1).chain(c.first()) {
                                mask.draw_line(last, local(next));
                                last = local(next);
                            }
                        }
                    }
                    mask.for_each_pixel(|i, alpha| {
                        if alpha > 0. { blend(b.left + i % width, b.top + i / width, *rgb, alpha); }
                    });
                }
                Content::Image(img, inverse) => {
                    for y in b.top..b.bottom {
                        for x in b.left..b.right {
                            let p = position(*inverse, x as f64 + 0.5, y as f64 + 0.5);
                            if !(0.0..1.0).contains(&p.x) || !(0.0..1.0).contains(&p.y) { continue; }
                            let u = ((p.x * img.width as f32) as usize).min(img.width - 1);
                            let v = (((1. - p.y) * img.height as f32) as usize).min(img.height - 1);
                            let data = &img.rgba[(v * img.width + u) * 4..];
                            blend(x, y, [data[0], data[1], data[2]], data[3] as f32 / 255.);
                        }
                    }
                }
            }
        }
    }
}

fn check_image(dict: &PdfDict) -> Result<()> {
    let w = dict.get_int("Width").unwrap_or(0) as usize;
    let h = dict.get_int("Height").unwrap_or(0) as usize;
    makepad_image_decode::Limits::DEFAULT.checked_pixel_count(w, h)
        .map_err(|_| PrintError::Invalid("Invalid PDF image dimensions".into()))?;
    Ok(())
}

fn decoded(mut image: PdfImage) -> Result<PdfImage> {
    if let Some(jpeg) = image.raw_data.take() {
        (image.width, image.height, image.rgba) = makepad_image_decode::decode_rgba(&jpeg)
            .map_err(|e| PrintError::Invalid(format!("PDF image decode failed: {e:?}")))?;
    }
    let len = image.width.checked_mul(image.height).and_then(|n| n.checked_mul(4));
    if image.width == 0 || image.height == 0 || len != Some(image.rgba.len()) {
        return Err(PrintError::Invalid("Invalid PDF image size".into()));
    }
    Ok(image)
}
