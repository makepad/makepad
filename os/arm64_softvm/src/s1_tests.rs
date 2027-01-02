use crate::{
    audit::AuditEvent,
    cpu::{decode::decode_insn, insn::Op, REG_SINK, REG_SP},
    test_asm::*,
    *,
};
use alloc::boxed::Box;
use core::sync::atomic::AtomicBool;

const RUN: AtomicBool = AtomicBool::new(false);
const HLT: u32 = 0xd440_0000;
const DATA: u64 = RAM_BASE + PAGE_SIZE;
const VBAR: u64 = RAM_BASE + 2 * PAGE_SIZE;

fn vm() -> SoftVm {
    SoftVm::new(SoftVmConfig::for_tests(RAM_MIN)).unwrap()
}

fn words(v: &mut SoftVm, addr: u64, program: &[u32]) {
    for (i, &word) in program.iter().enumerate() {
        v.ram.try_write_u32(addr + 4 * i as u64, word).unwrap();
    }
}

fn run_at(v: &mut SoftVm, pc: u64, budget: u64) -> StepOutcome {
    v.cpu.halted = false;
    v.cpu.pc = pc;
    v.run(budget, &RUN)
}

fn execute(v: &mut SoftVm, word: u32) -> StepOutcome {
    words(v, RAM_BASE, &[word, HLT]);
    run_at(v, RAM_BASE, 256)
}

fn one(v: &mut SoftVm, word: u32) {
    assert_eq!(execute(v, word), StepOutcome::Halted, "instruction {word:08x}");
}

// EL0 cannot HLT, so EL0 instructions end on `SVC #0xffff` with VBAR_EL1 = 0.
fn el0_landing(v: &mut SoftVm, start: u64, svc: u64) {
    assert_eq!(v.cpu.vbar_el1, 0);
    let landing = StepOutcome::Trapped { ec: 0x15, iss: 0xffff, pc: svc };
    assert_eq!((run_at(v, start, 256), v.cpu.el), (landing, 0));
}

fn one_el0(v: &mut SoftVm, word: u32) {
    words(v, RAM_BASE, &[word, exception(Exception::Svc, 0xffff)]);
    el0_landing(v, RAM_BASE, RAM_BASE + 4);
}

/// Decodes the line at `at` by running its first word, an SVC, at EL0.
fn prewarm_el0(v: &mut SoftVm, at: u64) {
    words(v, at, &[exception(Exception::Svc, 0xffff)]);
    el0_landing(v, at, at);
}

fn trap(v: &mut SoftVm, word: u32, ec: u8, iss: u32) {
    assert_eq!(execute(v, word), StepOutcome::Trapped { ec, iss, pc: RAM_BASE }, "instruction {word:08x}");
    assert_eq!(v.cpu.esr_el1, u64::from(ec) << 26 | 1 << 25 | u64::from(iss), "ESR for {word:08x}");
}

fn mask(size: u8) -> u64 {
    u64::MAX >> (64 - (8 << size))
}

#[test]
fn exclusives_ldxr_stxr_clrex_and_exception_clear() {
    let mut v = vm();
    v.cpu.set_x(1, DATA);
    let initial = 0x1234_5678_89ab_cdef;
    let new = 0xa5a5_a5a5_5a5a_5a5a;
    for size in 0..4 {
        for ordered in [false, true] {
            v.ram.try_write_u64(DATA, initial).unwrap();
            v.cpu.set_x(4, new);
            one(&mut v, ldxr(size, ordered, 2, 1));
            assert_eq!(v.cpu.x(2), initial & mask(size));
            let monitor = ExclusiveMonitor { active: true, granule_addr: DATA, size: 1 << size };
            assert_eq!(v.cpu.exclusive, monitor);
            one(&mut v, stlr(size, 4, 1));
            one(&mut v, ldar(size, 3, 1));
            assert_eq!(v.cpu.x(3), new & mask(size));
            assert_eq!(v.cpu.exclusive, monitor);
            one(&mut v, stxr(size, ordered, 5, 2, 1));
            assert_eq!(v.cpu.x(5), 0);
            assert_eq!(v.ram.try_read_u64(DATA).unwrap(), initial);
            one(&mut v, stxr(size, ordered, 5, 4, 1));
            assert_eq!(v.cpu.x(5), 1);
            assert_eq!(v.ram.try_read_u64(DATA).unwrap(), initial);
        }
    }

    for size in 2..4 {
        let bits = 8 << size;
        for ordered in [false, true] {
            let pair = u128::from(initial & mask(size)) | (u128::from(new & mask(size)) << bits);
            v.ram.try_write_u128(DATA, pair).unwrap();
            one(&mut v, ldxp(size, ordered, 2, 3, 1));
            assert_eq!((v.cpu.x(2), v.cpu.x(3)), (initial & mask(size), new & mask(size)));
            assert_eq!(v.cpu.exclusive.size, 2 << size);
            one(&mut v, stxp(size, ordered, 5, 3, 2, 1));
            let swapped = u128::from(new & mask(size)) | (u128::from(initial & mask(size)) << bits);
            assert_eq!(v.ram.try_read_u128(DATA).unwrap(), swapped);
            assert_eq!(v.cpu.x(5), 0);
            one(&mut v, stxp(size, ordered, 5, 2, 3, 1));
            assert_eq!(v.cpu.x(5), 1);
            assert_eq!(v.ram.try_read_u128(DATA).unwrap(), swapped);
        }
    }

    for (clear, syndrome) in [
        (clrex(3), None),
        (exception(Exception::Svc, 1), Some((0x15, 1))),
        (exception(Exception::Brk, 2), Some((0x3c, 2))),
        (exception(Exception::Hvc, 3), Some((0x16, 3))),
        (ERET, None),
    ] {
        one(&mut v, ldxr(3, false, 2, 1));
        v.cpu.elr_el1 = RAM_BASE + 4;
        v.cpu.spsr_el1 = 5;
        let expected = syndrome.map_or(StepOutcome::Halted, |(ec, iss)| StepOutcome::Trapped { ec, iss, pc: RAM_BASE });
        assert_eq!(execute(&mut v, clear), expected);
        assert!(!v.cpu.exclusive.active, "reservation after {clear:08x}");
        one(&mut v, stxr(3, false, 2, 31, 1));
        assert_eq!(v.cpu.x(2), 1);
    }

    // Reserve in the guest and again in its SVC handler. Exception entry
    // invalidates the first reservation, and ERET invalidates the second.
    v.cpu.vbar_el1 = VBAR;
    words(&mut v, VBAR + 0x200, &[stxr(3, true, 6, 31, 1), ldxr(3, true, 2, 1), ERET]);
    words(&mut v, RAM_BASE, &[ldxr(3, false, 2, 1), exception(Exception::Svc, 7), stxr(3, false, 7, 31, 1), HLT]);
    let before = v.ram.try_read_u64(DATA).unwrap();
    assert_eq!(run_at(&mut v, RAM_BASE, 256), StepOutcome::Halted);
    assert_eq!((v.cpu.x(6), v.cpu.x(7), v.ram.try_read_u64(DATA).unwrap()), (1, 1, before));
    v.cpu.vbar_el1 = 0;

    for (addr, size) in [(DATA + 64, 3), (DATA, 2)] {
        v.cpu.set_x(1, DATA);
        one(&mut v, ldxr(3, false, 2, 1));
        v.cpu.set_x(1, addr);
        let before = v.ram.try_read_u64(addr).unwrap();
        one(&mut v, stxr(size, true, 5, 31, 1));
        assert_eq!(v.cpu.x(5), 1);
        assert_eq!(v.ram.try_read_u64(addr).unwrap(), before);
    }
    // Same granule and size suffices; an intervening ordinary store is allowed.
    v.cpu.set_active_sp(DATA);
    one(&mut v, ldxr(3, true, 31, 31));
    v.cpu.set_x(1, DATA + 56);
    one(&mut v, scaled(Transfer::StrX, 4, 1, 0));
    one(&mut v, stxr(3, true, 1, 1, 1));
    assert_eq!(v.cpu.x(1), 0);
    assert_eq!(v.ram.try_read_u64(DATA + 56).unwrap(), DATA + 56);
    for size in 1..4 {
        let mut cases = alloc::vec![
            (ldxr(size, true, 2, 1), false),
            (stxr(size, true, 2, 4, 1), true),
            (ldar(size, 2, 1), false),
            (stlr(size, 4, 1), true)
        ];
        if size >= 2 {
            cases.extend([(ldxp(size, false, 2, 3, 1), false), (stxp(size, false, 2, 3, 4, 1), true)]);
        }
        let before = v.ram.try_read_u128(DATA).unwrap();
        v.cpu.set_x(2, 0xfeed);
        for (word, write) in cases {
            let addr = if decode_insn(word).aux & (1 << 21) != 0 { DATA + (1 << size) } else { DATA + 1 };
            v.cpu.set_x(1, addr);
            trap(&mut v, word, 0x25, 0x21 | u32::from(write) << 6);
            assert_eq!(v.cpu.far_el1, addr);
            assert_eq!(v.cpu.x(2), 0xfeed);
            assert_eq!(v.ram.try_read_u128(DATA).unwrap(), before);
        }
    }
    let end = RAM_BASE + RAM_MIN;
    v.cpu.set_x(1, end);
    for (word, size, iss) in
        [(ldxp(3, true, 2, 3, 1), 16, 0x10), (stxp(3, true, 2, 3, 4, 1), 16, 0x50), (stxr(3, true, 2, 3, 1), 8, 0x50)]
    {
        v.cpu.exclusive = ExclusiveMonitor { active: true, granule_addr: end, size };
        trap(&mut v, word, 0x25, iss);
        assert_eq!(v.cpu.far_el1, end);
        assert_eq!(v.cpu.x(2), 0xfeed);
        assert!(!v.cpu.exclusive.active);
    }
}

#[test]
fn lse_atomics_all_ops_sizes_and_promoted_fast_ops() {
    use Lse::*;
    let mut v = vm();
    v.cpu.set_x(1, DATA);
    for size in 0..4 {
        let mask = mask(size);
        let min = (mask >> 1) + 1;
        let max = min - 1;
        for (op, expected) in [
            (Add, mask),
            (Clr, min),
            (Eor, mask),
            (Set, mask),
            (Smax, max),
            (Smin, min),
            (Umax, min),
            (Umin, max),
            (Swp, max),
        ] {
            for (acquire, release) in [(false, false), (true, true)] {
                v.ram.try_write_u64(DATA, min | !mask).unwrap();
                // Nonzero high bits must be discarded for B/H/W operations.
                v.cpu.set_x(2, max | !mask);
                let word = lse(size, op, acquire, release, 2, 3, 1);
                let decoded = match (size, op) {
                    (3, Add) => Op::Ldadd64,
                    (3, Swp) => Op::Swp64,
                    _ => Op::AtomicSlow,
                };
                assert_eq!(decode_insn(word).op, decoded);
                one(&mut v, word);
                assert_eq!(v.cpu.x(3), min, "old {op:?}/{size}");
                assert_eq!(v.ram.try_read_u64(DATA).unwrap(), expected | !mask, "new {op:?}/{size}");
                // Exercise each store-only alias with overlapping bits (especially LDCLR).
                v.ram.try_write_u64(DATA, 7).unwrap();
                v.cpu.set_x(2, 3);
                one(&mut v, lse(size, op, acquire, release, 2, 31, 1));
                let alias = match op {
                    Add => 10,
                    Clr | Eor => 4,
                    Set | Smax | Umax => 7,
                    Smin | Umin | Swp => 3,
                };
                assert_eq!(v.ram.try_read_u64(DATA).unwrap(), alias);
                assert_eq!(v.cpu.x(31), 0);
            }
        }
        for acquire in [false, true] {
            for release in [false, true] {
                let word = cas(size, acquire, release, 2, 3, 1);
                assert_eq!(decode_insn(word).op, if size == 3 { Op::Cas64 } else { Op::AtomicSlow });
                v.ram.try_write_u64(DATA, 42).unwrap();
                v.cpu.set_x(2, 42 | !mask);
                v.cpu.set_x(3, 43 | !mask);
                one(&mut v, word);
                assert_eq!(v.cpu.x(2), 42);
                let snapshot = v.ram.snapshot_pages();
                let shared = v.ram.read_page(1).as_ptr();
                one(&mut v, word); // expected still 42, memory now 43
                assert_eq!(v.cpu.x(2), 43);
                assert_eq!(v.ram.try_read_u64(DATA).unwrap(), 43);
                assert_eq!(v.ram.read_page(1).as_ptr(), shared, "mismatch promoted shared CAS page");
                drop(snapshot);
            }
        }
        for (word, addr, iss) in [
            (cas(size, false, false, 2, 3, 1), RAM_BASE + RAM_MIN, 0x50),
            (lse(size, Add, true, true, 2, 3, 1), u64::MAX & !7, 0x50),
        ] {
            v.cpu.set_x(1, addr);
            trap(&mut v, word, 0x25, iss);
            assert_eq!(v.cpu.far_el1, addr);
        }
        if size > 0 {
            v.cpu.set_x(1, DATA + 1);
            for word in [cas(size, true, true, 2, 3, 1), lse(size, Swp, false, true, 2, 3, 1)] {
                trap(&mut v, word, 0x25, 0x61);
                assert_eq!(v.cpu.far_el1, DATA + 1);
            }
        }
        v.cpu.set_x(1, DATA);
    }

    for (width, size) in [(Width::W, 2), (Width::X, 3)] {
        let bits = 8 << size;
        for ordered in [false, true] {
            v.ram.try_write_u128(DATA, 15).unwrap();
            v.cpu.set_x(30, 15);
            v.cpu.set_x(2, 11);
            v.cpu.set_x(3, 12);
            let word = casp(width, ordered, ordered, 30, 2, 1);
            assert_eq!(decode_insn(word).op, Op::AtomicSlow);
            one(&mut v, word);
            assert_eq!((v.cpu.x(30), v.cpu.x(31)), (15, 0));
            let snapshot = v.ram.snapshot_pages();
            let shared = v.ram.read_page(1).as_ptr();
            one(&mut v, word);
            assert_eq!(v.cpu.x(30), 11);
            assert_eq!(v.ram.try_read_u128(DATA).unwrap(), 11 | (12 << bits));
            assert_eq!(v.ram.read_page(1).as_ptr(), shared, "mismatch promoted shared CASP page");
            drop(snapshot);
            one(&mut v, casp(width, ordered, ordered, 2, 30, 1));
            assert_eq!(v.ram.try_read_u128(DATA).unwrap(), 11);
            for (addr, iss) in [(DATA + (1 << size), 0x61), (RAM_BASE + RAM_MIN, 0x50)] {
                v.cpu.set_x(1, addr);
                trap(&mut v, word, 0x25, iss);
                assert_eq!(v.cpu.far_el1, addr);
            }
            v.cpu.set_x(1, DATA);
        }
    }
    v.ram.try_write_u64(DATA, 55).unwrap();
    one(&mut v, lse(3, Swp, true, true, 31, 1, 1));
    assert_eq!((v.cpu.x(1), v.ram.try_read_u64(DATA).unwrap()), (55, 0));
    v.cpu.set_active_sp(DATA);
    v.cpu.set_x(4, 5);
    one(&mut v, lse(3, Add, false, false, 4, 4, 31));
    assert_eq!((v.cpu.x(4), v.ram.try_read_u64(DATA).unwrap()), (0, 5));
    v.ram.try_write_u64(DATA, DATA).unwrap();
    v.cpu.set_x(1, DATA);
    one(&mut v, cas(3, false, false, 1, 31, 1));
    assert_eq!(v.ram.try_read_u64(DATA).unwrap(), 0);
    one(&mut v, cas(3, false, false, 31, 1, 1));
    assert_eq!((v.cpu.x(31), v.ram.try_read_u64(DATA).unwrap()), (0, DATA));

    // Prime the next instruction in the same decoded line, then patch it with CASAL.
    words(&mut v, RAM_BASE, &[cas(2, true, true, 2, 3, 1), exception(Exception::Brk, 0)]);
    v.cpu.set_x(1, RAM_BASE + 4);
    v.cpu.set_x(2, u64::from(exception(Exception::Brk, 0)));
    v.cpu.set_x(3, u64::from(HLT));
    assert_eq!(run_at(&mut v, RAM_BASE, 256), StepOutcome::Halted);
    assert_eq!(v.cpu.pc, RAM_BASE + 8);
}

#[test]
fn crc32_and_crc32c_known_vectors() {
    let mut v = vm();
    for (castagnoli, check) in [(false, 0xcbf4_3926), (true, 0xe306_9283)] {
        for sizes in [&[0; 9][..], &[3, 0], &[2, 1, 0, 0, 0]] {
            let mut input = &b"123456789"[..];
            v.cpu.set_w(1, u32::MAX);
            for &size in sizes {
                let len = 1 << size;
                let mut bytes = [0xff; 8];
                bytes[..len].copy_from_slice(&input[..len]);
                input = &input[len..];
                v.cpu.set_x(2, u64::from_le_bytes(bytes));
                one(&mut v, crc32(size, castagnoli, 1, 1, 2));
            }
            assert!(input.is_empty());
            assert_eq!(v.cpu.x(1) ^ u64::from(u32::MAX), check);
        }
    }
}

const SP_EL0: SysReg = (3, 0, 4, 1, 0);
const SPSEL: SysReg = (3, 0, 4, 2, 0);
const DAIF: SysReg = (3, 3, 4, 2, 1);
const MIDR: SysReg = (3, 0, 0, 0, 0);
const CTR: SysReg = (3, 3, 0, 0, 1);
const CNTVCT: SysReg = (3, 3, 14, 0, 2);

#[test]
fn el1_to_el0_svc_brk_illegal_eret_and_ec18_traps() {
    let mut v = vm();
    for offset in [0, 0x200, 0x400] {
        words(&mut v, VBAR + offset, &[HLT]);
    }
    v.cpu.set_x(0, VBAR | 0x7ff);
    one(&mut v, msr((3, 0, 12, 0, 0), 0));
    assert_eq!(v.cpu.vbar_el1, VBAR);
    v.cpu.set_active_sp(DATA + 0x200);
    v.cpu.set_x(0, DATA + 0x100);
    one(&mut v, msr(SP_EL0, 0));
    v.cpu.elr_el1 = RAM_BASE + 64;
    v.cpu.spsr_el1 = 0xb000_0140;
    let landing = exception(Exception::Svc, 0xffff);
    words(&mut v, RAM_BASE + 64, &[landing, exception(Exception::Svc, 0x7654), landing]);
    v.cpu.vbar_el1 = 0;
    let landed = StepOutcome::Trapped { ec: 0x15, iss: 0xffff, pc: RAM_BASE + 64 };
    assert_eq!(execute(&mut v, ERET), landed);
    v.cpu.vbar_el1 = VBAR;
    assert_eq!((v.cpu.el, v.cpu.sp_sel, v.cpu.x(REG_SP)), (0, 0, DATA + 0x100));
    assert_eq!((v.cpu.nzcv, v.cpu.daif), (0xb000_0000, 0x140));
    v.cpu.set_x(REG_SP, DATA + 0x88);
    let retired = v.cpu.retired_insns;
    assert_eq!(run_at(&mut v, RAM_BASE + 68, 256), StepOutcome::Halted);
    assert_eq!(v.cpu.retired_insns - retired, 2, "SVC and handler HLT retire");
    assert_eq!((v.cpu.pc, v.cpu.elr_el1, v.cpu.esr_el1), (VBAR + 0x404, RAM_BASE + 72, 0x5600_7654));
    assert_eq!((v.cpu.spsr_el1, v.cpu.daif), (0xb000_0140, 0x3c0));
    assert_eq!((v.cpu.el, v.cpu.sp_sel, v.cpu.x(REG_SP), v.cpu.sp_el0), (1, 1, DATA + 0x200, DATA + 0x88));
    v.cpu.vbar_el1 = 0;
    let landed = StepOutcome::Trapped { ec: 0x15, iss: 0xffff, pc: RAM_BASE + 72 };
    assert_eq!(execute(&mut v, ERET), landed);
    v.cpu.vbar_el1 = VBAR;
    assert_eq!((v.cpu.pc, v.cpu.x(REG_SP)), (RAM_BASE + 76, DATA + 0x88));
    for (el, sel, offset, mode) in [(0, 0, 0x400, 0), (1, 0, 0, 4), (1, 1, 0x200, 5)] {
        v.cpu.switch_el_sp(el, sel);
        let retired = v.cpu.retired_insns;
        one(&mut v, exception(Exception::Brk, 0xface));
        assert_eq!((v.cpu.pc, v.cpu.elr_el1), (VBAR + offset + 4, RAM_BASE));
        assert_eq!((v.cpu.esr_el1, v.cpu.spsr_el1 & 31), (0xf200_face, mode));
        assert_eq!(v.cpu.retired_insns - retired, 1, "only handler HLT retires");
    }
    for (mode, sel) in [(0x10, 0), (8, 1), (4 | (1 << 20), 0)] {
        v.cpu.switch_el_sp(1, sel);
        v.cpu.spsr_el1 = mode | 0x6000_0080;
        v.cpu.elr_el1 = 3; // IL takes priority over alignment and unmapped fetch.
        one(&mut v, ERET);
        assert_eq!((v.cpu.esr_el1, v.cpu.elr_el1), (0x3a00_0000, 3));
        assert_eq!(v.cpu.spsr_el1, 0x6010_0084 | u64::from(sel));
        assert_eq!(v.cpu.pc, VBAR + if sel == 0 { 4 } else { 0x204 });
        assert!(!v.cpu.pstate_il);
    }
    assert_eq!(
        execute(&mut v, exception(Exception::Hvc, 27)),
        StepOutcome::Trapped { ec: 0x16, iss: 27, pc: RAM_BASE }
    );

    v.cpu.switch_el_sp(0, 0);
    v.cpu.sctlr_el1 = 0;
    v.cpu.far_el1 = DATA;
    one(&mut v, mrs(31, CTR));
    assert_eq!((v.cpu.pc, v.cpu.elr_el1, v.cpu.esr_el1, v.cpu.far_el1), (VBAR + 0x404, RAM_BASE, 0x6232_c3e1, DATA));
    v.cpu.switch_el_sp(0, 0);
    v.cpu.set_x(1, DATA + 7);
    one(&mut v, cas(3, true, true, 2, 3, 1));
    assert_eq!(
        (v.cpu.pc, v.cpu.elr_el1, v.cpu.esr_el1, v.cpu.far_el1),
        (VBAR + 0x404, RAM_BASE, 0x9200_0061, DATA + 7)
    );
    v.cpu.vbar_el1 = 0;
    one(&mut v, spsel(0));
    assert_eq!(v.cpu.x(REG_SP), DATA + 0x88);
    for word in [mrs(1, SP_EL0), msr(SP_EL0, 1)] {
        trap(&mut v, word, 0, 0);
    }
    one(&mut v, mrs(2, SPSEL));
    assert_eq!(v.cpu.x(2), 0);
    one(&mut v, spsel(1));
    one(&mut v, mrs(2, SPSEL));
    assert_eq!((v.cpu.x(2), v.cpu.x(REG_SP)), (1, DATA + 0x200));
    one(&mut v, msr(SPSEL, 31));
    assert_eq!(v.cpu.sp_sel, 0);
    one(&mut v, msr(SPSEL, 2));
    assert_eq!(v.cpu.sp_sel, 1);
    v.cpu.switch_el_sp(0, 0);
    v.cpu.sctlr_el1 = 0;
    for word in [
        mrs(0, MIDR),
        mrs(0, SP_EL0),
        msr(SP_EL0, 0),
        spsel(1),
        mrs(0, SPSEL),
        ERET,
        exception(Exception::Hvc, 0),
        msr((3, 3, 13, 0, 3), 0),
        mrs(0, DAIF),
        daifset(1),
        daifclr(2),
        msr(DAIF, 0),
        msr(CTR, 0),
        msr(CNTVCT, 0),
        sys(0, 8, 7, 0, 31),
        sys(0, 7, 8, 0, 0),
        sys(0, 7, 5, 0, 31),
        HLT,
    ] {
        trap(&mut v, word, 0, 0);
    }
    trap(&mut v, WFI, 1, 0);
    assert!(!v.cpu.wfi);
    v.cpu.sctlr_el1 = 1 << 16;
    assert_eq!(execute(&mut v, WFI), StepOutcome::WaitingForInterrupt { wake_in_ns: None });
    v.cpu.wfi = false;

    trap(&mut v, mrs(0, CTR), 0x18, 0x32c001);
    trap(&mut v, mrs(31, CTR), 0x18, 0x32c3e1);
    v.cpu.sctlr_el1 = 1 << 15;
    one_el0(&mut v, mrs(0, CTR));
    assert_eq!(v.cpu.x(0), 0xb444_c004);

    let zva = sys(3, 7, 4, 1, 0);
    trap(&mut v, zva, 0x18, 0x12dc08);
    trap(&mut v, sys(3, 7, 4, 1, 31), 0x18, 0x12dfe8);
    v.cpu.sctlr_el1 = 1 << 14;
    v.ram.write_bytes(DATA - 1, &[0xab; 66]).unwrap();
    prewarm_el0(&mut v, DATA);
    assert!(v.cache.is_line_decoded(1, 0));
    v.cpu.set_x(0, DATA + 37);
    one_el0(&mut v, zva);
    let mut bytes = [0xff; 66];
    v.ram.read_bytes(DATA - 1, &mut bytes).unwrap();
    assert_eq!((bytes[0], &bytes[1..65], bytes[65]), (0xab, &[0; 64][..], 0xab));
    assert!(!v.cache.is_line_decoded(1, 0));
    for addr in [63, RAM_BASE + RAM_MIN + 17, u64::MAX] {
        v.cpu.set_x(0, addr);
        trap(&mut v, zva, 0x24, 0x50);
        assert_eq!(v.cpu.far_el1, addr);
    }
    v.cpu.set_x(REG_SINK, DATA);
    trap(&mut v, sys(3, 7, 4, 1, 31), 0x24, 0x50);
    assert_eq!(v.cpu.far_el1, 0);
    prewarm_el0(&mut v, DATA);
    v.cpu.set_x(0, DATA);
    for (crm, iss) in [(5, 0x12dc0a), (10, 0x12dc14), (11, 0x12dc16), (14, 0x12dc1c)] {
        v.cpu.sctlr_el1 = 0;
        let word = sys(3, 7, crm, 1, 0);
        trap(&mut v, word, 0x18, iss);
        v.cpu.sctlr_el1 = 1 << 26;
        one_el0(&mut v, word);
        assert!(v.cache.is_line_decoded(1, 0));
    }

    for (key, enable, iss) in [
        (CNTVCT, 2, 0x34f801),
        ((3, 3, 14, 0, 1), 1, 0x32f801),
        ((3, 3, 14, 0, 0), 1, 0x30f801),
        ((3, 3, 14, 0, 0), 2, 0x30f801),
        ((3, 3, 14, 3, 0), 1 << 8, 0x30f807),
        ((3, 3, 14, 2, 0), 1 << 9, 0x30f805),
    ] {
        v.cpu.cntkctl_el1 = 0;
        trap(&mut v, mrs(0, key), 0x18, iss);
        if key == CNTVCT {
            trap(&mut v, mrs(31, key), 0x18, 0x34fbe1);
        }
        let expected = if key.3 != 0 {
            trap(&mut v, msr(key, 0), 0x18, iss - 1);
            6
        } else if key.4 == 0 {
            24_000_000
        } else {
            500
        };
        v.cpu.cntkctl_el1 = enable;
        v.cpu.virtual_ticks = 500;
        v.cpu.insn_tick_rem = 0;
        v.cpu.cntp_cval_el0 = 506;
        v.cpu.cntv_cval_el0 = 506;
        one_el0(&mut v, mrs(0, key));
        assert_eq!(v.cpu.x(0), expected);
        if key.3 != 0 {
            v.cpu.set_x(0, 10);
            one_el0(&mut v, msr(key, 0));
            assert_eq!(if key.3 == 3 { v.cpu.cntv_cval_el0 } else { v.cpu.cntp_cval_el0 }, 510);
        }
    }
    v.cpu.sctlr_el1 = 1 << 9;
    v.cpu.set_x(0, 0xffff_ffff_0000_0041);
    one_el0(&mut v, msr(DAIF, 0));
    one_el0(&mut v, daifset(0b1100));
    one_el0(&mut v, daifclr(0b0101));
    one_el0(&mut v, mrs(2, DAIF));
    assert_eq!(v.cpu.x(2), 0x200);

    for el in [0, 1] {
        v.cpu.switch_el_sp(el, el);
        let addr = RAM_BASE + RAM_MIN;
        v.cpu.set_x(1, addr);
        for (word, write) in [(scaled(Transfer::LdrX, 2, 1, 0), false), (scaled(Transfer::StrX, 2, 1, 0), true)] {
            trap(&mut v, word, 0x24 + el, 0x10 | (u32::from(write) << 6));
            assert_eq!(v.cpu.far_el1, addr);
        }
        v.cpu.sctlr_el1 |= 2;
        v.cpu.set_x(1, DATA + 1);
        for (op, iss) in [(Transfer::LdrX, 0x21), (Transfer::StrX, 0x61)] {
            trap(&mut v, scaled(op, 2, 1, 0), 0x24 + el, iss);
            assert_eq!(v.cpu.far_el1, DATA + 1);
        }
        for (pc, ec, iss) in [(addr, 0x20 + el, 0x10), (addr + 1, 0x22, 0)] {
            assert_eq!(run_at(&mut v, pc, 1), StepOutcome::Trapped { ec, iss, pc });
            assert_eq!((v.cpu.far_el1, v.cpu.elr_el1), (pc, pc));
        }
    }
    assert_eq!(v.audit.pop(), None);
    v.cpu.vbar_el1 = VBAR;
    words(&mut v, VBAR + 0x200, &[0]);
    let retired = v.cpu.retired_insns;
    assert_eq!(run_at(&mut v, VBAR + 0x200, 200), StepOutcome::BudgetExhausted { retired: 0 });
    assert_eq!((v.cpu.pc, v.cpu.retired_insns), (VBAR + 0x200, retired));
    // A cached non-retiring fault must spend exactly one budget unit.
    words(&mut v, RAM_BASE, &[NOP, 0]);
    assert_eq!(run_at(&mut v, RAM_BASE, 200), StepOutcome::BudgetExhausted { retired: 1 });
    assert_eq!(run_at(&mut v, RAM_BASE, 2), StepOutcome::BudgetExhausted { retired: 1 });
    assert_eq!(v.cpu.pc, VBAR + 0x200);
    v.cpu.vbar_el1 = RAM_BASE + RAM_MIN;
    assert_eq!(run_at(&mut v, 3, 5), StepOutcome::BudgetExhausted { retired: 0 });
    assert_eq!((v.cpu.esr_el1 >> 26, v.cpu.far_el1), (0x21, v.cpu.vbar_el1 + 0x200));
}

struct NoEntropy;
impl EntropySource for NoEntropy {
    fn fill_bytes(&mut self, _: &mut [u8]) -> bool {
        false
    }
}

#[test]
fn id_space_debug_stubs_rndr_and_sysreg_undef_audit() {
    let mut v = vm();
    for (key, expected) in [
        (MIDR, 0x000f_0000),
        ((3, 0, 0, 0, 5), 0x8000_0000),
        ((3, 0, 0, 0, 6), 0),
        (CTR, 0xb444_c004),
        ((3, 3, 0, 0, 7), 4),
        ((3, 1, 0, 0, 1), 0x0a20_0023),
        ((3, 1, 0, 0, 0), 0x700f_e01a),
        ((3, 1, 0, 0, 7), 0),
    ] {
        one(&mut v, mrs(0, key));
        assert_eq!(v.cpu.x(0), expected, "ID {key:?}");
    }
    for crm in 1..=7 {
        for op2 in 0..8 {
            let expected = match (crm, op2) {
                (4, 0) => 0x1100_0000_0000_0011,
                (5, 0) => 6,
                (6, 0) => 0x1000_0000_0021_0000,
                (7, 0) => 0x0f00_0022,
                _ => 0,
            };
            one(&mut v, mrs(0, (3, 0, 0, crm, op2)));
            assert_eq!(v.cpu.x(0), expected, "ID CRm={crm} op2={op2}");
        }
    }
    let fixed = [
        (0, 2, 0),
        (0, 2, 2),
        (0, 6, 2),
        (1, 0, 0),
        (1, 0, 4),
        (1, 1, 4),
        (1, 3, 4),
        (1, 4, 4),
        (7, 8, 6),
        (7, 9, 6),
        (7, 14, 6),
    ];
    let banked = (0..16).flat_map(|crm| (4..=7).map(move |op2| (0, crm, op2)));
    for (crn, crm, op2) in fixed.into_iter().chain(banked) {
        let key = (2, 0, crn, crm, op2);
        v.cpu.set_x(0, u64::MAX);
        one(&mut v, msr(key, 0));
        one(&mut v, mrs(0, key));
        assert_eq!(v.cpu.x(0), if (crn, crm, op2) == (1, 1, 4) { 8 } else { 0 }, "debug {key:?}");
        v.cpu.switch_el_sp(0, 0);
        trap(&mut v, mrs(0, key), 0, 0);
        v.cpu.switch_el_sp(1, 1);
    }
    let mut reference = SeededEntropy::new(v.config.rng_seed);
    for available in [true, false] {
        if !available {
            v.entropy = Box::new(NoEntropy);
        }
        for el in [0, 1] {
            v.cpu.switch_el_sp(el, el);
            for op2 in [0, 1] {
                v.cpu.nzcv = 0xf000_0000;
                v.cpu.set_x(2, u64::MAX);
                if el == 0 {
                    one_el0(&mut v, mrs(2, (3, 3, 2, 4, op2)));
                } else {
                    one(&mut v, mrs(2, (3, 3, 2, 4, op2)));
                }
                let expected = if available { (reference.next_u64().unwrap(), 0) } else { (0, 1 << 30) };
                assert_eq!((v.cpu.x(2), v.cpu.nzcv), expected);
            }
        }
    }

    for bank in [2, 3] {
        let (tval, ctl, cval) = ((3, 3, 14, bank, 0), (3, 3, 14, bank, 1), (3, 3, 14, bank, 2));
        v.cpu.virtual_ticks = 100;
        v.cpu.insn_tick_rem = 0;
        v.cpu.set_x(1, 0xffff_fffd);
        one(&mut v, msr(tval, 1));
        one(&mut v, mrs(0, cval));
        assert_eq!(v.cpu.x(0), 97);
        one(&mut v, mrs(0, tval));
        assert_eq!(v.cpu.x(0), 0xffff_fffd);
        v.cpu.set_x(1, u64::MAX);
        one(&mut v, msr(ctl, 1));
        one(&mut v, mrs(0, ctl));
        assert_eq!(v.cpu.x(0), 7, "enabled masked timer past compare");
        v.cpu.set_x(1, 200);
        one(&mut v, msr(cval, 1));
        one(&mut v, mrs(0, ctl));
        assert_eq!(v.cpu.x(0), 3);
        v.cpu.virtual_ticks = 200;
        one(&mut v, mrs(0, ctl));
        assert_eq!(v.cpu.x(0), 7);
        one(&mut v, msr(ctl, 31));
        one(&mut v, mrs(0, ctl));
        assert_eq!(v.cpu.x(0), 0);
    }
    words(&mut v, RAM_BASE, &[mrs(0, CNTVCT), NOP, NOP, NOP, NOP, NOP, NOP, NOP, mrs(1, CNTVCT), HLT]);
    assert_eq!(run_at(&mut v, RAM_BASE, 256), StepOutcome::Halted);
    assert_eq!(v.cpu.x(1), v.cpu.x(0) + 1);

    assert_eq!(v.cpu.tlb_gen, 1);
    v.cpu.tlb_gen = u32::MAX;
    let sctlr = (3, 0, 1, 0, 0);
    one(&mut v, msr(sctlr, 31));
    assert_eq!(v.cpu.tlb_gen, 1);
    v.cpu.set_x(0, 0xfedc << 48);
    one(&mut v, msr((3, 0, 2, 0, 0), 0));
    assert_eq!(v.cpu.cur_asid, 0xdc);
    v.cpu.set_x(0, 0x9876 << 48);
    one(&mut v, msr((3, 0, 2, 0, 1), 0));
    assert_eq!((v.cpu.cur_asid, v.cpu.tlb_gen), (0xdc, 1));
    v.cpu.set_x(0, (1 << 22) | (1 << 36));
    one(&mut v, msr((3, 0, 2, 0, 2), 0));
    assert_eq!((v.cpu.cur_asid, v.cpu.tlb_gen), (0x9876, 2));
    // MMU off: a 40-bit flat map of Device-nGnRnE, Outer Shareable memory.
    v.cpu.set_x(0, 0xabcd_1234_5678_9abc);
    v.cpu.set_x(1, 0x0000_0012_3456_789a);
    for op2 in 0..=3 {
        one(&mut v, sys(0, 7, 8, op2, 0));
        assert_eq!(v.cpu.par_el1, 1, "address size fault, level 0");
        one(&mut v, sys(0, 7, 8, op2, 1));
        assert_eq!(v.cpu.par_el1, 0x0000_0012_3456_7100);
    }
    one(&mut v, sys(0, 7, 8, 0, 31));
    assert_eq!(v.cpu.par_el1, 0x100);
    for crm in [3, 7] {
        for op2 in [0, 1, 2, 3, 5, 7] {
            let generation = v.cpu.tlb_gen;
            one(&mut v, sys(0, 8, crm, op2, 31));
            assert_eq!(v.cpu.tlb_gen, generation + u32::from(op2 == 0), "only VMALLE1 bumps the generation");
        }
    }
    one(&mut v, msr((3, 2, 0, 0, 0), 0));
    one(&mut v, mrs(1, (3, 2, 0, 0, 0)));
    assert_eq!((v.cpu.csselr_el1, v.cpu.x(1)), (12, 12));
    for key in [
        (3, 0, 1, 0, 2),
        (3, 0, 5, 2, 0),
        (3, 0, 6, 0, 0),
        (3, 0, 7, 4, 0),
        (3, 0, 10, 2, 0),
        (3, 0, 13, 0, 4),
        (3, 3, 13, 0, 2),
        (3, 3, 13, 0, 3),
    ] {
        one(&mut v, msr(key, 0));
        one(&mut v, mrs(1, key));
        assert_eq!(v.cpu.x(1), v.cpu.x(0), "round trip {key:?}");
    }
    one(&mut v, msr((3, 0, 13, 0, 1), 0));
    one(&mut v, mrs(1, (3, 0, 13, 0, 1)));
    assert_eq!((v.cpu.x(0) >> 32, v.cpu.x(1)), (0xabcd_1234, 0x5678_9abc), "CONTEXTIDR_EL1 has 32 bits, the rest is RES0");
    v.cpu.set_x(0, u64::MAX);
    for (key, mask) in [((3, 3, 4, 4, 0), 0x07c0_0000), ((3, 3, 4, 4, 1), 0x0800_009f)] {
        one(&mut v, msr(key, 0));
        one(&mut v, mrs(1, key));
        assert_eq!(v.cpu.x(1), u64::from(v.cpu.w(0) & mask), "reserved bits read as zero");
    }
    v.cpu.set_x(REG_SINK, u64::MAX);
    for key in [SP_EL0, (3, 3, 13, 0, 2), (3, 3, 4, 2, 0), (3, 0, 13, 0, 4)] {
        one(&mut v, msr(key, 31));
        one(&mut v, mrs(1, key));
        assert_eq!(v.cpu.x(1), 0, "MSR source XZR {key:?}");
    }
    for key in [(3, 0, 1, 0, 1), (3, 0, 10, 3, 0)] {
        one(&mut v, msr(key, 0));
        one(&mut v, mrs(1, key));
        assert_eq!(v.cpu.x(1), 0);
    }
    assert_eq!(v.audit.pop(), None);
    let unknown = (3, 7, 15, 15, 7);
    for (key @ (op0, op1, crn, crm, op2), write) in [
        (unknown, false),
        (unknown, true),
        (MIDR, true),
        (CNTVCT, true),
        (CTR, true),
        ((3, 3, 2, 4, 0), true),
        ((3, 0, 0, 7, 5), true),
        ((3, 0, 4, 2, 2), true),
        ((1, 3, 7, 4, 1), false),
        ((2, 0, 1, 2, 4), false),
    ] {
        let word = if write { msr(key, 31) } else { mrs(31, key) };
        trap(&mut v, word, 0, 0);
        assert_eq!(
            v.audit.pop(),
            Some(AuditEvent::SysregUndef { op0, op1, crn, crm, op2, is_write: write, pc: RAM_BASE })
        );
        v.cpu.switch_el_sp(0, 0);
        trap(&mut v, word, 0, 0);
        assert_eq!(v.audit.pop(), None);
        v.cpu.switch_el_sp(1, 1);
    }
}
