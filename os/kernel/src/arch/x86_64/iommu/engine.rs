// SPDX-License-Identifier: MIT OR Apache-2.0
//! One owner and one queue per dedicated unit, from probe through handback.
//! Register protocols follow docs/hw-specs/x86-pci-assignment.md.
#![forbid(unsafe_code)]

use super::{amd, firmware::{Kind, Refusal, Unit}, intel, tables::{Mode, Pool, Profile, Tables, PAGE}, Page, Platform};
use core::sync::atomic::{fence, Ordering};
use makepad_os_core::{
    drv::Mmio, hal::HalError, hv::NestedRange, pci::PciDeviceDesc, safe_hw::{poll_bounded, PollError},
};

pub(super) fn wait(p: &impl Platform, mut step: impl FnMut() -> Result<bool, HalError>) -> Result<(), HalError> {
    // Match the VM drain budget. The iteration limit also bounds a failed
    // platform clock. A timeout never authorizes reclamation.
    poll_bounded(|| p.now_ns(), 2_000_000_000, 10_000_000,
        || step().map(|done| done.then_some(())).map_err(|_| PollError::BusFault),
        || p.spin()).map_err(|_| HalError::Io)
}

pub(super) fn require(ok: bool) -> Result<(), HalError> {
    if ok { Ok(()) } else { Err(HalError::Io) }
}

pub(super) struct Queue<B> {
    pub commands: B,
    completion: B,
    tail: usize,
}

impl<B: Page> Queue<B> {
    /// Each transaction starts with an empty ring and ends with a fenced
    /// status write. A fetched command (even an empty queue) is not a drain.
    pub fn submit<P: Platform<Block = B>>(&mut self, p: &P, head: u32, tail: u32, commands: &[[u64; 2]],
        finish: impl FnOnce(u64, u32) -> [u64; 2], healthy: impl Fn() -> bool) -> Result<(), HalError> {
        let regs = p.regs();
        require(healthy() && regs.r64(head) == self.tail as u64 && regs.r64(tail) == self.tail as u64
            && commands.len() + 1 < PAGE as usize / 16)?;
        let ticket = (self.tail / 16 + 1) as u32;
        self.completion.write(0, 0);
        let done = finish(self.completion.pa(), ticket);
        for &[low, high] in commands.iter().chain(core::iter::once(&done)) {
            self.commands.write(self.tail, low);
            self.commands.write(self.tail + 8, high);
            self.tail = (self.tail + 16) % PAGE as usize;
        }
        // Coherent memory. Publish all table and command stores first.
        fence(Ordering::SeqCst);
        regs.w64(tail, self.tail as u64);
        wait(p, || {
            require(healthy() && regs.r64(tail) == self.tail as u64)?;
            Ok(self.completion.read(0) == u64::from(ticket) && regs.r64(head) == self.tail as u64)
        })?;
        fence(Ordering::SeqCst);
        require(healthy())
    }
}

fn probe(p: &impl Platform, unit: Unit) -> Result<Profile, Refusal> {
    match unit.kind {
        Kind::Intel { .. } => intel::probe(p, unit),
        Kind::Amd { .. } => amd::probe(p, unit),
    }
}

pub(crate) struct Candidate<P> {
    platform: P,
    unit: Unit,
    profile: Profile,
    device: PciDeviceDesc,
}

impl<P: Platform> Candidate<P> {
    pub(super) fn new(platform: P, unit: Unit, device: &PciDeviceDesc) -> Result<Self, Refusal> {
        let profile = probe(&platform, unit)?;
        Ok(Self { platform, unit, profile, device: *device })
    }

    /// The caller pins these checked private RAM runs across assignment and
    /// all failure paths. A failure here hasn't published any host address.
    pub(crate) fn prepare(self, ram: &[NestedRange], apic: u8, vectors: &[u8]) -> Result<Domain<P>, HalError> {
        if vectors.len() > usize::from(self.device.msix_table_size) { return Err(HalError::InvalidArg); }
        let pool = Pool::new(&self.platform, &self.device, self.profile, ram)?;
        let tables = Tables::build(&pool, self.profile, ram, apic, vectors)?;
        let queue = Queue { commands: pool.alloc(0)?, completion: pool.alloc(0)?, tail: 0 };
        Ok(Domain { state: State::Prepared, owner: Some(Owner { tables, queue, candidate: self }) })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State { Prepared, Live, Blocked, Quarantined, Detached }

pub(super) struct Owner<P: Platform> {
    pub tables: Tables<P::Block>,
    pub queue: Queue<P::Block>,
    candidate: Candidate<P>,
}

impl<P: Platform> Owner<P> {
    pub fn parts(&mut self) -> (&P, Profile, &Tables<P::Block>, &mut Queue<P::Block>) {
        (&self.candidate.platform, self.candidate.profile, &self.tables, &mut self.queue)
    }
}

pub(crate) struct Domain<P: Platform> {
    state: State,
    owner: Option<Owner<P>>,
}

impl<P: Platform> Domain<P> {
    pub(crate) fn message(&self, index: usize) -> Result<(u64, u32), HalError> {
        require(matches!(self.state, State::Prepared | State::Live))?;
        self.owner.as_ref().ok_or(HalError::NotMapped)?.tables.message(index)
    }

    pub(crate) fn enable(&mut self) -> Result<(), HalError> {
        require(self.state == State::Prepared)?;
        let owner = self.owner.as_mut().ok_or(HalError::NotMapped)?;
        let candidate = &owner.candidate;
        require(probe(&candidate.platform, candidate.unit) == Ok(candidate.profile))?;
        self.state = State::Quarantined;
        fence(Ordering::SeqCst);
        match candidate.profile.mode {
            Mode::Intel { .. } => intel::enable(owner)?,
            Mode::Amd { .. } => amd::enable(owner)?,
        }
        self.state = State::Live;
        Ok(())
    }

    /// Stop the endpoint and mask its interrupts before withdrawal. The
    /// caller still drains APIC handlers and resets the device after success.
    pub(crate) fn block(&mut self) -> Result<(), HalError> {
        match self.state {
            State::Prepared | State::Blocked | State::Detached => return Ok(()),
            State::Quarantined => return Err(HalError::Io),
            State::Live => {}
        }
        self.state = State::Quarantined;
        let owner = self.owner.as_mut().ok_or(HalError::NotMapped)?;
        owner.tables.withdraw();
        fence(Ordering::SeqCst);
        match owner.candidate.profile.mode {
            Mode::Intel { .. } => intel::drain(owner)?,
            Mode::Amd { .. } => amd::drain(owner)?,
        }
        self.state = State::Blocked;
        Ok(())
    }

    /// Only after reset and verification may this function regain identity
    /// DMA. Any uncertain operation permanently retains the unit and pages.
    pub(crate) fn detach(&mut self) -> Result<(), HalError> {
        match self.state {
            State::Detached => return Ok(()),
            State::Prepared => {}
            State::Live | State::Quarantined => return Err(HalError::Io),
            State::Blocked => {
                self.state = State::Quarantined;
                let owner = self.owner.as_mut().ok_or(HalError::NotMapped)?;
                match owner.candidate.profile.mode {
                    Mode::Intel { .. } => intel::disable(owner)?,
                    Mode::Amd { .. } => amd::disable(owner)?,
                }
            }
        }
        self.state = State::Detached;
        self.owner = None;
        Ok(())
    }
}

impl<P: Platform> Drop for Domain<P> {
    fn drop(&mut self) {
        if !matches!(self.state, State::Prepared | State::Detached) {
            // Even a blocked unit can still fetch directory entries. Never
            // release the claim or the backing on a failed or skipped detach.
            core::mem::forget(self.owner.take());
        }
    }
}
