//! S2 stage-1 MMU and TLB tests. The device and boot tests in
//! `s2_dev_tests` share the small runners at the top of this file.
use crate::{
    bus::PL011_BASE,
    cpu::{
        mmu::{canonical_page, AccessKind, TlbEntry},
        REG_SP,
    },
    ram::PageSlot,
    test_asm::*,
    *,
};
use core::sync::atomic::AtomicBool;

pub(super) const RUN: AtomicBool = AtomicBool::new(false);
pub(super) const HLT: u32 = 0xd440_0000;
const TABLES: u64 = RAM_BASE + 0x10_0000;
const DATA: u64 = RAM_BASE + 0x20_0000;
const AF: u64 = 1 << 10;
const NG: u64 = 1 << 11;
const EL0: u64 = 1 << 6;
const RO: u64 = 1 << 7;
const PXN: u64 = 1 << 53;
const UXN: u64 = 1 << 54;
const TCR39: u64 = 25 | (25 << 16) | (2 << 30) | (2 << 32);
const TCR48: u64 = 16 | (16 << 16) | (2 << 30) | (2 << 32);
const HIGH39: u64 = 0xffff_ff80_0000_0000;
// Attr0 Device-nGnRE, Attr1 Normal write-back, Attr2 Normal non-cacheable.
const MAIR: u64 = 0x44_ff_04;
const TTBR0: SysReg = (3, 0, 2, 0, 0);
const TTBR1: SysReg = (3, 0, 2, 0, 1);
const TCR: SysReg = (3, 0, 2, 0, 2);

pub(super) fn vm() -> SoftVm { SoftVm::new(SoftVmConfig::for_tests(RAM_MIN)).unwrap() }
fn ldr(rt: u8, rn: u8) -> u32 { scaled(Transfer::LdrX, rt, rn, 0) }
fn str_x(rt: u8, rn: u8) -> u32 { scaled(Transfer::StrX, rt, rn, 0) }
fn page(pa: u64, attrs: u64) -> u64 { pa | 3 | AF | attrs }
fn block(pa: u64, attrs: u64) -> u64 { pa | 1 | AF | attrs }

pub(super) fn words(v: &mut SoftVm, pa: u64, program: &[u32]) {
    for (i, &word) in program.iter().enumerate() {
        v.ram.try_write_u32(pa + 4 * i as u64, word).unwrap();
    }
}

pub(super) fn run_at(v: &mut SoftVm, pc: u64, budget: u64) -> StepOutcome {
    (v.cpu.halted, v.cpu.pc) = (false, pc);
    v.run(budget, &RUN)
}

pub(super) fn execute(v: &mut SoftVm, word: u32) -> StepOutcome {
    words(v, RAM_BASE, &[word, HLT]);
    run_at(v, RAM_BASE, 256)
}

pub(super) fn one(v: &mut SoftVm, word: u32) {
    assert_eq!(execute(v, word), StepOutcome::Halted, "instruction {word:08x}");
}

pub(super) fn trap(v: &mut SoftVm, word: u32, ec: u8, iss: u32) {
    assert_eq!(execute(v, word), StepOutcome::Trapped { ec, iss, pc: RAM_BASE }, "instruction {word:08x}");
}

/// A same-EL data abort from `LDR X2, [X1]` (or `STR`) at `va`, with FAR = `va`.
fn data_fault(v: &mut SoftVm, write: bool, va: u64, fsc: u32) {
    v.cpu.set_x(1, va);
    trap(v, if write { str_x(2, 1) } else { ldr(2, 1) }, 0x25, fsc | (u32::from(write) << 6));
    assert_eq!(v.cpu.far_el1, va);
}

/// Bump-allocated translation tables in guest RAM.
struct Pt(u64);

impl Pt {
    fn table(&mut self) -> u64 {
        self.0 += 4096;
        self.0 - 4096
    }

    /// PA of the level-`level` entry for `va`, creating tables on the way.
    fn slot(&mut self, v: &mut SoftVm, root: u64, start: u32, va: u64, level: u32) -> u64 {
        let mut table = root;
        for l in start..level {
            let entry = table + ((va >> (39 - 9 * l)) & 511) * 8;
            let desc = v.ram.try_read_u64(entry).unwrap();
            table = if desc & 3 == 3 {
                desc & 0x0000_ffff_ffff_f000
            } else {
                let next = self.table();
                v.ram.try_write_u64(entry, next | 3).unwrap();
                next
            };
        }
        table + ((va >> (39 - 9 * level)) & 511) * 8
    }

    fn map(&mut self, v: &mut SoftVm, root: u64, start: u32, va: u64, level: u32, desc: u64) -> u64 {
        let entry = self.slot(v, root, start, va, level);
        v.ram.try_write_u64(entry, desc).unwrap();
        entry
    }
}

fn mmu_on(v: &mut SoftVm, tcr: u64, ttbr0: u64, ttbr1: u64) {
    (v.cpu.tcr_el1, v.cpu.ttbr0_el1, v.cpu.ttbr1_el1, v.cpu.mair_el1) = (tcr, ttbr0, ttbr1, MAIR);
    v.cpu.sctlr_el1 |= 1;
    v.cpu.recompute_asid();
    v.mmu.flush_all(&mut v.cpu);
}

/// A VM with 39-bit tables and RAM identity-mapped (EL1 RWX, EL0 execute) by a 1 GiB block.
fn setup39() -> (SoftVm, Pt, u64, u64) {
    let (mut v, mut pt) = (vm(), Pt(TABLES));
    let (r0, r1) = (pt.table(), pt.table());
    pt.map(&mut v, r0, 1, RAM_BASE, 1, block(RAM_BASE, (1 << 2) | (3 << 8)));
    mmu_on(&mut v, TCR39, r0, r1);
    (v, pt, r0, r1)
}

fn set_tcr(v: &mut SoftVm, tcr: u64) {
    v.cpu.tcr_el1 = tcr;
    v.mmu.flush_all(&mut v.cpu);
}

fn rewrite(v: &mut SoftVm, entry: u64, desc: u64) {
    v.ram.try_write_u64(entry, desc).unwrap();
    v.mmu.flush_all(&mut v.cpu);
}

fn read_va(v: &mut SoftVm, va: u64) -> u64 {
    v.cpu.set_x(1, va);
    one(v, ldr(2, 1));
    v.cpu.x(2)
}

fn xlate(v: &mut SoftVm, va: u64) -> Result<u64, u32> {
    v.mmu.translate(&v.cpu, &v.ram, va, AccessKind::Read, 1)
}

/// Runs a load or store (`Some(write)`) from RAM_BASE, or a fetch of `va` (`None`), at `el`.
/// Success lands on `SVC #0xffff` (VBAR_EL1 = 0); an abort returns its ISS after checking FAR.
fn probe(v: &mut SoftVm, el: u8, write: Option<bool>, va: u64) -> Result<(), u32> {
    v.cpu.switch_el_sp(el, el);
    v.cpu.set_x(1, va);
    let (start, ec) = match write {
        Some(w) => {
            words(v, RAM_BASE, &[if w { str_x(2, 1) } else { ldr(2, 1) }, exception(Exception::Svc, 0xffff)]);
            (RAM_BASE, 0x24 + el)
        }
        None => (va, 0x20 + el),
    };
    let result = match run_at(v, start, 256) {
        StepOutcome::Trapped { ec: 0x15, iss: 0xffff, .. } => Ok(()),
        StepOutcome::Trapped { ec: got, iss, pc } if (got, pc, v.cpu.far_el1) == (ec, start, va) => Err(iss),
        other => panic!("{write:?} {va:x} at EL{el}: {other:?}"),
    };
    v.cpu.switch_el_sp(1, 1);
    result
}

fn access(v: &mut SoftVm, el: u8, write: bool, va: u64) -> Result<(), u32> { probe(v, el, Some(write), va) }
fn fetch(v: &mut SoftVm, el: u8, va: u64) -> Result<(), u32> { probe(v, el, None, va) }

#[test]
fn mmu_4k_ttbr0_ttbr1_blocks_tbi_and_at_par() {
    let (mut v, mut pt, r0, r1) = setup39();
    let normal_nc_outer = (2 << 2) | (2 << 8);
    pt.map(&mut v, r0, 1, 0x8020_0000, 2, block(DATA, 3 << 8));
    pt.map(&mut v, r0, 1, 0x9000_1000, 3, page(DATA + 0x5000, normal_nc_outer));
    pt.map(&mut v, r1, 1, HIGH39 | 0x4000_0000, 1, block(RAM_BASE, 0));
    pt.map(&mut v, r1, 1, HIGH39 | 0x8020_3000, 3, page(DATA + 0x6000, 0));
    for (va, pa) in [(0x8020_1238, DATA + 0x1238), (0x9000_1008, DATA + 0x5008)]
        .into_iter()
        .chain([(HIGH39 | 0x4020_0010, DATA + 0x10), (HIGH39 | 0x8020_3ff8, DATA + 0x6ff8)])
    {
        v.ram.try_write_u64(pa, pa ^ 0x5a5a).unwrap();
        assert_eq!(read_va(&mut v, va), pa ^ 0x5a5a, "load via {va:x}");
        v.cpu.set_x(2, !pa);
        one(&mut v, str_x(2, 1));
        assert_eq!(v.ram.try_read_u64(pa).unwrap(), !pa, "store via {va:x}");
    }

    // TBI: tagged data and fetch addresses translate untagged; FAR and PC keep the tag.
    let tagged = (0x5a << 56) | 0x9000_1008;
    data_fault(&mut v, false, tagged, 0x04);
    set_tcr(&mut v, TCR39 | (1 << 37) | (1 << 38));
    assert_eq!(read_va(&mut v, tagged), !(DATA + 0x5008));
    let tagged_high = (0x3c << 56) | (HIGH39 & 0x00ff_ffff_ffff_ffff) | 0x8020_3ff8;
    assert_eq!(read_va(&mut v, tagged_high), !(DATA + 0x6ff8));
    data_fault(&mut v, false, (0x5a << 56) | 0x9000_3000, 0x07);
    // AT on a tagged VA translates it untagged and never writes ESR_EL1 or FAR_EL1.
    (v.cpu.esr_el1, v.cpu.far_el1) = (0xe5e5, 0xfa);
    let el1_page = (0x44 << 56) | (DATA + 0x5000) | (2 << 7);
    for (va, par) in [(tagged, el1_page), ((0x5a << 56) | 0x9000_3000, 1 | (0x07 << 1))] {
        v.cpu.set_x(1, va);
        one(&mut v, sys(0, 7, 8, 0, 1));
        assert_eq!((v.cpu.par_el1, v.cpu.esr_el1, v.cpu.far_el1), (par, 0xe5e5, 0xfa), "AT {va:x}");
    }
    // BR, BLR and RET drop the tag from their target: the PC and the ELR an exception saves are canonical.
    let (svc, brk) = (exception(Exception::Svc, 0xffff), exception(Exception::Brk, 7));
    words(&mut v, RAM_BASE + 0x40, &[svc, NOP, brk]);
    let high_svc = (0x3c << 56) | (HIGH39 & 0x00ff_ffff_ffff_ffff) | 0x4000_0040;
    let (x1, x30) = ((0x5a << 56) | (RAM_BASE + 0x40), (0x6b << 56) | (RAM_BASE + 0x48));
    for (word, reg, operand, target, ec, elr) in [
        (indirect(Indirect::Br, 1), 1, x1, RAM_BASE + 0x40, 0x15, RAM_BASE + 0x44),
        (indirect(Indirect::Blr, 2), 2, high_svc, HIGH39 | 0x4000_0040, 0x15, HIGH39 | 0x4000_0044),
        (indirect(Indirect::Ret, 30), 30, x30, RAM_BASE + 0x48, 0x3c, RAM_BASE + 0x48),
    ] {
        v.cpu.set_x(reg, operand);
        let iss = if ec == 0x15 { 0xffff } else { 7 };
        assert_eq!(execute(&mut v, word), StepOutcome::Trapped { ec, iss, pc: target }, "branch {word:08x}");
        assert_eq!(v.cpu.elr_el1, elr);
    }
    words(&mut v, RAM_BASE, &[NOP, HLT]);
    let tagged_pc = (0x77 << 56) | RAM_BASE;
    assert_eq!(run_at(&mut v, tagged_pc, 256), StepOutcome::Halted);
    assert_eq!(v.cpu.pc, tagged_pc + 8);
    // So do taken immediate branches from a tagged PC (B, BL, CBZ, TBZ and B.AL, each by +8).
    v.cpu.set_x(0, 0);
    for branch in [0x1400_0002, 0x9400_0002, 0xb400_0040, 0x3600_0040, 0x5400_004e] {
        words(&mut v, RAM_BASE, &[branch, NOP, svc]);
        let trapped = StepOutcome::Trapped { ec: 0x15, iss: 0xffff, pc: RAM_BASE + 8 };
        assert_eq!((run_at(&mut v, tagged_pc, 256), v.cpu.elr_el1), (trapped, RAM_BASE + 12), "branch {branch:08x}");
    }
    // And exception entry: a tagged VBAR_EL1 sends the PC to the canonical vector.
    words(&mut v, RAM_BASE + 0xa00, &[HLT]);
    v.cpu.switch_el_sp(1, 1);
    v.cpu.vbar_el1 = (0x66 << 56) | (RAM_BASE + 0x800);
    assert_eq!(execute(&mut v, svc), StepOutcome::Halted);
    assert_eq!((v.cpu.pc, v.cpu.elr_el1), (RAM_BASE + 0xa04, RAM_BASE + 4), "vector entered untagged");
    v.cpu.vbar_el1 = 0;
    set_tcr(&mut v, TCR39 | (1 << 38));
    assert_eq!(run_at(&mut v, tagged_pc, 256), StepOutcome::Trapped { ec: 0x21, iss: 0x04, pc: tagged_pc });
    assert_eq!(v.cpu.far_el1, tagged_pc);
    set_tcr(&mut v, TCR39);

    // AT S1E1R/W and S1E0R/W report attributes, shareability or the fault status.
    pt.map(&mut v, r0, 1, 0x9000_2000, 3, page(DATA + 0x7000, RO | EL0));
    let user_ro = (0x04 << 56) | (DATA + 0x7000);
    let perm = 1 | (0x0f << 1);
    for (va, pars) in [
        (0x9000_1008, [el1_page, el1_page, perm, perm]),
        (0x9000_2000, [user_ro, perm, user_ro, perm]),
        (0x9000_3000, [1 | (0x07 << 1); 4]),
        (0x0000_0080_0000_0000, [1 | (0x04 << 1); 4]),
    ] {
        v.cpu.set_x(1, va);
        for (op2, par) in pars.into_iter().enumerate() {
            v.cpu.par_el1 = 0xdead;
            let far = v.cpu.far_el1;
            one(&mut v, sys(0, 7, 8, op2 as u8, 1));
            assert_eq!((v.cpu.par_el1, v.cpu.far_el1), (par, far), "AT op2={op2} at {va:x}");
        }
    }

    // TCR checks fault at level 0: granules, EPDx, TxSZ range and the canonical hole.
    let (low, high) = (0x9000_1000, HIGH39 | 0x8020_3000);
    for (tcr, va) in [
        (TCR39 | (1 << 14), low), (TCR39 | (2 << 14), low), (TCR39 & !(3 << 30) | (1 << 30), high),
        (TCR39 | (3 << 30), high), (TCR39 | (1 << 7), low), (TCR39 | (1 << 23), high),
        (TCR39 & !63 | 15, low), (TCR39 & !63 | 40, low),
        (TCR39, 0x0000_0080_0000_0000), (TCR39, 0xffff_ff00_0000_0000),
    ] {
        set_tcr(&mut v, tcr);
        assert_eq!(xlate(&mut v, va), Err(0x04), "TCR {tcr:x} VA {va:x}");
    }

    // Output addresses above IPS fault as address size; table reads outside RAM as external aborts.
    pt.map(&mut v, r0, 1, 0x9000_4000, 3, page(0x1_2345_6000, 0));
    let l1 = pt.slot(&mut v, r0, 1, 0xc000_0000, 1);
    v.ram.try_write_u64(l1, 0x1_0000_0000 | 3).unwrap();
    set_tcr(&mut v, TCR39 & !(7 << 32));
    assert_eq!(xlate(&mut v, 0x9000_4000), Err(0x03));
    assert_eq!(xlate(&mut v, 0xc000_0000), Err(0x01));
    v.cpu.ttbr1_el1 = 0x1_0000_0000;
    assert_eq!(xlate(&mut v, high), Err(0x00));
    v.cpu.ttbr1_el1 = 0x10_0000_0000;
    v.ram.try_write_u64(l1, 0x10_0000_0000 | 3).unwrap();
    set_tcr(&mut v, TCR39);
    assert_eq!(xlate(&mut v, 0x9000_4000), Ok(0x1_2345_6000));
    assert_eq!(xlate(&mut v, high), Err(0x15));
    data_fault(&mut v, false, 0xc000_0008, 0x16);
    data_fault(&mut v, false, 0x9000_4000, 0x10);

    // Four levels: 48-bit VAs through L0, both halves, with a 1 GiB identity block for code.
    let (q0, q1) = (pt.table(), pt.table());
    pt.map(&mut v, q0, 0, RAM_BASE, 1, block(RAM_BASE, 0));
    pt.map(&mut v, q0, 0, 0x0000_8000_0000_1000, 3, page(DATA + 0x8000, 0));
    pt.map(&mut v, q0, 0, 0x0000_0040_4000_0000, 1, block(RAM_BASE, 0));
    pt.map(&mut v, q1, 0, 0xffff_8000_0000_2000, 3, page(DATA + 0x9000, 0));
    mmu_on(&mut v, TCR48, q0, q1);
    let cases = [(0x8000_0000_1010, DATA + 0x8010), (0x40_4020_0018, DATA + 0x18), (0xffff_8000_0000_2020, DATA + 0x9020)];
    for (va, pa) in cases {
        v.ram.try_write_u64(pa, pa.rotate_left(7)).unwrap();
        assert_eq!(read_va(&mut v, va), pa.rotate_left(7), "48-bit {va:x}");
    }
    assert_eq!(xlate(&mut v, 0x0001_0000_0000_0000), Err(0x04));
    v.cpu.set_x(1, 0x0000_8000_0000_1010);
    one(&mut v, sys(0, 7, 8, 0, 1));
    assert_eq!(v.cpu.par_el1, (0x04 << 56) | (DATA + 0x8000));

    // IPS 1 (36 bits): the last page below 64 GiB translates; the first page above is an L3 address size fault.
    pt.map(&mut v, q0, 0, 0x9000_0000, 3, page(0xf_ffff_f000, 0));
    pt.map(&mut v, q0, 0, 0x9000_1000, 3, page(0x10_0000_0000, 0));
    set_tcr(&mut v, (TCR48 & !(7 << 32)) | (1 << 32));
    assert_eq!((xlate(&mut v, 0x9000_0ff8), xlate(&mut v, 0x9000_1000)), (Ok(0xf_ffff_fff8), Err(0x03)));

    // Two levels: T0SZ 34 walks a 512-entry L2 root; T0SZ 37 a 64-entry root on a 512-byte boundary.
    for (t0sz, top) in [(34, 0x3fe0_0000), (37, 0x07e0_0000)] {
        let root = pt.table() + if t0sz == 37 { 0x200 } else { 0 };
        pt.map(&mut v, root, 2, top, 2, block(DATA, 0));
        pt.map(&mut v, root, 2, 0x1000, 3, page(DATA + 0x3000, 0));
        mmu_on(&mut v, (TCR48 & !63) | t0sz, root, q1);
        assert_eq!((xlate(&mut v, top + 0x1234), xlate(&mut v, 0x1008)), (Ok(DATA + 0x1234), Ok(DATA + 0x3008)));
        assert_eq!((xlate(&mut v, 0x40_0000), xlate(&mut v, top + 0x20_0000)), (Err(0x06), Err(0x04)), "T0SZ {t0sz}");
    }
}

#[test]
fn mmu_fault_syndromes_multipage_store_precheck_and_sp_align() {
    let (mut v, mut pt) = (vm(), Pt(TABLES));
    let (q0, q1) = (pt.table(), pt.table());
    pt.map(&mut v, q0, 0, RAM_BASE, 1, block(RAM_BASE, 0));
    mmu_on(&mut v, TCR48, q0, q1);

    // Translation and Access flag faults at every level.
    let x = 0x0000_0100_0000_0000;
    pt.map(&mut v, q0, 0, x, 3, page(DATA, 0));
    pt.map(&mut v, q0, 0, 0x0000_0180_0000_0000, 0, block(0, 0));
    pt.map(&mut v, q0, 0, x + 0x3000, 3, DATA | 1 | AF);
    pt.map(&mut v, q0, 0, x + 0x2000, 3, DATA | 3);
    pt.map(&mut v, q0, 0, x + (2 << 21), 2, DATA | 1);
    pt.map(&mut v, q0, 0, x + (2 << 30), 1, RAM_BASE | 1);
    for (va, fsc) in [
        (0x0000_0080_0000_0000, 0x04), (x + (1 << 30), 0x05), (x + (1 << 21), 0x06), (x + 0x1000, 0x07),
        (0x0000_0180_0000_0000, 0x04), (x + 0x3000, 0x07),
        (x + 0x2000, 0x0b), (x + (2 << 21), 0x0a), (x + (2 << 30), 0x09),
    ] {
        for write in [false, true] { data_fault(&mut v, write, va + 8, fsc) }
    }

    // Data permissions for every AP value at EL1 and EL0.
    let y = 0x0000_0200_0000_0000;
    let (rw_ro, ok) = (|write: bool| Err(0x0f | (u32::from(write) << 6)), Ok(()));
    let (t, f) = (true, false);
    for (k, attrs, allowed) in [(0, 0, [t, t, f, f]), (1, EL0, [t; 4]), (2, RO, [t, f, f, f]), (3, RO | EL0, [t, f, t, f])] {
        let va = y + k * 0x1000;
        pt.map(&mut v, q0, 0, va, 3, page(DATA + k * 0x1000, attrs));
        for (i, (el, write)) in [(1, false), (1, true), (0, false), (0, true)].into_iter().enumerate() {
            let expected = if allowed[i] { Ok(()) } else { rw_ro(write) };
            assert_eq!(access(&mut v, el, write, va), expected, "AP {attrs:x} EL{el} write={write}");
        }
    }
    // APTable[0] removes EL0 access, APTable[1] removes write access, below a table.
    let z = 0x0000_0280_0000_0000;
    pt.map(&mut v, q0, 0, z, 3, page(DATA + 0x4000, EL0));
    let table = pt.slot(&mut v, q0, 0, z, 2);
    let table_desc = v.ram.try_read_u64(table).unwrap();
    rewrite(&mut v, table, table_desc | (1 << 61));
    assert_eq!((access(&mut v, 1, true, z), access(&mut v, 0, false, z)), (ok, rw_ro(false)));
    rewrite(&mut v, table, table_desc | (1 << 62));
    assert_eq!((access(&mut v, 1, true, z), access(&mut v, 0, false, z)), (rw_ro(true), ok));
    rewrite(&mut v, table, table_desc);

    // Execute permissions: PXN, UXN, implicit PXN on EL0-writable pages, execute-only, WXN.
    let code = DATA + 0x10_0000;
    let (w, perm) = (0x0000_0300_0000_0000, Err(0x0f));
    for (k, attrs, el1, el0) in [
        (0, 0, ok, ok), (1, PXN, perm, ok), (2, UXN, ok, perm),
        (3, EL0, perm, ok), (4, RO | PXN, perm, ok), (5, RO | EL0, ok, ok),
    ] {
        words(&mut v, code + k * 0x1000, &[exception(Exception::Svc, 0xffff)]);
        let va = w + k * 0x1000;
        pt.map(&mut v, q0, 0, va, 3, page(code + k * 0x1000, attrs));
        assert_eq!((fetch(&mut v, 1, va), fetch(&mut v, 0, va)), (el1, el0), "fetch attrs {attrs:x}");
    }
    let table = pt.slot(&mut v, q0, 0, w, 2);
    let table_desc = v.ram.try_read_u64(table).unwrap();
    rewrite(&mut v, table, table_desc | (1 << 59));
    assert_eq!((fetch(&mut v, 1, w), fetch(&mut v, 0, w)), (perm, ok));
    rewrite(&mut v, table, table_desc | (1 << 60));
    assert_eq!((fetch(&mut v, 1, w), fetch(&mut v, 0, w)), (ok, perm));
    rewrite(&mut v, table, table_desc);
    assert_eq!(access(&mut v, 0, false, w + 0x4000), rw_ro(false), "execute-only is unreadable at EL0");
    v.cpu.sctlr_el1 |= 1 << 19;
    v.mmu.flush_all(&mut v.cpu);
    assert_eq!((fetch(&mut v, 1, w), fetch(&mut v, 0, w)), (perm, perm), "WXN on a writable page");
    assert_eq!((fetch(&mut v, 1, w + 0x5000), fetch(&mut v, 0, w + 0x5000)), (ok, ok));
    v.cpu.sctlr_el1 &= !(1 << 19);
    v.mmu.flush_all(&mut v.cpu);

    // LDTR/STTR at EL1 check EL0 permissions but report a same-EL abort.
    let (el1_only, user_rw, user_ro) = (y, y + 0x1000, y + 0x3000);
    let [ldtr, sttr] = [Transfer::LdrX, Transfer::StrX].map(|t| unscaled(t, 2, 1, 0, Index::Unprivileged));
    let cases = [(el1_only, ldtr, Some(0x0f)), (user_ro, ldtr, None), (user_ro, sttr, Some(0x4f)), (user_rw, sttr, None)];
    for (va, word, iss) in cases {
        v.cpu.set_x(1, va);
        match iss {
            Some(iss) => trap(&mut v, word, 0x25, iss),
            None => one(&mut v, word),
        }
    }

    // DC ZVA on a read-only page reports the untrimmed operand; on a writable page it zeroes.
    v.cpu.set_x(0, user_ro + 37);
    trap(&mut v, sys(3, 7, 4, 1, 0), 0x25, 0x4f);
    assert_eq!(v.cpu.far_el1, user_ro + 37);
    v.ram.write_bytes(DATA + 0x1040, &[0xcc; 64]).unwrap();
    v.cpu.set_x(0, user_rw + 0x47);
    one(&mut v, sys(3, 7, 4, 1, 0));
    assert_eq!(v.ram.try_read_u128(DATA + 0x1070).unwrap(), 0);

    // CAS/CASP/LDADD translate for write first: a failed compare on a read-only page still faults.
    v.ram.try_write_u128(DATA + 0x3000, 5).unwrap();
    v.cpu.set_x(1, user_ro);
    let rmw = [cas(3, false, false, 2, 3, 1), casp(Width::X, false, false, 4, 6, 1), lse(3, Lse::Add, false, false, 2, 3, 1)];
    for word in rmw {
        v.cpu.set_x(2, 99);
        v.cpu.set_x(3, 7);
        trap(&mut v, word, 0x25, 0x4f);
        assert_eq!((v.cpu.far_el1, v.cpu.x(2), v.cpu.x(3)), (user_ro, 99, 7));
        assert_eq!(v.ram.try_read_u128(DATA + 0x3000).unwrap(), 5);
    }
    // A CAS miss on a shared page holding decoded code returns the old value and changes nothing.
    let pfn = ((DATA + 0x1000 - RAM_BASE) >> 12) as usize;
    v.ram.try_write_u64(DATA + 0x1080, 0x5eed).unwrap();
    words(&mut v, DATA + 0x1088, &[HLT]);
    assert_eq!(run_at(&mut v, DATA + 0x1088, 256), StepOutcome::Halted);
    let snapshot = v.ram.snapshot_pages();
    assert!(matches!(snapshot[pfn], PageSlot::Shared(_)) && v.ram.is_code_page(pfn));
    assert!(v.cache.is_line_decoded(pfn as u32, 2), "the HLT beside the CAS word decoded its line");
    let shared = v.ram.read_page(pfn).as_ptr();
    v.cpu.set_x(1, user_rw + 0x80);
    v.cpu.set_x(2, 99);
    one(&mut v, cas(3, false, false, 2, 3, 1));
    assert_eq!((v.cpu.x(2), v.ram.read_page(pfn).as_ptr(), v.ram.has_pending_code_inval()), (0x5eed, shared, false));
    assert!(v.cache.is_line_decoded(pfn as u32, 2), "a CAS miss leaves the line decoded");
    drop(snapshot);

    // Exclusives reserve the physical granule: LDXR/LDXP through one VA, STXR/STXP through an alias.
    let (alias_a, alias_b) = (0x0000_0380_0010_0040, 0x0000_0380_0020_0040);
    for va in [alias_a, alias_b] { pt.map(&mut v, q0, 0, va, 3, page(DATA + 0x6000, 0)); }
    v.ram.write_bytes(DATA + 0x6040, &[0x11; 16]).unwrap();
    let program = [ldxr(3, false, 4, 1), stxr(3, false, 5, 6, 2), ldxp(3, false, 7, 8, 1), stxp(3, false, 9, 10, 11, 2), HLT];
    words(&mut v, RAM_BASE, &program);
    for (r, value) in [(1, alias_a), (2, alias_b), (6, 0x66), (10, 0xaa), (11, 0xbb)] { v.cpu.set_x(r, value) }
    assert_eq!(run_at(&mut v, RAM_BASE, 256), StepOutcome::Halted);
    let old = 0x1111_1111_1111_1111;
    assert_eq!([4, 5, 7, 8, 9].map(|r| v.cpu.x(r)), [old, 0, 0x66, old, 0]);
    assert_eq!(v.ram.try_read_u128(DATA + 0x6040).unwrap(), (0xbb << 64) | 0xaa);

    // A split access may pair RAM with MMIO (mapped Normal here): both halves move.
    let (m1, normal) = (0x0000_0380_0030_1000, 1 << 2);
    pt.map(&mut v, q0, 0, m1 - 0x1000, 3, page(DATA + 0x7000, 0));
    pt.map(&mut v, q0, 0, m1, 3, page(PL011_BASE, normal));
    v.ram.try_write_u32(DATA + 0x7ffc, 0xc0de_cafe).unwrap();
    v.bus.uart.push_rx(b"A");
    v.cpu.set_x(1, m1 - 4);
    one(&mut v, ldr(2, 1));
    assert_eq!(v.cpu.x(2), (u64::from(b'A') << 32) | 0xc0de_cafe, "RAM low half, UARTDR then RAZ high half");
    (v.cpu.regs[1], v.cpu.regs[2]) = (m1 - 2, 0x0042_beef);
    let writes = v.bus.writes;
    one(&mut v, scaled(Transfer::StrW, 2, 1, 0));
    assert_eq!((v.ram.try_read_u16(DATA + 0x7ffe).unwrap(), v.bus.uart.drain_tx()), (0xbeef, b"B".to_vec()));
    assert!(v.bus.writes > writes, "the device half went through Bus::write");
    // An MMIO page followed by a read-only page faults before a single bus write.
    let m2 = 0x0000_0380_0040_1000;
    pt.map(&mut v, q0, 0, m2 - 0x1000, 3, page(PL011_BASE, normal));
    let m2_leaf = pt.map(&mut v, q0, 0, m2, 3, page(DATA + 0x7000, RO));
    (v.cpu.regs[1], v.cpu.regs[2]) = (m2 - 4, 0x1234_5678_9abc_def0);
    let (writes, ram) = (v.bus.writes, v.ram.try_read_u32(DATA + 0x7000).unwrap());
    trap(&mut v, str_x(2, 1), 0x25, 0x4f);
    assert_eq!((v.cpu.far_el1, v.bus.uart.tx_len(), v.bus.writes), (m2, 0, writes));
    // Writable, but with the RAM page's preflight failing: still no bus write, and the RAM keeps its bytes.
    rewrite(&mut v, m2_leaf, page(DATA + 0x7000, 0));
    v.bus.fail_preflight_page = Some(DATA + 0x7000);
    trap(&mut v, str_x(2, 1), 0x25, 0x50);
    assert_eq!((v.cpu.far_el1, v.bus.writes, v.ram.try_read_u32(DATA + 0x7000).unwrap()), (m2, writes, ram));
    v.bus.fail_preflight_page = None;

    // SP alignment: the raw SP is checked first, at the current EL, and leaves FAR alone.
    let base = user_rw + 0x100;
    let sp_load = |offset: i16| unscaled(Transfer::LdrX, 2, 31, offset, Index::Offset);
    v.cpu.sctlr_el1 |= (1 << 3) | 2;
    v.cpu.far_el1 = 0xfa11;
    for (sp, word) in [
        (base + 8, sp_load(-8)), (base + 8, sp_load(1)), (base + 8, unscaled(Transfer::LdrX, 2, 31, 0, Index::Unprivileged)),
        (base + 4, lse(3, Lse::Add, false, false, 2, 3, 31)), (base + 8, cas(3, false, false, 2, 3, 31)),
        (base + 8, ldxr(3, false, 2, 31)), (base + 8, pair(PairSize::Double, false, PairMode::Pre, 2, 3, 31, -1)),
    ] {
        v.cpu.set_active_sp(sp);
        trap(&mut v, word, 0x26, 0);
        assert_eq!((v.cpu.far_el1, v.cpu.x(REG_SP)), (0xfa11, sp), "SP {sp:x} for {word:08x}");
    }
    v.cpu.set_active_sp(base);
    one(&mut v, sp_load(8));
    v.cpu.sctlr_el1 = (v.cpu.sctlr_el1 & !(1 << 3 | 2)) | (1 << 4);
    v.cpu.set_active_sp(base + 8);
    one(&mut v, sp_load(-8));
    one(&mut v, unscaled(Transfer::LdrX, 2, 31, -8, Index::Unprivileged));
    v.cpu.switch_el_sp(0, 0);
    v.cpu.set_active_sp(base + 8);
    trap(&mut v, sp_load(-8), 0x26, 0);
    v.cpu.switch_el_sp(1, 1);
    v.cpu.sctlr_el1 &= !(1 << 4);

    // A store across a RW page and a RO page faults on the second page before writing either.
    let p1 = 0x0000_0380_0000_1000;
    pt.map(&mut v, q0, 0, p1 - 0x1000, 3, page(DATA + 0x23000, 0));
    let ro_leaf = pt.map(&mut v, q0, 0, p1, 3, page(DATA + 0x21000, RO));
    v.ram.write_bytes(DATA + 0x23ff0, &[0xee; 16]).unwrap();
    v.ram.write_bytes(DATA + 0x21000, &[0xdd; 16]).unwrap();
    v.cpu.set_x(1, 0x1111_2222_3333_4444);
    v.cpu.set_x(2, 0x5555_6666_7777_8888);
    let stp = |mode, elements| pair(PairSize::Double, false, mode, 1, 2, 3, elements);
    set_tcr(&mut v, TCR48 | (1 << 37));
    for (word, x3) in [
        (stp(PairMode::Pre, -2), p1 + 8), (stp(PairMode::Post, 2), p1 - 8), (stp(PairMode::Offset, 0), p1 - 4),
        (unscaled(Transfer::StrX, 1, 3, 4, Index::Post), p1 - 4), (unscaled(Transfer::StrX, 1, 3, -4, Index::Pre), p1 + 1),
        (scaled(Transfer::StrW, 1, 3, 0), p1 - 2), (stp(PairMode::Pre, -2), (0x2b << 56) | (p1 + 8)),
    ] {
        v.cpu.set_x(3, x3);
        trap(&mut v, word, 0x25, 0x4f);
        let far = (x3 & (0xff << 56)) | p1;
        assert_eq!((v.cpu.far_el1, v.cpu.x(3)), (far, x3), "split store {word:08x} at {x3:x}");
        assert_eq!(v.ram.try_read_u128(DATA + 0x23ff0).unwrap(), u128::from_le_bytes([0xee; 16]));
        assert_eq!(v.ram.try_read_u128(DATA + 0x21000).unwrap(), u128::from_le_bytes([0xdd; 16]));
    }
    rewrite(&mut v, ro_leaf, page(DATA + 0x21000, 0));
    // Both writable, but the second page's preflight fails (as if out of memory): an external abort
    // with the tagged second-page VA in FAR, and both pages, X3 and the bus untouched.
    v.bus.fail_preflight_page = Some(DATA + 0x21000);
    let (x3, writes) = ((0x2b << 56) | (p1 + 8), v.bus.writes);
    v.cpu.set_x(3, x3);
    trap(&mut v, stp(PairMode::Pre, -2), 0x25, 0x50);
    assert_eq!((v.cpu.far_el1, v.cpu.x(3), v.bus.writes), ((0x2b << 56) | p1, x3, writes));
    assert_eq!(v.ram.try_read_u128(DATA + 0x23ff0).unwrap(), u128::from_le_bytes([0xee; 16]));
    assert_eq!(v.ram.try_read_u128(DATA + 0x21000).unwrap(), u128::from_le_bytes([0xdd; 16]));
    v.bus.fail_preflight_page = None;
    v.cpu.set_x(3, p1 + 8);
    one(&mut v, stp(PairMode::Pre, -2));
    assert_eq!(v.cpu.x(3), p1 - 8);
    assert_eq!(v.ram.try_read_u64(DATA + 0x23ff8).unwrap(), 0x1111_2222_3333_4444);
    assert_eq!(v.ram.try_read_u64(DATA + 0x21000).unwrap(), 0x5555_6666_7777_8888);
    one(&mut v, pair(PairSize::Double, true, PairMode::Offset, 4, 5, 3, 0));
    assert_eq!((v.cpu.x(4), v.cpu.x(5)), (0x1111_2222_3333_4444, 0x5555_6666_7777_8888));
    v.cpu.set_x(3, p1 - 3);
    one(&mut v, ldr(6, 3));
    assert_eq!(v.cpu.x(6), 0x6677_7788_8811_1122, "unaligned load across frames");

    // A split store whose second page holds decoded code invalidates only the line it writes and
    // takes effect when that code next runs. With a read-only page on either side (c2: the code
    // page's own RO alias; c3: code page first) it faults with no byte written or line invalidated.
    let (c1, c2, c3) = (0x0000_0380_0050_1000, 0x0000_0380_0060_1000, 0x0000_0380_0070_1000);
    let code = ((DATA + 0x9000 - RAM_BASE) >> 12) as u32;
    let (low, code_pa) = (DATA + 0x8000, DATA + 0x9000);
    for (va, low, high, attrs) in [(c1, low, code_pa, 0), (c2, low, code_pa, RO), (c3, code_pa, DATA + 0x21000, RO)] {
        pt.map(&mut v, q0, 0, va - 0x1000, 3, page(low, 0));
        pt.map(&mut v, q0, 0, va, 3, page(high, attrs));
    }
    words(&mut v, DATA + 0x9000, &[HLT]);
    words(&mut v, DATA + 0x9ff8, &[HLT]);
    assert_eq!((run_at(&mut v, c1, 256), v.cpu.pc), (StepOutcome::Halted, c1 + 4));
    assert_eq!((run_at(&mut v, c1 + 0xff8, 256), v.cpu.pc), (StepOutcome::Halted, c1 + 0xffc));
    let lines = |v: &SoftVm| [0, 63].map(|line| v.cache.is_line_decoded(code, line));
    let watched = [low + 0xff8, code_pa, code_pa + 0xff8, DATA + 0x21000];
    let bytes = |v: &SoftVm| watched.map(|pa| v.ram.try_read_u64(pa).unwrap());
    let before = bytes(&v);
    (v.cpu.regs[4], v.cpu.regs[5]) = (7, u64::from(NOP) | (u64::from(HLT) << 32));
    for va in [c2, c3] {
        v.cpu.set_x(3, va + 8);
        trap(&mut v, pair(PairSize::Double, false, PairMode::Pre, 4, 5, 3, -2), 0x25, 0x4f);
        assert_eq!((v.cpu.far_el1, v.cpu.x(3), lines(&v)), (va, va + 8, [true, true]), "store at {va:x}");
        assert_eq!((bytes(&v), v.ram.has_pending_code_inval()), (before, false), "store at {va:x}");
    }
    v.cpu.set_x(3, c1 + 8);
    one(&mut v, pair(PairSize::Double, false, PairMode::Pre, 4, 5, 3, -2));
    assert_eq!(lines(&v), [false, true], "only the written line is invalidated");
    assert_eq!((run_at(&mut v, c1, 256), v.cpu.pc), (StepOutcome::Halted, c1 + 8), "the new code ran");
    assert_eq!(v.ram.try_read_u64(DATA + 0x8ff8).unwrap(), 7);
}

/// The live data TLB entry for `va`, if any.
fn cached(v: &SoftVm, va: u64) -> Option<TlbEntry> {
    let page = canonical_page(va >> 12);
    let e = v.mmu.dtlb[(page & 511) as usize];
    (e.gen == v.cpu.tlb_gen && e.va_page == page).then_some(e)
}

#[test]
fn mmu_asid_a1_as_global_and_tlbi_invalidation() {
    for (a1, as16) in [(false, false), (true, false), (false, true), (true, true)] {
        let (mut v, mut pt, r0, r1) = setup39();
        // Non-global pages in both halves, global ones in both halves, and one more non-global page.
        let (ng, g, gh, ngh, other) = (0x9000_0000, 0x9000_1000, HIGH39 | 0x9000_2000, HIGH39 | 0x9000_3000, 0x9000_4000);
        let entries = [(r0, ng, NG), (r0, g, 0), (r1, gh, 0), (r1, ngh, NG), (r0, other, NG)]
            .map(|(root, va, a)| pt.map(&mut v, root, 1, va, 3, page(DATA, a)));
        v.ram.try_write_u64(DATA, 0xa).unwrap();
        v.ram.try_write_u64(DATA + 0x1000, 0xb).unwrap();
        v.cpu.set_x(0, TCR39 | (u64::from(a1) << 22) | (u64::from(as16) << 36));
        one(&mut v, msr(TCR, 0));
        // The ASID comes from TTBR1 when A1 is set, else TTBR0; the other TTBR's field is ignored.
        let set_asid = |v: &mut SoftVm, asid: u64| {
            let (key, root, other_key, other_root) = if a1 { (TTBR1, r1, TTBR0, r0) } else { (TTBR0, r0, TTBR1, r1) };
            v.cpu.set_x(0, root | (asid << 48));
            v.cpu.set_x(1, other_root | (0x77 << 48));
            one(v, msr(key, 0));
            one(v, msr(other_key, 1));
        };
        let generation = v.cpu.tlb_gen;
        set_asid(&mut v, 0x1205);
        assert_eq!((v.cpu.cur_asid, v.cpu.tlb_gen), (if as16 { 0x1205 } else { 0x05 }, generation));
        assert_eq!([ng, g, gh, ngh, other].map(|va| read_va(&mut v, va)), [0xa; 5]);
        for va in [ng, ngh] {
            assert_eq!(cached(&v, va).map(|e| (e.asid, e.is_global())), Some((v.cpu.cur_asid, false)));
        }
        assert!(cached(&v, g).is_some_and(|e| e.is_global()) && cached(&v, gh).is_some_and(|e| e.is_global()));
        for entry in entries {
            let desc = v.ram.try_read_u64(entry).unwrap();
            v.ram.try_write_u64(entry, desc + 0x1000).unwrap();
        }
        // Switching ASID keeps global entries in both halves; 8-bit ASIDs alias 0x1205 and 0x0305.
        set_asid(&mut v, 0x0305);
        assert_eq!([ng, ngh].map(|va| read_va(&mut v, va)), [if as16 { 0xb } else { 0xa }; 2]);
        assert_eq!((read_va(&mut v, g), read_va(&mut v, gh)), (0xa, 0xa));
        // TLBI ASIDE1IS drops the ASID's non-global entries in both halves (8-bit operands ignore the
        // top byte); another ASID's entry stays unless 8-bit ASIDs alias the two.
        v.cpu.set_x(0, if as16 { 0x0305 } else { 0xab05 } << 48);
        one(&mut v, sys(0, 8, 3, 2, 0));
        assert_eq!(v.cpu.tlb_gen, generation);
        assert_eq!([ng, ngh, g, gh].map(|va| cached(&v, va).is_some()), [false, false, true, true]);
        assert_eq!(cached(&v, other).map(|e| e.asid), as16.then_some(0x1205), "A1={a1} AS={as16}");
        assert_eq!([ng, ngh, g, gh].map(|va| read_va(&mut v, va)), [0xb, 0xb, 0xa, 0xa]);
        // TLBI VAE1IS removes a global page whatever ASID it names.
        v.cpu.set_x(0, (0x4242 << 48) | (g >> 12));
        one(&mut v, sys(0, 8, 3, 1, 0));
        assert_eq!((read_va(&mut v, g), read_va(&mut v, gh)), (0xb, 0xa));
        one(&mut v, sys(0, 8, 3, 0, 31));
        assert_eq!((v.cpu.tlb_gen, read_va(&mut v, gh)), (generation + 1, 0xb));
    }

    // VMALLE1 at the last generation clears every entry so generation 1 cannot come back stale.
    let (mut v, mut pt, r0, _) = setup39();
    let entry = pt.map(&mut v, r0, 1, 0x9000_0000, 3, page(DATA, 0));
    v.ram.try_write_u64(DATA, 0xa).unwrap();
    v.ram.try_write_u64(DATA + 0x1000, 0xb).unwrap();
    v.cpu.tlb_gen = 1;
    assert_eq!(read_va(&mut v, 0x9000_0000), 0xa);
    assert!(v.mmu.large_entries_lo > 0);
    v.ram.try_write_u64(entry, page(DATA + 0x1000, 0)).unwrap();
    v.cpu.tlb_gen = u32::MAX;
    one(&mut v, sys(0, 8, 3, 0, 31));
    assert_eq!((v.cpu.tlb_gen, v.mmu.large_entries_lo, v.mmu.large_entries_hi), (1, 1, 0));
    assert_eq!(read_va(&mut v, 0x9000_0000), 0xb);
}

#[test]
fn tlbi_va_invalidates_whole_block() {
    let (mut v, mut pt) = (vm(), Pt(TABLES));
    let (r0, r1) = (pt.table(), pt.table());
    // Code runs from a 4 KiB page in TLB slot 2, so only the test blocks count as large.
    let code = RAM_BASE + 0x2000;
    pt.map(&mut v, r0, 1, code, 3, page(code, 0));
    let (low, high) = (0x8040_0000, HIGH39 | 0x8040_0000);
    let low_entry = pt.map(&mut v, r0, 1, low, 2, block(DATA, 0));
    pt.map(&mut v, r1, 1, high, 2, block(DATA + 0x20_0000, 0));
    mmu_on(&mut v, TCR39, r0, r1);
    let run = |v: &mut SoftVm, word: u32| {
        words(v, code, &[word, HLT]);
        assert_eq!(run_at(v, code, 256), StepOutcome::Halted);
    };
    let populate = |v: &mut SoftVm, va: u64| {
        let data = v.mmu.translate(&v.cpu, &v.ram, va, AccessKind::Read, 1);
        let insn = v.mmu.translate_fetch(&v.cpu, &v.ram, va);
        assert_eq!(data, insn);
        data.unwrap()
    };
    let live = |v: &SoftVm, va: u64| {
        let slot = (canonical_page(va >> 12) & 511) as usize;
        let gen = v.cpu.tlb_gen;
        [v.mmu.dtlb[slot], v.mmu.itlb[slot]].map(|e| e.gen == gen && e.va_page == canonical_page(va >> 12))
    };
    let low_pages = [0, 0x1000, 0x7f000, 0x1ff000].map(|off| low + off);
    let high_pages = [0x3000, 0x5000].map(|off| high + off);
    for (i, &va) in low_pages.iter().enumerate() {
        assert_eq!(populate(&mut v, va + 0x18), DATA + (va - low) + 0x18);
        assert_eq!(v.mmu.large_entries_lo as usize, 2 * (i + 1));
        assert_eq!(v.mmu.dtlb[(canonical_page(va >> 12) & 511) as usize].log2_size, 21);
    }
    for va in high_pages { populate(&mut v, va); }
    assert_eq!((v.mmu.large_entries_lo, v.mmu.large_entries_hi), (8, 4));
    // The high block's first slice shares slot 0 with the low block's: replacing it moves the counts.
    assert_eq!(populate(&mut v, high), DATA + 0x20_0000);
    assert_eq!((live(&v, low), live(&v, high)), ([false; 2], [true; 2]));
    assert_eq!((v.mmu.large_entries_lo, v.mmu.large_entries_hi), (6, 6));
    populate(&mut v, low);
    assert_eq!((v.mmu.large_entries_lo, v.mmu.large_entries_hi), (8, 4));
    run(&mut v, NOP);

    // One TLBI VAE1IS on the first slice removes all four slices from both TLBs.
    v.ram.try_write_u64(low_entry, block(DATA + 0x40_0000, 0)).unwrap();
    let generation = v.cpu.tlb_gen;
    v.cpu.set_x(0, (u64::from(v.cpu.cur_asid) << 48) | (low >> 12));
    run(&mut v, sys(0, 8, 3, 1, 0));
    assert_eq!(v.cpu.tlb_gen, generation, "selective TLBI keeps the generation");
    assert!(low_pages.iter().all(|&va| live(&v, va) == [false, false]));
    assert_eq!((v.mmu.large_entries_lo, v.mmu.large_entries_hi), (0, 4));
    assert!(high_pages.iter().all(|&va| live(&v, va) == [true, true]));
    assert_eq!(populate(&mut v, low + 0x7f008), DATA + 0x40_0000 + 0x7f008);

    // TLBI VAAE1IS names the high half through VA[55:12] and clears its slices too.
    v.cpu.set_x(0, ((high + 0x15_5000) >> 12) & ((1 << 44) - 1));
    run(&mut v, sys(0, 8, 3, 3, 0));
    assert_eq!((v.mmu.large_entries_lo, v.mmu.large_entries_hi), (2, 0));
    assert!(high_pages.iter().all(|&va| live(&v, va) == [false, false]));

    // With no blocks in a half, a page TLBI touches only its own slot and honours the ASID.
    one_page_tlbi(&mut v, &mut pt, r0, run);
}

fn one_page_tlbi(v: &mut SoftVm, pt: &mut Pt, r0: u64, run: impl Fn(&mut SoftVm, u32)) {
    v.mmu.flush_all(&mut v.cpu);
    let (p, q) = (0x9000_0000, 0x9000_1000);
    pt.map(v, r0, 1, p, 3, page(DATA, NG));
    pt.map(v, r0, 1, q, 3, page(DATA, NG));
    for va in [p, q] { xlate(v, va).unwrap(); }
    assert_eq!(v.mmu.large_entries_lo, 0);
    v.cpu.set_x(0, (7 << 48) | (p >> 12));
    run(v, sys(0, 8, 3, 5, 0));
    assert!(cached(v, p).is_some(), "TLBI VALE1IS for another ASID keeps a non-global page");
    v.cpu.set_x(0, p >> 12);
    run(v, sys(0, 8, 3, 1, 0));
    assert!(cached(v, p).is_none() && cached(v, q).is_some());

    // TLBI ASIDE1IS removes a non-global 2 MiB block entry and its count.
    let nb = 0x80a0_3000;
    pt.map(v, r0, 1, nb, 2, block(DATA, NG));
    xlate(v, nb).unwrap();
    assert_eq!((cached(v, nb).map(|e| e.log2_size), v.mmu.large_entries_lo), (Some(21), 1));
    v.cpu.set_x(0, u64::from(v.cpu.cur_asid) << 48);
    run(v, sys(0, 8, 3, 2, 0));
    assert_eq!((cached(v, nb).is_none(), cached(v, q).is_none(), v.mmu.large_entries_lo), (true, true, 0));
}
