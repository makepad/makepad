//! Firmware mailbox obligations: `makepad_os_core::drv::mailbox::MailboxScheduler` bound to the
//! Apple PMP's RTKit link.
//!
//! The PMP's application endpoint (EP 0x20) is a mandatory-reply endpoint: every request it
//! posts must be answered, and the link must be pumped even while nobody asks, or its outbox
//! fills. The link's runtime service reports each request, reply and service turn here
//! ([`pmp_request`], [`pmp_replied`], [`pmp_serviced`]), and the kernel's one-second loop checks
//! the obligations ([`check`]): a reply that was never sent (the link stopped mid-exchange) or a
//! service that stopped coming is reported once, as a structured timeout with a flight record,
//! instead of surfacing later as wedged firmware.
//!
//! Bookkeeping only: the link keeps its own order of service, and a missed obligation is
//! reported, not acted on. Observed from the first runtime service on, never during bootstrap.

use super::record;
use crate::arch::arm64::Arm64;
use makepad_os_core::drv::mailbox::{EndpointClass, EndpointHandle, EndpointId, EndpointSpec, MailboxScheduler, ReplyTicket};
use makepad_os_core::drv::resources::{DeviceId, Generation};
use makepad_os_core::sync::IrqSpinLock;

/// The PMP coprocessor in flight records.
const PMP: DeviceId = DeviceId(0x0003_0001);

/// Requests are answered inside the service turn that reads them; the one-second loop and every
/// encoded frame pump the link.
const APP: EndpointSpec = EndpointSpec {
    id: EndpointId(0x20),
    class: EndpointClass::MandatoryReply,
    owner: PMP,
    generation: Generation(1),
    reply_capacity: 1,
    reply_timeout_ns: 100_000_000,
    max_service_gap_ns: 5_000_000_000,
};

struct Link {
    scheduler: MailboxScheduler<1, 4>,
    app: Option<EndpointHandle>,
    owed: Option<ReplyTicket>,
}

/// Touched by the one thread that services the link and the loop that checks it.
static LINK: IrqSpinLock<Link, Arm64> = IrqSpinLock::new(Link { scheduler: MailboxScheduler::new(4, 1), app: None, owed: None });

/// An application request arrived: the host owes it a reply.
pub fn pmp_request(now_ns: u64) {
    let mut link = LINK.lock();
    let Link { scheduler, app: Some(app), owed } = &mut *link else { return };
    if owed.is_none() {
        *owed = scheduler.request_reply(app, now_ns).ok();
    }
}

/// The reply to the request went out.
pub fn pmp_replied(now_ns: u64) {
    let mut link = LINK.lock();
    if let Some(ticket) = link.owed.take() {
        let _ = link.scheduler.reply_sent(ticket, now_ns);
    }
}

/// The link's runtime service ran and handled `handled` messages.
pub fn pmp_serviced(handled: u32, now_ns: u64) {
    let mut link = LINK.lock();
    let Link { scheduler, app, .. } = &mut *link;
    match app {
        Some(app) => {
            let _ = scheduler.serviced(app, handled, now_ns);
        }
        None => *app = scheduler.register(APP, now_ns).ok(),
    }
}

/// The link stopped: a reply it still owed becomes uncertain, and nothing is checked again.
pub fn pmp_detached() {
    let mut link = LINK.lock();
    let Some(app) = link.app.take() else { return };
    link.owed = None;
    let detached = link.scheduler.detach(&app);
    drop(link);
    if let Ok(report) = detached {
        if let Some(failure) = report.failure {
            record(failure.flight());
        }
        kprintln!("[mailbox] PMP EP 0x20 detached, {} replies uncertain", report.uncertain_replies);
    }
}

/// Reports each missed obligation once.
pub fn check(now_ns: u64) {
    let Some(failure) = LINK.lock().scheduler.check(now_ns) else { return };
    record(failure.flight());
    kprintln!("[mailbox] PMP EP {:#x}: {:?} since {} ms, {} replies pending: {:?}", failure.endpoint.0, failure.kind,
        failure.since_ns / 1_000_000, failure.pending_replies, failure.driver_error(now_ns));
}
