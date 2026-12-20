//! What the controls pane holds: the chosen options, the printer list and the
//! job being sent. No widgets here, so every rule is testable.

use makepad_print::{
    ColorMode, DuplexMode, MarkerSupply, Orientation, PageRange, PaperSize, PrintCommand, PrintDocument,
    PrintError, PrintJobState, PrintSnapshot, PrintTicket, PrintWorker, PrinterInfo, PrinterState,
    ScaleMode, Transport,
};
use std::collections::{HashSet, VecDeque};
use std::sync::{mpsc::TrySendError, Arc};

pub const MAX_COPIES: u16 = 99;

/// Below this window width the preview stacks above the options.
pub const NARROW_BELOW: f64 = 720.0;

pub fn is_narrow(width: f64) -> bool {
    width < NARROW_BELOW
}

/// `1-3, 5` as ascending, non-overlapping ranges. With a known page count,
/// ranges end at the last page and a start past it is refused; 0 means unknown.
pub fn parse_page_range(text: &str, pages: u32) -> Result<PageRange, String> {
    let example = || "Enter pages like 1-3, 5".to_string();
    let number = |s: &str| s.trim().parse::<u32>().ok().filter(|n| *n >= 1 && *n <= i32::MAX as u32);
    let mut ranges = Vec::new();
    for part in text.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let (a, b) = part.split_once('-').unwrap_or((part, part));
        let (Some(a), Some(mut b)) = (number(a), number(b)) else { return Err(example()) };
        if a > b {
            return Err(format!("{a}-{b} runs backwards"));
        }
        if pages > 0 {
            if a > pages {
                return Err(format!("There is no page {a}"));
            }
            b = b.min(pages);
        }
        ranges.push((a, b));
    }
    ranges.sort_unstable();
    let mut merged: Vec<(u32, u32)> = Vec::new();
    for (a, b) in ranges {
        match merged.last_mut() {
            Some(last) if a <= last.1.saturating_add(1) => last.1 = last.1.max(b),
            _ => merged.push((a, b)),
        }
    }
    if merged.is_empty() {
        return Err(example());
    }
    Ok(PageRange::Range(merged))
}

#[derive(Clone, Debug, PartialEq)]
pub struct PrintSettings {
    pub copies: u16,
    pub all_pages: bool,
    pub pages: String,
    pub paper: PaperSize,
    pub orientation: Orientation,
    pub duplex: DuplexMode,
    pub color: bool,
    pub scale: ScaleMode,
}

impl Default for PrintSettings {
    fn default() -> Self {
        Self {
            copies: 1, all_pages: true, pages: String::new(), paper: PaperSize::A4,
            orientation: Orientation::Portrait, duplex: DuplexMode::OneSided, color: true,
            scale: ScaleMode::FitToPage,
        }
    }
}

impl PrintSettings {
    pub fn step_copies(&mut self, delta: i32) {
        self.copies = (self.copies as i32 + delta).clamp(1, MAX_COPIES as i32) as u16;
    }

    pub fn page_range(&self, pages: u32) -> Result<PageRange, String> {
        if self.all_pages { Ok(PageRange::All) } else { parse_page_range(&self.pages, pages) }
    }

    pub fn ticket(&self, printer_id: &str, pages: u32) -> Result<PrintTicket, String> {
        Ok(PrintTicket {
            printer_id: printer_id.into(),
            copies: self.copies,
            page_range: self.page_range(pages)?,
            color_mode: if self.color { ColorMode::Color } else { ColorMode::Monochrome },
            duplex: self.duplex,
            paper: self.paper,
            orientation: self.orientation,
            scale: self.scale,
            ..PrintTicket::default()
        })
    }
}

pub fn paper_label(paper: PaperSize) -> String {
    match paper {
        PaperSize::A4 => "A4".into(),
        PaperSize::Letter => "US Letter".into(),
        PaperSize::Legal => "US Legal".into(),
        PaperSize::Photo4x6 => "Photo 4×6".into(),
        PaperSize::Photo5x7 => "Photo 5×7".into(),
        PaperSize::CustomMm(w, h) => format!("{w:.0}×{h:.0} mm"),
    }
}

/// One ink or toner supply as the sheet shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct Pill {
    pub label: String,
    /// `None` when the printer does not say.
    pub level: Option<u8>,
    pub rgb: [u8; 3],
    pub low: bool,
}

pub fn pill(marker: &MarkerSupply) -> Pill {
    let rgb = marker.color_hex.strip_prefix('#').and_then(|h| h.get(..6))
        .and_then(|h| u32::from_str_radix(h, 16).ok())
        .map_or([128; 3], |v| [(v >> 16) as u8, (v >> 8) as u8, v as u8]);
    let name = match rgb {
        [0, 0, 0] => "K",
        [0, 255, 255] => "C",
        [255, 0, 255] => "M",
        [255, 255, 0] => "Y",
        _ => marker.name.split_whitespace().next().unwrap_or("Ink"),
    };
    let level = u8::try_from(marker.level_pct).ok().filter(|v| *v <= 100);
    Pill {
        label: level.map_or_else(|| format!("{name} ?"), |v| format!("{name} {v}%")),
        level,
        rgb,
        low: level.is_some_and(|v| v as i32 <= marker.low_level_pct.max(10)),
    }
}

/// Where the print requests go: [`PrintWorker`], or a stand-in under test.
pub trait PrintBackend {
    /// Never blocks; a full queue hands the command back.
    fn send(&mut self, command: PrintCommand) -> Result<(), TrySendError<PrintCommand>>;
    fn poll(&mut self) -> Option<Arc<PrintSnapshot>>;
}

impl PrintBackend for PrintWorker {
    fn send(&mut self, command: PrintCommand) -> Result<(), TrySendError<PrintCommand>> {
        self.try_send(command)
    }

    fn poll(&mut self) -> Option<Arc<PrintSnapshot>> {
        self.try_recv()
    }
}

/// A backend that finds no printers and sends nothing: for app tests and
/// previews, which must not reach the network or the saved printers.
pub struct NoPrinters;

impl PrintBackend for NoPrinters {
    fn send(&mut self, _: PrintCommand) -> Result<(), TrySendError<PrintCommand>> {
        Ok(())
    }

    fn poll(&mut self) -> Option<Arc<PrintSnapshot>> {
        None
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum Phase {
    #[default]
    Ready,
    /// The document is being laid out before it is sent.
    Preparing,
    Sending { id: u64, bytes: u64 },
    /// The printer's certificate changed; nothing is sent until the person decides.
    Trust(PrintError),
    /// The printer accepted the job.
    Sent,
    Failed(String),
}

/// The printer side of one sheet.
#[derive(Default)]
pub struct Session {
    backend: Option<Box<dyn PrintBackend>>,
    snapshot: Arc<PrintSnapshot>,
    /// `None` is Save as PDF.
    selected: Option<String>,
    /// The person picked a destination, so the default no longer applies.
    chosen: bool,
    pub phase: Phase,
    pending: VecDeque<PrintCommand>,
    probed: HashSet<String>,
    dismissed: Option<PrintError>,
    last_id: u64,
}

impl Session {
    pub fn has_backend(&self) -> bool {
        self.backend.is_some()
    }

    pub fn set_backend(&mut self, backend: Box<dyn PrintBackend>) {
        self.backend = Some(backend);
    }

    /// Start browsing for printers as the sheet opens.
    pub fn open(&mut self) {
        self.phase = Phase::Ready;
        self.chosen = false;
        self.selected = None;
        self.probed.clear();
        self.dismissed = None;
        self.send(PrintCommand::Discover(true));
        self.apply_default();
    }

    /// Browsing stops; a job already accepted keeps being followed.
    pub fn close(&mut self) {
        self.phase = Phase::Ready;
        self.send(PrintCommand::Discover(false));
    }

    fn send(&mut self, command: PrintCommand) {
        self.pending.push_back(command);
        self.flush();
    }

    fn flush(&mut self) {
        let Some(backend) = self.backend.as_mut() else { return };
        while let Some(command) = self.pending.pop_front() {
            match backend.send(command) {
                Ok(()) => {}
                Err(TrySendError::Full(command)) => {
                    self.pending.push_front(command);
                    break;
                }
                Err(TrySendError::Disconnected(_)) => {
                    self.pending.clear();
                    self.phase = Phase::Failed("Printing is unavailable".into());
                }
            }
        }
    }

    /// Saved printers first, then those found on the network.
    pub fn printers(&self) -> impl Iterator<Item = &PrinterInfo> {
        let saved = &self.snapshot.printers;
        saved.iter().chain(self.snapshot.discovered.iter().filter(|p| !saved.iter().any(|s| s.id == p.id)))
    }

    pub fn selected(&self) -> Option<&PrinterInfo> {
        let id = self.selected.as_deref()?;
        self.printers().find(|p| p.id == id)
    }

    pub fn saving_as_pdf(&self) -> bool {
        self.selected().is_none()
    }

    /// Row `index` of the picker: the printers, then Save as PDF.
    pub fn select(&mut self, index: usize) {
        self.chosen = true;
        let picked = self.printers().nth(index).map(|p| p.id.clone());
        self.selected = picked;
        self.phase = Phase::Ready;
        self.probe();
    }

    pub fn selected_index(&self) -> usize {
        self.printers().position(|p| Some(&p.id) == self.selected.as_ref())
            .unwrap_or_else(|| self.printers().count())
    }

    fn apply_default(&mut self) {
        if self.chosen || self.selected.is_some() {
            return;
        }
        let Some(id) = self.snapshot.default_printer.clone() else { return };
        if self.printers().any(|p| p.id == id) {
            self.selected = Some(id);
            self.probe();
        }
    }

    /// Ask the chosen printer for its supplies and state, once per opening.
    fn probe(&mut self) {
        let Some(printer) = self.selected().filter(|p| p.transport != Transport::Raw9100).cloned() else { return };
        if self.probed.insert(printer.id.clone()) {
            self.send(PrintCommand::Probe(printer));
        }
    }

    /// Take the worker's latest snapshot; true when there was one.
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        while let Some(snapshot) = self.backend.as_mut().and_then(|b| b.poll()) {
            self.apply(snapshot);
            changed = true;
        }
        self.flush();
        changed
    }

    fn apply(&mut self, snapshot: Arc<PrintSnapshot>) {
        self.snapshot = snapshot;
        self.apply_default();
        let change = self.snapshot.error.as_ref()
            .filter(|e| matches!(e, PrintError::CertChanged { .. }));
        let Phase::Sending { id, .. } = self.phase else {
            if let Some(change) = change.filter(|c| Some(*c) != self.dismissed.as_ref()) {
                self.phase = Phase::Trust(change.clone());
            }
            return;
        };
        let Some(job) = self.snapshot.jobs.iter().find(|j| j.id == id) else { return };
        self.phase = match job.state {
            PrintJobState::Failed | PrintJobState::Aborted => match change {
                Some(change) => Phase::Trust(change.clone()),
                None => Phase::Failed(job.reasons.last().cloned().unwrap_or_else(|| "Printing failed".into())),
            },
            PrintJobState::Canceled => Phase::Ready,
            PrintJobState::Completed => Phase::Sent,
            _ if job.remote_id.is_some() => Phase::Sent,
            _ => Phase::Sending { id, bytes: job.bytes_sent },
        };
    }

    pub fn submit(&mut self, title: &str, ticket: PrintTicket, document: PrintDocument) {
        self.last_id += 1;
        let id = self.last_id;
        self.phase = Phase::Sending { id, bytes: 0 };
        self.send(PrintCommand::Submit { id, title: title.into(), ticket, document });
    }

    pub fn cancel(&mut self) {
        if let Phase::Sending { id, .. } = self.phase {
            self.send(PrintCommand::Cancel(id));
        }
        self.phase = Phase::Ready;
    }

    /// Pin the certificate shown in the banner; true when there was one.
    pub fn trust(&mut self) -> bool {
        let Phase::Trust(change) = &self.phase else { return false };
        let change = change.clone();
        self.dismissed = Some(change.clone());
        self.phase = Phase::Ready;
        self.send(PrintCommand::TrustCertificate(change));
        true
    }

    pub fn refuse_trust(&mut self) {
        if let Phase::Trust(change) = &self.phase {
            self.dismissed = Some(change.clone());
            self.phase = Phase::Ready;
        }
    }

    pub fn pills(&self) -> Vec<Pill> {
        self.selected().map(|p| p.capabilities.markers.iter().map(pill).collect()).unwrap_or_default()
    }

    /// What the footer says about the destination.
    pub fn status(&self) -> String {
        match &self.phase {
            Phase::Preparing => return "Preparing…".into(),
            Phase::Sending { bytes, .. } => return format!("Sending… {} KB", bytes / 1024),
            Phase::Sent => return "Sent to the printer".into(),
            Phase::Failed(why) => return why.clone(),
            Phase::Trust(_) => return "Waiting for your decision".into(),
            Phase::Ready => {}
        }
        if let Some(error) = &self.snapshot.error {
            if !matches!(error, PrintError::CertChanged { .. }) {
                return error.to_string();
            }
        }
        let Some(printer) = self.selected() else { return String::new() };
        let caps = &printer.capabilities;
        let reasons: Vec<&str> = caps.reasons.iter().map(String::as_str).filter(|r| *r != "none").collect();
        if !reasons.is_empty() {
            return reasons.join(", ");
        }
        let state = match caps.state {
            PrinterState::Unknown => return String::new(),
            PrinterState::Idle => "Ready",
            PrinterState::Processing => "Busy",
            PrinterState::Stopped => "Stopped",
        };
        let secure = if printer.uri.starts_with("ipps://") { " · Encrypted" } else { "" };
        format!("{state}{secure}")
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use makepad_print::{PrintJobStatus, PrinterCapabilities};
    use std::{cell::RefCell, rc::Rc};

    #[derive(Default)]
    pub(crate) struct Wire {
        pub sent: Vec<PrintCommand>,
        pub snapshots: VecDeque<Arc<PrintSnapshot>>,
        pub full: bool,
    }

    #[derive(Clone, Default)]
    pub(crate) struct Mock(pub Rc<RefCell<Wire>>);

    impl PrintBackend for Mock {
        fn send(&mut self, command: PrintCommand) -> Result<(), TrySendError<PrintCommand>> {
            let mut wire = self.0.borrow_mut();
            if wire.full {
                return Err(TrySendError::Full(command));
            }
            wire.sent.push(command);
            Ok(())
        }

        fn poll(&mut self) -> Option<Arc<PrintSnapshot>> {
            self.0.borrow_mut().snapshots.pop_front()
        }
    }

    pub(crate) fn office() -> PrinterInfo {
        let marker = |name: &str, color: &str, level| MarkerSupply {
            name: name.into(), color_hex: color.into(), kind: "toner".into(), level_pct: level, low_level_pct: 15,
        };
        PrinterInfo {
            id: "office".into(), name: "Office Laser".into(), uri: "ipps://127.0.0.1:631/ipp/print".into(),
            capabilities: Arc::new(PrinterCapabilities {
                state: PrinterState::Idle, color: true,
                markers: vec![marker("Black Toner", "#000000", 74), marker("Cyan Toner", "#00FFFF", 9),
                    marker("Magenta Toner", "#FF00FF", -2), marker("Yellow Toner", "#FFFF00", 100)],
                ..PrinterCapabilities::default()
            }),
            ..PrinterInfo::default()
        }
    }

    pub(crate) fn snapshot(error: Option<PrintError>, job: Option<PrintJobStatus>) -> Arc<PrintSnapshot> {
        Arc::new(PrintSnapshot {
            default_printer: Some("office".into()), printers: vec![office()], error,
            jobs: job.into_iter().collect(), ..PrintSnapshot::default()
        })
    }

    #[test]
    fn page_ranges_merge_clamp_and_refuse() {
        let ranges = |r: &[(u32, u32)]| PageRange::Range(r.to_vec());
        assert_eq!(parse_page_range("1-3, 5", 9).unwrap(), ranges(&[(1, 3), (5, 5)]));
        assert_eq!(parse_page_range(" 5,2-3 ,4,", 0).unwrap(), ranges(&[(2, 5)]));
        assert_eq!(parse_page_range("2-99", 4).unwrap(), ranges(&[(2, 4)]));
        for bad in ["", ",", "0", "a", "3-1", "1-", "-2", "1-2-3", "5"] {
            assert!(parse_page_range(bad, 4).is_err(), "{bad:?}");
        }
        let mut settings = PrintSettings::default();
        settings.step_copies(-5);
        assert_eq!(settings.copies, 1);
        settings.step_copies(500);
        assert_eq!(settings.copies, MAX_COPIES);
        settings.all_pages = false;
        settings.pages = "2".into();
        settings.color = false;
        let ticket = settings.ticket("office", 3).unwrap();
        assert_eq!((ticket.page_range.clone(), ticket.color_mode), (ranges(&[(2, 2)]), ColorMode::Monochrome));
        ticket.validate().unwrap();
        assert!(is_narrow(719.0) && !is_narrow(720.0));
    }

    #[test]
    fn printers_supplies_trust_and_submission() {
        let mock = Mock::default();
        let mut session = Session::default();
        session.set_backend(Box::new(mock.clone()));
        session.open();
        assert!(session.saving_as_pdf(), "usable with no printer at all");
        assert_eq!(session.selected_index(), 0);

        mock.0.borrow_mut().snapshots.push_back(snapshot(None, None));
        assert!(session.poll());
        assert_eq!(session.selected().unwrap().name, "Office Laser");
        assert!(matches!(mock.0.borrow().sent.last(), Some(PrintCommand::Probe(_))));
        let pills = session.pills();
        assert_eq!(pills.iter().map(|p| p.label.as_str()).collect::<Vec<_>>(), ["K 74%", "C 9%", "M ?", "Y 100%"]);
        assert_eq!(pills.iter().map(|p| p.low).collect::<Vec<_>>(), [false, true, false, false]);
        assert_eq!(session.status(), "Ready · Encrypted");

        let ticket = PrintSettings::default().ticket("office", 1).unwrap();
        let document = PrintDocument::PlainText("hello".into());
        mock.0.borrow_mut().full = true;
        session.submit("Note", ticket.clone(), document.clone());
        let before = mock.0.borrow().sent.len();
        mock.0.borrow_mut().full = false;
        session.poll();
        assert_eq!(mock.0.borrow().sent.len(), before + 1, "a full queue keeps the job and retries");

        let change = PrintError::CertChanged {
            host_port: "127.0.0.1:631".into(), old_hex: "aa".repeat(32), new_hex: "bb".repeat(32),
        };
        let failed = PrintJobStatus { id: 1, state: PrintJobState::Failed, ..Default::default() };
        mock.0.borrow_mut().snapshots.push_back(snapshot(Some(change.clone()), Some(failed)));
        session.poll();
        assert_eq!(session.phase, Phase::Trust(change.clone()));
        assert!(session.trust());
        assert!(matches!(mock.0.borrow().sent.last(), Some(PrintCommand::TrustCertificate(c)) if *c == change));

        session.submit("Note", ticket.clone(), document.clone());
        let job = |state, remote_id, bytes_sent| PrintJobStatus { id: 2, state, remote_id, bytes_sent, ..Default::default() };
        mock.0.borrow_mut().snapshots.push_back(snapshot(None, Some(job(PrintJobState::Uploading, None, 4096))));
        session.poll();
        assert_eq!((session.phase.clone(), session.status()), (Phase::Sending { id: 2, bytes: 4096 }, "Sending… 4 KB".into()));
        mock.0.borrow_mut().snapshots.push_back(snapshot(None, Some(job(PrintJobState::Pending, Some(7), 8192))));
        session.poll();
        assert_eq!(session.phase, Phase::Sent);

        session.submit("Note", ticket, document);
        session.cancel();
        assert!(matches!(mock.0.borrow().sent.last(), Some(PrintCommand::Cancel(3))));
        session.select(1);
        assert!(session.saving_as_pdf());
        mock.0.borrow_mut().snapshots.push_back(snapshot(None, None));
        session.poll();
        assert!(session.saving_as_pdf(), "a choice outlasts the default printer");
        session.close();
        assert!(matches!(mock.0.borrow().sent.last(), Some(PrintCommand::Discover(false))));
    }
}
