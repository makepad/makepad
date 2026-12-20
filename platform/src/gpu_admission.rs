//! The device-wide GPU admission ledger (KERNELS.md §5.3).
//!
//! Every live document on the device (a VJ deck, a Motion layer, a preview,
//! a thumbnail renderer) reserves the GPU memory its frame plan needs —
//! render targets including depth, history and accumulation, kernel buffers —
//! *before* it allocates anything. The ledger sums every reservation against
//! one device budget and one per-document budget, so a document whose plan
//! does not fit is refused (or queued by its host) with a message, instead
//! of the device running out of memory mid-frame for every document at once.
//!
//! It also caps one submission: a command buffer's draw count and the bytes
//! it touches, so a long export is split into bounded submissions rather than
//! handing the driver one unbounded batch.
//!
//! Cx owns the admission client. The HAL reports actual device usage after submitted
//! allocations; new reservations remain charged locally until that report acknowledges
//! their epoch. Admission reads this cached state, never the HAL pipe. The reported
//! bytes include other sessions and unowned allocations. Like any asynchronous device
//! snapshot, this is planning admission, not a driver-enforced allocation guarantee.
//! Reservations are RAII; dropping a document or reservation returns its planned bytes.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fmt;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use crate::hardware_budgets::HardwareBudgets;

/// The limits the ledger admits against. Until a host sets its own, they follow the hardware
/// ([`GpuBudget::from_hardware`]: the device's working set, its per-document and per-submission
/// shares); the device budget is set from the device when the backend knows it (Metal's
/// recommended working set).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuBudget {
    /// All documents together.
    pub device_bytes: u64,
    /// One document.
    pub document_bytes: u64,
    /// Bytes one submission may read or write.
    pub submission_bytes: u64,
    /// Draw (or dispatch) calls in one submission.
    pub submission_draws: u64,
}

/// The budget of a device that has not reported its size.
impl Default for GpuBudget {
    fn default() -> Self {
        Self {
            device_bytes: 4 << 30,
            document_bytes: 1 << 30,
            submission_bytes: 2 << 30,
            submission_draws: 1 << 20,
        }
    }
}

impl GpuBudget {
    /// The admission limits of [`HardwareBudgets`].
    pub fn from_hardware(budgets: &HardwareBudgets) -> Self {
        Self {
            device_bytes: budgets.gpu_device_bytes,
            document_bytes: budgets.gpu_document_bytes,
            submission_bytes: budgets.gpu_submission_bytes,
            submission_draws: budgets.gpu_submission_draws,
        }
    }
}

/// Why the ledger refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GpuRefusal {
    /// A size computation overflowed (a hostile or broken plan).
    Overflow(String),
    /// The document's own budget would be exceeded.
    Document {
        document: String,
        wanted: u64,
        held: u64,
        limit: u64,
    },
    /// The device budget would be exceeded (all documents together).
    Device {
        document: String,
        wanted: u64,
        in_use: u64,
        limit: u64,
    },
    /// One submission is over its caps: split it.
    Submission {
        bytes: u64,
        draws: u64,
        budget: GpuBudget,
    },
}

impl fmt::Display for GpuRefusal {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let mib = |b: &u64| *b as f64 / (1u64 << 20) as f64;
        match self {
            Self::Overflow(m) => write!(f, "GPU size overflow: {m}"),
            Self::Document { document, wanted, held, limit } => write!(
                f,
                "{document}: {:.1} MiB more would bring it to {:.1} MiB, over its {:.1} MiB GPU budget",
                mib(wanted),
                mib(&held.saturating_add(*wanted)),
                mib(limit)
            ),
            Self::Device { document, wanted, in_use, limit } => write!(
                f,
                "{document}: {:.1} MiB does not fit, {:.1} of the device's {:.1} MiB are in use",
                mib(wanted),
                mib(in_use),
                mib(limit)
            ),
            Self::Submission { bytes, draws, budget } => write!(
                f,
                "submission of {draws} draws / {:.1} MiB is over the cap ({} draws / {:.1} MiB): split it",
                mib(bytes),
                budget.submission_draws,
                mib(&budget.submission_bytes)
            ),
        }
    }
}

impl std::error::Error for GpuRefusal {}

/// Bytes of one render target: `width` x `height` x `layers` texels of
/// `bytes_per_texel`, with `mips` levels (1 for none), all checked. The
/// frame plan sums these for every attachment, depth, history and
/// accumulation target before asking the ledger.
pub fn target_bytes(
    width: u64,
    height: u64,
    layers: u64,
    bytes_per_texel: u64,
    mips: u32,
) -> Result<u64, GpuRefusal> {
    let overflow =
        || GpuRefusal::Overflow(format!("{width}x{height}x{layers} x {bytes_per_texel} B"));
    let base = width
        .checked_mul(height)
        .and_then(|v| v.checked_mul(layers))
        .and_then(|v| v.checked_mul(bytes_per_texel))
        .ok_or_else(overflow)?;
    if mips <= 1 {
        return Ok(base);
    }
    // A full chain is at most 4/3 of the base level.
    base.checked_add(base / 3).ok_or_else(overflow)
}

#[derive(Debug)]
struct DocEntry {
    label: String,
    held: u64,
    working: bool,
}

#[derive(Debug)]
struct LedgerState {
    budget: GpuBudget,
    /// The host set the budget ([`GpuLedger::set_budget`]): from then on only the device's size
    /// follows the hardware.
    explicit: bool,
    next_id: u64,
    docs: BTreeMap<u64, DocEntry>,
    reserved: u64,
    device_used: u64,
    reclaim: u64,
    epoch: u64,
    #[cfg(not(target_arch = "wasm32"))]
    submitted_epoch: u64,
    pending: BTreeMap<u64, (u64, u64)>, // epoch -> (document, bytes)
    pending_bytes: u64,
    #[cfg(not(target_arch = "wasm32"))]
    refused: bool,
    pressure: bool,
}

impl LedgerState {
    fn in_use(&self) -> u64 {
        self.device_used
            .saturating_add(self.pending_bytes)
            .max(self.reserved)
            .saturating_add(READBACK_BYTES.load(Ordering::Acquire))
    }
}

/// The admission state of one Cx, accessed through `Cx::gpu_admission`.
#[derive(Debug)]
pub struct GpuLedger {
    state: Rc<RefCell<LedgerState>>,
}

/// One document's registration. Dropping it releases everything the
/// document still holds.
#[derive(Debug)]
pub struct GpuDocument {
    state: Rc<RefCell<LedgerState>>,
    id: u64,
}

/// Bytes admitted for one document. Dropping it gives them back.
#[derive(Debug)]
pub struct GpuReservation {
    state: Rc<RefCell<LedgerState>>,
    doc: u64,
    bytes: u64,
    epoch: u64,
}

/// What the ledger holds right now, for a host's memory panel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuLedgerSnapshot {
    pub budget: GpuBudget,
    pub in_use: u64,
    /// (label, bytes held) per live document, in registration order.
    pub documents: Vec<(String, u64)>,
}

/// Readback accounting is released by the last lease view, possibly on a worker.
#[derive(Debug)]
#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct ReadbackReservation { bytes: u64 }
static READBACK_BYTES: AtomicU64 = AtomicU64::new(0);
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn release_readback_bytes(bytes: u64) { READBACK_BYTES.fetch_sub(bytes, Ordering::AcqRel); }
#[cfg(not(target_arch = "wasm32"))]
impl ReadbackReservation {
    /// Transfer the charge to a HAL token; its final HostBuf release returns these bytes.
    pub(crate) fn transfer(&mut self, bytes: u64) {
        assert!(bytes <= self.bytes);
        self.bytes -= bytes;
    }
    pub(crate) fn split(&mut self, bytes: u64) -> Self {
        assert!(bytes <= self.bytes);
        self.bytes -= bytes;
        Self { bytes }
    }
}
#[cfg(not(target_arch = "wasm32"))]
impl Drop for ReadbackReservation {
    fn drop(&mut self) { release_readback_bytes(self.bytes); }
}

impl GpuLedger {
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn admit_readback(&self, bytes: u64) -> Result<ReadbackReservation, GpuRefusal> {
        let mut state = self.state.borrow_mut();
        let base = state.device_used.saturating_add(state.pending_bytes).max(state.reserved);
        // Reserve atomically across Cx instances; release hooks run on arbitrary threads.
        if let Err(held) = READBACK_BYTES.try_update(Ordering::AcqRel, Ordering::Acquire, |held| {
            let total = held.checked_add(bytes)?;
            base.checked_add(total).filter(|n| *n <= state.budget.device_bytes).map(|_| total)
        }) {
            state.reclaim = state.reclaim.max(bytes);
            // A refused read is memory pressure: yield just as for a document refusal.
            #[cfg(not(target_arch = "wasm32"))] { state.refused = true; }
            return Err(GpuRefusal::Device { document: "readback".into(), wanted: bytes, in_use: base.saturating_add(held), limit: state.budget.device_bytes });
        }
        Ok(ReadbackReservation { bytes })
    }

    pub fn new(budget: GpuBudget) -> Self {
        Self {
            state: Rc::new(RefCell::new(LedgerState {
                budget,
                explicit: false,
                next_id: 0,
                docs: BTreeMap::new(),
                reserved: 0,
                device_used: 0,
                reclaim: 0,
                epoch: 0,
                pending: BTreeMap::new(),
                pending_bytes: 0,
                #[cfg(not(target_arch = "wasm32"))]
                submitted_epoch: 0,
                #[cfg(not(target_arch = "wasm32"))]
                refused: false,
                pressure: false,
            })),
        }
    }

    /// Mark reservations whose allocations are included in this batch. Control-only batches
    /// may refresh usage, but must not acknowledge plans that have not been drawn yet.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn submitted(&self, has_frames: bool) -> u64 {
        let mut state = self.state.borrow_mut();
        if has_frames {
            state.submitted_epoch = state.epoch;
        }
        state.submitted_epoch
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn update(&self, epoch: u64, device_bytes: u64, used_bytes: u64) -> bool {
        let mut state = self.state.borrow_mut();
        let old_room = state.budget.device_bytes.saturating_sub(state.in_use());
        if device_bytes != 0 {
            state.budget.device_bytes = device_bytes;
        }
        state.device_used = used_bytes;
        while state
            .pending
            .first_key_value()
            .is_some_and(|(key, _)| *key <= epoch)
        {
            let (_, (_, bytes)) = state.pending.pop_first().unwrap();
            state.pending_bytes -= bytes;
        }
        let retry =
            state.refused && state.budget.device_bytes.saturating_sub(state.in_use()) > old_room;
        if retry {
            state.refused = false;
        }
        retry
    }

    pub fn budget(&self) -> GpuBudget {
        self.state.borrow().budget
    }

    /// Replace the limits with the host's own: from then on the hardware moves only the device
    /// budget. Existing reservations stay; new ones see the new limits.
    pub fn set_budget(&self, budget: GpuBudget) {
        let mut state = self.state.borrow_mut();
        state.budget = budget;
        state.explicit = true;
    }

    /// Takes the hardware's admission limits: all of them while the host set none, else only the
    /// device's size.
    pub(crate) fn follow_hardware(&self, budgets: &HardwareBudgets) {
        let mut state = self.state.borrow_mut();
        if state.explicit {
            state.budget.device_bytes = budgets.gpu_device_bytes;
        } else {
            state.budget = GpuBudget::from_hardware(budgets);
        }
    }

    /// Whether the person is interacting with what this GPU draws (a drag, an edit, a study
    /// they wait on): the app (or, on a node, its host) sets it, and every GPU user that sizes
    /// its own submissions (compute programs, an app's own GPU core) reads it as it sizes the next
    /// one, keeping each short and one in flight while it holds.
    pub fn set_pressure(&self, pressure: bool) {
        self.state.borrow_mut().pressure = pressure;
    }

    pub fn pressure(&self) -> bool {
        self.state.borrow().pressure
    }

    /// Set only the device-wide byte budget (the backend's measured size).
    pub fn set_device_bytes(&self, device_bytes: u64) {
        self.state.borrow_mut().budget.device_bytes = device_bytes;
    }

    /// Register a document under `label` (shown in refusals and snapshots).
    pub fn register(&self, label: impl Into<String>) -> GpuDocument {
        self.register_kind(label.into(), false)
    }

    /// Transient working memory is bounded by the device envelope, not the
    /// persistent per-document allowance. Pressure asks other clients to yield.
    pub fn register_working_set(&self, label: impl Into<String>) -> GpuDocument {
        self.register_kind(label.into(), true)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn take_reclaim(&self) -> u64 {
        std::mem::take(&mut self.state.borrow_mut().reclaim)
    }

    fn register_kind(&self, label: String, working: bool) -> GpuDocument {
        let mut state = self.state.borrow_mut();
        let id = state.next_id;
        state.next_id += 1;
        state.docs.insert(
            id,
            DocEntry {
                label,
                held: 0,
                working,
            },
        );
        GpuDocument {
            state: self.state.clone(),
            id,
        }
    }

    pub fn snapshot(&self) -> GpuLedgerSnapshot {
        let state = self.state.borrow();
        GpuLedgerSnapshot {
            budget: state.budget,
            in_use: state.in_use(),
            documents: state
                .docs
                .values()
                .map(|d| (d.label.clone(), d.held))
                .collect(),
        }
    }

    /// Whether one submission of `draws` calls touching `bytes` is within
    /// the caps. A caller over them splits the work into several
    /// submissions; it never sends it whole.
    pub fn check_submission(&self, bytes: u64, draws: u64) -> Result<(), GpuRefusal> {
        let budget = self.budget();
        if bytes > budget.submission_bytes || draws > budget.submission_draws {
            return Err(GpuRefusal::Submission {
                bytes,
                draws,
                budget,
            });
        }
        Ok(())
    }
}

impl GpuDocument {
    /// Reserve `bytes` for this document, or refuse without reserving
    /// anything when the document's or the device's budget would be
    /// exceeded.
    pub fn admit(&self, bytes: u64) -> Result<GpuReservation, GpuRefusal> {
        let mut state = self.state.borrow_mut();
        let budget = state.budget;
        let in_use = state.in_use();
        let doc = state.docs.get_mut(&self.id).expect("registered document");
        let working = doc.working;
        let held = doc.held;
        let limit = if working { budget.device_bytes } else { budget.document_bytes };
        let over_doc = held
            .checked_add(bytes)
            .is_none_or(|t| t > limit);
        if over_doc {
            let refusal = GpuRefusal::Document {
                document: doc.label.clone(),
                wanted: bytes,
                held,
                limit,
            };
            return Err(refusal);
        }
        let over_device = in_use
            .checked_add(bytes)
            .is_none_or(|t| t > budget.device_bytes);
        if over_device {
            let refusal = GpuRefusal::Device {
                document: doc.label.clone(),
                wanted: bytes,
                in_use,
                limit: budget.device_bytes,
            };
            if working { state.reclaim = state.reclaim.max(bytes); }
            #[cfg(not(target_arch = "wasm32"))]
            {
                state.refused = true;
            }
            return Err(refusal);
        }
        state.docs.get_mut(&self.id).unwrap().held += bytes;
        state.reserved += bytes;
        state.epoch += 1;
        let epoch = state.epoch;
        state.pending.insert(epoch, (self.id, bytes));
        state.pending_bytes += bytes;
        Ok(GpuReservation {
            state: self.state.clone(),
            doc: self.id,
            bytes,
            epoch,
        })
    }

    /// Bytes this document holds across its live reservations.
    pub fn held(&self) -> u64 {
        self.state.borrow().docs.get(&self.id).map_or(0, |d| d.held)
    }
}

impl Drop for GpuDocument {
    fn drop(&mut self) {
        let mut state = self.state.borrow_mut();
        if let Some(doc) = state.docs.remove(&self.id) {
            state.reserved -= doc.held;
        }
        let mut released = 0;
        state.pending.retain(|_, (doc, bytes)| {
            if *doc == self.id {
                released += *bytes;
                false
            } else {
                true
            }
        });
        state.pending_bytes -= released;
    }
}

impl GpuReservation {
    pub fn bytes(&self) -> u64 {
        self.bytes
    }
}

impl Drop for GpuReservation {
    fn drop(&mut self) {
        let mut state = self.state.borrow_mut();
        if let Some(doc) = state.docs.get_mut(&self.doc) {
            doc.held -= self.bytes;
            state.reserved -= self.bytes;
            crate::thread::SignalToUI::set_ui_signal();
        }
        if let Some((_, bytes)) = state.pending.remove(&self.epoch) {
            state.pending_bytes -= bytes;
        }
    }
}

impl Default for GpuLedger {
    fn default() -> Self {
        Self::new(GpuBudget::default())
    }
}

impl crate::cx::Cx {
    /// The admission ledger, its limits following the device once the backend reported its size
    /// ([`crate::Cx::hardware_budgets`]).
    pub fn gpu_admission(&self) -> &GpuLedger {
        if crate::gpu_info::gpu_working_set_bytes() != 0 {
            self.gpu_admission.follow_hardware(&self.hardware_budgets());
        }
        &self.gpu_admission
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hardware_budgets::{HardwareCaps, PlatformClass};

    fn budgets_for(working_set: u64) -> HardwareBudgets {
        let caps = HardwareCaps { gpu_working_set_bytes: working_set, cpu_cores: 8, ..HardwareCaps::unknown(PlatformClass::Desktop) };
        HardwareBudgets::from_caps(&caps)
    }

    #[test]
    fn the_budget_follows_the_device_until_the_host_sets_its_own() {
        const MIB: u64 = 1 << 20;
        let ledger = GpuLedger::default();
        ledger.follow_hardware(&budgets_for(512 * MIB));
        let small = GpuBudget { device_bytes: 512 * MIB, document_bytes: 128 * MIB, submission_bytes: 256 * MIB, submission_draws: 1 << 20 };
        assert_eq!(ledger.budget(), small, "a 512 MiB GPU kept the flat 1 GiB document and 2 GiB submission caps");
        let doc = ledger.register("deck");
        assert!(matches!(doc.admit(129 * MIB), Err(GpuRefusal::Document { limit, .. }) if limit == 128 * MIB));
        ledger.follow_hardware(&budgets_for(64 << 30));
        assert_eq!((ledger.budget().document_bytes, ledger.budget().submission_bytes), (16 << 30, 32 << 30));
        // An unmeasured device keeps the long-standing defaults.
        ledger.follow_hardware(&budgets_for(0));
        assert_eq!(ledger.budget(), GpuBudget::default());

        // The host's own limits win; the hardware still moves the device's size.
        let host = GpuBudget { device_bytes: 1 << 30, document_bytes: 100 * MIB, submission_bytes: 50 * MIB, submission_draws: 64 };
        ledger.set_budget(host);
        ledger.follow_hardware(&budgets_for(8 << 30));
        assert_eq!(ledger.budget(), GpuBudget { device_bytes: 8 << 30, ..host });
        ledger.set_device_bytes(3 << 30);
        assert_eq!(ledger.budget(), GpuBudget { device_bytes: 3 << 30, ..host }, "set_device_bytes moves only the device budget");
    }
}
