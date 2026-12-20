//! A session's ordered completion requests. Markers in the submission queue
//! assign fences. Replies run after leaving the GPU bridge.
#![forbid(unsafe_code)]

use makepad_hal::completion::{Completion, CompletionReply};
use makepad_hal::{session::{Session, HOST}, window_kind, Id};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

/// A HAL splash may attach before it draws. Its successor and the resident
/// desktop both have to supply a completed front.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ScreenHandoff {
    Splash,
    Application(u32),
    Desktop,
}

impl ScreenHandoff {
    pub(super) fn candidate(s: &Session, boot: u32, native: bool, occupied: bool) -> Option<Self> {
        if s.id == HOST || s.closing { return None }
        if boot != 0 {
            return if s.id == boot { (!occupied).then_some(Self::Splash) } else { Some(Self::Application(boot)) };
        }
        (native && !occupied && s.privileged && s.parent == 0).then_some(Self::Desktop)
    }

    pub(super) fn matches(self, s: &Session, window: Id, size: (u32, u32), mode: (u32, u32)) -> bool {
        if size != mode { return false }
        if self != Self::Desktop { return true }
        // Keep the scanout target consistent with remote_input::present_desktop.
        s.windows.get(s.id, window).is_ok_and(|w| {
            matches!(w.val.kind & 0xff, window_kind::NORMAL | window_kind::CHROMELESS) && w.val.parent.is_none()
        })
    }

    /// The window to hand over: one that has shown a frame and fits the display, the one that
    /// asked before first. It is looked up from the windows each time. A request made only as
    /// a frame completes is lost while the display cannot take it, and with both buffers of
    /// the window shown no other frame completes.
    pub(super) fn asking(
        self, s: &Session, mode: (u32, u32), before: Option<Id>, shown: impl Iterator<Item = (Id, (u32, u32))>,
    ) -> Option<Id> {
        let mut first = None;
        for (id, size) in shown {
            if !self.matches(s, id, size, mode) { continue }
            if before == Some(id) { return before }
            first = first.or(Some(id));
        }
        first
    }

    /// Claim the first-frame notification only after selection succeeds.
    /// A nonzero session also needs waking to retire the HAL splash.
    pub(super) fn finish(self, boot: &AtomicU32, armed: &AtomicBool) -> Option<u32> {
        match self {
            Self::Splash => None,
            Self::Application(sid) => boot.compare_exchange(sid, 0, Ordering::AcqRel, Ordering::Acquire).ok(),
            Self::Desktop => armed.swap(false, Ordering::AcqRel).then_some(0),
        }
    }
}

#[derive(Default)]
pub(super) struct FrameCompletions {
    queued: VecDeque<CompletionReply>,
    submitted: VecDeque<(u64, CompletionReply)>,
}

impl FrameCompletions {
    pub(super) fn request(&mut self, notify: Arc<dyn Fn() + Send + Sync>) -> Completion {
        let (completion, reply) = CompletionReply::new(notify);
        self.queued.push_back(reply);
        completion
    }

    pub(super) fn submitted(&mut self, fence: u64) {
        let reply = self.queued.pop_front().expect("completion marker without a request");
        self.submitted.push_back((fence, reply));
    }

    pub(super) fn awaiting_fence(&self) -> bool {
        !self.submitted.is_empty()
    }

    pub(super) fn resolve(&mut self, completed: u64) {
        while self.submitted.front().is_some_and(|(fence, _)| *fence <= completed) {
            let (_, reply) = self.submitted.pop_front().unwrap();
            reply.send(Ok(None));
        }
    }

    pub(super) fn fail(&mut self, reason: &str) {
        for reply in self.submitted.drain(..).map(|(_, r)| r).chain(self.queued.drain(..)) {
            reply.send(Err(reason.into()));
        }
    }
}
