//! The scanner's own thread. It owns the `ThreeStageScanner` (the store,
//! the workbooks and the fleet pool) for the life of an account's view;
//! the UI talks to it over channels and never waits for it.
use super::{
    engine::{GmailScanSource, ScanMailSource, ThreeStageScanner},
    fleet_pool::HubFleetBackend,
    store::AiScannerStore,
    AiScanReply, AiScanRequest,
};
use crate::{attachment_cache::AttachmentCache, credentials::AccountConfigStore, gmail::client::GmailClient};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError},
        Arc,
    },
    thread::JoinHandle,
    time::Duration,
};

/// Requests that may wait for the scanner; `send` hands back what does not fit.
const REQUEST_QUEUE: usize = 64;
/// The longest a request waits behind a running scan's idle step.
const ACTIVE_TICK: Duration = Duration::from_millis(25);

/// Called on the scanner's thread after every reply, to wake the UI.
pub type WakeUi = Box<dyn Fn() + Send>;

pub struct AiScanWorker {
    requests: SyncSender<AiScanRequest>,
    replies: Receiver<AiScanReply>,
    stop: Arc<AtomicBool>,
    /// Raised when the thread has ended and closed its store.
    finished: Arc<AtomicBool>,
    /// It was told to end behind its queue: dropping it must not cut that short.
    retired: bool,
    /// The scanner's mail, to end the request it has on the wire when it is told to stop.
    mail: Option<Arc<dyn ScanMailSource>>,
    /// The thread, for the one caller that waits for its end.
    thread: Option<JoinHandle<()>>,
}

/// Raises the flag when the thread ends, however it ends.
struct Finished(Arc<AtomicBool>);

impl Drop for Finished {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

impl AiScanWorker {
    /// Start the thread. `build` makes the scanner on it (a workbook never
    /// changes threads) and is given where the scanner's replies go. `mail`
    /// is the source that scanner reads, when its requests can be cancelled.
    pub fn spawn(mail: Option<Arc<dyn ScanMailSource>>, build: impl FnOnce(Box<dyn FnMut(AiScanReply)>) -> Result<ThreeStageScanner, String> + Send + 'static, wake: Option<WakeUi>) -> Result<Self, String> {
        let (requests, request_rx) = mpsc::sync_channel::<AiScanRequest>(REQUEST_QUEUE);
        let (reply_tx, replies) = mpsc::channel::<AiScanReply>();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let finished = Arc::new(AtomicBool::new(false));
        let done = Finished(finished.clone());
        let run = move || {
            // Declared first, so dropped last: the scanner has closed its store by then.
            let _done = done;
            let failed = reply_tx.clone();
            let say = move |reply: AiScanReply| {
                // The view may be gone; the scan still ends in an orderly way.
                let _ = reply_tx.send(reply);
                if let Some(wake) = &wake {
                    wake();
                }
            };
            let mut scanner = match build(Box::new(say)) {
                Ok(scanner) => scanner,
                Err(error) => {
                    // The view finds this on its next poll.
                    let _ = failed.send(AiScanReply::Notice(format!("The AI scanner could not start: {error}")));
                    return;
                }
            };
            while !stopped.load(Ordering::Relaxed) {
                // Asleep while nothing scans; between the steps of a scan a request waits 25 ms at most.
                let request = if scanner.is_active() {
                    match request_rx.try_recv() {
                        Ok(request) => Some(request),
                        Err(TryRecvError::Empty) => None,
                        Err(TryRecvError::Disconnected) => break,
                    }
                } else {
                    match request_rx.recv() {
                        Ok(request) => Some(request),
                        Err(_) => break,
                    }
                };
                match request {
                    Some(AiScanRequest::Shutdown) => break,
                    Some(request) => scanner.handle_request(request),
                    None => scanner.tick(ACTIVE_TICK),
                }
            }
            scanner.shutdown();
        };
        let thread = std::thread::Builder::new().name("mail-ai-scan".into()).spawn(run).map_err(|error| format!("The AI scanner thread could not start: {error}"))?;
        Ok(Self { requests, replies, stop, finished, retired: false, mail, thread: Some(thread) })
    }

    /// The scanner of a Gmail account: its store and attachment cache in the
    /// account's private folder, its mail on the account's own client, its
    /// models on the AI Hub GPUs.
    pub fn for_gmail(accounts: &AccountConfigStore, email: &str, client: &GmailClient, wake: Option<WakeUi>) -> Result<Self, String> {
        let (db_path, mailboxes_dir) = (accounts.ai_scan_db_path_for(email), accounts.mailboxes_dir());
        let cache = Arc::new(AttachmentCache::for_account(accounts, email));
        let mail: Arc<dyn ScanMailSource> = Arc::new(GmailScanSource::new(client));
        Self::spawn(Some(mail.clone()), move |emit| ThreeStageScanner::new(AiScannerStore::open(&db_path)?, mailboxes_dir, mail, cache, Arc::new(HubFleetBackend), emit), wake)
    }

    /// Queue a request without waiting. A request that does not fit, or
    /// that finds the scanner gone, comes back: keep it and send it again on
    /// a later frame.
    pub fn send(&self, request: AiScanRequest) -> Result<(), AiScanRequest> {
        self.requests.try_send(request).map_err(|error| match error {
            TrySendError::Full(request) | TrySendError::Disconnected(request) => request,
        })
    }

    /// The next reply, if one is there.
    pub fn poll(&self) -> Option<AiScanReply> {
        self.replies.try_recv().ok()
    }

    /// The mail request the scanner has on the wire ends now, and no other
    /// is made: the thread cannot sit in one while it is asked to end.
    fn end_mail(&self) {
        if let Some(mail) = &self.mail {
            mail.shutdown();
        }
    }

    /// End the thread at its next step, without waiting for it: its mail
    /// request in flight is cancelled at once, and a running scan is left
    /// paused with its spreadsheet saved. What still waits in the queue is
    /// not handled.
    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.requests.try_send(AiScanRequest::Shutdown);
        self.end_mail();
    }

    /// Tell the thread to end once it has handled what is queued, a last
    /// save of the person's edits included, and cancel its mail request in
    /// flight. Nothing waits here; `retire` and `shutdown_and_join` say how
    /// the end is heard of.
    pub fn wind_down(&mut self) {
        if std::mem::replace(&mut self.retired, true) {
            return;
        }
        // The end is queued before the mail is cut, so that the thread finds it when its request returns.
        if self.requests.try_send(AiScanRequest::Shutdown).is_err() {
            // The queue is full: the thread stops at its next step instead.
            self.stop.store(true, Ordering::Relaxed);
        }
        self.end_mail();
    }

    /// `wind_down`, for a caller that looks again later: the flag is raised
    /// when the thread has ended and let go of the store, the spreadsheets
    /// and the attachments.
    pub fn retire(mut self) -> Arc<AtomicBool> {
        self.wind_down();
        self.finished.clone()
    }

    /// `wind_down`, then wait for the thread's end: when this returns, the
    /// last spreadsheet is saved, a running scan is recorded as paused, and
    /// the store and the attachments are no longer in use, so they can be
    /// deleted. The wait is as long as what is queued plus one step of a
    /// scan, with no mail request in it. It is for a background thread (the
    /// sign-out) and for the app's last event; never for a frame.
    pub fn shutdown_and_join(mut self) {
        self.wind_down();
        if let Some(thread) = self.thread.take() {
            // A scanner that panicked has ended too.
            let _ = thread.join();
        }
    }
}

impl Drop for AiScanWorker {
    fn drop(&mut self) {
        if self.retired {
            return;
        }
        // A full queue cannot hold this back: the flag is read at every step, and the closed channel ends a sleep.
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai_scanner::{
        engine::testkit::{invoice_mail, plain_mail, Rig},
        templates::QueryTemplateId,
        workbook_bridge::MailboxBook,
        ScanRunStatus,
    };
    use std::{sync::atomic::AtomicUsize, time::Instant};

    #[test]
    fn worker_thread_scans_on_request_and_never_blocks_its_caller() {
        let rig = Arc::new(Rig::new(
            "ai-scan-worker",
            vec![invoice_mail("inv-a", "2023-05-14", "Hetzner Online GmbH", "INV-1", "100.00", "21.00", "121.00"), plain_mail("lunch", "2023-04-04", "Alice <alice@company.example>", "Lunch?")],
        ));
        let wakes = Arc::new(AtomicUsize::new(0));
        let worker = {
            let (rig, wakes) = (rig.clone(), wakes.clone());
            AiScanWorker::spawn(Some(rig.mail.clone()), move |emit| Ok(rig.build(1, emit)), Some(Box::new(move || {
                wakes.fetch_add(1, Ordering::Relaxed);
            }))).unwrap()
        };
        let until = |what: &str, mut seen: Box<dyn FnMut(&AiScanReply) -> bool>| {
            let started = Instant::now();
            loop {
                match worker.poll() {
                    Some(reply) if seen(&reply) => break,
                    Some(_) => {}
                    None => {
                        assert!(started.elapsed() < Duration::from_secs(20), "no reply: {what}");
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
            }
        };
        let spec = rig.spec(QueryTemplateId::Invoices, "all of 2023", true);
        assert!(worker.send(AiScanRequest::CreateMailbox { spec, start_immediately: true }).is_ok());
        let mut rows = 0;
        until(
            "the scan completes",
            Box::new(move |reply| match reply {
                AiScanReply::WorkbookUpdated { links, .. } => {
                    rows = links.len();
                    false
                }
                AiScanReply::Progress { status: ScanRunStatus::Completed, progress, .. } => {
                    assert_eq!((rows, progress.matched, progress.not_matched), (1, 1, 1), "the sheet reached the UI before the scan was reported done");
                    true
                }
                _ => false,
            }),
        );
        assert!(wakes.load(Ordering::Relaxed) >= 3, "every reply wakes the UI");
        // Asleep between scans, the thread still answers at once.
        assert!(worker.send(AiScanRequest::ListMailboxes).is_ok());
        until("the mailbox list", Box::new(|reply| matches!(reply, AiScanReply::Mailboxes(all) if all.len() == 1 && all[0].status == ScanRunStatus::Completed)));
        // After a shutdown a request comes back to its sender instead of blocking it.
        worker.shutdown();
        let started = Instant::now();
        while worker.send(AiScanRequest::ListMailboxes).is_ok() {
            assert!(started.elapsed() < Duration::from_secs(20), "the scanner thread did not end");
            std::thread::sleep(Duration::from_millis(1));
        }
        // Retiring says when the thread has let go of its files.
        let finished = worker.retire();
        while !finished.load(Ordering::Acquire) {
            assert!(started.elapsed() < Duration::from_secs(20), "the scanner thread never reported its end");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn shutdown_and_join_lands_the_last_save_and_cancels_mail_in_flight() {
        fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
            let started = Instant::now();
            while !done() {
                assert!(started.elapsed() < Duration::from_secs(20), "never happened: {what}");
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        fn start(rig: &Arc<Rig>) -> AiScanWorker {
            let build = rig.clone();
            AiScanWorker::spawn(Some(rig.mail.clone()), move |emit| Ok(build.build(1, emit)), None).unwrap()
        }
        let rig = Arc::new(Rig::new("ai-scan-join", vec![invoice_mail("inv-a", "2023-05-14", "Hetzner Online GmbH", "INV-1", "100.00", "21.00", "121.00")]));
        let (db, attachments) = (rig.dir.path().join("ai-scan.sqlite3"), rig.dir.path().join("attachments"));
        let worker = start(&rig);
        assert!(worker.send(AiScanRequest::CreateMailbox { spec: rig.spec(QueryTemplateId::Invoices, "all of 2023", true), start_immediately: true }).is_ok());
        let (mut sheet, mut id) = (None, String::new());
        wait_until("the scan completes", || match worker.poll() {
            Some(AiScanReply::WorkbookUpdated { workbook, .. }) => {
                sheet = Some(workbook);
                false
            }
            Some(AiScanReply::Progress { mailbox_id, status: ScanRunStatus::Completed, .. }) => {
                id = mailbox_id;
                true
            }
            _ => false,
        });
        // The person's last edit is still in the queue when the app goes: it is on disk when the join returns.
        let mut sheet = sheet.unwrap();
        sheet.sheets[0].cells.iter_mut().find(|cell| cell.pos == (1, 1)).unwrap().input = "Hetzner".into();
        sheet.sheets.retain(|sheet| !sheet.hidden);
        assert!(worker.send(AiScanRequest::SaveUserWorkbook { mailbox_id: id.clone(), workbook: sheet }).is_ok());
        worker.shutdown_and_join();
        assert!(rig.mail.shutdowns() >= 1, "the scanner's mail was told to end");
        let path = AiScannerStore::open(&db).unwrap().get_mailbox(&id).unwrap().unwrap().config.xlsx_path;
        assert_eq!(MailboxBook::load(&path, &id).unwrap().read_range("B2").unwrap(), "2\tHetzner\n");
        // Nothing of the scanner's is in use any more: a sign-out deletes its store and its attachments, and the spreadsheet stays.
        AiScannerStore::remove_db(&db).unwrap();
        AttachmentCache::at_dir(attachments.clone()).remove_all().unwrap();
        assert!(!db.exists() && !attachments.exists() && path.is_file());

        // A scan whose mail server never answers: `shutdown` ends the request on the wire, so the thread ends and leaves the scan paused.
        let rig = Arc::new(Rig::new("ai-scan-join-held", vec![plain_mail("lunch", "2023-04-04", "Alice <alice@company.example>", "Lunch?")]));
        rig.mail.hold();
        let worker = start(&rig);
        assert!(worker.send(AiScanRequest::CreateMailbox { spec: rig.spec(QueryTemplateId::Invoices, "all of 2023", true), start_immediately: true }).is_ok());
        wait_until("a mail request is in flight", || rig.mail.waiting() == 1);
        worker.shutdown();
        assert!(rig.mail.shutdowns() >= 1, "cancelled by the call itself: the thread sat in its request until then");
        worker.shutdown_and_join();
        let mut store = AiScannerStore::open(&rig.dir.path().join("ai-scan.sqlite3")).unwrap();
        let rows = store.list_mailbox_rows().unwrap();
        assert_eq!((rows.len(), rows[0].status, rig.mail.waiting()), (1, ScanRunStatus::Paused, 1), "the scan was left paused, and no other request was made");
    }
}
