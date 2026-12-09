#![forbid(unsafe_code)]
//! The protocol thread admits runs and coalesces their credit and cancellation.
//! The VM worker alone steps the engines and reads the mounted workspace.
use super::lock;
use crate::supervisor::{AccelHandler, AccelOpenRequest, AccelSink, SendError};
use makepad_agent_vm_proto::AccelEventKind;
use makepad_os_arm64_softvm::{dev::timer::INSNS_PER_TICK_SHIFT, MountedWorkspace, SoftVm};
use makepad_os_arm64_softvm_accel::{
    AccelRequest, AccelSession, AccelStep, AccelTarget, AccelTool, MAX_CONCURRENT_SESSIONS,
};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, Weak};

struct Control {
    sink: AccelSink,
    cancelled: AtomicBool,
    credit: AtomicU32,
}

struct Run {
    control: Arc<Control>,
    session: AccelSession,
    pending: Option<AccelEventKind>,
    waiting_for_credit: bool,
}

#[derive(Default)]
struct Inbox {
    // Includes newly admitted runs until the worker takes ownership of them.
    controls: BTreeMap<u32, Arc<Control>>,
    starts: BTreeMap<u32, Run>,
}

#[derive(Default)]
struct Mail {
    inbox: Mutex<Inbox>,
    new_runs: AtomicBool,
}

struct Handler {
    mail: Weak<Mail>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

pub(super) struct Runner {
    mail: Arc<Mail>,
    active: BTreeMap<u32, Run>,
}

pub(super) fn channel(wake: Arc<dyn Fn() + Send + Sync>) -> (Arc<dyn AccelHandler>, Runner) {
    let mail = Arc::new(Mail::default());
    let handler = Handler { mail: Arc::downgrade(&mail), wake };
    (Arc::new(handler), Runner { mail, active: BTreeMap::new() })
}

impl AccelHandler for Handler {
    fn open(&self, id: u32, request: AccelOpenRequest, sink: AccelSink) -> bool {
        let Some(mail) = self.mail.upgrade() else { return false };
        let Some(tool) = AccelTool::from_u8(request.tool) else { return false };
        let req = AccelRequest {
            tool,
            cwd_ino: request.cwd_ino,
            args: request.args,
            targets: request.targets.into_iter().map(|t| AccelTarget { ino: t.ino, display: t.display }).collect(),
            stdin_is_tty: request.stdin_is_tty,
            stdout_is_tty: request.stdout_is_tty,
            stdin_is_pipe_or_file: request.stdin_is_pipe_or_file,
            locale: request.locale,
            has_external_ignore_cfg: request.has_external_ignore_cfg,
        };
        let Ok(session) = AccelSession::start_with_credit(req, request.initial_credit) else { return false };
        let mut inbox = lock(&mail.inbox);
        if let Some(previous) = inbox.controls.get(&id) {
            // A guest may already have reused an id whose Done was queued
            // while the worker was still retiring the old engine.
            if previous.sink.is_open() {
                return false;
            }
            previous.cancelled.store(true, Ordering::Release);
        } else if inbox.controls.len() >= MAX_CONCURRENT_SESSIONS {
            return false;
        }
        let control = Arc::new(Control { sink, cancelled: AtomicBool::new(false), credit: AtomicU32::new(0) });
        inbox.controls.insert(id, control.clone());
        let old = inbox.starts.insert(id, Run { control, session, pending: None, waiting_for_credit: false });
        mail.new_runs.store(true, Ordering::Release);
        drop(inbox);
        drop(old);
        (self.wake)();
        true
    }

    fn credit(&self, id: u32, bytes: u32) {
        let Some(mail) = self.mail.upgrade() else { return };
        let control = lock(&mail.inbox).controls.get(&id).cloned();
        if let Some(control) = control {
            let _ = control.credit.try_update(Ordering::AcqRel, Ordering::Acquire, |n| Some(n.saturating_add(bytes)));
            (self.wake)();
        }
    }

    fn cancel(&self, id: u32) {
        let Some(mail) = self.mail.upgrade() else { return };
        let mut inbox = lock(&mail.inbox);
        if let Some(control) = inbox.controls.remove(&id) {
            control.cancelled.store(true, Ordering::Release);
        }
        let discarded = inbox.starts.remove(&id);
        drop(inbox);
        drop(discarded);
        (self.wake)();
    }
}

enum Next {
    Runnable,
    Waiting,
    Ended,
}

impl Run {
    fn step(&mut self, workspace: &mut MountedWorkspace<'_>, fuel: &mut u64) -> Next {
        if self.control.cancelled.load(Ordering::Acquire) {
            return Next::Ended;
        }
        let credit = self.control.credit.swap(0, Ordering::AcqRel);
        if credit > 0 {
            self.session.add_credit(credit);
            self.waiting_for_credit = false;
        }
        if self.waiting_for_credit {
            return Next::Waiting;
        }
        let event = match self.pending.take() {
            Some(event) => event,
            None => match self.session.step(workspace, fuel) {
                AccelStep::NeedMoreFuel => return Next::Runnable,
                AccelStep::WaitingForCredit => {
                    self.waiting_for_credit = true;
                    return Next::Waiting;
                }
                AccelStep::Stdout(data) => AccelEventKind::Stdout(data),
                AccelStep::Stderr(data) => AccelEventKind::Stderr(data),
                AccelStep::Done(code) => AccelEventKind::Done(code),
                AccelStep::Fallback(_) => AccelEventKind::Fallback,
            },
        };
        match self.control.sink.send(event.clone()) {
            Ok(()) if matches!(event, AccelEventKind::Done(_) | AccelEventKind::Fallback) => Next::Ended,
            Ok(()) => Next::Runnable,
            Err(SendError::Full) => {
                self.pending = Some(event);
                Next::Waiting
            }
            Err(SendError::Closed | SendError::TooLarge) => Next::Ended,
        }
    }
}

impl Runner {
    /// There is no capacity notification from a full supervisor queue. The
    /// VM worker uses a short timed wait in WFI until it can send again.
    pub(super) fn retry_pending(&self) -> bool {
        self.active.values().any(|run| run.pending.is_some())
    }

    /// Returns true while an engine has immediate work.
    pub(super) fn step(&mut self, vm: &mut SoftVm, remaining: &mut u64) -> bool {
        if self.mail.new_runs.swap(false, Ordering::AcqRel) {
            let starts = std::mem::take(&mut lock(&self.mail.inbox).starts);
            self.active.extend(starts);
        }
        if self.active.is_empty() {
            return false;
        }
        let mut workspace = vm.workspace_vfs();
        // Share the slice with the CPU, which must be able to consume
        // output and issue credit even with every accelerator slot in use.
        let initial = *remaining;
        let share = initial / (self.active.len() as u64 + 1);
        let mut runnable = false;
        self.active.retain(|id, run| {
            let mut fuel = share;
            let next = run.step(&mut workspace, &mut fuel);
            *remaining -= share - fuel;
            match next {
                Next::Waiting => true,
                Next::Runnable => {
                    runnable = true;
                    true
                }
                Next::Ended => {
                    let mut inbox = lock(&self.mail.inbox);
                    if inbox.controls.get(id).is_some_and(|control| Arc::ptr_eq(control, &run.control)) {
                        inbox.controls.remove(id);
                    }
                    false
                }
            }
        });
        // The timer counts this work at the board's normal rate. Retired
        // guest instructions are counted only by the CPU.
        let work = initial - *remaining + u64::from(vm.cpu.insn_tick_rem);
        vm.cpu.virtual_ticks = vm.cpu.virtual_ticks.wrapping_add(work >> INSNS_PER_TICK_SHIFT);
        vm.cpu.insn_tick_rem = (work & ((1 << INSNS_PER_TICK_SHIFT) - 1)) as u8;
        runnable
    }
}
