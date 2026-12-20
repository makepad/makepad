//! Non-blocking mock fence lifecycle. No live path can emit a descriptor,
//! access a register or claim ownership of a firmware stream.

use crate::dart_group::{GroupError, Trad, TripleTradGroup};
use alloc::sync::Arc;
use makepad_os_apple_core::apple_adt::AdtError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AneError {
    Adt(AdtError),
    MissingDevice,
    InvalidTopology(&'static str),
    Group(GroupError),
    InvalidJob,
    FenceExhausted,
    TargetSpecIncomplete { missing: &'static str },
}

impl From<GroupError> for AneError {
    fn from(error: GroupError) -> Self { Self::Group(error) }
}

/// Logical submission metadata. The test chooses the stream explicitly because
/// H16G's stream roles and descriptor lengths have not been verified.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AneJob {
    pub sid: u8,
    pub td_head_dva: u64,
    pub td_count: u32,
}

/// A sequence number is meaningful only on the transport that issued it.
#[derive(Clone, Debug)]
pub struct Fence {
    owner: Arc<()>,
    sequence: u64,
}

impl PartialEq for Fence {
    fn eq(&self, other: &Self) -> bool {
        self.sequence == other.sequence && Arc::ptr_eq(&self.owner, &other.owner)
    }
}

impl Eq for Fence {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Completion {
    Completed,
    Cancelled,
}

pub trait AneTransport {
    fn submit(&mut self, job: AneJob) -> Result<Fence, AneError>;
    /// Consume a positive completion acknowledgement.
    fn complete(&mut self, fence: &Fence) -> Result<Completion, AneError>;
    /// Success means the cancellation was acknowledged and DMA has stopped.
    fn cancel(&mut self, fence: &Fence) -> Result<Completion, AneError>;
    fn quiesce(&mut self) -> Result<(), AneError>;
}

pub struct MockAneTransport {
    group: TripleTradGroup,
    owner: Arc<()>,
    last_fence: u64,
}

impl MockAneTransport {
    pub fn new(group: TripleTradGroup) -> Self { Self { group, owner: Arc::new(()), last_fence: 0 } }
    pub fn group(&self) -> &TripleTradGroup { &self.group }

    fn retire(&mut self, fence: &Fence, completion: Completion) -> Result<Completion, AneError> {
        if !Arc::ptr_eq(&self.owner, &fence.owner) { return Err(GroupError::InvalidFence.into()); }
        self.group.complete_dma(fence.sequence)?;
        Ok(completion)
    }

    /// Simulate a fault interrupt. The entire group loses DMA ownership certainty.
    pub fn fault(&mut self, trad: Trad, status: u32, iova: u64) -> Result<(), AneError> {
        self.group.inject_fault(trad, status, iova)?;
        self.group.quarantine();
        Ok(())
    }

    /// A timeout or unacknowledged cancel leaves all outstanding pages pinned.
    pub fn timeout(&mut self) { self.group.quarantine(); }
}

impl AneTransport for MockAneTransport {
    fn submit(&mut self, job: AneJob) -> Result<Fence, AneError> {
        if self.group.is_quarantined() { return Err(GroupError::Quarantined.into()); }
        if job.td_count == 0 || !self.group.readable(job.sid, job.td_head_dva) {
            return Err(AneError::InvalidJob);
        }
        let next = self.last_fence.checked_add(1).ok_or(AneError::FenceExhausted)?;
        self.group.begin_dma(next)?;
        self.last_fence = next;
        Ok(Fence { owner: self.owner.clone(), sequence: next })
    }

    fn complete(&mut self, fence: &Fence) -> Result<Completion, AneError> {
        self.retire(fence, Completion::Completed)
    }

    fn cancel(&mut self, fence: &Fence) -> Result<Completion, AneError> {
        self.retire(fence, Completion::Cancelled)
    }

    fn quiesce(&mut self) -> Result<(), AneError> {
        Ok(self.group.quiesce()?)
    }
}

/// Stage-A blockers. No bus, register addresses or fallback transport.
pub struct H16gLiveTransport;

fn incomplete<T>(missing: &'static str) -> Result<T, AneError> {
    Err(AneError::TargetSpecIncomplete { missing })
}

impl H16gLiveTransport {
    pub fn power_on(&mut self) -> Result<(), AneError> {
        incomplete("ANE PMGR chain and reset ownership")
    }

    pub fn configure_fpag(&mut self) -> Result<(), AneError> {
        incomplete("FPAG clock-protection polarity")
    }

    pub fn activate_dart(&mut self) -> Result<(), AneError> {
        incomplete("DAPF ordering relative to TTBR/TCR and stream enable")
    }

    pub fn configure_sid10(&mut self) -> Result<(), AneError> {
        incomplete("SID 10 boot ownership and DART versus DAPF bypass policy")
    }

    pub fn vote_pmp(&mut self) -> Result<(), AneError> {
        incomplete("PMP ANE0 vote ownership and operating points")
    }

    pub fn encode_td(&self, _job: AneJob) -> Result<(), AneError> {
        incomplete("H16G TD fields, chaining and address bindings")
    }
}

impl AneTransport for H16gLiveTransport {
    fn submit(&mut self, _job: AneJob) -> Result<Fence, AneError> {
        incomplete("H16G TD/TQ transport, doorbell and coherency")
    }

    fn complete(&mut self, _fence: &Fence) -> Result<Completion, AneError> {
        incomplete("H16G completion and IRQ acknowledgement")
    }

    fn cancel(&mut self, _fence: &Fence) -> Result<Completion, AneError> {
        incomplete("H16G cancellation and DMA idle acknowledgement")
    }

    fn quiesce(&mut self) -> Result<(), AneError> {
        incomplete("H16G shutdown and DMA quiescence")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dart_group::MockMmioBus;
    use crate::topology::{test_topology, VM_BASE};
    use apple_dart::{layout::t8110, IoProt, DART_PAGE_SIZE};

    const JOB: AneJob = AneJob { sid: 11, td_head_dva: VM_BASE, td_count: 1 };
    const PA: u64 = 0x80000;

    fn mock() -> MockAneTransport {
        let mut group = TripleTradGroup::new(&test_topology(), MockMmioBus::default());
        group.map_page(JOB.sid, VM_BASE, PA, IoProt::RO).unwrap();
        group.map_page(JOB.sid, VM_BASE + DART_PAGE_SIZE, PA + DART_PAGE_SIZE, IoProt::WO).unwrap();
        MockAneTransport::new(group)
    }

    #[test]
    fn only_valid_readable_heads_get_fences_and_each_retires_once() {
        let mut transport = mock();
        for bad in [
            AneJob { td_count: 0, ..JOB }, AneJob { sid: 10, ..JOB },
            AneJob { td_head_dva: VM_BASE + DART_PAGE_SIZE, ..JOB },
            AneJob { td_head_dva: VM_BASE + 2 * DART_PAGE_SIZE, ..JOB },
        ] {
            assert_eq!(transport.submit(bad), Err(AneError::InvalidJob));
        }
        let a = transport.submit(JOB).unwrap();
        let b = transport.submit(JOB).unwrap();
        assert_eq!((a.sequence, b.sequence), (1, 2));
        assert_eq!(transport.cancel(&b), Ok(Completion::Cancelled));
        assert_eq!(transport.complete(&b), Err(AneError::Group(GroupError::InvalidFence)));
        assert_eq!(transport.complete(&a), Ok(Completion::Completed));
        assert!(!transport.group().can_warm_kexec());
        transport.quiesce().unwrap();
        assert!(transport.group().can_warm_kexec());
    }

    #[test]
    fn a_foreign_fence_cannot_release_an_active_buffer() {
        let mut transport = mock();
        let local = transport.submit(JOB).unwrap();
        let foreign = mock().submit(JOB).unwrap();
        assert_eq!(local.sequence, foreign.sequence);
        assert_ne!(local, foreign);
        assert_eq!(transport.complete(&foreign), Err(AneError::Group(GroupError::InvalidFence)));
        assert_eq!(transport.cancel(&foreign), Err(AneError::Group(GroupError::InvalidFence)));
        assert_eq!(transport.quiesce(), Err(AneError::Group(GroupError::DmaActive)));
        assert!(transport.group().is_pinned(PA));
    }

    #[test]
    fn fault_and_timeout_leave_dma_unresolved() {
        for fault in [true, false] {
            let mut transport = mock();
            let fence = transport.submit(JOB).unwrap();
            if fault {
                let status = t8110::ERROR_FLAG | t8110::ERROR_NO_PTE | (11 << t8110::ERROR_STREAM_SHIFT);
                transport.fault(Trad::Bwr, status, VM_BASE).unwrap();
                assert_eq!(transport.group().faults()[2].unwrap().raw, status);
            } else {
                transport.timeout();
            }
            let err = AneError::Group(GroupError::Quarantined);
            assert_eq!(transport.cancel(&fence), Err(err));
            assert_eq!(transport.submit(JOB), Err(err));
            assert_eq!(transport.quiesce(), Err(err));
            assert!(transport.group().is_pinned(PA));
            assert!(!transport.group().can_warm_kexec());
        }
    }

    #[test]
    fn every_live_operation_fails_closed() {
        let mut live = H16gLiveTransport;
        let fence = mock().submit(JOB).unwrap();
        for result in [
            live.power_on(), live.configure_fpag(), live.activate_dart(), live.configure_sid10(),
            live.vote_pmp(), live.encode_td(JOB), live.submit(JOB).map(drop),
            live.complete(&fence).map(drop), live.cancel(&fence).map(drop), live.quiesce(),
        ] {
            assert!(matches!(result, Err(AneError::TargetSpecIncomplete { missing }) if !missing.is_empty()));
        }
    }
}
