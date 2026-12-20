//! Save as PDF: needs no printer and no network.

use makepad_print::{write_document, PrintDocument, PrintTicket, PrinterCapabilities};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

/// The document as PDF bytes. A PDF printed whole is kept byte for byte.
pub fn pdf_bytes(document: &PrintDocument, ticket: &PrintTicket) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    write_document(document, ticket, &PrinterCapabilities::default(), "application/pdf", &mut out)
        .map_err(|e| e.to_string())?;
    Ok(out)
}

/// Write beside `path`, then rename over it: a failed save leaves the old file.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    static SERIAL: AtomicU64 = AtomicU64::new(0);
    let mut name = std::ffi::OsString::from(".");
    name.push(path.file_name().ok_or_else(|| io::Error::other("Not a file name"))?);
    name.push(format!(".{}.{}.tmp", std::process::id(), SERIAL.fetch_add(1, Ordering::Relaxed)));
    let tmp = path.with_file_name(name);
    let mut file = OpenOptions::new().create_new(true).write(true).open(&tmp)?;
    let saved = file.write_all(bytes).and_then(|_| file.sync_all()).and_then(|_| {
        drop(file);
        fs::rename(&tmp, path)
    });
    if saved.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    saved
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn saves_atomically_with_no_printer() {
        let dir = std::env::temp_dir().join(format!("print-ui-save-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("Report.pdf");
        let source = makepad_pdf_parse::generate_test_pdf(2);
        let document = PrintDocument::PdfBytes(Arc::from(source.as_slice()));
        let bytes = pdf_bytes(&document, &PrintTicket::default()).unwrap();
        assert_eq!(bytes, source, "a whole PDF is not re-encoded");
        write_atomic(&path, b"old").unwrap();
        write_atomic(&path, &bytes).unwrap();
        assert_eq!(fs::read(&path).unwrap(), source);
        assert!(write_atomic(&dir.join("missing").join("x.pdf"), &bytes).is_err());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1, "no temporary file is left");
        fs::remove_dir_all(dir).unwrap();
    }
}
