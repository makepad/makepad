//! The preview pane's pages, and the sheet's one worker thread.
//!
//! A page is rendered by the print library's own rasterizer, the one that
//! feeds raster-only printers, so paper, orientation, scale and monochrome look
//! as they print. Cost per page shown: O(document bytes) to parse plus
//! O(pixels) to paint, off the UI thread; queued previews collapse to the last.

use crate::{save_pdf, PrintSource, SourceKind};
use makepad_pdf_parse::PdfDocument;
use makepad_print::{
    write_document, Orientation, PageRange, PaperSize, PrintDocument, PrintTicket, PrinterCapabilities, ScaleMode,
};
use makepad_widgets::makepad_platform::thread::ToUISender;
use std::path::PathBuf;
use std::sync::mpsc::Receiver;

const PREVIEW_DPI: u32 = 96;

/// A rendered page, `0xAARRGGBB` per pixel.
pub struct PagePixels {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<u32>,
}

pub enum Job {
    /// The sheet opened; `open` marks everything that belongs to this opening.
    Open(Box<dyn PrintSource>),
    Close,
    /// Render the `index`th of the ticket's pages.
    Preview { open: u64, generation: u64, ticket: PrintTicket, index: u32, own_paper: bool },
    Document { open: u64, ticket: PrintTicket },
    Save { open: u64, ticket: PrintTicket, path: PathBuf, own_paper: bool },
}

pub struct Preview {
    /// The pages the ticket selects, and which of them this is.
    pub selected: u32,
    pub index: u32,
    pub total: u32,
    pub page: PagePixels,
}

pub enum Done {
    Preview { open: u64, generation: u64, result: Result<Preview, String> },
    Document { open: u64, ticket: PrintTicket, result: Result<PrintDocument, String> },
    Saved { open: u64, result: Result<PathBuf, String> },
}

struct Prepared {
    key: (PaperSize, Orientation),
    /// What is printed.
    document: PrintDocument,
    /// The same, held in memory for page rendering.
    preview: PrintDocument,
    pages: u32,
}

#[derive(Default)]
pub struct Engine {
    source: Option<Box<dyn PrintSource>>,
    prepared: Option<Prepared>,
}

impl Engine {
    pub fn open(&mut self, source: Option<Box<dyn PrintSource>>) {
        self.source = source;
        self.prepared = None;
    }

    fn prepare(&mut self, ticket: &PrintTicket) -> Result<&Prepared, String> {
        let source = self.source.as_mut().ok_or("Nothing to print")?;
        let relaid = matches!(source.kind(), SourceKind::Reflow | SourceKind::Text);
        let key = if relaid { (ticket.paper, ticket.orientation) } else { Default::default() };
        if self.prepared.as_ref().is_none_or(|p| p.key != key) {
            let document = source.document(ticket)?;
            let preview = match &document {
                PrintDocument::PdfFile(path) => PrintDocument::PdfBytes(
                    std::fs::read(path).map_err(|e| format!("Could not read the file: {e}"))?.into()),
                PrintDocument::PlainText(_) => {
                    let whole = PrintTicket { page_range: PageRange::All, ..ticket.clone() };
                    PrintDocument::PdfBytes(save_pdf::pdf_bytes(&document, &whole)?.into())
                }
                other => other.clone(),
            };
            let pages = match &preview {
                PrintDocument::PdfBytes(bytes) => {
                    PdfDocument::parse(bytes).map_err(|e| e.to_string())?.page_count() as u32
                }
                _ => 1,
            };
            self.prepared = Some(Prepared { key, document, preview, pages });
        }
        Ok(self.prepared.as_ref().unwrap())
    }

    pub fn preview(&mut self, ticket: &PrintTicket, index: u32, own_paper: bool) -> Result<Preview, String> {
        let prepared = self.prepare(ticket)?;
        let total = prepared.pages;
        let ranges = match &ticket.page_range {
            PageRange::All => vec![(1, total)],
            PageRange::Range(ranges) => ranges.iter().map(|&(a, b)| (a, b.min(total))).collect(),
        };
        let count = |&(a, b): &(u32, u32)| (b + 1).saturating_sub(a);
        let selected: u32 = ranges.iter().map(count).sum();
        if selected == 0 {
            return Err("No pages in that range".into());
        }
        let index = index.min(selected - 1);
        let mut left = index;
        let mut number = 1;
        for range in &ranges {
            if left < count(range) {
                number = range.0 + left;
                break;
            }
            left -= count(range);
        }
        let mut one = PrintTicket {
            page_range: if total > 1 { PageRange::Range(vec![(number, number)]) } else { PageRange::All },
            copies: 1,
            duplex: Default::default(),
            quality: Default::default(),
            ..ticket.clone()
        };
        if own_paper {
            fit_own_paper(&mut one, &prepared.preview, number - 1)?;
        }
        let page = render(&prepared.preview, &one)?;
        Ok(Preview { selected, index, total, page })
    }

    pub fn document(&mut self, ticket: &PrintTicket) -> Result<PrintDocument, String> {
        Ok(self.prepare(ticket)?.document.clone())
    }

    pub fn save(&mut self, ticket: &PrintTicket, path: PathBuf, own_paper: bool) -> Result<PathBuf, String> {
        let prepared = self.prepare(ticket)?;
        let mut ticket = PrintTicket { copies: 1, ..ticket.clone() };
        if own_paper {
            fit_own_paper(&mut ticket, &prepared.preview, 0)?;
            ticket.scale = ScaleMode::FitToPage;
        }
        let bytes = save_pdf::pdf_bytes(&prepared.document, &ticket)?;
        save_pdf::write_atomic(&path, &bytes).map_err(|e| format!("Could not save the PDF: {e}"))?;
        Ok(path)
    }
}

/// Put a fixed PDF on paper of its own page's size, as Save as PDF keeps it.
fn fit_own_paper(ticket: &mut PrintTicket, document: &PrintDocument, index: u32) -> Result<(), String> {
    let PrintDocument::PdfBytes(bytes) = document else { return Ok(()) };
    let mut pdf = PdfDocument::parse(bytes).map_err(|e| e.to_string())?;
    let page = pdf.page(index as usize).map_err(|e| e.to_string())?;
    let (mut w, mut h) = (page.width(), page.height());
    if page.rotate.rem_euclid(180) == 90 {
        std::mem::swap(&mut w, &mut h);
    }
    ticket.paper = PaperSize::CustomMm((w * 25.4 / 72.0) as f32, (h * 25.4 / 72.0) as f32);
    ticket.orientation = Orientation::Portrait;
    Ok(())
}

fn render(document: &PrintDocument, ticket: &PrintTicket) -> Result<PagePixels, String> {
    let caps = PrinterCapabilities {
        urf: vec![format!("RS{PREVIEW_DPI}"), "SRGB24".into()],
        color: true,
        ..PrinterCapabilities::default()
    };
    let mut raster = Vec::new();
    write_document(document, ticket, &caps, "image/urf", &mut raster).map_err(|e| e.to_string())?;
    decode_urf(&raster).ok_or_else(|| "Could not render the page".into())
}

/// The first page of an Apple Raster stream in three bytes per pixel.
fn decode_urf(data: &[u8]) -> Option<PagePixels> {
    if !data.starts_with(b"UNIRAST\0") {
        return None;
    }
    let header = data.get(12..44)?;
    let word = |at: usize| Some(u32::from_be_bytes(header.get(at..at + 4)?.try_into().ok()?) as usize);
    let (width, height) = (word(12)?, word(16)?);
    if header[0] != 24 || width == 0 {
        return None;
    }
    let argb = |p: &[u8]| 0xff00_0000 | (p[0] as u32) << 16 | (p[1] as u32) << 8 | p[2] as u32;
    let mut pixels = Vec::with_capacity(width.checked_mul(height)?);
    let mut at = 44;
    while pixels.len() < width * height {
        let repeats = *data.get(at)? as usize + 1;
        at += 1;
        let start = pixels.len();
        while pixels.len() - start < width {
            let code = *data.get(at)? as usize;
            at += 1;
            match code {
                0..=127 => {
                    let pixel = argb(data.get(at..at + 3)?);
                    at += 3;
                    pixels.resize(pixels.len() + code + 1, pixel);
                }
                128 => pixels.resize(start + width, 0xffff_ffff),
                _ => {
                    let literal = data.get(at..at + (257 - code) * 3)?;
                    at += literal.len();
                    pixels.extend(literal.chunks_exact(3).map(argb));
                }
            }
        }
        if pixels.len() - start != width {
            return None;
        }
        for _ in 1..repeats {
            pixels.extend_from_within(start..start + width);
        }
    }
    (pixels.len() == width * height).then_some(PagePixels { width, height, pixels })
}

/// The worker: ends when the sheet drops its sender.
pub fn run(jobs: Receiver<(u64, Job)>, done: ToUISender<Done>) {
    let mut engine = Engine::default();
    let mut current = 0;
    while let Ok(first) = jobs.recv() {
        let mut queue = vec![first];
        queue.extend(jobs.try_iter());
        let latest = queue.iter().rposition(|(_, job)| matches!(job, Job::Preview { .. }));
        for (at, (open, job)) in queue.into_iter().enumerate() {
            let reply = match job {
                Job::Open(source) => {
                    current = open;
                    engine.open(Some(source));
                    continue;
                }
                Job::Close => {
                    engine.open(None);
                    continue;
                }
                _ if open != current => continue,
                Job::Preview { open, generation, ticket, index, own_paper } => {
                    if Some(at) != latest {
                        continue;
                    }
                    Done::Preview { open, generation, result: engine.preview(&ticket, index, own_paper) }
                }
                Job::Document { open, ticket } => {
                    let result = engine.document(&ticket);
                    Done::Document { open, ticket, result }
                }
                Job::Save { open, ticket, path, own_paper } => {
                    Done::Saved { open, result: engine.save(&ticket, path, own_paper) }
                }
            };
            if done.send(reply).is_err() {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PrintRequest;
    use makepad_print::ColorMode;

    #[test]
    fn pages_follow_range_orientation_and_color() {
        let mut engine = Engine::default();
        engine.open(Some(PrintRequest::reflow("Test", |_| Ok(makepad_pdf_parse::generate_test_pdf(3))).source));
        let mut ticket = PrintTicket { page_range: PageRange::Range(vec![(2, 3)]), ..PrintTicket::default() };
        let first = engine.preview(&ticket, 0, false).unwrap();
        assert_eq!((first.total, first.selected, first.index), (3, 2, 0));
        assert_eq!((first.page.width, first.page.height), (794, 1123));
        let colored = |page: &PagePixels| page.pixels.iter().any(|p| (p >> 16 & 255) != (p & 255));
        assert!(colored(&first.page));
        assert_eq!(engine.preview(&ticket, 9, false).unwrap().index, 1);

        ticket.orientation = Orientation::Landscape;
        ticket.color_mode = ColorMode::Monochrome;
        let turned = engine.preview(&ticket, 0, false).unwrap();
        assert_eq!((turned.page.width, turned.page.height), (1123, 794));
        assert!(!colored(&turned.page));

        ticket.page_range = PageRange::Range(vec![(9, 9)]);
        assert!(engine.preview(&ticket, 0, false).is_err());
    }
}
