#![forbid(unsafe_code)]

//! The Print sheet every app shares.
//!
//! An app registers it with [`register`] (or [`script_mod`]) after the
//! widgets, places `PrintSheet{}` anywhere in its tree, and opens it with a
//! [`PrintRequest`]. While it is open the app hands input to
//! [`PrintSheetRef::intercept`] first.

pub mod controls;
pub mod preview;
pub mod print_sheet;
pub mod save_pdf;

pub use makepad_print as print;
pub use print_sheet::{
    is_input, is_print_shortcut, register, script_mod, PrintSheet, PrintSheetAction, PrintSheetRef,
    PrintSheetWidgetExt, PrintSheetWidgetRefExt,
};

use makepad_print::{Orientation, PaperSize, PrintDocument, PrintTicket};
use std::{path::PathBuf, sync::Arc};

/// How a document meets the paper, which decides the options that apply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceKind {
    /// The app lays the document out again for each paper and orientation.
    Reflow,
    /// Fixed pages: an existing PDF.
    Pdf,
    /// One picture placed on the paper.
    Image,
    /// Plain text set on the paper.
    Text,
}

/// What is being printed. Every call runs on the sheet's worker thread.
pub trait PrintSource: Send {
    fn kind(&self) -> SourceKind;
    /// The document laid out for the ticket's paper and orientation.
    fn document(&mut self, ticket: &PrintTicket) -> Result<PrintDocument, String>;
}

struct Fixed(SourceKind, PrintDocument);

impl PrintSource for Fixed {
    fn kind(&self) -> SourceKind { self.0 }
    fn document(&mut self, _: &PrintTicket) -> Result<PrintDocument, String> { Ok(self.1.clone()) }
}

struct Reflow<F>(F);

impl<F: FnMut(&PrintTicket) -> Result<Vec<u8>, String> + Send> PrintSource for Reflow<F> {
    fn kind(&self) -> SourceKind { SourceKind::Reflow }
    fn document(&mut self, ticket: &PrintTicket) -> Result<PrintDocument, String> {
        (self.0)(ticket).map(|bytes| PrintDocument::PdfBytes(Arc::from(bytes)))
    }
}

struct TextFile(PathBuf);

impl PrintSource for TextFile {
    fn kind(&self) -> SourceKind { SourceKind::Text }
    fn document(&mut self, _: &PrintTicket) -> Result<PrintDocument, String> {
        let bytes = std::fs::read(&self.0).map_err(|e| format!("Could not read the file: {e}"))?;
        Ok(PrintDocument::PlainText(String::from_utf8_lossy(&bytes).into()))
    }
}

/// One document and the choices the sheet opens with.
pub struct PrintRequest {
    pub title: String,
    pub source: Box<dyn PrintSource>,
    /// The papers offered; the first is chosen when `paper` is not among them.
    pub papers: Vec<PaperSize>,
    pub paper: PaperSize,
    pub orientation: Orientation,
    /// The app writes the PDF itself: the sheet reports
    /// [`PrintSheetAction::SaveInHost`] and shows no file dialog.
    pub host_saves: bool,
    /// Where the Save as PDF dialog starts.
    pub save_dir: Option<PathBuf>,
}

impl PrintRequest {
    pub fn new(title: impl Into<String>, source: Box<dyn PrintSource>) -> Self {
        let photo = source.kind() == SourceKind::Image;
        let mut papers = vec![PaperSize::A4, PaperSize::Letter, PaperSize::Legal];
        if photo {
            papers.extend([PaperSize::Photo4x6, PaperSize::Photo5x7]);
        }
        Self {
            title: title.into(), source, papers, paper: PaperSize::A4,
            orientation: Orientation::Portrait, host_saves: false, save_dir: None,
        }
    }

    fn file(path: PathBuf, source: Box<dyn PrintSource>) -> Self {
        let title = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        Self { save_dir: path.parent().map(Into::into), ..Self::new(title, source) }
    }

    pub fn pdf_file(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        Self::file(path.clone(), Box::new(Fixed(SourceKind::Pdf, PrintDocument::PdfFile(path))))
    }

    pub fn image_file(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        Self::file(path.clone(), Box::new(Fixed(SourceKind::Image, PrintDocument::ImageFile(path))))
    }

    pub fn text_file(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        Self::file(path.clone(), Box::new(TextFile(path)))
    }

    /// A document the app exports to PDF for the chosen paper and orientation.
    pub fn reflow(
        title: impl Into<String>,
        export: impl FnMut(&PrintTicket) -> Result<Vec<u8>, String> + Send + 'static,
    ) -> Self {
        Self::new(title, Box::new(Reflow(export)))
    }
}
