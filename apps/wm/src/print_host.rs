//! The desktop's printing: one [`PrintWorker`] whose snapshots feed the tray
//! item and its queue flyout, the Printers & Scanners settings page and the
//! assistant's `print` service. Nothing here blocks: commands wait in an
//! outbox while the worker is busy, and its state arrives as snapshots.
//!
//! The host is the only writer of the printer list on disk, so it keeps the
//! list itself once the worker has read it.

use crate::shell::bar::PrintBadge;
use makepad_ai_services::wire::{ServiceCall, ToolResult};
use makepad_print::*;
use std::result::Result;
use makepad_strict_json as json;
use makepad_widgets::makepad_micro_serde::*;
use makepad_wm_api::os_settings::*;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::mpsc::TrySendError;
use std::sync::Arc;

/// How long one assistant call keeps discovery running.
const DISCOVERY_LEASE: f64 = 30.0;
/// Asking a printer that has a job or a fault how it is.
const PROBE_EVERY: f64 = 5.0;

#[derive(Default)]
pub struct PrintHost {
    worker: Option<PrintWorker>,
    dir: PathBuf,
    outbox: VecDeque<PrintCommand>,
    snapshot: Arc<PrintSnapshot>,
    /// `None` until the worker's first snapshot.
    registry: Option<PrinterRegistry>,
    /// The list on disk did not read: it is never written over.
    unreadable: bool,
    /// Actions that arrived before the list did.
    deferred: Vec<PrintAction>,
    /// Submitted jobs the worker has not reached yet.
    queued: Vec<PrintJobStatus>,
    last_job: u64,
    /// The printers page is open.
    watching: bool,
    lease_until: f64,
    discovering: bool,
    probe_at: f64,
    certificate: Option<CertificateWarning>,
    message: String,
    /// The fault last announced.
    announced: Option<String>,
}

/// What a printer or job reason asks of the person; `None` for the rest.
pub fn fault_text(reason: &str) -> Option<&'static str> {
    if reason.ends_with("-report") {
        return None;
    }
    let (base, warning) = match reason.strip_suffix("-warning") {
        Some(base) => (base, true),
        None => (reason.strip_suffix("-error").unwrap_or(reason), false),
    };
    let text = match base {
        "media-jam" => return Some("Paper jam"),
        "media-empty" | "media-needed" => "Out of paper",
        "toner-empty" => "Out of toner",
        "marker-supply-empty" => "Out of ink",
        "cover-open" | "door-open" | "interlock-open" => "A cover is open",
        "input-tray-missing" => "A paper tray is missing",
        "output-area-full" => "The output tray is full",
        "marker-waste-full" => "The waste container is full",
        _ => return None,
    };
    // a warning still prints (another tray, a second cartridge)
    (!warning).then_some(text)
}

fn job_fault(job: &PrintJobStatus) -> Option<String> {
    if let Some(text) = job.reasons.iter().find_map(|r| fault_text(r)) {
        if !job.state.terminal() || job.state != PrintJobState::Completed {
            return Some(text.into());
        }
    }
    match job.state {
        PrintJobState::Stopped => Some("Printing stopped".into()),
        PrintJobState::Failed | PrintJobState::Aborted => Some(format!("\u{201c}{}\u{201d} did not print", job.title)),
        _ => None,
    }
}

fn ink(marker: &MarkerSupply) -> InkLevel {
    let hex = marker.color_hex.strip_prefix('#').and_then(|h| h.get(..6));
    let color = hex.and_then(|h| u32::from_str_radix(h, 16).ok()).unwrap_or(0x808080);
    let percent = if marker.level_pct < 0 { -1 } else { marker.level_pct.min(100) };
    let low_at = if marker.low_level_pct > 0 { marker.low_level_pct } else { 10 };
    InkLevel { name: marker.name.clone(), color, percent, low: (0..=low_at).contains(&percent) }
}

fn row(printer: &PrinterInfo, saved: bool, is_default: bool) -> PrinterRow {
    let caps = &printer.capabilities;
    let fault = caps.reasons.iter().find_map(|r| fault_text(r));
    let (condition, status) = match (fault, caps.state) {
        (Some(fault), _) => (PrinterCondition::Attention, fault),
        (None, PrinterState::Idle) => (PrinterCondition::Idle, "Idle"),
        (None, PrinterState::Processing) => (PrinterCondition::Printing, "Printing"),
        (None, PrinterState::Stopped) => (PrinterCondition::Stopped, "Stopped"),
        (None, PrinterState::Unknown) => (PrinterCondition::Unknown, if saved { "Not checked" } else { "Found nearby" }),
    };
    let detail: Vec<&str> = [caps.model.as_str(), caps.location.as_str()].into_iter().filter(|s| !s.is_empty()).collect();
    PrinterRow {
        id: printer.id.clone(),
        name: printer.name.clone(),
        detail: detail.join(" \u{b7} "),
        uri: printer.uri.clone(),
        link: match printer.transport {
            Transport::Ipp => PrinterLink::Network,
            Transport::Raw9100 => PrinterLink::Raw,
            Transport::Usb => PrinterLink::Usb,
        },
        saved,
        is_default,
        condition,
        status: status.into(),
        inks: caps.markers.iter().filter(|m| !m.kind.contains("waste")).map(ink).collect(),
        secure: printer.uri.starts_with("ipps://"),
        pin: printer.pinned_cert_sha256.clone().or_else(|| caps.tls_fingerprint.clone()).unwrap_or_default(),
    }
}

/// The printer an address typed by hand names.
fn manual_printer(address: &str, raw: bool, dir: &Path) -> Result<PrinterInfo, String> {
    let address = address.trim();
    let uri = match address.contains("://") {
        true => address.to_string(),
        false if raw => format!("socket://{address}"),
        false => format!("ipp://{}/ipp/print", address.trim_end_matches('/')),
    };
    let raw = uri.starts_with("socket://");
    let invalid = || "That is not a printer address".to_string();
    // the client's own reading of the address, so what is saved will load
    let after = uri.split_once("://").map(|(_, rest)| rest).ok_or_else(invalid)?;
    let host = after.split('/').next().unwrap_or_default();
    if address.is_empty() || host.is_empty() || (raw && after.contains('/')) {
        return Err(invalid());
    }
    NetworkTransport::new(&uri.replacen("socket://", "ipp://", 1), dir).map_err(|_| invalid())?;
    let name = match host.rsplit_once(':') {
        Some((name, port)) if !port.contains(']') => name,
        _ => host,
    };
    Ok(PrinterInfo {
        id: uri.clone(),
        name: name.to_string(),
        uri,
        transport: if raw { Transport::Raw9100 } else { Transport::Ipp },
        ..PrinterInfo::default()
    })
}

/// A file as the print engine takes it, by its extension.
fn document(path: &Path) -> Result<PrintDocument, String> {
    if !path.is_absolute() || !path.is_file() {
        return Err("`path` must be the absolute path of a file".into());
    }
    let extension = path.extension().and_then(|e| e.to_str()).unwrap_or_default().to_ascii_lowercase();
    match extension.as_str() {
        "pdf" => Ok(PrintDocument::PdfFile(path.into())),
        "png" | "jpg" | "jpeg" => Ok(PrintDocument::ImageFile(path.into())),
        "txt" | "md" | "csv" | "rs" | "toml" | "json" | "log" => {
            let bytes = std::fs::read(path).map_err(|e| format!("could not read the file: {e}"))?;
            Ok(PrintDocument::PlainText(String::from_utf8_lossy(&bytes).into()))
        }
        _ => Err("only PDF, PNG, JPEG and plain text files can be printed".into()),
    }
}

/// `1-3,5` as the ticket's page ranges.
fn page_range(text: &str) -> Option<PageRange> {
    let ranges = text
        .split(',')
        .map(|part| {
            let (a, b) = part.split_once('-').unwrap_or((part, part));
            Some((a.trim().parse().ok()?, b.trim().parse().ok()?))
        })
        .collect::<Option<Vec<(u32, u32)>>>()?;
    Some(PageRange::Range(ranges))
}

/// The ticket `print.print_file`'s arguments ask for.
fn ticket(args: &json::Value, paper: PaperSize, duplex: DuplexMode, color: ColorMode) -> Result<PrintTicket, String> {
    let mut ticket = PrintTicket { paper, duplex, color_mode: color, ..PrintTicket::default() };
    let text = |key: &str| match args.get(key) {
        None | Some(json::Value::Null) => Ok(None),
        Some(value) => value.as_str().map(Some).ok_or_else(|| format!("`{key}` must be a string")),
    };
    if let Some(value) = args.get("copies") {
        ticket.copies = value.as_u64().and_then(|n| u16::try_from(n).ok()).ok_or("`copies` must be 1 to 999")?;
    }
    if let Some(pages) = text("pages")? {
        ticket.page_range = page_range(pages).ok_or("`pages` reads like 1-3,5")?;
    }
    if let Some(value) = text("duplex")? {
        ticket.duplex = match value {
            "one-sided" => DuplexMode::OneSided,
            "long-edge" => DuplexMode::LongEdge,
            "short-edge" => DuplexMode::ShortEdge,
            _ => return Err("`duplex` is one-sided, long-edge or short-edge".into()),
        };
    }
    if let Some(value) = text("color")? {
        ticket.color_mode = match value {
            "auto" => ColorMode::Auto,
            "color" => ColorMode::Color,
            "monochrome" => ColorMode::Monochrome,
            _ => return Err("`color` is auto, color or monochrome".into()),
        };
    }
    if let Some(value) = text("paper")? {
        ticket.paper = PaperSize::from_keyword(value).ok_or("`paper` is A4, Letter, Legal, 4x6 or 5x7")?;
    }
    ticket.validate().map_err(|e| e.to_string())?;
    Ok(ticket)
}

impl PrintHost {
    /// Reads the printer list and serves it. No network traffic starts here.
    pub fn start(&mut self, dir: PathBuf, wake: Arc<dyn Fn() + Send + Sync>) {
        self.dir = dir.clone();
        if cfg!(target_arch = "wasm32") {
            return;
        }
        match PrintWorker::start(dir, wake) {
            Ok(worker) => self.worker = Some(worker),
            Err(e) => self.message = format!("Printing is unavailable: {e}"),
        }
    }

    fn send(&mut self, command: PrintCommand) {
        self.outbox.push_back(command);
        self.flush();
    }

    fn flush(&mut self) {
        let Some(worker) = &mut self.worker else { return };
        while let Some(command) = self.outbox.pop_front() {
            match worker.try_send(command) {
                Ok(()) => {}
                Err(TrySendError::Full(command)) => {
                    self.outbox.push_front(command);
                    break;
                }
                Err(TrySendError::Disconnected(_)) => {
                    self.message = "The print service stopped".into();
                    break;
                }
            }
        }
    }

    /// Takes the worker's snapshots; true when there was one.
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        while let Some(snapshot) = self.worker.as_ref().and_then(|w| w.try_recv()) {
            self.apply(snapshot);
            changed = true;
        }
        self.flush();
        changed
    }

    pub fn apply(&mut self, snapshot: Arc<PrintSnapshot>) {
        match &snapshot.error {
            Some(PrintError::CertChanged { host_port, old_hex, new_hex }) => {
                self.certificate = Some(CertificateWarning {
                    host_port: host_port.clone(),
                    old_hex: old_hex.clone(),
                    new_hex: new_hex.clone(),
                });
                self.message = format!("The certificate of {host_port} changed");
            }
            Some(error) => self.message = error.to_string(),
            None => {}
        }
        self.queued.retain(|q| !snapshot.jobs.iter().any(|j| j.id == q.id));
        if let Some(registry) = &mut self.registry {
            // what a probe learned stays with the list
            for known in &mut registry.printers {
                let Some(seen) = snapshot.printers.iter().find(|p| p.id == known.id && p.uri == known.uri) else { continue };
                if *seen.capabilities != PrinterCapabilities::default() {
                    known.capabilities = seen.capabilities.clone();
                    known.pinned_cert_sha256.clone_from(&seen.pinned_cert_sha256);
                }
            }
            self.snapshot = snapshot;
            return;
        }
        self.unreadable = snapshot.error.is_some();
        self.registry = Some(PrinterRegistry {
            default_printer: snapshot.default_printer.clone(),
            printers: snapshot.printers.clone(),
        });
        self.snapshot = snapshot;
        for action in std::mem::take(&mut self.deferred) {
            if let Err(error) = self.perform(action) {
                self.message = error;
            }
        }
    }

    fn jobs(&self) -> impl Iterator<Item = &PrintJobStatus> {
        self.snapshot.jobs.iter().chain(&self.queued)
    }

    /// The saved printers, then the ones only discovered.
    fn printers(&self) -> Vec<(&PrinterInfo, bool)> {
        let saved: &[PrinterInfo] = self.registry.as_ref().map_or(&[], |r| &r.printers);
        let found = self
            .snapshot
            .discovered
            .iter()
            .filter(|d| !saved.iter().any(|p| p.id == d.id || p.uri == d.uri));
        saved.iter().map(|p| (p, true)).chain(found.map(|p| (p, false))).collect()
    }

    fn printer(&self, id: &str) -> Option<&PrinterInfo> {
        self.printers().into_iter().map(|(p, _)| p).find(|p| p.id == id)
    }

    fn default_id(&self) -> Option<&str> {
        let registry = self.registry.as_ref()?;
        registry.default_printer.as_deref().or(match registry.printers.as_slice() {
            [only] => Some(&only.id),
            _ => None,
        })
    }

    fn fault(&self) -> Option<String> {
        let saved: &[PrinterInfo] = self.registry.as_ref().map_or(&[], |r| &r.printers);
        self.jobs()
            .find_map(job_fault)
            .or_else(|| {
                saved.iter().find_map(|p| {
                    let text = p.capabilities.reasons.iter().find_map(|r| fault_text(r))?;
                    Some(format!("{text} on {}", p.name))
                })
            })
            .or_else(|| self.certificate.as_ref().map(|c| format!("The certificate of {} changed", c.host_port)))
    }

    pub fn badge(&self) -> PrintBadge {
        PrintBadge { jobs: self.jobs().filter(|j| !j.state.terminal()).count(), fault: self.fault() }
    }

    /// A fault not announced yet.
    pub fn take_notice(&mut self) -> Option<String> {
        let fault = self.fault();
        if fault == self.announced {
            return None;
        }
        self.announced = fault.clone();
        fault
    }

    fn job_rows(&self) -> Vec<PrintJobRow> {
        self.jobs()
            .map(|job| {
                let state = match job.state {
                    PrintJobState::Pending => "Waiting",
                    PrintJobState::Uploading => "Sending",
                    PrintJobState::Held => "Held",
                    PrintJobState::Processing => "Printing",
                    PrintJobState::Stopped => "Stopped",
                    PrintJobState::Canceled => "Canceled",
                    PrintJobState::Aborted => "Aborted",
                    PrintJobState::Completed => "Done",
                    PrintJobState::Failed => "Failed",
                };
                let failed = matches!(job.state, PrintJobState::Failed | PrintJobState::Aborted);
                let reason = job.reasons.iter().find_map(|r| fault_text(r).map(String::from))
                    .or_else(|| failed.then(|| job.reasons.last().cloned()).flatten());
                let detail = match (reason, job.impressions_completed, job.state) {
                    (Some(reason), ..) => reason,
                    (None, pages @ 1.., _) => format!("{pages} page{} printed", if pages == 1 { "" } else { "s" }),
                    (None, 0, PrintJobState::Uploading) => format!("{} KB sent", job.bytes_sent / 1024),
                    _ => String::new(),
                };
                PrintJobRow {
                    id: job.id,
                    printer: self.printer(&job.printer_id).map_or_else(String::new, |p| p.name.clone()),
                    title: job.title.clone(),
                    state: state.into(),
                    detail,
                    active: !job.state.terminal(),
                    failed,
                }
            })
            .collect()
    }

    fn printer_rows(&self) -> Vec<PrinterRow> {
        let default = self.default_id();
        self.printers().into_iter().map(|(p, saved)| row(p, saved, default == Some(p.id.as_str()))).collect()
    }

    pub fn status(&self) -> PrintStatus {
        PrintStatus {
            printers: self.printer_rows(),
            jobs: self.job_rows(),
            certificate: self.certificate.clone(),
            message: self.message.clone(),
            loaded: self.registry.is_some(),
            discovering: self.discovering,
        }
    }

    fn sync_discovery(&mut self, now: f64) {
        let wanted = self.watching || now < self.lease_until;
        if wanted != self.discovering {
            self.discovering = wanted;
            self.send(PrintCommand::Discover(wanted));
        }
    }

    fn probe(&mut self, id: &str) {
        if let Some(printer) = self.printer(id).filter(|p| p.transport != Transport::Raw9100).cloned() {
            self.send(PrintCommand::Probe(printer));
        }
    }

    /// Once a second: discovery's lease runs out, and printers with work or
    /// trouble are asked how they are.
    pub fn tick(&mut self, now: f64) {
        self.sync_discovery(now);
        self.flush();
        if now < self.probe_at {
            return;
        }
        // an upload holds the worker: asking would only pile up behind it
        if !self.queued.is_empty() || self.jobs().any(|j| j.state == PrintJobState::Uploading) {
            return;
        }
        let mut wanted: Vec<String> = self.jobs().filter(|j| !j.state.terminal()).map(|j| j.printer_id.clone()).collect();
        if let Some(registry) = &self.registry {
            wanted.extend(
                registry.printers.iter()
                    .filter(|p| p.capabilities.reasons.iter().any(|r| fault_text(r).is_some()))
                    .map(|p| p.id.clone()),
            );
        }
        wanted.sort();
        wanted.dedup();
        if !wanted.is_empty() {
            self.probe_at = now + PROBE_EVERY;
        }
        for id in wanted {
            self.probe(&id);
        }
    }

    fn save(&mut self) -> Result<(), String> {
        if self.unreadable {
            return Err("The printer list on disk could not be read, so it is left as it is".into());
        }
        if let Some(registry) = self.registry.clone() {
            self.send(PrintCommand::SaveRegistry(registry));
        }
        Ok(())
    }

    fn keep(&mut self, printer: PrinterInfo) -> Result<(), String> {
        let registry = self.registry.as_mut().ok_or("The printer list is still loading")?;
        if registry.printers.iter().any(|p| p.id == printer.id || p.uri == printer.uri) {
            return Err("That printer is already in the list".into());
        }
        if registry.default_printer.is_none() {
            registry.default_printer = Some(printer.id.clone());
        }
        registry.printers.push(PrinterInfo {
            name: if printer.name.is_empty() { printer.uri.clone() } else { printer.name.clone() },
            ..printer
        });
        self.save()
    }

    /// Queues a document; `printer` empty takes the default.
    pub fn submit(&mut self, printer: &str, title: &str, mut ticket: PrintTicket, document: PrintDocument) -> Result<u64, String> {
        let id = match printer {
            "" => self.default_id().ok_or("There is no default printer: name one with `printer_id`")?.to_string(),
            id => id.to_string(),
        };
        if self.printer(&id).is_none() {
            return Err(format!("There is no printer `{id}`"));
        }
        ticket.printer_id = id.clone();
        ticket.validate().map_err(|e| e.to_string())?;
        self.last_job += 1;
        let job = self.last_job;
        self.queued.push(PrintJobStatus { id: job, printer_id: id, title: title.into(), ..PrintJobStatus::default() });
        self.message.clear();
        self.send(PrintCommand::Submit { id: job, title: title.into(), ticket, document });
        Ok(job)
    }

    fn test_page(&mut self, printer: &str) -> Result<u64, String> {
        let paper = self
            .printer(if printer.is_empty() { self.default_id().unwrap_or_default() } else { printer })
            .map_or_else(PaperSize::default, |p| p.default_paper);
        let bytes = test_page(paper).map_err(|e| e.to_string())?;
        let ticket = PrintTicket { paper, ..PrintTicket::default() };
        self.submit(printer, "Test Page", ticket, PrintDocument::PdfBytes(bytes.into()))
    }

    pub fn cancel(&mut self, job: u64) -> Result<(), String> {
        if !self.jobs().any(|j| j.id == job && !j.state.terminal()) {
            return Err(format!("There is no active job {job}"));
        }
        // the worker records a job canceled before it began
        self.send(PrintCommand::Cancel(job));
        Ok(())
    }

    /// What a settings window or the queue flyout asked for.
    pub fn act(&mut self, action: PrintAction, now: f64) {
        if let PrintAction::Watch(on) = action {
            self.watching = on;
            if on {
                self.message.clear();
            }
            self.sync_discovery(now);
            return;
        }
        if self.registry.is_none() {
            self.deferred.push(action);
            return;
        }
        self.message.clear();
        if let Err(error) = self.perform(action) {
            self.message = error;
        }
    }

    fn perform(&mut self, action: PrintAction) -> Result<(), String> {
        match action {
            PrintAction::Watch(_) => {}
            PrintAction::AddPrinter { address, raw } => {
                let printer = manual_printer(&address, raw, &self.dir)?;
                let id = printer.id.clone();
                self.keep(printer)?;
                self.probe(&id);
            }
            PrintAction::Keep { printer } => {
                let found = self.snapshot.discovered.iter().find(|p| p.id == printer).cloned()
                    .ok_or("That printer is no longer there")?;
                self.keep(found)?;
                self.probe(&printer);
            }
            PrintAction::Remove { printer } => {
                let registry = self.registry.as_mut().ok_or("The printer list is still loading")?;
                registry.printers.retain(|p| p.id != printer);
                if registry.default_printer.as_deref() == Some(&printer) {
                    registry.default_printer = registry.printers.first().map(|p| p.id.clone());
                }
                self.save()?;
            }
            PrintAction::SetDefault { printer } => {
                if let Some(found) = self.printers().into_iter().find(|(p, saved)| p.id == printer && !saved) {
                    self.keep(found.0.clone())?;
                }
                let registry = self.registry.as_mut().ok_or("The printer list is still loading")?;
                if !registry.printers.iter().any(|p| p.id == printer) {
                    return Err("That printer is not in the list".into());
                }
                registry.default_printer = Some(printer);
                self.save()?;
            }
            PrintAction::TestPage { printer } => {
                self.test_page(&printer)?;
            }
            PrintAction::Cancel { job } => self.cancel(job)?,
            PrintAction::ClearFinished => {
                self.queued.retain(|j| !j.state.terminal());
                Arc::make_mut(&mut self.snapshot).jobs.retain(|j| !j.state.terminal());
                self.send(PrintCommand::ClearFinished);
            }
            PrintAction::TrustCertificate { host_port, new_hex } => {
                let warning = self.certificate.take_if(|c| c.host_port == host_port && c.new_hex == new_hex)
                    .ok_or("That certificate warning is no longer current")?;
                self.send(PrintCommand::TrustCertificate(PrintError::CertChanged {
                    host_port: warning.host_port,
                    old_hex: warning.old_hex,
                    new_hex: warning.new_hex,
                }));
            }
        }
        Ok(())
    }

    /// One call of the `print` service. The destructive tools get here only
    /// after the person allowed them.
    pub fn call(&mut self, call: &ServiceCall, now: f64) -> ToolResult {
        let id = call.call_id.as_str();
        let mut result = match self.answer(call, now) {
            Ok(text) => ToolResult::ok(id, text, call.tool.as_str()),
            Err(reason) => ToolResult::refused(id, reason),
        };
        result.bound();
        result
    }

    fn answer(&mut self, call: &ServiceCall, now: f64) -> Result<String, String> {
        let args = json::parse(call.args.as_bytes()).map_err(|e| format!("bad arguments: {e}"))?;
        let printer = args.get("printer_id").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        if self.registry.is_none() {
            return Err("The printer list is still loading; ask again".into());
        }
        match call.tool.as_str() {
            "list_printers" => {
                self.lease_until = now + DISCOVERY_LEASE;
                self.sync_discovery(now);
                Ok(self.printer_rows().serialize_json())
            }
            "queue_status" => Ok(self.job_rows().serialize_json()),
            "printer_ink" => {
                let id = match printer.as_str() {
                    "" => self.default_id().ok_or("There is no default printer: name one with `printer_id`")?.to_string(),
                    _ => printer,
                };
                let found = self.printer(&id).ok_or_else(|| format!("There is no printer `{id}`"))?;
                let inks = row(found, true, false).inks;
                self.probe(&id);
                match inks.is_empty() {
                    true => Ok("No ink levels yet; the printer is being asked".into()),
                    false => Ok(inks.serialize_json()),
                }
            }
            "print_file" => {
                let path = PathBuf::from(args.get("path").and_then(|v| v.as_str()).ok_or("print_file needs a `path`")?);
                let chosen = self.printer(if printer.is_empty() { self.default_id().unwrap_or_default() } else { &printer });
                let (paper, duplex, color) = chosen.map_or_else(Default::default, |p| (p.default_paper, p.default_duplex, p.default_color));
                let ticket = ticket(&args, paper, duplex, color)?;
                let title = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let job = self.submit(&printer, &title, ticket, document(&path)?)?;
                Ok(format!("Queued job {job}"))
            }
            "test_page" => Ok(format!("Queued job {}", self.test_page(&printer)?)),
            "cancel_job" => {
                let job = args.get("job_id").and_then(|v| v.as_u64()).ok_or("cancel_job needs a `job_id`")?;
                self.cancel(job)?;
                Ok(format!("Canceling job {job}"))
            }
            other => Err(format!("print has no tool `{other}`")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_ai_services::wire::{CallOrigin, ToolOutcome};

    fn printer(id: &str) -> PrinterInfo {
        PrinterInfo { id: id.into(), name: format!("Printer {id}"), uri: format!("ipp://127.0.0.1:631/{id}"), ..Default::default() }
    }

    fn job(id: u64, state: PrintJobState, reasons: &[&str]) -> PrintJobStatus {
        PrintJobStatus {
            id, printer_id: "a".into(), title: "Report".into(), state,
            reasons: reasons.iter().map(|r| (*r).into()).collect(),
            ..Default::default()
        }
    }

    fn snapshot(jobs: Vec<PrintJobStatus>) -> Arc<PrintSnapshot> {
        Arc::new(PrintSnapshot { printers: vec![printer("a")], jobs, ..Default::default() })
    }

    fn call(tool: &str, args: &str) -> ServiceCall {
        ServiceCall { call_id: "c1".into(), tool: tool.into(), args: args.into(), caller: None, origin: CallOrigin::Conversation }
    }

    /// Without a worker the commands stay in the outbox, where the test reads them.
    fn loaded() -> PrintHost {
        let mut host = PrintHost::default();
        host.apply(snapshot(Vec::new()));
        host
    }

    #[test]
    fn the_tray_follows_jobs_and_faults() {
        use crate::shell::bar::{BarData, BarModule};
        use crate::DesktopStyle;
        let mut host = loaded();
        let shown = |host: &PrintHost| {
            let data = BarData { printing: host.badge(), ..BarData::default() };
            data.shows(BarModule::Printers, DesktopStyle::Macos)
        };
        assert!(!shown(&host));
        // queued counts before the worker has reached it
        let id = host.submit("", "Report", PrintTicket::default(), PrintDocument::PlainText("x".into())).unwrap();
        assert_eq!(host.badge(), PrintBadge { jobs: 1, fault: None });
        assert!(shown(&host));
        host.apply(snapshot(vec![job(id, PrintJobState::Processing, &["job-printing"])]));
        assert_eq!(host.badge().jobs, 1);
        assert_eq!(host.take_notice(), None);
        host.apply(snapshot(vec![job(id, PrintJobState::Stopped, &["media-jam-error"])]));
        assert_eq!(host.badge().fault.as_deref(), Some("Paper jam"));
        assert_eq!((host.take_notice().as_deref(), host.take_notice()), (Some("Paper jam"), None));
        host.apply(snapshot(vec![job(id, PrintJobState::Completed, &["job-completed-successfully"])]));
        assert_eq!(host.badge(), PrintBadge::default());
        assert!(!shown(&host));
        // a printer's own jam shows with nothing queued
        let mut jammed = printer("a");
        jammed.capabilities = Arc::new(PrinterCapabilities { reasons: vec!["media-empty-error".into()], ..Default::default() });
        host.apply(Arc::new(PrintSnapshot { printers: vec![jammed], ..Default::default() }));
        assert_eq!(host.badge(), PrintBadge { jobs: 0, fault: Some("Out of paper on Printer a".into()) });
        assert!(shown(&host));
        assert_eq!(host.status().printers[0].condition, PrinterCondition::Attention);
        // pinned, the item stays when idle
        let mut data = BarData::default();
        data.menu_bar.set_visibility(MenuBarModule::Printers, MenuBarVisibility::Always);
        assert!(data.shows(BarModule::Printers, DesktopStyle::Macos));
    }

    #[test]
    fn reasons_read_as_faults_only_when_they_stop_printing() {
        for (reason, text) in [
            ("media-jam-warning", Some("Paper jam")),
            ("media-needed", Some("Out of paper")),
            ("toner-empty-error", Some("Out of toner")),
            ("media-empty-warning", None),
            ("media-jam-report", None),
            ("toner-low", None),
            ("none", None),
        ] {
            assert_eq!(fault_text(reason), text, "{reason}");
        }
    }

    #[test]
    fn the_print_service_queues_cancels_and_refuses() {
        let mut host = PrintHost::default();
        assert_eq!(host.call(&call("list_printers", "{}"), 0.0).outcome, ToolOutcome::Refused);
        host.apply(snapshot(Vec::new()));
        let listed = host.call(&call("list_printers", "{}"), 0.0);
        assert!(listed.text.contains("Printer a"), "{}", listed.text);
        assert!(matches!(host.outbox.pop_front(), Some(PrintCommand::Discover(true))));
        host.tick(DISCOVERY_LEASE + 1.0);
        assert!(matches!(host.outbox.pop_front(), Some(PrintCommand::Discover(false))));

        let dir = std::env::temp_dir().join(format!("makepad-wm-print-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("note.txt");
        std::fs::write(&file, "hello").unwrap();
        let args = format!(r#"{{"path":{},"copies":2,"pages":"1","duplex":"long-edge","paper":"Letter"}}"#, json::s(file.to_str().unwrap()).to_json());
        assert_eq!(host.call(&call("print_file", &args), 0.0).text, "Queued job 1");
        let Some(PrintCommand::Submit { id: 1, ticket, document: PrintDocument::PlainText(text), .. }) = host.outbox.pop_front() else { panic!("no job") };
        assert_eq!((ticket.printer_id.as_str(), ticket.copies, ticket.duplex, ticket.paper, &*text), ("a", 2, DuplexMode::LongEdge, PaperSize::Letter, "hello"));
        assert!(host.call(&call("queue_status", "{}"), 0.0).text.contains("note.txt"));
        assert_eq!(host.call(&call("cancel_job", r#"{"job_id":1}"#), 0.0).outcome, ToolOutcome::Ok);
        assert!(matches!(host.outbox.pop_front(), Some(PrintCommand::Cancel(1))));
        assert_eq!(host.call(&call("test_page", "{}"), 0.0).outcome, ToolOutcome::Ok);
        assert!(matches!(host.outbox.pop_front(), Some(PrintCommand::Submit { id: 2, document: PrintDocument::PdfBytes(_), .. })));
        for (tool, args) in [
            ("print_file", r#"{"path":"relative.pdf"}"#),
            ("print_file", r#"{}"#),
            ("test_page", r#"{"printer_id":"nobody"}"#),
            ("cancel_job", r#"{"job_id":99}"#),
            ("format_disk", "{}"),
        ] {
            assert_eq!(host.call(&call(tool, args), 0.0).outcome, ToolOutcome::Refused, "{tool} {args}");
        }
        assert!(host.outbox.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_printer_list_is_edited_once_read_and_never_over_a_bad_file() {
        let mut host = PrintHost::default();
        host.act(PrintAction::AddPrinter { address: "127.0.0.1:8631".into(), raw: false }, 0.0);
        assert!(host.outbox.is_empty(), "nothing is written before the list is read");
        host.apply(snapshot(Vec::new()));
        let Some(PrintCommand::SaveRegistry(saved)) = host.outbox.pop_front() else { panic!("no save") };
        assert_eq!(saved.printers.len(), 2);
        assert_eq!((saved.printers[1].name.as_str(), saved.printers[1].uri.as_str()), ("127.0.0.1", "ipp://127.0.0.1:8631/ipp/print"));
        assert!(matches!(host.outbox.pop_front(), Some(PrintCommand::Probe(_))));

        for (address, raw) in [("", false), ("two words", false), ("http://127.0.0.1/", false), ("socket://127.0.0.1/path", true), ("127.0.0.1:0", true)] {
            host.act(PrintAction::AddPrinter { address: address.into(), raw }, 0.0);
            assert!(!host.status().message.is_empty() && host.outbox.is_empty(), "{address:?}");
        }
        host.act(PrintAction::AddPrinter { address: "127.0.0.1".into(), raw: true }, 0.0);
        let Some(PrintCommand::SaveRegistry(saved)) = host.outbox.pop_front() else { panic!("no save") };
        assert_eq!(saved.printers[2].transport, Transport::Raw9100);
        assert!(host.outbox.is_empty(), "a raw printer cannot be asked anything");
        host.act(PrintAction::SetDefault { printer: saved.printers[2].id.clone() }, 0.0);
        host.act(PrintAction::Remove { printer: saved.printers[2].id.clone() }, 0.0);
        let status = host.status();
        assert_eq!((status.printers.len(), status.printers[0].is_default), (2, true));

        let mut broken = PrintHost::default();
        broken.apply(Arc::new(PrintSnapshot { error: Some(PrintError::Invalid("bad toml".into())), ..Default::default() }));
        broken.act(PrintAction::AddPrinter { address: "127.0.0.1".into(), raw: false }, 0.0);
        assert!(!broken.outbox.iter().any(|c| matches!(c, PrintCommand::SaveRegistry(_))));
    }

    #[test]
    fn only_the_certificate_that_was_shown_is_trusted() {
        let mut host = loaded();
        let change = PrintError::CertChanged { host_port: "127.0.0.1:631".into(), old_hex: "aa".into(), new_hex: "bb".into() };
        host.apply(Arc::new(PrintSnapshot { error: Some(change), printers: vec![printer("a")], ..Default::default() }));
        // later snapshots without it keep the warning up
        host.apply(snapshot(Vec::new()));
        assert_eq!(host.status().certificate.map(|c| c.new_hex).as_deref(), Some("bb"));
        host.act(PrintAction::TrustCertificate { host_port: "127.0.0.1:631".into(), new_hex: "cc".into() }, 0.0);
        assert!(host.outbox.is_empty());
        host.act(PrintAction::TrustCertificate { host_port: "127.0.0.1:631".into(), new_hex: "bb".into() }, 0.0);
        assert!(matches!(host.outbox.pop_front(), Some(PrintCommand::TrustCertificate(_))));
        assert_eq!(host.status().certificate, None);
    }
}
