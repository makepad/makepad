//! The inline PDF preview: a PDF attachment read in the mailbox window, in
//! the reader's place. The file is read and parsed page by page on the task
//! pool and handed over in batches, so a long document never holds up the
//! UI thread; a generation number drops what a replaced document still
//! sends. The `PdfView` widget is `MailboxView`'s: this is the loader and
//! the zoom.
//!
//! The file is an attachment from outside: it is bounded before it is
//! read, has to start as a PDF, is refused when encrypted, and a parser
//! that panics on it fails the load instead of a task-pool thread.
use crate::pdf_reader::MAX_PDF_BYTES;
use makepad_pdf_parse::{content::parse_content_stream, document::PdfDocument, PdfPage};
use makepad_widgets::makepad_platform::thread::{Class, TaskHandle};
use makepad_widgets::{CachedPage, Cx, SignalToUI};
use std::{
    panic::{catch_unwind, AssertUnwindSafe},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
        Arc,
    },
};

/// The first page goes over alone, to show at once; the batches then grow.
const FIRST_BATCH: usize = 1;
const MAX_BATCH: usize = 16;
/// The zoom buttons' step, and how far they go.
const ZOOM_STEP: f64 = 1.25;
pub const ZOOM_RANGE: (f64, f64) = (0.25, 4.0);
/// The paper keeps this much of the pane's width free at Fit: its gutter and the scroll bar.
const FIT_GUTTER: f64 = 28.0;

pub enum PdfLoadEvent {
    /// The file is a PDF of this many pages; none is parsed yet.
    Opened { page_count: usize },
    /// The next pages, in document order.
    Pages(Vec<CachedPage>),
    Done,
    Failed(String),
}

struct PdfLoadMsg {
    generation: u64,
    event: PdfLoadEvent,
}

/// Read and parse `path`, handing every step to `send`. Ends early when
/// `cancel` is raised or `send` says nobody listens.
pub fn load_pdf(path: &Path, cancel: &AtomicBool, send: &mut dyn FnMut(PdfLoadEvent) -> bool) {
    let name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    // Asked before the file is read: one past the bound is never taken into memory.
    if std::fs::metadata(path).is_ok_and(|file| file.len() > MAX_PDF_BYTES as u64) {
        send(PdfLoadEvent::Failed(too_large(&name)));
        return;
    }
    match std::fs::read(path) {
        Ok(bytes) => load_pdf_bytes(&bytes, &name, cancel, send),
        Err(error) => {
            send(PdfLoadEvent::Failed(format!("{name} could not be read. {error}")));
        }
    }
}

fn too_large(name: &str) -> String {
    format!("{name} is larger than {} MiB and is not shown here. Use Open Externally.", MAX_PDF_BYTES / (1024 * 1024))
}

/// The same for a file already in memory.
pub fn load_pdf_bytes(bytes: &[u8], name: &str, cancel: &AtomicBool, send: &mut dyn FnMut(PdfLoadEvent) -> bool) {
    if bytes.len() > MAX_PDF_BYTES {
        send(PdfLoadEvent::Failed(too_large(name)));
        return;
    }
    // Real files may begin with a byte order mark or blank lines.
    let Some(start) = bytes[..bytes.len().min(1024)].windows(5).position(|window| window == b"%PDF-") else {
        send(PdfLoadEvent::Failed(format!("{name} is not a PDF this viewer can read (it has no %PDF- header).")));
        return;
    };
    let bytes = &bytes[start..];
    let damaged = || format!("{name} is damaged and cannot be shown here. Use Open Externally.");
    // The parser is written for files that may be damaged, but one that
    // panics on a hostile file must not take the task pool's thread with it.
    let mut doc = match catch_unwind(|| PdfDocument::parse(bytes)) {
        Ok(Ok(doc)) => doc,
        Ok(Err(error)) => {
            send(PdfLoadEvent::Failed(format!("{name} is not a PDF this viewer can read ({error:?}).")));
            return;
        }
        Err(_) => {
            send(PdfLoadEvent::Failed(damaged()));
            return;
        }
    };
    // Its pages are ciphertext: nothing of them is drawn.
    if doc.trailer().get("Encrypt").is_some() {
        send(PdfLoadEvent::Failed(format!("{name} is password-protected (encrypted) and cannot be shown here. Use Open Externally.")));
        return;
    }
    let page_count = doc.page_count();
    if cancel.load(Ordering::Relaxed) || !send(PdfLoadEvent::Opened { page_count }) {
        return;
    }
    let (mut batch, mut target) = (Vec::new(), FIRST_BATCH);
    for index in 0..page_count {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        // A broken page is a blank sheet, never the end of the document. A page
        // the parser panics on ends the load: the document's state is not known after it.
        let parsed = catch_unwind(AssertUnwindSafe(|| {
            doc.page(index).map(|page| {
                let ops = parse_content_stream(&page.content_data).unwrap_or_default();
                CachedPage::new(page, ops)
            })
        }));
        batch.push(match parsed {
            Ok(Ok(page)) => page,
            Ok(Err(_)) => CachedPage::new(PdfPage::default(), Vec::new()),
            Err(_) => {
                send(PdfLoadEvent::Failed(damaged()));
                return;
            }
        });
        if batch.len() >= target {
            if !send(PdfLoadEvent::Pages(std::mem::take(&mut batch))) {
                return;
            }
            target = (target * 2).min(MAX_BATCH);
        }
    }
    if !batch.is_empty() && !send(PdfLoadEvent::Pages(batch)) {
        return;
    }
    send(PdfLoadEvent::Done);
}

/// The document the preview shows, and the load that fills it.
pub struct PdfPreview {
    generation: u64,
    cancel: Arc<AtomicBool>,
    task: Option<TaskHandle<()>>,
    tx: Sender<PdfLoadMsg>,
    rx: Receiver<PdfLoadMsg>,
    pub path: Option<PathBuf>,
    pub name: String,
    pub page_count: usize,
    pub loaded_pages: usize,
    pub done: bool,
    pub error: Option<String>,
    /// The zoom follows the pane's width until a zoom button says otherwise.
    pub fit: bool,
    pub zoom: f64,
    /// The first page's width in PDF points, once it is parsed.
    pub page_width: f64,
}

impl Default for PdfPreview {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            generation: 0,
            cancel: Arc::default(),
            task: None,
            tx,
            rx,
            path: None,
            name: String::new(),
            page_count: 0,
            loaded_pages: 0,
            done: false,
            error: None,
            fit: true,
            zoom: 1.0,
            page_width: 612.0,
        }
    }
}

impl PdfPreview {
    /// Forget the document, and stop the load of it that still runs.
    pub fn close(&mut self) {
        self.generation += 1;
        self.cancel.store(true, Ordering::Relaxed);
        if let Some(task) = self.task.take() {
            task.cancel();
        }
        (self.path, self.page_count, self.loaded_pages, self.done, self.error) = (None, 0, 0, false, None);
        self.name.clear();
    }

    /// Show `path` from its first page: the document before it is dropped,
    /// and its pages arrive through `poll`.
    pub fn open(&mut self, cx: &mut Cx, path: PathBuf, name: &str) {
        self.close();
        self.cancel = Arc::default();
        self.name = name.to_owned();
        self.path = Some(path.clone());
        self.fit = true;
        let (generation, cancel, tx) = (self.generation, self.cancel.clone(), self.tx.clone());
        let task = cx.task_pool().submit_named(Class::Background, "mail-pdf-preview", move || {
            load_pdf(&path, &cancel, &mut |event| {
                let sent = tx.send(PdfLoadMsg { generation, event }).is_ok();
                SignalToUI::set_ui_signal();
                sent
            });
        });
        match task {
            Ok(task) => self.task = Some(task),
            Err(error) => self.error = Some(format!("The PDF could not be opened. {error}")),
        }
    }

    /// What the load of the current document sent since the last call.
    /// Pages of a document that was replaced are dropped here.
    pub fn poll(&mut self) -> Vec<PdfLoadEvent> {
        let mut events = Vec::new();
        for message in self.rx.try_iter() {
            if message.generation != self.generation {
                continue;
            }
            match &message.event {
                PdfLoadEvent::Opened { page_count } => self.page_count = *page_count,
                PdfLoadEvent::Pages(pages) => {
                    if self.loaded_pages == 0 {
                        if let Some(first) = pages.first() {
                            self.page_width = first.size().x;
                        }
                    }
                    self.loaded_pages += pages.len();
                }
                PdfLoadEvent::Done => {
                    self.done = true;
                    self.task = None;
                }
                PdfLoadEvent::Failed(message) => {
                    self.error = Some(message.clone());
                    self.task = None;
                }
            }
            events.push(message.event);
        }
        events
    }

    /// The zoom at which the first page is as wide as a pane of `pane_width`.
    pub fn fit_zoom(&self, pane_width: f64) -> f64 {
        ((pane_width - FIT_GUTTER) / self.page_width.max(1.0)).clamp(ZOOM_RANGE.0, ZOOM_RANGE.1)
    }

    /// The zoom to draw at in a pane of `pane_width`.
    pub fn zoom_for(&self, pane_width: f64) -> f64 {
        if self.fit {
            self.fit_zoom(pane_width)
        } else {
            self.zoom
        }
    }

    /// One step in (`steps > 0`) or out from what a pane of `pane_width` shows now.
    pub fn step_zoom(&mut self, steps: i32, pane_width: f64) {
        let from = self.zoom_for(pane_width);
        self.zoom = (from * ZOOM_STEP.powi(steps)).clamp(ZOOM_RANGE.0, ZOOM_RANGE.1);
        self.fit = false;
    }

    pub fn set_actual_size(&mut self) {
        (self.zoom, self.fit) = (1.0, false);
    }

    /// `Page 2 of 14`, with how far the load is while it runs.
    pub fn page_label(&self, first_visible: usize) -> String {
        if self.page_count == 0 {
            return String::new();
        }
        let page = (first_visible + 1).min(self.page_count);
        if self.done || self.loaded_pages >= self.page_count {
            format!("Page {page} of {}", self.page_count)
        } else {
            format!("Page {page} of {} · loading {}", self.page_count, self.loaded_pages)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_arrive_in_growing_batches_and_a_replaced_document_is_dropped() {
        let bytes = makepad_pdf_parse::generate_test_pdf(5);
        let collect = |cancel_after: Option<usize>| {
            let (cancel, mut seen) = (AtomicBool::new(false), Vec::new());
            load_pdf_bytes(&bytes, "five.pdf", &cancel, &mut |event| {
                seen.push(match event {
                    PdfLoadEvent::Opened { page_count } => format!("opened {page_count}"),
                    PdfLoadEvent::Pages(pages) => format!("pages {}", pages.len()),
                    PdfLoadEvent::Done => "done".to_owned(),
                    PdfLoadEvent::Failed(message) => format!("failed {message}"),
                });
                if cancel_after == Some(seen.len()) {
                    cancel.store(true, Ordering::Relaxed);
                }
                true
            });
            seen
        };
        assert_eq!(collect(None), ["opened 5", "pages 1", "pages 2", "pages 2", "done"], "the first page goes over alone");
        assert_eq!(collect(Some(2)), ["opened 5", "pages 1"], "a cancelled load stops between pages");
        let mut failed = Vec::new();
        load_pdf_bytes(b"not a pdf", "note.pdf", &AtomicBool::new(false), &mut |event| {
            failed.push(matches!(&event, PdfLoadEvent::Failed(message) if message.starts_with("note.pdf is not a PDF")));
            true
        });
        assert_eq!(failed, [true], "a file that is no PDF says so and sends nothing else");

        // A file from outside: junk before the header is skipped, an encrypted or oversized file is refused before any page is parsed.
        let failure = |load: &dyn Fn(&mut dyn FnMut(PdfLoadEvent) -> bool)| {
            let mut events = Vec::new();
            load(&mut |event| {
                events.push(match event {
                    PdfLoadEvent::Failed(message) => message,
                    _ => "not a failure".to_owned(),
                });
                true
            });
            events
        };
        let never = AtomicBool::new(false);
        let mut with_mark = b"\xEF\xBB\xBF\r\n".to_vec();
        with_mark.extend_from_slice(&bytes);
        assert_eq!(failure(&|send| load_pdf_bytes(&with_mark, "mark.pdf", &never, send)).len(), 5, "a byte order mark before %PDF- is no reason to refuse");
        let encrypted = crate::pdf_reader::testpdf::one_page("BT /F1 11 Tf 1 0 0 1 72 740 Tm (secret) Tj ET", "", &["<< /Filter /Standard /V 1 /R 2 /Length 40 /P -44 >>".to_owned()], "/Encrypt 6 0 R");
        assert_eq!(failure(&|send| load_pdf_bytes(&encrypted, "locked.pdf", &never, send)), ["locked.pdf is password-protected (encrypted) and cannot be shown here. Use Open Externally."]);
        let dir = crate::gmail::testutil::TempDir::new("pdf-preview");
        let huge = dir.path().join("huge.pdf");
        std::fs::File::create(&huge).unwrap().set_len(MAX_PDF_BYTES as u64 + 1).unwrap();
        assert_eq!(failure(&|send| load_pdf(&huge, &never, send)), ["huge.pdf is larger than 25 MiB and is not shown here. Use Open Externally."], "the size is asked before the file is read");
        assert!(failure(&|send| load_pdf(&dir.path().join("gone.pdf"), &never, send))[0].starts_with("gone.pdf could not be read."));

        // The preview takes the current document's pages and drops a replaced one's.
        let mut preview = PdfPreview::default();
        let stale = preview.generation;
        preview.generation += 1;
        let page = || CachedPage::new(PdfPage::default(), Vec::new());
        for (generation, event) in [
            (stale, PdfLoadEvent::Opened { page_count: 99 }),
            (preview.generation, PdfLoadEvent::Opened { page_count: 3 }),
            (stale, PdfLoadEvent::Pages(vec![page()])),
            (preview.generation, PdfLoadEvent::Pages(vec![page(), page()])),
        ] {
            preview.tx.send(PdfLoadMsg { generation, event }).unwrap();
        }
        assert_eq!(preview.poll().len(), 2, "only the current document's events come through");
        assert_eq!((preview.page_count, preview.loaded_pages, preview.done), (3, 2, false));
        assert_eq!(preview.page_label(0), "Page 1 of 3 · loading 2");
        preview.tx.send(PdfLoadMsg { generation: preview.generation, event: PdfLoadEvent::Done }).unwrap();
        preview.poll();
        assert_eq!(preview.page_label(7), "Page 3 of 3", "the label never names a page past the last");

        // Fit follows the pane; a zoom button takes over from it.
        preview.page_width = 612.0;
        assert!(preview.fit && (preview.zoom_for(440.0) - 412.0 / 612.0).abs() < 1e-9);
        preview.step_zoom(1, 440.0);
        assert!(!preview.fit && (preview.zoom - 412.0 / 612.0 * 1.25).abs() < 1e-9, "a step starts from what is shown");
        preview.step_zoom(40, 440.0);
        assert_eq!(preview.zoom, ZOOM_RANGE.1, "the zoom stops at its bound");
        preview.set_actual_size();
        assert_eq!(preview.zoom_for(440.0), 1.0);
        preview.close();
        assert_eq!((preview.page_count, preview.path.is_none()), (0, true));
    }
}
