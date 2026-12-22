// SPDX-License-Identifier: MIT OR Apache-2.0
//! VM ownership of a single exclusive PCI function. The mapping gate
//! serializes long operations, never a VM or driver mutex.
#![deny(unsafe_op_in_unsafe_fn)]

use super::*;
use crate::dev::pci::passthrough::{self, Device};
use makepad_os_core::hv::{
    HvPciCtl, HvPciInfo, NestedRange, HV_PCI_UNTOUCHED, VCPU_CTL_PCI_QUERY, VCPU_CTL_PCI_CLAIM,
    VCPU_CTL_PCI_COMMAND, VCPU_CTL_PCI_WAIT, VCPU_CTL_PCI_RELEASE,
};

pub(super) const RUNNABLE: u32 = 0;
pub(super) const RETAIN: u32 = 1;
const DETACHED: u32 = 2;

pub(super) const FEATURE: u64 = makepad_os_core::hv::HV_FEAT_PCI_ASSIGN;

pub(super) fn size(op: u32) -> Option<usize> {
    match op {
        VCPU_CTL_PCI_QUERY | VCPU_CTL_PCI_CLAIM => Some(core::mem::size_of::<HvPciInfo>()),
        VCPU_CTL_PCI_COMMAND | VCPU_CTL_PCI_WAIT | VCPU_CTL_PCI_RELEASE => Some(core::mem::size_of::<HvPciCtl>()),
        _ => None,
    }
}

fn sync(slot: &VmSlot) -> Result<(), HalError> {
    slot.npt_generation.fetch_add(1, Ordering::SeqCst);
    flush_nested_osjit(true)
}

fn prepare(slot: &'static VmSlot, index: u32) -> Result<(MappingGuard, Box<Device>), HalError> {
    let mapping = MappingGuard::begin(slot)?;
    mapping.exclude_walkers()?;
    if slot.retirement.load(Ordering::Acquire) != RUNNABLE || slot.vcpus.iter().any(|v| v.vcpu.lock().is_some()) {
        return Err(HalError::AlreadyMapped);
    }
    let (vm_id, slots) = {
        let guard = slot.core.lock();
        let vm = guard.as_ref().ok_or(HalError::NotFound)?;
        if vm.assigned.is_some() || vm.parent.is_some() || !vm.frames.is_empty() {
            return Err(HalError::AlreadyMapped);
        }
        (vm.vm_id, vm.mem_slots)
    };
    let caps = query_caps();
    if caps.features & FEATURE == 0 { return Err(HalError::Unsupported); }
    let mut ram: Vec<NestedRange> = Vec::new();
    let mut npt = slot.nested_table();
    let mut end = 0;
    for mem in slots.iter().flatten() {
        let limit = mem.gpa.checked_add(mem.len).ok_or(HalError::InvalidArg)?;
        if mem.host_va.is_none() || mem.gpa < (1 << 32) && limit > 0xb000_0000 {
            return Err(HalError::InvalidArg);
        }
        end = end.max(limit);
        // SAFETY: private allocations of this unstarted VM only. The gate
        // excludes walkers and the device owner then prevents reclaim.
        let mut ranges = unsafe { npt.private_ram_ranges(&KernelPtMem, mem.gpa, mem.len)? };
        ram.try_reserve(ranges.len()).map_err(|_| HalError::OutOfMemory)?;
        ram.append(&mut ranges);
    }
    if ram.is_empty() { return Err(HalError::InvalidArg); }
    let device = Box::new(Device::prepare(vm_id, index, end, &ram)?);
    drop(ram);
    // SAFETY: exclusive ownership of all BAR pages, no walkers or vCPUs.
    // Preparation has not changed any device state, so rollback is local.
    unsafe {
        npt.map_mmio_ranges(&mut KernelPtMem, &device.mmio, caps.features & HV_FEAT_HUGE_2M != 0, || sync(slot))?;
    }
    Ok((mapping, device))
}

fn claim(vm_id: u32, index: u32, arg: *mut HvPciInfo) -> Result<(), HalError> {
    let slot = vm_slot(vm_id)?;
    let (_mapping, mut device) = match prepare(slot, index) {
        Ok(pair) => pair,
        Err(e) => {
            // Software reservations and every unobserved BAR leaf were
            // rolled back. No command, DMA or interrupt table was published.
            let rejected = HvPciInfo { index, disposition: HV_PCI_UNTOUCHED, ..Default::default() };
            // SAFETY: integer-only ABI record, faultable copy with no locks held.
            unsafe { crate::pal::write_user(arg, &rejected) }.map_err(|_| HalError::InvalidArg)?;
            return Err(e);
        }
    };
    let result = device.activate().and_then(|_| {
        // SAFETY: fully initialized integer-only record. A fault during copy
        // must never publish an unowned assignment or release its RAM.
        unsafe { crate::pal::write_user(arg, &device.info) }.map_err(|_| HalError::InvalidArg)
    });
    if let Err(e) = result {
        slot.retirement.store(RETAIN, Ordering::Release);
        device.quarantine();
        kprintln!("[hv] PCI activation failed for VM {} ({:?}), ownership retained", vm_id, e);
    }
    slot.core.lock().as_mut().ok_or(HalError::NotFound)?.assigned = Some(device);
    result
}

fn release(slot: &'static VmSlot, token: u64) -> Result<(), HalError> {
    let mut device = {
        let mut guard = slot.core.lock();
        let vm = guard.as_mut().ok_or(HalError::NotFound)?;
        if vm.assigned.as_ref().is_none_or(|d| d.info.token != token)
            || slot.retirement.load(Ordering::Acquire) != RUNNABLE {
            return Err(HalError::NotFound);
        }
        // This transition also pins against destroy and freeze if another
        // mapper is active or times out. All failures below run the fence.
        slot.retirement.store(RETAIN, Ordering::Release);
        vm.assigned.take().ok_or(HalError::NotFound)?
    };
    device.stop_waiter();
    let result = (|| {
        let mapping = wait_for_vm(|| match MappingGuard::begin(slot) {
            Err(HalError::AlreadyMapped) => None,
            Err(HalError::NotFound) if slot.state.load(Ordering::Acquire) == SLOT_DESTROYING => None,
            other => Some(other),
        })??;
        mapping.exclude_walkers()?;
        // SAFETY: entry is permanently closed. Withdraw the exact installed
        // ranges and invalidate cached translations before touching the card.
        unsafe { slot.nested_table().revoke_mmio_ranges(&mut KernelPtMem, &device.mmio, || sync(slot))? };
        device.release()
    })();
    if let Err(e) = result {
        device.quarantine();
        kprintln!("[hv] PCI handback failed ({:?}), device and VM memory quarantined", e);
        slot.core.lock().as_mut().ok_or(HalError::NotFound)?.assigned = Some(device);
    } else {
        drop(device);
        slot.retirement.store(DETACHED, Ordering::Release);
    }
    result
}

pub(super) fn control(vm_id: u32, op: u32, arg: *mut u8) -> Result<(), HalError> {
    if matches!(op, VCPU_CTL_PCI_QUERY | VCPU_CTL_PCI_CLAIM) {
        let arg = arg.cast::<HvPciInfo>();
        // SAFETY: the dispatcher checked the integer-only record and size.
        let info = unsafe { crate::pal::read_user(arg) }.map_err(|_| HalError::InvalidArg)?;
        if info != (HvPciInfo { index: info.index, ..Default::default() }) { return Err(HalError::InvalidArg); }
        if op == VCPU_CTL_PCI_CLAIM { return claim(vm_id, info.index, arg); }
        if vm_id != 0 || query_caps().features & FEATURE == 0 { return Err(HalError::Unsupported); }
        let info = passthrough::query(info.index)?;
        // SAFETY: same checked buffer, no locks held across the user copy.
        return unsafe { crate::pal::write_user(arg, &info) }.map_err(|_| HalError::InvalidArg);
    }
    let arg = arg.cast::<HvPciCtl>();
    // SAFETY: as above. Caller values never supply physical routing or addresses.
    let mut ctl = unsafe { crate::pal::read_user(arg) }.map_err(|_| HalError::InvalidArg)?;
    if ctl._pad != 0 || ctl.token == 0 || op != VCPU_CTL_PCI_COMMAND && ctl.value != 0 {
        return Err(HalError::InvalidArg);
    }
    match op {
        VCPU_CTL_PCI_WAIT => {
            ctl.value = passthrough::wait(vm_id, ctl.token)?;
            // SAFETY: checked record. The notification lock was dropped before returning.
            unsafe { crate::pal::write_user(arg, &ctl) }.map_err(|_| HalError::InvalidArg)
        }
        VCPU_CTL_PCI_RELEASE => release(vm_slot(vm_id)?, ctl.token),
        VCPU_CTL_PCI_COMMAND => {
            let slot = vm_slot(vm_id)?;
            let guard = slot.core.lock();
            let device = guard.as_ref().and_then(|vm| vm.assigned.as_ref())
                .filter(|d| d.info.token == ctl.token).ok_or(HalError::NotFound)?;
            if slot.retirement.load(Ordering::Acquire) != RUNNABLE { return Err(HalError::NotFound); }
            device.command(ctl.value)
        }
        _ => Err(HalError::InvalidArg),
    }
}
