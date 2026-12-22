// SPDX-License-Identifier: MIT OR Apache-2.0
//! Exclusive PCI GPU handoff. Hardware facts and outstanding platform
//! qualifications are in docs/hw-specs/x86-pci-assignment.md.
//! A prepared owner holds only software reservations. Once activated the
//! VM must retain the owner and all guest RAM through a successful release.
#![deny(unsafe_op_in_unsafe_fn)]

use super::*;
use crate::arch::x86_64::{self, iommu, KLock};
use crate::sched::{self, futex::futex_wait};
use core::sync::atomic::AtomicU64;
use makepad_os_core::{
    abi::PhysMemKind, hal::PhysAddr, hv::{HvPciInfo, NestedRange, HV_MAX_VMS, HV_PCI_IRQ_BITS},
    pci::{assignment, reset::{self, Reset}}, safe_hw::poll_bounded,
};

/// An epoch transition and the first software reservation exclude each other.
/// The count includes failed handbacks, not just running machines.
static OWNERS: AtomicU32 = AtomicU32::new(0);
const TRANSITION: u32 = u32::MAX;

pub(crate) struct KexecGuard;

pub(crate) fn begin_kexec() -> Option<KexecGuard> {
    OWNERS.compare_exchange(0, TRANSITION, Ordering::AcqRel, Ordering::Acquire).ok().map(|_| KexecGuard)
}

impl Drop for KexecGuard {
    fn drop(&mut self) { OWNERS.store(0, Ordering::Release); }
}

/// Device MMIO must be positively identified. Reserved RAM and holes in an
/// incomplete firmware map are insufficient, even with a programmed BAR.
pub(super) fn isolated_at_boot(i: usize, found: &[Function], ecam: &McfgInfo, bi: &BootInfo) -> bool {
    let f = &found[i];
    let d = &f.desc;
    if d.class != PCI_CLASS_DISPLAY || d.addr.func != 0 || f.bridge.is_some() { return false; }
    let Some(parent) = f.parent.map(|p| &found[p as usize]) else { return false };
    if !assignment::qualified_handoff(bi.boot_flags, &parent.desc, d, f.cfg.read32(0x2c))
        || assignment::check_endpoint(&f.cfg, d).is_err()
        || parent.parent.is_some() || parent.desc.addr.segment != d.addr.segment
        || found.iter().enumerate().any(|(j, other)| i != j && other.desc.addr.segment == d.addr.segment
            && (other.desc.addr.bus == d.addr.bus || other.parent == f.parent)) {
        return false;
    }
    let map = crate::mm::memory_map(bi);
    for b in &d.bars {
        if b.flags & PCI_BAR_IO != 0 || b.size == 0 { continue; }
        let Some(end) = b.phys.checked_add(b.size) else { return false };
        let overlaps = |base: u64, size: u64| size != 0 && base < end && base.saturating_add(size) > b.phys;
        if b.phys == 0 || end > 1 << x86_64::phys_addr_bits().min(52) || b.flags & PCI_BAR_UNASSIGNED != 0
            || bi.fb.present != 0 && overlaps(bi.fb.phys_base, bi.fb.size)
            || ecam.entries[..ecam.count].iter().any(|w| overlaps(w.base, w.len()))
            || !map.iter().any(|r| r.kind == PhysMemKind::Mmio as u32 && r.base <= b.phys
                && r.base.checked_add(r.len).is_some_and(|limit| limit >= end))
            || map.iter().any(|r| r.kind != PhysMemKind::Mmio as u32 && overlaps(r.base, r.len))
            || found.iter().enumerate().any(|(j, other)| i != j && other.desc.bars.iter()
                .any(|o| o.flags & PCI_BAR_IO == 0 && overlaps(o.phys, o.size))) {
            return false;
        }
    }
    true
}

struct Signal {
    /// Serializes waiter consumption against token replacement. The ISR
    /// touches only the atomic words and always targets the boot core.
    token: KLock<u64>,
    pending: AtomicU32,
    seq: AtomicU32,
}

const _: () = assert!(idt::MSIX_VECTORS == HV_PCI_IRQ_BITS);
static SIGNALS: [Signal; HV_MAX_VMS] = [const { Signal {
    token: KLock::new(0), pending: AtomicU32::new(0), seq: AtomicU32::new(0),
} }; HV_MAX_VMS];
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

impl Signal {
    fn wake(&self) {
        self.seq.fetch_add(1, Ordering::Release);
        futex_wake(&self.seq, u32::MAX);
    }

    fn set(&self, token: u64) {
        {
            let mut active = self.token.lock();
            self.pending.store(0, Ordering::Release);
            *active = token;
        }
        self.wake();
    }
}

fn on_msix(ctx: u32) {
    let signal = &SIGNALS[ctx as usize / HV_PCI_IRQ_BITS];
    if signal.pending.fetch_or(1 << (ctx % u32::BITS), Ordering::Release) == 0 { signal.wake(); }
}

/// No lifetime pin spans the blocking wait. The stable notification word
/// outlives the VM and a stale waiter cannot consume its successor's bits.
pub(crate) fn wait(vm_id: u32, token: u64) -> Result<u32, HalError> {
    let signal = SIGNALS.get(vm_id.wrapping_sub(1) as usize).ok_or(HalError::NotFound)?;
    loop {
        let seq = signal.seq.load(Ordering::Acquire);
        {
            let active = signal.token.lock();
            if token == 0 || *active != token { return Err(HalError::NotFound); }
            let bits = signal.pending.swap(0, Ordering::AcqRel);
            if bits != 0 { return Ok(bits); }
        }
        futex_wait(&signal.seq, seq, None);
    }
}

// Request only after source masking, remapping invalidations and write
// drainage. The boot APIC dispatches this below every MSI-X priority class.
static DRAIN: AtomicU32 = AtomicU32::new(0);

pub(crate) fn on_drain() {
    let _ = DRAIN.compare_exchange(1, 2, Ordering::Release, Ordering::Relaxed);
}

fn drain_handlers() -> Result<(), HalError> {
    // At most one outstanding fence. An earlier IPI cannot acknowledge a
    // later barrier. A failed drain prevents reuse of the affected vectors.
    let mut sent = false;
    poll_bounded(time::monotonic_ns, 2_000_000_000, 10_000_000, || {
        if !sent && DRAIN.compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire).is_ok() {
            sent = true;
            apic::send_ipi(0, idt::VEC_PCI_DRAIN);
        }
        Ok((sent && DRAIN.compare_exchange(2, 0, Ordering::AcqRel, Ordering::Acquire).is_ok()).then_some(()))
    }, sched::yield_now).map_err(|_| HalError::Io)
}

struct Group {
    card: &'static Function,
    root: &'static Function,
    parked: bool,
    vectors: Vec<u8>,
}

impl Drop for Group {
    fn drop(&mut self) {
        for &vector in &self.vectors { idt::unregister_msix(vector); }
        self.root.state.lock().leased = false;
        self.card.state.lock().leased = false;
        OWNERS.fetch_sub(1, Ordering::Release);
    }
}

fn resolve(index: u32) -> Result<(&'static Function, &'static Function), HalError> {
    let card = function(index)?;
    if !card.assignable { return Err(HalError::Unsupported); }
    Ok((card, function(card.parent.ok_or(HalError::Unsupported)?)?))
}

fn idle(index: u32, card: &Function, s: &DeviceState) -> Result<bool, HalError> {
    let parked = !s.awake && power_state(&card.cfg, card.pm_cap) == 3;
    // Previously opened functions require a confirmed D3hot handoff. A
    // host WC alias and the guest's UC mapping cannot safely coexist.
    if s.leased || card.claimed.load(Ordering::Acquire) && !parked
        || s.bars.iter().flatten().any(|b| b.2)
        || IRQS.iter().any(|h| h.owner.load(Ordering::Acquire) >> 16 == index + 1) {
        return Err(HalError::AlreadyMapped);
    }
    assignment::check_endpoint(&card.cfg, &card.desc)?;
    Ok(parked)
}

fn route(root: &Function, card: &Function) -> Result<(Reset, u8), HalError> {
    if power_state(&root.cfg, root.pm_cap) != 0 { return Err(HalError::Unsupported); }
    assignment::check_root(&root.cfg, &card.desc)?;
    let apic = apic::device_irq_target().and_then(|id| u8::try_from(id).ok()).ok_or(HalError::Unsupported)?;
    // GB202's WPR2 lifetime crosses FLR. Require a bus reset whenever
    // assigning NVIDIA hardware rather than assuming an engine can be reused.
    let interval = reset::bridge_assertion_us(&root.desc).filter(|_| functions().iter().any(|f| {
        let d = &f.desc;
        d.vendor_id == PCI_VENDOR_INTEL && d.class == 6 && d.subclass == 0
            && d.addr == PciAddr::new(root.desc.addr.segment, 0, 0, 0)
    }));
    let reset = Reset::select(&card.cfg, card.desc.vendor_id == PCI_VENDOR_NVIDIA, interval)?;
    reset.check_port(&root.cfg)?;
    Ok((reset, apic))
}

fn description(index: u32, card: &Function, ram_end: u64) -> Result<HvPciInfo, HalError> {
    let high = makepad_os_core::hv::shared_frame_aperture(ram_end, x86_64::phys_addr_bits().min(48))
        .ok_or(HalError::Unsupported)?;
    Ok(HvPciInfo {
        index, device: assignment::layout(&card.desc, high)?,
        subsystem: card.cfg.read32(0x2c), ..Default::default()
    })
}

/// No wake, BAR sizing, reset or remapping writes during a scheduler probe.
/// The full checks run again under ownership on the actual VM.
pub(crate) fn query(index: u32) -> Result<HvPciInfo, HalError> {
    let (card, root) = resolve(index)?;
    let info = {
        let state = card.state.lock();
        // An opened host driver can park later. Only existing WC aliases
        // permanently rule out the UC mapping. Claim checks the live owner.
        if state.leased || state.bars.iter().flatten().any(|b| b.2) { return Err(HalError::AlreadyMapped); }
        description(index, card, 0)?
    };
    {
        let guard = root.state.lock();
        if guard.leased { return Err(HalError::AlreadyMapped); }
        route(root, card)?;
    }
    iommu::candidate(&card.desc, &[root.desc])?;
    Ok(info)
}

impl Group {
    fn reserve(index: u32) -> Result<Self, HalError> {
        let (card, root) = resolve(index)?;
        let parked = {
            let mut s = card.state.lock();
            let parked = idle(index, card, &s)?;
            OWNERS.try_update(Ordering::AcqRel, Ordering::Acquire,
                |n| (n < HV_MAX_VMS as u32).then(|| n + 1)).map_err(|_| HalError::AlreadyMapped)?;
            s.leased = true;
            parked
        };
        let mut guard = root.state.lock();
        if guard.leased {
            drop(guard);
            card.state.lock().leased = false;
            OWNERS.fetch_sub(1, Ordering::Release);
            return Err(HalError::AlreadyMapped);
        }
        guard.leased = true;
        Ok(Self { card, root, parked, vectors: Vec::new() })
    }
}

/// All resources here belong to the VM even on a failed hardware operation.
/// The outer mapping gate serializes activation, command and handback.
pub(crate) struct Device {
    group: Group,
    signal: &'static Signal,
    domain: iommu::Domain,
    reset: Reset,
    pub(crate) info: HvPciInfo,
    pub(crate) mmio: Vec<NestedRange>,
}

impl Device {
    pub(crate) fn prepare(vm_id: u32, index: u32, ram_end: u64, ram: &[NestedRange]) -> Result<Self, HalError> {
        let slot = vm_id.wrapping_sub(1) as usize;
        let signal = SIGNALS.get(slot).ok_or(HalError::NotFound)?;
        let mut group = Group::reserve(index)?;
        let (card, root) = (group.card, group.root);
        let (reset, apic) = route(root, card)?;
        let mut info = description(index, card, ram_end)?;
        let mut mmio = Vec::new();
        assignment::direct_ranges(&card.desc, |i, r| {
            mmio.push(NestedRange {
                gpa: info.device.bars[i].phys + r.start,
                hpa: PhysAddr(card.desc.bars[i].phys + r.start),
                len: r.end - r.start,
            });
            Ok(())
        })?;
        for i in 0..usize::from(card.desc.msix_table_size).min(HV_PCI_IRQ_BITS) {
            let ctx = (slot * HV_PCI_IRQ_BITS + i) as u32;
            let Some(vector) = idt::register_msix(on_msix, ctx) else { break };
            group.vectors.push(vector);
        }
        if group.vectors.is_empty() || mmio.is_empty() { return Err(HalError::NoSpace); }
        let domain = iommu::candidate(&card.desc, &[root.desc])?.prepare(ram, apic, &group.vectors)?;
        info.vectors = group.vectors.len() as u32;
        info.token = NEXT_TOKEN.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map_err(|_| HalError::NoSpace)?;
        Ok(Self { group, signal, domain, reset, info, mmio })
    }

    pub(crate) fn command(&self, value: u32) -> Result<(), HalError> {
        if value & !u32::from(PCI_CMD_MEM_SPACE | PCI_CMD_BUS_MASTER) != 0 { return Err(HalError::InvalidArg); }
        let f = self.group.card;
        let command = value as u16 | PCI_CMD_INTX_DISABLE;
        f.cfg.write32(PCI_COMMAND, u32::from(command));
        if f.cfg.read16(PCI_COMMAND) != command { return Err(HalError::Io); }
        Ok(())
    }

    fn silence(&self) -> Result<u64, HalError> {
        let f = self.group.card;
        stop_bus_master(f)?;
        self.command(u32::from(PCI_CMD_MEM_SPACE))?;
        let ctrl = u16::from(f.desc.msix_cap) + 2;
        let masked = (f.cfg.read16(ctrl) | MSIX_CTRL_FUNCTION_MASK) & !MSIX_CTRL_ENABLE;
        f.cfg.write16(ctrl, masked);
        if f.cfg.read16(ctrl) != masked || f.desc.msi_cap != 0
            && f.cfg.read16(u16::from(f.desc.msi_cap) + 2) & MSI_CTRL_ENABLE != 0 {
            return Err(HalError::Io);
        }
        let mut s = f.state.lock();
        if s.msix_table_va == 0 { s.msix_table_va = map_msix_table(f)?; }
        else { mask_msix_table(f, s.msix_table_va); }
        for i in 0..u64::from(f.desc.msix_table_size) {
            let at = s.msix_table_va + i * u64::from(MSIX_ENTRY_LEN) + u64::from(MSIX_ENTRY_VECTOR_CTRL);
            // SAFETY: map_msix_table checked the complete table, including this control word.
            if unsafe { (at as *const u32).read_volatile() } != MSIX_ENTRY_CTRL_MASKED { return Err(HalError::Io); }
        }
        Ok(s.msix_table_va)
    }

    fn reset_and_verify(&self) -> Result<(), HalError> {
        let f = self.group.card;
        self.reset.run(&f.cfg, Some(&self.group.root.cfg), |us| time::delay_ns(us * 1000))?;
        assignment::check_endpoint(&f.cfg, &f.desc)?;
        assignment::check_root(&self.group.root.cfg, &f.desc)?;
        if f.cfg.read32(0x2c) != self.info.subsystem || describe(&f.cfg, f.desc.addr) != f.desc {
            return Err(HalError::Io);
        }
        Ok(())
    }

    pub(crate) fn activate(&mut self) -> Result<(), HalError> {
        let f = self.group.card;
        f.claimed.store(true, Ordering::Release);
        wake_locked(self.info.index, f, &mut f.state.lock())?;
        assignment::check_endpoint(&f.cfg, &f.desc)?;
        self.silence()?;
        self.reset_and_verify()?;
        let table = self.silence()?;
        self.domain.enable()?;
        for i in 0..self.group.vectors.len() {
            let (address, data) = self.domain.message(i)?;
            if !write_vector(table, i as u16, address, data) { return Err(HalError::Io); }
        }
        self.signal.set(self.info.token);
        let ctrl = u16::from(f.desc.msix_cap) + 2;
        let enabled = (f.cfg.read16(ctrl) | MSIX_CTRL_ENABLE) & !MSIX_CTRL_FUNCTION_MASK;
        f.cfg.write16(ctrl, enabled);
        if f.cfg.read16(ctrl) != enabled { return Err(HalError::Io); }
        self.command(0)
    }

    pub(crate) fn stop_waiter(&self) { self.signal.set(0); }

    /// Keep the group, interrupt slots and VM memory pinned even if this
    /// best-effort fence succeeds. The VM's CPU mapping state is uncertain.
    pub(crate) fn quarantine(&mut self) {
        self.stop_waiter();
        let _ = stop_bus_master(self.group.card);
        let _ = self.domain.block();
    }

    /// The caller has stopped guest entry and revoked all guest BARs. Even a
    /// failed stop must attempt to withdraw the remapper's authorizations.
    pub(crate) fn release(&mut self) -> Result<(), HalError> {
        let silent = self.silence();
        let blocked = self.domain.block();
        silent?;
        blocked?;
        drain_handlers()?;
        self.reset_and_verify()?;
        self.silence()?;
        self.command(0)?;
        self.domain.detach()?;
        let f = self.group.card;
        if self.group.parked { park_locked(f, &mut f.state.lock())?; }
        f.claimed.store(false, Ordering::Release);
        Ok(())
    }
}

/// Bound the self-test before it enters the PAL's blocking wait.
#[cfg(feature = "selftest")]
pub(crate) fn await_test_irq(vm_id: u32) -> Result<(), HalError> {
    let signal = SIGNALS.get(vm_id.wrapping_sub(1) as usize).ok_or(HalError::NotFound)?;
    poll_bounded(time::monotonic_ns, 2_000_000_000, 10_000_000, || {
        Ok((signal.pending.load(Ordering::Acquire) != 0).then_some(()))
    }, sched::yield_now).map_err(|_| HalError::Io)
}

/// Exercise the physical vector path with a boot-CPU IPI only. No PCI
/// configuration or remapper register participates in this rehearsal.
#[cfg(feature = "selftest")]
pub(crate) fn check_interrupt(vm_id: u32) -> Result<(), HalError> {
    let n = vm_id.checked_sub(1).ok_or(HalError::InvalidArg)? as usize;
    let signal = SIGNALS.get(n).ok_or(HalError::InvalidArg)?;
    let token = NEXT_TOKEN.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .map_err(|_| HalError::NoSpace)?;
    let vector = idt::register_msix(on_msix, (n * HV_PCI_IRQ_BITS + 1) as u32).ok_or(HalError::NoSpace)?;
    signal.set(token);
    apic::send_ipi(0, vector);
    drain_handlers()?;
    let bits = signal.pending.load(Ordering::Acquire);
    let ok = bits == 2 && wait(vm_id, token) == Ok(2);
    signal.set(0);
    if !idt::unregister_msix(vector) || !ok || wait(vm_id, token).is_ok() { return Err(HalError::Io); }
    Ok(())
}
