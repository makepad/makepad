// SPDX-License-Identifier: MIT OR Apache-2.0
//! AMD-Vi unsegmented host table, basic interrupt remapping, and coherent
//! command ring. docs/hw-specs/x86-pci-assignment.md, AMD admission checks.
#![forbid(unsafe_code)]

use super::{
    engine::{require, wait, Owner}, firmware::{record, Kind, Refusal, Unit},
    tables::{Mode, Profile, DID}, Page, Platform, IOMMU_CONTROL as CONTROL,
};
use makepad_os_core::{drv::Mmio, hal::HalError};

const DEVICES: u32 = 0;
const COMMANDS: u32 = 8;
const FEATURES: u32 = 0x30;
const FILTERS: u32 = 0x60;
const HEAD: u32 = 0x2000;
const TAIL: u32 = 0x2008;
const STATUS: u32 = 0x2020;
const RUNNING: u64 = 1 << 4;
const SMI_FILTER: u64 = 1 << 22;
const PROCESS: u64 = 1 << 12;
const ENABLE: u64 = 1;
const RING_SIZE: u64 = 8 << 56; // 256 records, one page

/// A verified family-specific decoder must establish the entry origin and
/// widths, basic unsegmented mode, snooped tables, no exclusion bypass and
/// no restriction on host completion stores. Preserve its idle control word.
/// The hardware card does not yet establish those facts for a real IVHD.
pub(super) struct Layout<'a> {
    pub entries: &'a [u8],
    pub segment: u16,
    pub host_bits: u8,
    pub guest_bits: u8,
    pub off_control: u64,
}

pub(super) fn dedicated<'a>(mut records: &'a [u8], segment: u16, requester: u16, host_bits: &mut u8,
    layout: impl FnOnce(&'a [u8]) -> Result<Layout<'a>, Refusal>) -> Result<(u64, Kind), Refusal> {
    let block = record(&mut records)?;
    if block[0] != 0x10 || !records.is_empty() {
        return Err(Refusal::Unknown("unresolved IVRS hardware or reserved memory records"));
    }
    // Same envelope check as makepad_os_core::acpi. The minimum size does
    // not imply that device entries start at that offset.
    if block.len() < 24 { return Err(Refusal::Malformed); }
    let base = u64::from_le_bytes(block[8..16].try_into().unwrap());
    if base == 0 || base % 4096 != 0 { return Err(Refusal::Malformed); }
    let layout = layout(block)?;
    let [2, lo, hi, 0] = *layout.entries else {
        return Err(Refusal::Unknown("IVHD requires one explicit, unaliased endpoint without firmware policy"));
    };
    if u16::from_le_bytes([lo, hi]) != requester || segment != layout.segment {
        return Err(Refusal::Unknown("IVHD does not cover the requested function"));
    }
    if !(32..=52).contains(&layout.host_bits) || !(32..=48).contains(&layout.guest_bits) {
        return Err(Refusal::Malformed);
    }
    *host_bits = (*host_bits).min(layout.host_bits);
    Ok((base, Kind::Amd { guest_bits: layout.guest_bits, off_control: layout.off_control }))
}

// Only the first four slots have confirmed offsets on the baseline family.
// A locked inactive slot is safe. An unlocked slot can change underneath us.
fn smi_isolated(r: &impl Mmio, requester: u16) -> bool {
    let features = r.r64(FEATURES);
    let exponent = (features >> 18 & 7) as u32;
    if features >> 16 & 3 != 1 || exponent > 2 { return false; }
    (0..1u32 << exponent).all(|i| {
        let slot = r.r32(FILTERS + 8 * i);
        slot != u32::MAX && slot & (1 << 17) != 0 && (slot & (1 << 16) == 0 || slot as u16 != requester)
    })
}

pub(super) fn probe(p: &impl Platform, unit: Unit) -> Result<Profile, Refusal> {
    let Kind::Amd { guest_bits, off_control } = unit.kind else { return Err(Refusal::Malformed) };
    let r = p.regs();
    if off_control & (SMI_FILTER | PROCESS | ENABLE | 4) != SMI_FILTER
        || r.r64(CONTROL) != off_control || !smi_isolated(r, unit.requester) {
        return Err(Refusal::Unknown("unverified AMD-Vi controls or SMI filter"));
    }
    if r.r64(STATUS) != 0 || r.r64(DEVICES) != 0 || r.r64(COMMANDS) != RING_SIZE
        || r.r64(HEAD) != 0 || r.r64(TAIL) != 0 {
        return Err(Refusal::Unknown("AMD-Vi firmware tables, running ring or pending fault"));
    }
    Ok(Profile {
        mode: Mode::Amd { off_control },
        host_bits: unit.host_bits, guest_bits, requester: unit.requester,
    })
}

fn valid(r: &impl Mmio, profile: Profile, root: u64, ring: u64) -> bool {
    let Mode::Amd { off_control } = profile.mode else { return false };
    r.r64(CONTROL) == (off_control | ENABLE | PROCESS) && r.r64(STATUS) == RUNNING
        && r.r64(DEVICES) == (root | 511) && r.r64(COMMANDS) == (ring | RING_SIZE)
        && smi_isolated(r, profile.requester)
}

pub(super) fn enable<P: Platform>(owner: &mut Owner<P>) -> Result<(), HalError> {
    let (p, profile, tables, queue) = owner.parts();
    let Mode::Amd { off_control } = profile.mode else { return Err(HalError::InvalidArg) };
    let r = p.regs();
    r.w64(DEVICES, tables.root.pa() | 511);
    r.w64(COMMANDS, queue.commands.pa() | RING_SIZE);
    require(r.r64(DEVICES) == (tables.root.pa() | 511) && r.r64(COMMANDS) == (queue.commands.pa() | RING_SIZE)
        && r.r64(HEAD) == 0 && r.r64(TAIL) == 0 && r.r64(CONTROL) == off_control)?;
    r.w64(CONTROL, off_control | ENABLE | PROCESS);
    wait(p, || {
        require(r.r64(STATUS) & !RUNNING == 0)?;
        Ok(valid(r, profile, tables.root.pa(), queue.commands.pa()))
    })?;
    drain(owner)
}

pub(super) fn drain<P: Platform>(owner: &mut Owner<P>) -> Result<(), HalError> {
    let (p, profile, tables, queue) = owner.parts();
    let ring = queue.commands.pa();
    let id = u64::from(profile.requester);
    // Device entry, entire host domain including directories, interrupt
    // information, then the store-only, flushing completion wait.
    queue.submit(p, HEAD, TAIL, &[
        [2 << 60 | id, 0],
        [3 << 60 | DID << 32, 0x7fff_ffff_ffff_f003],
        [5 << 60 | id, 0],
    ], |status, ticket| [1 << 60 | status | 5, u64::from(ticket)],
    || valid(p.regs(), profile, tables.root.pa(), ring))
}

pub(super) fn disable<P: Platform>(owner: &mut Owner<P>) -> Result<(), HalError> {
    let (p, profile, tables, queue) = owner.parts();
    let Mode::Amd { off_control } = profile.mode else { return Err(HalError::InvalidArg) };
    let r = p.regs();
    require(valid(r, profile, tables.root.pa(), queue.commands.pa()) && r.r64(HEAD) == r.r64(TAIL))?;
    r.w64(CONTROL, off_control | ENABLE);
    wait(p, || {
        require(r.r64(STATUS) & !RUNNING == 0)?;
        Ok(r.r64(CONTROL) == (off_control | ENABLE) && r.r64(STATUS) == 0)
    })?;
    r.w64(CONTROL, off_control);
    require(r.r64(CONTROL) == off_control && r.r64(STATUS) == 0)?;
    r.w64(COMMANDS, RING_SIZE);
    r.w64(DEVICES, 0);
    require(r.r64(COMMANDS) == RING_SIZE && r.r64(DEVICES) == 0 && r.r64(HEAD) == 0 && r.r64(TAIL) == 0)
}
