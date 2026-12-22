// SPDX-License-Identifier: MIT OR Apache-2.0
//! VT-d legacy structures, coherent walks and 128-bit queued invalidation.
//! See docs/hw-specs/x86-pci-assignment.md, Intel activation.
#![forbid(unsafe_code)]

use super::{
    dmar::{GSTS, TRANSLATION_ENABLED as TE}, engine::{require, wait, Owner},
    firmware::{Kind, Refusal, Unit}, tables::{Mode, Profile, Tables}, Page, Platform,
};
use makepad_os_core::{drv::Mmio, hal::HalError};

const CAP: u32 = 0x08;
const ECAP: u32 = 0x10;
const GCMD: u32 = 0x18;
const RTADDR: u32 = 0x20;
const CCMD: u32 = 0x28;
const FSTS: u32 = 0x34;
const IQH: u32 = 0x80;
const IQT: u32 = 0x88;
const IQA: u32 = 0x90;
const IRTA: u32 = 0xb8;
const ECRSP: u32 = 0x410;
const SRTP: u32 = 1 << 30;
const QIE: u32 = 1 << 26;
const IRE: u32 = 1 << 25;
const SIRTP: u32 = 1 << 24;
const CFI: u32 = 1 << 23;
const POINTERS: u32 = SRTP | SIRTP;
const ACTIVE: u32 = TE | QIE | IRE;

fn enhanced_idle(r: &impl Mmio) -> bool {
    r.r64(CAP) & (1 << 61) == 0 || r.r64(ECRSP) & 0xff == 0
}

pub(super) fn probe(p: &impl Platform, unit: Unit) -> Result<Profile, Refusal> {
    let Kind::Intel { extended } = unit.kind else { return Err(Refusal::Malformed) };
    let r = p.regs();
    let cap = r.r64(CAP);
    let ecap = r.r64(ECAP);
    let status = r.r32(GSTS);
    if cap == u64::MAX || ecap == u64::MAX || cap & (3 << 54) != 3 << 54 || ecap & 11 != 11 {
        return Err(Refusal::Unknown("VT-d needs coherent walks, QI, interrupt remapping and both drains"));
    }
    if extended && ecap & (1 << 4) == 0 {
        return Err(Refusal::Unknown("VT-d extended interrupt mode unsupported"));
    }
    let iotlb = ((ecap >> 8 & 1023) * 16 + 8) as u32;
    if !(0xc0..4096).contains(&iotlb) || r.r64(CCMD) >> 63 != 0 || r.r64(iotlb) >> 63 != 0 {
        return Err(Refusal::Unknown("unverified register invalidation state"));
    }
    if status & !(POINTERS | CFI) != 0 || r.r32(FSTS) != 0 || !enhanced_idle(r)
        || [RTADDR, IRTA, IQA, IQT, IQH].iter().any(|&off| r.r64(off) != 0) {
        return Err(Refusal::Unknown("VT-d firmware state or pending fault"));
    }
    let levels = if cap & (1 << 10) != 0 { 4 } else if cap & (1 << 9) != 0 { 3 }
        else { return Err(Refusal::Unknown("unsupported adjusted address width")); };
    let guest_bits = ((cap >> 16 & 63) as u8 + 1).min(12 + levels * 9);
    if guest_bits < 32 { return Err(Refusal::Malformed); }
    Ok(Profile {
        mode: Mode::Intel { levels, extended, restore_cfi: status & CFI != 0 },
        host_bits: unit.host_bits, guest_bits, requester: unit.requester,
    })
}

// GCMD is write-only. Update one field at a time from the verified stable
// state and never replay either pointer command as an enable bit.
fn change(p: &impl Platform, from: u32, field: u32) -> Result<(), HalError> {
    let r = p.regs();
    require(r.r32(FSTS) == 0 && r.r32(GSTS) & !POINTERS == from && enhanced_idle(r))?;
    let next = from ^ (field & !POINTERS);
    let trigger = field & POINTERS;
    r.w32(GCMD, next | trigger);
    wait(p, || {
        require(r.r32(FSTS) == 0)?;
        let status = r.r32(GSTS);
        Ok(status & !POINTERS == next && status & trigger == trigger)
    })
}

fn irta<B: Page>(tables: &Tables<B>, mode: Mode) -> u64 {
    // One 4 KiB page contains 256 legacy IRTEs. Unused entries stay absent.
    let extended = matches!(mode, Mode::Intel { extended: true, .. });
    tables.irq.pa() | u64::from(extended) << 11 | 7
}

fn valid(r: &impl Mmio, state: u32, root: u64, ir: u64, queue: u64) -> bool {
    r.r32(FSTS) == 0 && r.r32(GSTS) == (state | POINTERS) && r.r64(RTADDR) == root
        && r.r64(IRTA) == ir && r.r64(IQA) == queue
}

fn invalidate<P: Platform>(owner: &mut Owner<P>, state: u32) -> Result<(), HalError> {
    let (p, profile, tables, queue) = owner.parts();
    let base = queue.commands.pa();
    // Global context, global IOTLB with both drains, global IEC. These also
    // cover the root-complex write-buffer flush required on RWBF units.
    queue.submit(p, IQH, IQT, &[[0x11, 0], [0xd2, 0], [4, 0]],
        |status, ticket| [u64::from(ticket) << 32 | 0x65, status],
        || valid(p.regs(), state, tables.root.pa(), irta(tables, profile.mode), base))
}

pub(super) fn enable<P: Platform>(owner: &mut Owner<P>) -> Result<(), HalError> {
    let (p, profile, tables, queue) = owner.parts();
    let r = p.regs();
    if matches!(profile.mode, Mode::Intel { restore_cfi: true, .. }) {
        change(p, CFI, CFI)?;
    }
    r.w64(IQT, 0);
    r.w64(IQA, queue.commands.pa());
    require(r.r64(IQA) == queue.commands.pa() && r.r64(IQT) == 0 && r.r64(IQH) == 0)?;
    change(p, 0, QIE)?;
    r.w64(RTADDR, tables.root.pa());
    require(r.r64(RTADDR) == tables.root.pa())?;
    change(p, QIE, SRTP)?;
    r.w64(IRTA, irta(tables, profile.mode));
    require(r.r64(IRTA) == irta(tables, profile.mode))?;
    change(p, QIE, SIRTP)?;
    invalidate(owner, QIE)?;
    let (p, profile, tables, queue) = owner.parts();
    change(p, QIE, TE)?;
    change(p, QIE | TE, IRE)?;
    require(valid(p.regs(), ACTIVE, tables.root.pa(), irta(tables, profile.mode), queue.commands.pa()))
}

pub(super) fn drain<P: Platform>(owner: &mut Owner<P>) -> Result<(), HalError> {
    invalidate(owner, ACTIVE)
}

pub(super) fn disable<P: Platform>(owner: &mut Owner<P>) -> Result<(), HalError> {
    let (p, profile, tables, queue) = owner.parts();
    let r = p.regs();
    require(valid(r, ACTIVE, tables.root.pa(), irta(tables, profile.mode), queue.commands.pa())
        && r.r64(IQH) == r.r64(IQT))?;
    change(p, ACTIVE, IRE)?;
    change(p, TE | QIE, TE)?;
    change(p, QIE, QIE)?;
    require(r.r64(IQH) == 0)?;
    for reg in [IQT, IQA, RTADDR, IRTA] {
        r.w64(reg, 0);
        require(r.r64(reg) == 0)?;
    }
    if matches!(profile.mode, Mode::Intel { restore_cfi: true, .. }) {
        change(p, 0, CFI)?;
    }
    require(r.r32(FSTS) == 0)
}
