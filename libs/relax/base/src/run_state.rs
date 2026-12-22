//! Native run observers share the compiler's diagnostics. No UI or HAL dependency.
use crate::diag::Diagnostic;
use std::sync::{Arc, OnceLock};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(usize)]
pub enum Phase {
    #[default]
    Resolve,
    Parse,
    Typecheck,
    Codegen,
    Link,
    FirstFrame,
}

impl Phase {
    pub fn name(self) -> &'static str {
        match self {
            Self::Resolve => "resolve",
            Self::Parse => "parse",
            Self::Typecheck => "typecheck",
            Self::Codegen => "codegen",
            Self::Link => "link",
            Self::FirstFrame => "first_frame",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParkedPanic {
    pub id: String,
    pub message: String,
    pub location: String,
    /// the thread that stopped (`main` for the UI thread)
    pub thread: String,
    /// The choices the run's view offers, in its order (a subset of those inspect's panic event
    /// advertises: a retry only on the main thread, where the frame it reruns is the UI's).
    pub choices: Vec<String>,
    /// a restart hands the app's own state to the new run (it supports restarts with state and
    /// the stopped thread is not its UI thread, which must reach its safe point)
    pub keeps_state: bool,
    /// a stale access (code the JIT invalidated was run), not a panic
    pub stale: bool,
}

/// Layout of the same run-state document before and after window handover.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Boot,
    Overlay,
    /// Compilation is waiting for an update to the loader itself.
    Update,
}

/// Where the loader's own update is, as the update view and the boot field say it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HostUpdatePhase {
    #[default]
    Offered,
    Building,
    Restarting,
    Failed,
    CannotBuild,
}

/// The loader's own update: its phase and what cargo said last of its build.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostUpdate {
    pub phase: HostUpdatePhase,
    pub done: u32,
    pub total: u32,
    pub building: String,
    pub waiting: String,
    pub elapsed_secs: u64,
    /// Actionable guidance when `CannotBuild`, or short summary on `Failed`.
    pub detail: String,
}

/// Target-neutral snapshot consumed by native run presenters.
#[derive(Clone, Debug, Default)]
pub struct State {
    pub mode: Mode,
    pub app: String,
    pub phase: Phase,
    pub done: Option<u64>,
    pub total: Option<u64>,
    pub current: String,
    pub warm: bool,
    /// Body checks across the run, including those done alongside compilation.
    pub checked_bodies: u64,
    pub elapsed: f64,
    /// Raw timing inputs; the boot document computes its phase-weighted target.
    pub completed_weight: f64,
    pub phase_weight: f64,
    pub total_weight: f64,
    pub phase_elapsed: f64,
    /// Resolve / parse / typecheck / codegen / link / first-frame timing weights.
    pub phase_weights: [f64; 6],
    pub diagnostics: Arc<[Diagnostic]>,
    pub parked: Option<ParkedPanic>,
    pub domain: String,
    pub can_retry: bool,
    pub can_restart: bool,
    /// The loader's own update, while one is offered or on its way.
    pub host_update: Option<HostUpdate>,
}

#[derive(Clone, Debug)]
pub enum Event {
    Progress {
        domain: Option<u32>,
        phase: Phase,
        done: Option<u64>,
        total: Option<u64>,
        item: String,
    },
    Warm {
        domain: Option<u32>,
        warm: bool,
    },
    Diagnostic {
        domain: Option<u32>,
        record: Diagnostic,
    },
    /// The loader's own library changed: compilation waits for an explicitly accepted update.
    UpdateReady {
        domain: Option<u32>,
        message: String,
    },
    /// Host loader build phase or Cargo progress changed; observers refresh from `reload::host`.
    HostUpdate,
    /// Cold boot detected a stale loader and automatically started rebuilding it
    /// while keeping the boot Ignition Field active (no click required).
    BootUpdating {
        message: String,
    },
    /// The final outcome of a live edit. Only a completely applied patch clears
    /// the previous error; partial edits and restart requests retain the panel.
    Patch {
        domain: Option<u32>,
        applied: bool,
        records: Arc<[Diagnostic]>,
    },
}

static OBSERVER: OnceLock<fn(Event)> = OnceLock::new();

pub fn set_observer(observer: fn(Event)) {
    let _ = OBSERVER.set(observer);
}
pub fn observed() -> bool {
    OBSERVER.get().is_some()
}
pub fn emit(event: Event) {
    if let Some(observer) = OBSERVER.get() {
        observer(event);
    }
}

pub fn progress(
    domain: Option<u32>,
    phase: Phase,
    done: Option<u64>,
    total: Option<u64>,
    item: &str,
) {
    if observed() {
        emit(Event::Progress {
            domain,
            phase,
            done,
            total,
            item: item.into(),
        });
    }
}

pub fn diagnostic(domain: Option<u32>, record: Diagnostic) {
    emit(Event::Diagnostic { domain, record });
}
