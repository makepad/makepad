// ported from N:rustc_errors/src/lib.rs @8d1a764
use crate::next_solver::fulfill::ObligationCause;
use std::sync::{Arc, OnceLock};
use relax_session::sync::Mutex;

thread_local! { static THREAD_EMITTED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) }; }
#[cfg(test)]
thread_local! {
    /// What runs on this thread as a check ends, before it takes its errors (a test's session drain).
    pub(crate) static BEFORE_TAKE: std::cell::Cell<Option<fn(&DiagCtxt)>> = const { std::cell::Cell::new(None) };
}
#[derive(Clone, Debug)]
pub struct Diagnostic { pub cause: ObligationCause, pub message: String }
#[derive(Default)]
pub struct Taken {
    pub errors: Vec<Diagnostic>,
    pub warnings: Vec<Diagnostic>,
    /// The first error the session drained from this check.
    pub drained: Option<Diagnostic>,
}
#[derive(Debug, PartialEq, Eq)]
pub enum Untaken { Delivered, OtherThread(u32), EarlierCopy }
/// `echo`: an error the session has already, emitted by another check (a handle of
/// `into_taintable`: one inference context): the session prints it once (`drain_reported` skips
/// echoes, `err_count` does not count them), and the check that emitted it again takes it as its own
/// (`take_since`, `report_to_buffer`). Without it a body checked a second time (the background check
/// after an ahead check of it, or its own retry once the skipped files loaded) had only "type
/// checking failed due to previous errors", and its real error was reported by nothing.
/// `claimable`: the session's drain delivered it before the check that would take it did (a
/// running program prints new errors while checks run); that check claims it at its take, so it
/// never comes out clean. A row the drain did not deliver is never claimable.
struct Emitted { diagnostic: Diagnostic, thread: u32, delivered: bool, echo: bool, claimable: bool }
/// The thread of an error no check takes (`report_unowned`): conc::thread_id counts from 1.
const UNOWNED: u32 = 0;
#[derive(Default)]
struct DiagCtxtInner {
    errors: Vec<Emitted>,
    warnings: Vec<Emitted>,
    delayed_bugs: Vec<Diagnostic>,
    reported_error: bool,
}

/// The session's diagnostics, shared by every inference context and query.
/// rustc_errors/src/lib.rs:1427: delayed bugs belong to the session, not a query
/// result. A handle made by `into_taintable` is rustc_errors' DiagCtxtHandle with
/// `tainted_with_errors` (lib.rs:279,566-571): every error emitted through it, also a
/// deduplicated one (lib.rs:1362-1371), taints its owner (the InferCtxt).
#[derive(Clone, Default)]
pub struct DiagCtxt {
    // Clean checks only load the cell, even when many workers share this session.
    data: Arc<OnceLock<Mutex<DiagCtxtInner>>>,
    /// Initialized by the first error through this handle, including a duplicate.
    emitted: Option<Arc<OnceLock<Mutex<Vec<(ObligationCause, String)>>>>>,
}
#[derive(Clone, Copy)]
pub struct DiagnosticCheckpoint { errors: usize, warnings: usize }
impl DiagCtxt {
    pub fn checkpoint(&self) -> DiagnosticCheckpoint {
        let Some(data) = self.data.get() else { return DiagnosticCheckpoint { errors: 0, warnings: 0 } };
        let data = data.lock().unwrap();
        DiagnosticCheckpoint { errors: data.errors.len(), warnings: data.warnings.len() }
    }
    fn session(&self) -> &Mutex<DiagCtxtInner> { self.data.get_or_init(Default::default) }
    pub fn err_count(&self) -> usize {
        self.data.get().map_or(0, |d| d.lock().unwrap().errors.iter().filter(|e| !e.echo).count())
    }
    /// A handle on the same session diagnostics with its own taint flag (one check's).
    pub fn into_taintable(&self) -> Self {
        Self { data: self.data.clone(), emitted: Some(Arc::default()) }
    }
    /// The session diagnostics without this handle's taint flag.
    pub fn untainted(&self) -> Self { Self { data: self.data.clone(), emitted: None } }
    pub fn tainted_with_errors(&self) -> bool { self.emitted.as_ref().is_some_and(|t| t.get().is_some()) }
    fn taint(&self) { if let Some(t) = &self.emitted { t.get_or_init(Default::default); } }
    pub fn has_errors(&self) -> bool { self.data.get().is_some_and(|d| d.lock().unwrap().reported_error) }
    pub fn note_reported_error(&self) { self.session().lock().unwrap().reported_error = true; }
    pub fn report(&self, cause: ObligationCause, message: String) {
        self.taint();
        let mut data = self.session().lock().unwrap();
        data.reported_error = true;
        self.emit_error(&mut data.errors, cause, message);
    }
    pub fn report_to_buffer(&self, cause: ObligationCause, message: String) -> Option<Diagnostic> {
        self.taint();
        let mut data = self.session().lock().unwrap();
        data.reported_error = true;
        let index = data.errors.len();
        self.emit_error(&mut data.errors, cause, message);
        if data.errors.len() == index { return None; }
        data.errors[index].delivered = true;
        Some(data.errors[index].diagnostic.clone())
    }
    /// rustc_errors/src/lib.rs (emit_fatal) and rustc_errors/src/fatal.rs:
    /// a fatal diagnostic aborts compilation through the unwinding boundary.
    pub fn fatal(&self, cause: ObligationCause, message: String) -> ! {
        self.report(cause, message.clone());
        std::panic::resume_unwind(Box::new(FatalError(message)));
    }
    pub fn warn(&self, cause: ObligationCause, message: String) {
        Self::emit(&mut self.session().lock().unwrap().warnings, cause, message);
    }
    /// Diagnostics (errors and warnings, also deduplicated ones) this thread has emitted so far:
    /// a check that ran on one thread compares it before and after to know it found nothing.
    pub fn thread_emitted() -> u64 { THREAD_EMITTED.with(|c| c.get()) }
    fn emit(log: &mut Vec<Emitted>, cause: ObligationCause, message: String) {
        Self::emit_as(log, cause, message, crate::conc::thread_id());
    }
    fn emit_as(log: &mut Vec<Emitted>, cause: ObligationCause, message: String, thread: u32) {
        THREAD_EMITTED.with(|c| c.set(c.get() + 1));
        if log.iter().any(|d| d.diagnostic.cause == cause && d.diagnostic.message == message) { return; }
        log.push(Emitted { diagnostic: Diagnostic { cause, message }, thread, delivered: false, echo: false, claimable: false });
    }
    /// An error of no check: rustc reports it while it resolves names, before any inference
    /// context exists, so it taints none. Only the session's drain takes it (no thread is
    /// `UNOWNED`): where it is printed does not depend on which body or signature first asked, on
    /// its thread, for the lazy query that reported it.
    pub fn report_unowned(&self, cause: ObligationCause, message: String) {
        let mut data = self.session().lock().unwrap();
        data.reported_error = true;
        Self::emit_as(&mut data.errors, cause, message, UNOWNED);
    }
    /// [`Self::emit`] of an error: one the session has from another check is this check's too (an
    /// echo of it), once per check.
    fn emit_error(&self, log: &mut Vec<Emitted>, cause: ObligationCause, message: String) {
        let first_here = self.emitted.as_ref().is_some_and(|m| {
            let mut m = m.get().unwrap().lock().unwrap();
            let first = !m.iter().any(|(c, s)| *c == cause && *s == message);
            if first { m.push((cause, message.clone())); }
            first
        });
        let thread = crate::conc::thread_id();
        let same = |d: &Emitted| d.diagnostic.cause == cause && d.diagnostic.message == message;
        // (one this thread has not taken yet comes to this check anyway)
        if first_here && log.iter().any(same) && !log.iter().any(|d| same(d) && d.thread == thread && !d.delivered) {
            THREAD_EMITTED.with(|c| c.set(c.get() + 1));
            log.push(Emitted { diagnostic: Diagnostic { cause, message }, thread, delivered: false, echo: true, claimable: false });
            return;
        }
        Self::emit(log, cause, message);
    }
    pub fn delayed_bug(&self, cause: ObligationCause, message: String) {
        let mut data = self.session().lock().unwrap();
        if !data.delayed_bugs.iter().any(|d| d.cause == cause && d.message == message) {
            data.delayed_bugs.push(Diagnostic { cause, message });
        }
    }
    pub fn drain_reported(&self) -> (Vec<Diagnostic>, Vec<Diagnostic>) {
        let Some(data) = self.data.get() else { return Default::default() };
        let mut data = data.lock().unwrap();
        let mut errors = Vec::new();
        for e in data.errors.iter_mut().filter(|e| !e.delivered) {
            e.delivered = true;
            e.claimable = e.thread != UNOWNED;
            // The check can claim an echo, but the session prints the error once.
            if !e.echo { errors.push(e.diagnostic.clone()); }
        }
        (errors, Self::take(&mut data.warnings, 0, false))
    }
    /// Body error lists feed JIT stubbing. Capture diagnostics emitted on this
    /// checking thread; unrelated concurrent bodies keep their own diagnostics.
    pub fn take_since(&self, checkpoint: DiagnosticCheckpoint) -> Taken {
        #[cfg(test)]
        if let Some(hook) = BEFORE_TAKE.with(|h| h.get()) { hook(self); }
        let Some(data) = self.data.get() else { return Taken::default() };
        let mut data = data.lock().unwrap();
        let thread = crate::conc::thread_id();
        let mut taken = Taken::default();
        for e in data.errors[checkpoint.errors..].iter_mut().filter(|e| e.thread == thread) {
            if !e.delivered {
                e.delivered = true;
                taken.errors.push(e.diagnostic.clone());
            } else if e.claimable {
                e.claimable = false;
                taken.drained.get_or_insert_with(|| e.diagnostic.clone());
            }
        }
        taken.warnings = Self::take(&mut data.warnings, checkpoint.warnings, true);
        taken
    }
    /// When this check took no errors, identify the first one its handle emitted and where it went.
    pub fn first_untaken(&self) -> Option<(Diagnostic, Untaken)> {
        // emit_error holds data when it locks emitted. Drop the emitted guard before reading data.
        let (cause, message) = self.emitted.as_ref()?.get()?.lock().unwrap().first()?.clone();
        let data = self.session().lock().unwrap();
        let entry = data.errors.iter().find(|e| e.diagnostic.cause == cause && e.diagnostic.message == message)?;
        let how = if entry.delivered {
            Untaken::Delivered
        } else if entry.thread != crate::conc::thread_id() {
            Untaken::OtherThread(entry.thread)
        } else {
            Untaken::EarlierCopy
        };
        Some((Diagnostic { cause, message }, how))
    }
    fn take(log: &mut [Emitted], start: usize, current_thread: bool) -> Vec<Diagnostic> {
        let thread = crate::conc::thread_id();
        let mut result = Vec::new();
        for item in &mut log[start..] {
            if !item.delivered && (!current_thread || item.thread == thread) {
                item.delivered = true;
                result.push(item.diagnostic.clone());
            }
        }
        result
    }
    /// The delayed bugs not yet turned into errors, taken (a check reports each as an internal
    /// failure instead of ending the session on them).
    pub fn take_delayed(&self) -> Vec<String> {
        let Some(data) = self.data.get() else { return Vec::new() };
        let mut data = data.lock().unwrap();
        std::mem::take(&mut data.delayed_bugs).into_iter().map(|bug| bug.message).collect()
    }
    pub fn flush_delayed(&self) {
        let bugs = {
            let Some(data) = self.data.get() else { return };
            let mut data = data.lock().unwrap();
            let bugs = std::mem::take(&mut data.delayed_bugs);
            if data.reported_error { return; }
            bugs
        };
        if !bugs.is_empty() {
            let mut message = String::new();
            for bug in bugs {
                if !message.is_empty() { message.push('\n'); }
                message.push_str(&bug.message);
            }
            panic!("delayed bug at session end: {message}");
        }
    }
}

#[derive(Debug)]
pub struct FatalError(pub String);

#[cfg(test)]
mod tests {
    use super::*;

    /// A body checked a second time (the background check after an ahead check of it on another
    /// thread, or its own retry): the second check has the error as well, once, and the session
    /// counts and prints it once. Before, the second check had nothing but its taint ("type checking
    /// failed due to previous errors"), and lazy_typeck's background case missed its E0308 (11-06).
    #[test]
    fn a_body_checked_again_has_its_error() {
        let session = DiagCtxt::default();
        let cause = ObligationCause { span: 7, body_id: crate::program::NO_DEF };
        let msg = || "mismatched types [E0308]".to_string();
        // the first check, on a thread of its own, takes its error
        let ahead = session.into_taintable();
        let first = std::thread::scope(|s| s.spawn(|| {
            let at = ahead.checkpoint();
            ahead.report(cause, msg());
            ahead.take_since(at)
        }).join().unwrap());
        assert_eq!(first.errors.len(), 1);
        // the second check, here: the error is its own too, once however often it emits it
        let again = session.into_taintable();
        let at = again.checkpoint();
        again.report(cause, msg());
        again.report(cause, msg());
        let second = again.take_since(at);
        assert_eq!(second.errors.iter().map(|d| (d.cause, d.message.as_str())).collect::<Vec<_>>(), [(cause, "mismatched types [E0308]")]);
        assert!(again.tainted_with_errors());
        // a check's buffered errors (Fcx::err): the same
        let buffered = session.into_taintable();
        assert!(buffered.report_to_buffer(cause, msg()).is_some());
        assert!(buffered.report_to_buffer(cause, msg()).is_none());
        // one error in the session, each copy delivered to its check: nothing printed twice
        assert_eq!(session.err_count(), 1);
        assert!(session.drain_reported().0.is_empty());
        // and a check on the session's own handle keeps the plain dedup
        let at = session.checkpoint();
        session.report(cause, msg());
        assert!(session.take_since(at).errors.is_empty());
    }

    #[test]
    fn a_check_with_no_error_taken_names_its_first_untaken_error() {
        let session = DiagCtxt::default();
        let cause = ObligationCause { span: 7, body_id: crate::program::NO_DEF };
        let first = |check: &DiagCtxt| check.first_untaken().map(|(d, how)| (d.cause, d.message, how));

        let drained = session.into_taintable();
        let at = drained.checkpoint();
        drained.report(cause, "drained first".into());
        drained.report(cause, "drained second".into());
        assert_eq!(session.drain_reported().0.len(), 2, "the session delivers both errors");
        let taken = drained.take_since(at);
        assert!(taken.errors.is_empty(), "the check cannot take a drained error");
        assert_eq!(taken.drained.map(|d| (d.cause, d.message)), Some((cause, "drained first".into())));
        assert!(drained.take_since(at).drained.is_none(), "the first take claims both drained errors");
        assert!(drained.tainted_with_errors(), "draining leaves the check tainted");
        assert_eq!(first(&drained), Some((cause, "drained first".into(), Untaken::Delivered)),
            "the fallback identifies the first error delivered by the session");

        let buffered = session.into_taintable();
        let at = buffered.checkpoint();
        assert!(buffered.report_to_buffer(cause, "buffered".into()).is_some());
        assert!(session.drain_reported().0.is_empty());
        assert!(buffered.take_since(at).drained.is_none(), "an error delivered to a buffer cannot be claimed");

        let shared = session.into_taintable();
        let at = shared.checkpoint();
        let thread = std::thread::scope(|s| s.spawn(|| {
            shared.report(cause, "from another thread".into());
            crate::conc::thread_id()
        }).join().unwrap());
        assert!(shared.take_since(at).errors.is_empty(), "the check cannot take another thread's error");
        assert_eq!(first(&shared), Some((cause, "from another thread".into(), Untaken::OtherThread(thread))),
            "the fallback identifies the emitting thread");
        assert_eq!(session.drain_reported().0.len(), 1);
        assert!(shared.take_since(at).drained.is_none(), "the check cannot claim another thread's drained error");

        session.into_taintable().report(cause, "earlier copy".into());
        let later = session.into_taintable();
        let at = later.checkpoint();
        later.report(cause, "earlier copy".into());
        assert!(later.take_since(at).errors.is_empty(), "the undelivered copy precedes the checkpoint");
        assert_eq!(first(&later), Some((cause, "earlier copy".into(), Untaken::EarlierCopy)),
            "the fallback identifies the earlier check's copy on this thread");
    }
}
