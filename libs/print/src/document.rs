use crate::{raster::{self, pdf, Layout, PWG, URF}, PageRange, PaperSize, PrintError, PrintQuality, PrintTicket, PrinterCapabilities, Result, ScaleMode};
use makepad_pdf_parse::PdfDocument;
use makepad_pdf_write::{DocInfo, FontId, FontMetrics, Glyph, Page, PageImage, PdfWriter, Rect, Replacement, RgbImageEncoder, RunTag, TextMode, TextRun};
use std::{borrow::Cow, fs::File, io::{Read, Write}, path::PathBuf, sync::Arc};
use ttf_parser::Face;

const PDF: &str = "application/pdf";
pub(crate) const SANS: &[u8] = include_bytes!("../../../widgets/resources/IBMPlexSans-Text.ttf");

#[derive(Clone)]
pub enum PrintDocument {
    PdfBytes(Arc<[u8]>),
    PdfFile(PathBuf),
    ImageBytes { bytes: Arc<[u8]>, mime: String },
    ImageFile(PathBuf),
    ImageRgba { width: u32, height: u32, rgba: Arc<[u8]> },
    PlainText(Arc<str>),
    RasterPages(Arc<dyn RasterPageSource + Send + Sync>),
}

/// A replayable source. Page and row indices are zero-based. Render packed
/// RGB8, top to bottom within a band. Duplex can request bands in reverse.
pub trait RasterPageSource {
    fn page_count(&self) -> u32;
    fn render_rgb(&self, page: u32, width: u32, height: u32, first_row: u32, band: &mut [u8]) -> Result<()>;
}

impl From<makepad_pdf_parse::PdfError> for PrintError {
    fn from(error: makepad_pdf_parse::PdfError) -> Self {
        Self::Invalid(error.to_string())
    }
}

fn direct_type(doc: &PrintDocument) -> Result<Option<&'static str>> {
    let mut head = [0; 12];
    let bytes = match doc {
        PrintDocument::ImageBytes { bytes, .. } => bytes.as_ref(),
        PrintDocument::ImageFile(path) => {
            let n = File::open(path)?.read(&mut head)?;
            &head[..n]
        }
        _ => return Ok(None),
    };
    Ok(match makepad_image_decode::detect_image_format(bytes) {
        Some("jpg") => Some("image/jpeg"),
        Some("png") => Some("image/png"),
        _ => None,
    })
}

pub fn negotiate_format(doc: &PrintDocument, caps: &PrinterCapabilities) -> Result<&'static str> {
    negotiate_format_for_ticket(doc, &PrintTicket::default(), caps)
}

pub fn negotiate_format_for_ticket(
    doc: &PrintDocument, ticket: &PrintTicket, caps: &PrinterCapabilities,
) -> Result<&'static str> {
    let supports = |mime: &str| caps.formats.iter().any(|s| s.eq_ignore_ascii_case(mime));
    if supports(PDF) { return Ok(PDF); }
    // IPP print-scaling offers no percentage keyword.
    let scale_locally = matches!(ticket.scale, ScaleMode::Percent(n) if n != 100);
    if !scale_locally {
        if let Some(mime) = direct_type(doc)?.filter(|s| supports(s)) { return Ok(mime); }
    }
    if supports(PWG) && (caps.pwg_types.is_empty() || caps.pwg_types.iter().any(|s| matches!(s.as_str(), "sgray_8" | "srgb_8"))) {
        return Ok(PWG);
    }
    if supports(URF) { return Ok(URF); }
    if scale_locally && direct_type(doc)?.is_some() {
        return Err(PrintError::Invalid("This printer cannot apply percentage scaling to images".into()));
    }
    Err(PrintError::Invalid("No supported printer format for this document".into()))
}

fn stream(mut file: File, out: &mut dyn Write) -> Result<()> {
    let mut buf = vec![0; 65536];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 { return Ok(()); }
        out.write_all(&buf[..n])?;
    }
}

fn selected(count: u32, range: &PageRange) -> Result<impl Iterator<Item = u32> + Clone> {
    let ranges = match range {
        PageRange::All => vec![(1, count)],
        PageRange::Range(ranges) => ranges.clone(),
    };
    if count == 0 || ranges.last().is_none_or(|r| r.1 > count) {
        return Err(PrintError::Invalid("Page range outside document".into()));
    }
    Ok(ranges.into_iter().flat_map(|(start, end)| start - 1..end))
}

/// Writes a complete document, with a fresh file cursor and renderer on every
/// invocation so a protocol-version retry replays exactly the same request.
pub fn write_document(
    doc: &PrintDocument, ticket: &PrintTicket, caps: &PrinterCapabilities,
    format: &str, out: &mut dyn Write,
) -> Result<()> {
    ticket.validate()?;
    let range = if format == PDF && caps.page_ranges_supported { &PageRange::All } else { &ticket.page_range };
    let scale_locally = matches!(ticket.scale, ScaleMode::Percent(n) if n != 100);
    if format == PDF && *range == PageRange::All && !scale_locally {
        match doc {
            PrintDocument::PdfBytes(data) => return Ok(out.write_all(data)?),
            PrintDocument::PdfFile(path) => return stream(File::open(path)?, out),
            PrintDocument::PlainText(text) => return Ok(out.write_all(&text_pdf(ticket, text, false)?)?),
            _ => {}
        }
    }
    if !scale_locally && matches!(format, "image/jpeg" | "image/png") && direct_type(doc)? == Some(format) {
        let _ = selected(1, range)?;
        match doc {
            PrintDocument::ImageBytes { bytes, .. } => return Ok(out.write_all(bytes)?),
            PrintDocument::ImageFile(path) => return stream(File::open(path)?, out),
            _ => {}
        }
    }
    if !matches!(format, PDF | PWG | URF) {
        return Err(PrintError::Invalid(format!("Cannot produce {format}")));
    }
    let pdf_data: Option<Cow<'_, [u8]>> = match doc {
        PrintDocument::PdfBytes(data) => Some(Cow::Borrowed(data)),
        PrintDocument::PdfFile(path) => Some(Cow::Owned(std::fs::read(path)?)),
        PrintDocument::PlainText(text) => Some(Cow::Owned(text_pdf(ticket, text, false)?)),
        _ => None,
    };
    let mut parsed = pdf_data.as_deref().map(PdfDocument::parse).transpose()?;
    let count = match (doc, &parsed) {
        (PrintDocument::RasterPages(src), _) => src.page_count(),
        (_, Some(pdf)) => u32::try_from(pdf.page_count()).map_err(|_| PrintError::Invalid("Page count overflow".into()))?,
        _ => 1,
    };
    let indices = selected(count, range)?;
    let image = match doc {
        PrintDocument::ImageBytes { bytes, .. } => Some(Image::decode(bytes)?),
        PrintDocument::ImageFile(path) => Some(Image::decode(&std::fs::read(path)?)?),
        PrintDocument::ImageRgba { width, height, rgba } => Some(Image::new(*width as usize, *height as usize, Cow::Borrowed(rgba))?),
        _ => None,
    };
    if format == PDF {
        let mut writer = writer("Print");
        let (w, h) = ticket.points();
        for index in indices {
            let mut page = blank(ticket);
            if let Some(image) = &image {
                let mut encoder = RgbImageEncoder::new(image.width as u32, image.height as u32);
                let mut rgb = vec![0; 3 * image.width];
                for row in image.data.chunks_exact(image.width * 4) {
                    for (dst, src) in rgb.chunks_exact_mut(3).zip(row.chunks_exact(4)) {
                        dst.copy_from_slice(&opaque(src));
                    }
                    encoder.write(&rgb);
                }
                page.images.push(PageImage { image: encoder.finish(), rect: image.frame(ticket) });
            } else {
                let dpi = if ticket.quality == PrintQuality::High { 600 } else { 300 };
                let (width, height) = raster::dimensions(ticket, dpi)?;
                let mut encoder = RgbImageEncoder::new(width, height);
                let scene = parsed.as_mut().map(|pdf| pdf::Scene::build(pdf, index, ticket, width, height, dpi)).transpose()?;
                raster::bands(width, height, false, |y, band| {
                    if let Some(scene) = &scene {
                        scene.paint(y, band);
                    } else if let PrintDocument::RasterPages(src) = doc {
                        source_band(src.as_ref(), ticket.scale, index, width, height, y, band)?;
                    }
                    encoder.write(band);
                    Ok(())
                })?;
                page.images.push(PageImage { image: encoder.finish(), rect: Rect { x: 0., y: 0., w, h } });
            }
            writer.add_page(page);
        }
        out.write_all(&writer.finish())?;
    } else {
        let layout = Layout::new(ticket, caps, format, indices.clone().count() as u32)?;
        layout.start(out)?;
        let (width, height) = (layout.width, layout.height);
        for (page, index) in indices.enumerate() {
            let scene = parsed.as_mut().map(|pdf| pdf::Scene::build(pdf, index, ticket, width, height, layout.dpi)).transpose()?;
            layout.page(out, ticket, page, |y, band| {
                if let Some(scene) = &scene {
                    scene.paint(y, band);
                } else if let Some(image) = &image {
                    image.paint(ticket, width, height, y, band);
                } else if let PrintDocument::RasterPages(src) = doc {
                    source_band(src.as_ref(), ticket.scale, index, width, height, y, band)?;
                }
                Ok(())
            })?;
        }
    }
    Ok(())
}

fn source_band(
    src: &dyn RasterPageSource, scale: ScaleMode, page: u32,
    width: u32, height: u32, y: u32, band: &mut [u8],
) -> Result<()> {
    let percent = match scale {
        ScaleMode::Percent(n) if n != 100 => n,
        _ => return src.render_rgb(page, width, height, y, band),
    };
    let sample = |i: usize, n: u32| {
        let half = n as f64 * 0.5;
        let pos = half + (i as f64 + 0.5 - half) * 100. / percent as f64;
        (0.0..n as f64).contains(&pos).then_some(pos as usize)
    };
    let stride = 3 * width as usize;
    let mut row = vec![255; stride];
    let mut cached = None;
    for (dy, dst) in band.chunks_exact_mut(stride).enumerate() {
        let Some(sy) = sample(y as usize + dy, height) else { continue };
        if cached != Some(sy) {
            row.fill(255);
            src.render_rgb(page, width, height, sy as u32, &mut row)?;
            cached = Some(sy);
        }
        for (x, pixel) in dst.chunks_exact_mut(3).enumerate() {
            if let Some(sx) = sample(x, width) { pixel.copy_from_slice(&row[sx * 3..sx * 3 + 3]); }
        }
    }
    Ok(())
}

pub(crate) fn frame(size: (f32, f32), target: (f32, f32), scale: ScaleMode) -> Rect {
    let (w, h) = size;
    let (width, height) = target;
    let ratio = match scale {
        ScaleMode::FitToPage => (width / w).min(height / h),
        ScaleMode::FillPage | ScaleMode::Borderless => (width / w).max(height / h),
        ScaleMode::ActualSize => 1.,
        ScaleMode::Percent(n) => n as f32 / 100.,
    };
    let (w, h) = (w * ratio, h * ratio);
    Rect { x: (width - w) * 0.5, y: (height - h) * 0.5, w, h }
}

fn opaque(p: &[u8]) -> [u8; 3] {
    std::array::from_fn(|i| 255 - ((255 - p[i] as u16) * p[3] as u16 / 255) as u8)
}

struct Image<'a> {
    width: usize,
    height: usize,
    data: Cow<'a, [u8]>,
}

impl<'a> Image<'a> {
    fn new(width: usize, height: usize, data: Cow<'a, [u8]>) -> Result<Self> {
        if width == 0 || height == 0 || width.checked_mul(height).and_then(|n| n.checked_mul(4)) != Some(data.len()) {
            return Err(PrintError::Invalid("Invalid RGBA dimensions".into()));
        }
        Ok(Self { width, height, data })
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        let (w, h, rgba) = makepad_image_decode::decode_rgba(bytes)
            .map_err(|e| PrintError::Invalid(format!("Image decode failed: {e:?}")))?;
        Self::new(w, h, Cow::Owned(rgba))
    }

    fn frame(&self, ticket: &PrintTicket) -> Rect {
        // Uncalibrated image pixels use the CSS convention of 96 dpi.
        frame((self.width as f32 * 0.75, self.height as f32 * 0.75), ticket.points(), ticket.scale)
    }

    fn paint(&self, ticket: &PrintTicket, width: u32, height: u32, y: u32, band: &mut [u8]) {
        let bounds = self.frame(ticket);
        let (w, h) = ticket.points();
        for (i, row) in band.chunks_exact_mut(width as usize * 3).enumerate() {
            let v = (((y + i as u32) as f32 + 0.5) * h / height as f32 - bounds.y) / bounds.h;
            if !(0.0..1.0).contains(&v) { continue; }
            let sy = ((v * self.height as f32) as usize).min(self.height - 1);
            for (x, p) in row.chunks_exact_mut(3).enumerate() {
                let u = ((x as f32 + 0.5) * w / width as f32 - bounds.x) / bounds.w;
                if !(0.0..1.0).contains(&u) { continue; }
                let sx = ((u * self.width as f32) as usize).min(self.width - 1);
                p.copy_from_slice(&opaque(&self.data[4 * (sy * self.width + sx)..]));
            }
        }
    }
}

fn writer(title: &str) -> PdfWriter {
    PdfWriter::new(DocInfo { title: title.into(), producer: "Makepad".into() })
}

fn blank(ticket: &PrintTicket) -> Page {
    let (width, height) = ticket.points();
    Page { width, height, images: vec![], text: vec![], links: vec![] }
}

fn line(font: FontId, size: f32, origin: [f32; 2], color: [f32; 4]) -> TextRun {
    TextRun { font, size, origin, color, clip: None, mode: TextMode::Fill, glyphs: vec![], stretch: 1.,
        tag: RunTag::None, replacement: Replacement::None }
}

fn text_pdf(ticket: &PrintTicket, text: &str, test: bool) -> Result<Vec<u8>> {
    let mut pdf = writer(if test { "Printer test" } else { "Text" });
    let face = Face::parse(SANS, 0).map_err(|_| PrintError::Invalid("Missing print font".into()))?;
    let bbox = face.global_bounding_box();
    let font = pdf.add_font(FontMetrics {
        postscript_name: "IBMPlexSans-Text".into(), units_per_em: face.units_per_em(),
        ascent: face.ascender(), descent: face.descender(), cap_height: face.capital_height().unwrap_or(face.ascender()),
        bbox: [bbox.x_min, bbox.y_min, bbox.x_max, bbox.y_max],
    });
    let mut page = blank(ticket);
    let margin = 30f32.min(page.width * 0.08).min(page.height * 0.08);
    let mut y = margin;
    for (i, row) in text.split('\n').enumerate() {
        let (size, color) = match (test, i) {
            (true, 0) => (19., [0.09, 0.16, 0.3, 1.]),
            (true, 2) => (16., [0., 0.7, 0.9, 1.]),
            (true, 3) => (16., [0.9, 0., 0.6, 1.]),
            (true, 4) => (16., [1., 0.76, 0., 1.]),
            (true, 5) => (16., [0., 0., 0., 1.]),
            _ => (11., [0.1, 0.1, 0.1, 1.]),
        };
        let mut run = line(font, size, [margin, y + size], color);
        let mut x = 0.;
        for c in row.trim_end_matches('\r').replace('\t', "    ").chars() {
            let id = face.glyph_index(c).unwrap_or(ttf_parser::GlyphId(0));
            let advance = face.glyph_hor_advance(id).unwrap_or_default();
            let step = advance as f32 * size / face.units_per_em() as f32;
            if x > 0. && x + step > page.width - 2. * margin {
                page.text.push(run);
                y += size * 1.35;
                run = line(font, size, [margin, y + size], color);
                x = 0.;
            }
            if y + size > page.height - margin && !page.text.is_empty() && run.glyphs.is_empty() {
                pdf.add_page(page);
                page = blank(ticket);
                y = margin;
                run.origin[1] = y + size;
            }
            run.glyphs.push(Glyph { id: id.0, x, y: 0., advance, text: c.to_string() });
            x += step;
        }
        page.text.push(run);
        y += size * 1.35;
    }
    pdf.add_page(page);
    pdf.set_font_program(font, SANS.to_vec());
    Ok(pdf.finish())
}

pub fn test_page(paper: PaperSize) -> Result<Vec<u8>> {
    let ticket = PrintTicket { paper, ..PrintTicket::default() };
    ticket.validate()?;
    text_pdf(&ticket, "Makepad printer test\nColor and type check\nCyan    0123456789\nMagenta 0123456789\nYellow  0123456789\nBlack    0123456789\n\nAa Bb Cc Dd Ee Ff Gg Hh Ii Jj Kk Ll Mm\nNn Oo Pp Qq Rr Ss Tt Uu Vv Ww Xx Yy Zz", true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Orientation;
    use makepad_pdf_parse::{parse_content_stream, PdfOp};

    #[test]
    fn vector_test_page() {
        for paper in [PaperSize::A4, PaperSize::Letter, PaperSize::Photo4x6] {
            let bytes = test_page(paper).unwrap();
            let mut doc = PdfDocument::parse(&bytes).unwrap();
            assert_eq!(doc.page_count(), 1);
            let page = doc.page(0).unwrap();
            let (w, h) = paper.points();
            assert!((page.width() - w as f64).abs() < 0.01 && (page.height() - h as f64).abs() < 0.01);
            assert!(!page.fonts.is_empty());
            assert!(parse_content_stream(&page.content_data).unwrap().iter().any(|op| {
                matches!(op, PdfOp::ShowText(_) | PdfOp::ShowTextArray(_))
            }));
            if paper == PaperSize::Photo4x6 {
                let ticket = PrintTicket { paper, ..PrintTicket::default() };
                let scene = pdf::Scene::build(&mut doc, 0, &ticket, 144, 216, 36).unwrap();
                let mut pixels = vec![255; 144 * 216 * 3];
                scene.paint(0, &mut pixels);
                assert!(pixels.chunks_exact(3).any(|p| p[0] < 60 && p[1] > 120 && p[2] > 180));
                assert!(pixels.chunks_exact(3).any(|p| p[0] > 160 && p[1] < 60 && p[2] > 100));
            }
        }
    }

    #[test]
    fn image_pdf_and_raster_agree() {
        let doc = PrintDocument::ImageRgba {
            width: 3, height: 2,
            rgba: Arc::from([255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255,
                0, 0, 0, 0, 255, 255, 0, 255, 0, 0, 0, 255]),
        };
        let caps = PrinterCapabilities {
            formats: vec![URF.into(), PDF.into()], color: true, urf: vec!["RS1".into()],
            ..PrinterCapabilities::default()
        };
        let ticket = PrintTicket { paper: PaperSize::Photo4x6, orientation: Orientation::Landscape, ..PrintTicket::default() };
        assert_eq!(negotiate_format(&doc, &caps).unwrap(), PDF);
        let mut bytes = Vec::new();
        write_document(&doc, &ticket, &caps, PDF, &mut bytes).unwrap();
        let mut pdf = PdfDocument::parse(&bytes).unwrap();
        let page = pdf.page(0).unwrap();
        assert_eq!((page.width(), page.height()), (432., 288.));
        assert_eq!(page.xobjects.len(), 1);
        let mut direct = Vec::new();
        let mut rasterized = Vec::new();
        write_document(&doc, &ticket, &caps, URF, &mut direct).unwrap();
        write_document(&PrintDocument::PdfBytes(bytes.into()), &ticket, &caps, URF, &mut rasterized).unwrap();
        assert_eq!(rasterized, direct);
        assert_eq!(&direct[44..49], &[1, 1, 255, 0, 0]);
    }

    #[test]
    fn selected_pages_and_vector_paths() {
        let data = makepad_pdf_parse::generate_test_pdf(2);
        let doc = PrintDocument::PdfBytes(Arc::from(data));
        let ticket = PrintTicket {
            page_range: PageRange::Range(vec![(2, 2)]), paper: PaperSize::Letter, ..PrintTicket::default()
        };
        let caps = PrinterCapabilities { color: true, urf: vec!["RS12".into()], ..PrinterCapabilities::default() };
        let mut out = vec![];
        write_document(&doc, &ticket, &caps, URF, &mut out).unwrap();
        assert_eq!(&out[8..12], &1u32.to_be_bytes());
        assert!(out.windows(3).any(|pixel| pixel == [38, 77, 140]));
        let invalid = PrintTicket { page_range: PageRange::Range(vec![(3, 3)]), ..ticket };
        assert!(write_document(&doc, &invalid, &caps, URF, &mut vec![]).is_err());
    }

    #[test]
    fn text_pagination_and_native_page_ranges() {
        let text = PrintDocument::PlainText("first\nsecond\nthird\nfourth".into());
        let ticket = PrintTicket {
            paper: PaperSize::CustomMm(32., 13.), page_range: PageRange::Range(vec![(2, 2)]),
            ..PrintTicket::default()
        };
        let caps = PrinterCapabilities { page_ranges_supported: true, ..PrinterCapabilities::default() };
        let mut bytes = vec![];
        write_document(&text, &ticket, &caps, PDF, &mut bytes).unwrap();
        assert_eq!(PdfDocument::parse(&bytes).unwrap().page_count(), 2);
        let all = PrintDocument::PdfBytes(Arc::from(bytes.as_slice()));
        let mut direct = vec![];
        write_document(&all, &ticket, &caps, PDF, &mut direct).unwrap();
        assert_eq!(bytes, direct);
        let mut local = vec![];
        write_document(&all, &ticket, &PrinterCapabilities::default(), PDF, &mut local).unwrap();
        assert_eq!(PdfDocument::parse(&local).unwrap().page_count(), 1);
    }

    #[test]
    fn percentage_scaling_is_centered_locally() {
        let input = PrintDocument::ImageBytes { bytes: Arc::from([0xff, 0xd8]), mime: "image/jpeg".into() };
        let caps = PrinterCapabilities { formats: vec!["image/jpeg".into(), PWG.into()], ..PrinterCapabilities::default() };
        let mut ticket = PrintTicket { paper: PaperSize::CustomMm(5.08, 5.08), ..PrintTicket::default() };
        assert_eq!(negotiate_format(&input, &caps).unwrap(), "image/jpeg");
        let square = PrintDocument::ImageRgba { width: 1, height: 1, rgba: Arc::from([0, 0, 0, 255]) };
        let mut original = vec![];
        write_document(&square, &ticket, &caps, PDF, &mut original).unwrap();
        ticket.scale = ScaleMode::Percent(50);
        assert_eq!(negotiate_format_for_ticket(&input, &ticket, &caps).unwrap(), PWG);
        let mut scaled = vec![];
        write_document(&PrintDocument::PdfBytes(original.into()), &ticket, &caps, PDF, &mut scaled).unwrap();
        let mut pdf = PdfDocument::parse(&scaled).unwrap();
        let page = pdf.page(0).unwrap();
        let bitmap = makepad_pdf_parse::extract_image(&mut pdf, page.xobjects["Im0"].obj_ref).unwrap();
        assert_eq!((bitmap.width, bitmap.height), (60, 60));
        for (i, pixel) in bitmap.rgba.chunks_exact(4).enumerate() {
            let inside = (15..45).contains(&(i % 60)) && (15..45).contains(&(i / 60));
            assert_eq!(pixel[..3], [if inside { 0 } else { 255 }; 3]);
        }
    }
}
