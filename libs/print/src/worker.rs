use crate::ipp::{IppClient, Job};
use crate::mdns::{Browser, DiscoveredPrinter};
use crate::{
    config, transport, write_document, NetworkTransport, PrintDocument, PrintError, PrintJobState,
    PrintJobStatus, PrintSnapshot, PrintTicket, PrinterCapabilities, PrinterInfo, PrinterRegistry,
    Result, Transport,
};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError},
    Arc, Weak,
};
use std::time::{Duration, Instant};

pub enum PrintCommand {
    Discover(bool),
    SaveRegistry(PrinterRegistry),
    Probe(PrinterInfo),
    TrustCertificate(PrintError),
    /// Assign a unique local id so cancellation also works before Create-Job.
    Submit { id: u64, title: String, ticket: PrintTicket, document: PrintDocument },
    Cancel(u64),
    ClearFinished,
}

enum Event {
    Command(PrintCommand, Arc<AtomicBool>),
    Consumed,
}

pub struct PrintWorker {
    commands: SyncSender<Event>,
    updates: Receiver<Arc<PrintSnapshot>>,
    tokens: HashMap<u64, Weak<AtomicBool>>,
    closed: Arc<AtomicBool>,
}

impl PrintWorker {
    pub fn start(dir: PathBuf, wake: Arc<dyn Fn() + Send + Sync>) -> std::io::Result<Self> {
        let (commands, inbox) = mpsc::sync_channel(64);
        let (sender, updates) = mpsc::sync_channel(1);
        let closed = Arc::new(AtomicBool::new(false));
        let shutdown = closed.clone();
        std::thread::Builder::new().name("print".into()).spawn(move || {
            let mut worker = Engine {
                dir, sender, wake, closed: shutdown, dirty: false,
                snapshot: PrintSnapshot::default(), browser: None, active: HashMap::new(),
            };
            worker.run(inbox);
        })?;
        Ok(Self { commands, updates, tokens: HashMap::new(), closed })
    }

    /// The caller retains the full command, including its document, on backpressure.
    pub fn try_send(&mut self, command: PrintCommand) -> std::result::Result<(), TrySendError<PrintCommand>> {
        let token = Arc::new(AtomicBool::new(false));
        let submit = if let PrintCommand::Submit { id, .. } = &command { Some(*id) } else { None };
        let cancel = if let PrintCommand::Cancel(id) = &command { self.tokens.get(id).and_then(Weak::upgrade) } else { None };
        match self.commands.try_send(Event::Command(command, token.clone())) {
            Ok(()) => {
                if let Some(id) = submit {
                    self.tokens.retain(|_, t| t.strong_count() > 0);
                    self.tokens.insert(id, Arc::downgrade(&token));
                }
                if let Some(flag) = cancel { flag.store(true, Ordering::Release); }
                Ok(())
            }
            Err(TrySendError::Full(Event::Command(command, _))) => {
                eprintln!("Print queue busy, retain command for retry");
                Err(TrySendError::Full(command))
            }
            Err(TrySendError::Disconnected(Event::Command(command, _))) => Err(TrySendError::Disconnected(command)),
            Err(_) => unreachable!(),
        }
    }

    pub fn try_recv(&self) -> Option<Arc<PrintSnapshot>> {
        let snapshot = self.updates.try_recv().ok()?;
        // A full inbox also guarantees the worker will revisit the mailbox.
        let _ = self.commands.try_send(Event::Consumed);
        Some(snapshot)
    }
}

impl Drop for PrintWorker {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
    }
}

struct Active {
    client: IppClient<NetworkTransport>,
    remote: i32,
    next: Instant,
    delay: Duration,
}

struct Engine {
    dir: PathBuf,
    sender: SyncSender<Arc<PrintSnapshot>>,
    wake: Arc<dyn Fn() + Send + Sync>,
    closed: Arc<AtomicBool>,
    dirty: bool,
    snapshot: PrintSnapshot,
    browser: Option<Browser>,
    active: HashMap<u64, Active>,
}

impl Engine {
    fn publish(&mut self) {
        self.dirty = self.sender.try_send(Arc::new(self.snapshot.clone())).is_err();
        if !self.dirty { (self.wake)(); }
    }

    fn set_registry(&mut self, registry: PrinterRegistry) {
        self.snapshot.printers = registry.printers;
        self.snapshot.default_printer = registry.default_printer;
    }

    fn run(&mut self, inbox: Receiver<Event>) {
        let mut last_discovery = Vec::new();
        match PrinterRegistry::load(&self.dir) {
            Ok(registry) => self.set_registry(registry),
            Err(error) => self.snapshot.error = Some(error),
        }
        self.publish();
        while !self.closed.load(Ordering::Acquire) {
            self.poll_jobs();
            let browse = self.browser.as_mut().map(|b| b.poll());
            if let Some(result) = browse {
                match result {
                    Ok(found) if found != last_discovery => {
                        // Keep probed capabilities across identical advertisements
                        // and arrivals/departures of other printers.
                        let previous: HashMap<_, _> = self.snapshot.discovered.iter()
                            .map(|p| (p.uri.as_str(), p)).collect();
                        self.snapshot.discovered = found.iter().map(|p| {
                            let mut info = PrinterInfo::from(p);
                            if let Some(old) = previous.get(info.uri.as_str()).filter(|old| old.id == info.id) {
                                if old.capabilities.state != crate::PrinterState::Unknown {
                                    info.capabilities = old.capabilities.clone();
                                    info.pinned_cert_sha256.clone_from(&old.pinned_cert_sha256);
                                }
                            }
                            info
                        }).collect();
                        last_discovery = found;
                        self.publish();
                    }
                    Ok(_) => {}
                    Err(e) => {
                        self.browser = None;
                        self.snapshot.error = Some(e.into());
                        self.publish();
                    }
                }
            }
            if self.browser.is_none() { last_discovery.clear(); }
            let now = Instant::now();
            let timeout = self.active.values().map(|j| j.next.saturating_duration_since(now))
                .chain(self.browser.as_ref().map(|_| Duration::from_millis(200))).min();
            let event = match timeout {
                None => inbox.recv().map_err(|_| RecvTimeoutError::Disconnected),
                Some(timeout) => inbox.recv_timeout(timeout),
            };
            match event {
                Ok(Event::Command(command, token)) => {
                    self.snapshot.error = None;
                    if let Err(e) = self.handle(command, &token) { self.snapshot.error = Some(e); }
                    self.publish();
                }
                Ok(Event::Consumed) => if self.dirty { self.publish(); },
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    fn handle(&mut self, command: PrintCommand, cancel: &AtomicBool) -> Result<()> {
        match command {
            PrintCommand::Discover(enabled) => {
                self.browser = if enabled { Browser::open()? } else { None };
                if self.browser.is_none() { self.snapshot.discovered.clear(); }
            }
            PrintCommand::SaveRegistry(registry) => {
                registry.save(&self.dir)?;
                self.set_registry(registry);
            }
            PrintCommand::TrustCertificate(change) => config::trust_change(&self.dir, &change)?,
            PrintCommand::Probe(mut printer) => {
                let mut client = IppClient::new(NetworkTransport::for_printer(&printer, &self.dir)?);
                self.probe(&mut printer, &mut client)?;
            }
            PrintCommand::Submit { id, title, ticket, document } => {
                if self.snapshot.jobs.iter().any(|j| j.id == id) {
                    return Err(PrintError::Invalid("Duplicate local job id".into()));
                }
                self.snapshot.jobs.push(PrintJobStatus {
                    id, title: title.clone(), printer_id: ticket.printer_id.clone(),
                    ..PrintJobStatus::default()
                });
                let index = self.snapshot.jobs.len() - 1;
                self.publish();
                if let Err(error) = self.submit(index, &title, &ticket, &document, cancel) {
                    let job = &mut self.snapshot.jobs[index];
                    if error == PrintError::Canceled {
                        job.state = PrintJobState::Canceled;
                    } else {
                        job.state = PrintJobState::Failed;
                        job.reasons.push(error.to_string());
                        return Err(error);
                    }
                }
            }
            PrintCommand::Cancel(id) => {
                if let Some(active) = self.active.get_mut(&id) {
                    active.client.cancel_job(active.remote)?;
                    self.active.remove(&id);
                    if let Some(job) = self.snapshot.jobs.iter_mut().find(|j| j.id == id) {
                        job.state = PrintJobState::Canceled;
                    }
                }
            }
            PrintCommand::ClearFinished => self.snapshot.jobs.retain(|j| !j.state.terminal()),
        }
        Ok(())
    }

    fn probe(&mut self, printer: &mut PrinterInfo, client: &mut IppClient<NetworkTransport>) -> Result<()> {
        let mut caps = client.get_printer_attributes()?;
        let hints = &printer.capabilities;
        if caps.formats.is_empty() { caps.formats.clone_from(&hints.formats); }
        if caps.urf.is_empty() { caps.urf.clone_from(&hints.urf); }
        if caps.adminurl.is_empty() { caps.adminurl.clone_from(&hints.adminurl); }
        if printer.name.is_empty() { printer.name.clone_from(&caps.name); }
        printer.pinned_cert_sha256.clone_from(&caps.tls_fingerprint);
        printer.capabilities = Arc::new(caps);
        if let Some(known) = self.snapshot.printers.iter_mut().chain(&mut self.snapshot.discovered)
            .find(|p| p.id == printer.id && p.uri == printer.uri) {
            *known = printer.clone();
        } else {
            self.snapshot.discovered.push(printer.clone());
        }
        Ok(())
    }

    fn submit(&mut self, index: usize, title: &str, ticket: &PrintTicket, document: &PrintDocument, cancel: &AtomicBool) -> Result<()> {
        ticket.validate()?;
        if cancel.load(Ordering::Acquire) { return Err(PrintError::Canceled); }
        let mut printer = self.snapshot.printers.iter().chain(&self.snapshot.discovered)
            .find(|p| p.id == ticket.printer_id).cloned()
            .ok_or_else(|| PrintError::Invalid("Unknown printer".into()))?;
        let client = if printer.transport == Transport::Raw9100 {
            None
        } else {
            let mut client = IppClient::new(NetworkTransport::for_printer(&printer, &self.dir)?);
            self.probe(&mut printer, &mut client)?;
            Some(client)
        };
        if cancel.load(Ordering::Acquire) { return Err(PrintError::Canceled); }
        self.snapshot.jobs[index].state = PrintJobState::Uploading;
        self.publish();
        let mut last_update = Instant::now();
        let mut report = |bytes| {
            self.snapshot.jobs[index].bytes_sent = bytes;
            if last_update.elapsed() >= Duration::from_millis(100) {
                self.publish();
                last_update = Instant::now();
            }
            !cancel.load(Ordering::Acquire) && !self.closed.load(Ordering::Acquire)
        };
        if let Some(mut client) = client {
            let job = Job { title, ticket, document, capabilities: &printer.capabilities };
            let remote = client.submit(&job, &mut report)?;
            let status = &mut self.snapshot.jobs[index];
            status.remote_id = Some(remote);
            status.state = PrintJobState::Pending;
            let delay = Duration::from_millis(500);
            self.active.insert(status.id, Active { client, remote, next: Instant::now() + delay, delay });
        } else {
            transport::raw9100(&printer.uri, true, &mut |out| {
                write_document(document, ticket, &PrinterCapabilities::default(), "application/pdf", out)
            }, &mut report)?;
            self.snapshot.jobs[index].state = PrintJobState::Completed;
        }
        Ok(())
    }

    fn poll_jobs(&mut self) {
        let mut changed = false;
        self.active.retain(|id, active| {
            if Instant::now() < active.next { return true; }
            let Some(status) = self.snapshot.jobs.iter_mut().find(|j| j.id == *id) else { return false };
            changed = true;
            match active.client.get_job_attributes(active.remote) {
                Ok(job) => {
                    status.state = job.state;
                    status.reasons = job.reasons;
                    status.impressions_completed = job.impressions_completed;
                    status.sheets_completed = job.sheets_completed;
                }
                Err(error) => {
                    status.reasons = vec![error.to_string()];
                    self.snapshot.error = Some(error);
                }
            }
            active.delay = (active.delay * 2).min(Duration::from_secs(2));
            active.next = Instant::now() + active.delay;
            !status.state.terminal()
        });
        if changed { self.publish(); }
    }
}

impl From<&DiscoveredPrinter> for PrinterInfo {
    fn from(p: &DiscoveredPrinter) -> Self {
        let uri = p.uri().unwrap_or_default().to_owned();
        Self {
            id: if p.uuid.is_empty() { uri.clone() } else { p.uuid.clone() },
            name: p.name.clone(), uri,
            fallback_uri: p.ipps_uri.as_ref().and(p.ipp_uri.clone()),
            capabilities: Arc::new(PrinterCapabilities {
                name: p.name.clone(), model: p.ty.clone(), location: p.note.clone(),
                uuid: p.uuid.clone(), adminurl: p.adminurl.clone(), formats: p.pdl.clone(),
                urf: p.urf.clone(), color: p.color.unwrap_or(false), duplex_long: p.duplex.unwrap_or(false),
                ..PrinterCapabilities::default()
            }),
            ..Self::default()
        }
    }
}
