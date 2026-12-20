//! S2 device and boot tests: GICv2, Generic Timer, PL011, PSCI, the FDT
//! builder and the Linux Image loader.
use crate::{
    boot::{validate_image, DEFAULT_CMDLINE, DTB_MAX_BYTES, DTB_PA, KERNEL_PA},
    bus::{Bus, GICC_BASE, GICD_BASE, PL011_BASE},
    dev::{build_fdt, exact_fdt_len, pl011::PL011_RING_CAP, psci::*, timer::ticks_to_ns_sat, FdtParams},
    dev::{GenericTimerState, GicV2State},
    s2_tests::{execute, one, run_at, trap, vm, words, HLT, RUN},
    test_asm::*,
    *,
};
use alloc::{vec, vec::Vec};
use makepad_os_core::{
    arm64::{ImageHeader, IMAGE_FLAGS_4K_ANYWHERE, SCTLR_EL1_MMU_OFF},
    dtb::{DtbMemRegion, DtbView},
};

const B_SELF: u32 = 0x1400_0000;
const VBAR: u64 = RAM_BASE + 0x8000;
const CNTV_TVAL: SysReg = (3, 3, 14, 3, 0);

fn gd(v: &mut SoftVm, off: u64, size: usize) -> u64 { v.bus.read(GICD_BASE + off, size).unwrap() }
fn gd_w(v: &mut SoftVm, off: u64, size: usize, value: u64) { assert!(v.bus.write(GICD_BASE + off, size, value).unwrap()) }
fn gc(v: &mut SoftVm, off: u64) -> u64 { v.bus.read(GICC_BASE + off, 4).unwrap() }
fn gc_w(v: &mut SoftVm, off: u64, value: u64) { assert!(v.bus.write(GICC_BASE + off, 4, value).unwrap()) }
fn uart(v: &mut SoftVm, off: u64) -> u64 { v.bus.read(PL011_BASE + off, 4).unwrap() }

fn gic_on(v: &mut SoftVm, irqs: &[u64]) {
    gd_w(v, 0, 4, 1);
    gc_w(v, 0, 1);
    gc_w(v, 4, 0xff);
    for &irq in irqs {
        gd_w(v, 0x100 + 4 * (irq / 32), 4, 1 << (irq % 32));
    }
}

#[test]
fn gicv2_level_repend_and_timer_tval_deadline_folding() {
    let mut v = vm();
    // TVAL is a signed 32-bit view of CVAL - now.
    (v.cpu.virtual_ticks, v.cpu.insn_tick_rem) = (1000, 0);
    v.cpu.set_x(1, 0xffff_fffb);
    one(&mut v, msr(CNTV_TVAL, 1));
    one(&mut v, mrs(0, CNTV_TVAL));
    assert_eq!((v.cpu.cntv_cval_el0, v.cpu.x(0)), (995, 0xffff_fffb));
    v.cpu.set_x(1, 0x7fff_ffff);
    one(&mut v, msr(CNTV_TVAL, 1));
    assert_eq!(v.cpu.cntv_cval_el0, 1000 + 0x7fff_ffff);
    // One tick per eight retired instructions; idle advance in whole milliseconds.
    v.cpu.insn_tick_rem = 0;
    let (retired, ticks) = (v.cpu.retired_insns, v.cpu.virtual_ticks);
    words(&mut v, RAM_BASE, &[&[NOP; 79][..], &[HLT]].concat());
    assert_eq!(run_at(&mut v, RAM_BASE, 1000), StepOutcome::Halted);
    assert_eq!((v.cpu.retired_insns - retired, v.cpu.virtual_ticks - ticks, v.cpu.insn_tick_rem), (80, 10, 0));
    for (idle, advanced) in [(1, 24_000), (24_001, 48_000), (0, 0), (24_000, 24_000)] {
        let before = v.cpu.virtual_ticks;
        assert_eq!(v.advance_idle_clock(idle), advanced);
        assert_eq!(v.cpu.virtual_ticks - before, advanced);
    }
    v.advance_idle_clock_exact(5);
    assert_eq!((v.cpu.virtual_ticks - ticks, v.cpu.retired_insns - retired), (10 + 96_005, 80));

    // Distributor and CPU interface identification, byte and word priority/target access.
    let mut v = vm();
    assert_eq!([gd(&mut v, 4, 4), gd(&mut v, 8, 4), gd(&mut v, 0xfe8, 4)], [2, 0x0200_043b, 0x20]);
    assert_eq!(gc(&mut v, 0xfc), 0x0002_043b);
    gd_w(&mut v, 0x400 + 40, 1, 0xa0);
    gd_w(&mut v, 0x42c, 4, 0x1122_3344);
    assert_eq!((gd(&mut v, 0x428, 4), gd(&mut v, 0x42e, 2), gd(&mut v, 0x42d, 1)), (0xa0, 0x1122, 0x33));
    gd_w(&mut v, 0x800, 4, 0);
    gd_w(&mut v, 0x800 + 42, 1, 0);
    assert_eq!((gd(&mut v, 0x800, 4), gd(&mut v, 0x828, 4)), (0x0101_0101, 0x0100_0101));
    gd_w(&mut v, 0x828, 2, 0x0101);
    // Only CPU 0 exists and only combined EOI is offered: the other bits read as zero.
    gd_w(&mut v, 0x800 + 41, 1, 0xff);
    gc_w(&mut v, 0, 0x201);
    assert_eq!((gd(&mut v, 0x829, 1), gc(&mut v, 0)), (1, 1));
    // Byte registers take byte, halfword and word accesses: a doubleword reads zero and writes nothing.
    let (priority, targets) = (gd(&mut v, 0x428, 4), gd(&mut v, 0x828, 4));
    for off in [0x428, 0x828] { gd_w(&mut v, off, 8, u64::MAX) }
    assert_eq!([gd(&mut v, 0x428, 8), gd(&mut v, 0x828, 8)], [0, 0]);
    assert_eq!((gd(&mut v, 0x428, 4), gd(&mut v, 0x828, 4)), (priority, targets));
    assert_eq!((priority, targets), (0xa0, 0x0100_0101), "IRQ 42 targets nothing, so a wide write would show");
    gd_w(&mut v, 0xc00, 4, 0);
    for off in [0xc04, 0xc08] { gd_w(&mut v, off, 4, u64::MAX) }
    assert_eq!([0xc00, 0xc04, 0xc08].map(|off| gd(&mut v, off, 4)), [0xaaaa_aaaa, 0, 0xaaaa_aaaa]);
    gd_w(&mut v, 0xc08, 4, 1 << 5);

    // A level interrupt whose line is still high is pending again right after EOI.
    gic_on(&mut v, &[34, 40]);
    v.bus.gic.set_irq_level(40, true);
    assert!(v.bus.gic.irq_pending());
    assert_eq!((gc(&mut v, 0x18), gc(&mut v, 0x0c), gc(&mut v, 0x14)), (40, 40, 0xa0));
    assert_eq!((gc(&mut v, 0x0c), v.bus.gic.irq_pending()), (1023, false));
    gd_w(&mut v, 0x284, 4, 1 << 8);
    gc_w(&mut v, 0x10, 40);
    assert!(v.bus.gic.irq_pending() && v.bus.gic.is_pending(40));
    assert_eq!((gd(&mut v, 0x204, 4) & (1 << 8), gc(&mut v, 0x0c)), (1 << 8, 40));
    v.bus.gic.set_irq_level(40, false);
    gc_w(&mut v, 0x10, 40);
    assert_eq!((v.bus.gic.irq_pending(), gc(&mut v, 0x0c), gc(&mut v, 0x14)), (false, 1023, 0xff));
    // An edge interrupt latches once per rising edge.
    v.bus.gic.set_irq_level(34, true);
    assert_eq!(gc(&mut v, 0x0c), 34);
    gc_w(&mut v, 0x10, 34);
    assert!(!v.bus.gic.irq_pending());
    v.bus.gic.set_irq_level(34, true);
    assert!(!v.bus.gic.irq_pending());
    for high in [false, true] { v.bus.gic.set_irq_level(34, high) }
    assert_eq!(gc(&mut v, 0x0c), 34);
    gc_w(&mut v, 0x10, 34);
    // SGIs through GICD_SGIR (self or target list) and the SGI set/clear-pending bytes.
    for (sgir, pending) in [((1 << 16) | 3, true), ((2 << 24) | 5, true), ((1 << 24) | 6, false), (7, false)] {
        gd_w(&mut v, 0xf00, 4, sgir);
        assert_eq!(v.bus.gic.irq_pending(), pending, "SGIR {sgir:x}");
        if pending {
            let id = gc(&mut v, 0x0c);
            assert_eq!(id, sgir & 15);
            gc_w(&mut v, 0x10, id);
        }
    }
    gd_w(&mut v, 0xf20 + 9, 1, 1);
    assert_eq!((gd(&mut v, 0xf18, 4), gc(&mut v, 0x18)), (0x100, 9));
    gd_w(&mut v, 0xf10 + 9, 1, 1);
    assert!(!v.bus.gic.irq_pending());

    // Preemption: a higher group priority nests under an active interrupt; BPR merges groups; PMR masks.
    let mut v = vm();
    gic_on(&mut v, &[40, 41]);
    gd_w(&mut v, 0x428, 2, 0x4080);
    gd_w(&mut v, 0x204, 4, 1 << 8);
    assert_eq!((gc(&mut v, 0x0c), gc(&mut v, 0x14)), (40, 0x80));
    gd_w(&mut v, 0x204, 4, 1 << 9);
    for (bpr, pmr, preempts) in [(7, 0xff, false), (6, 0xff, true), (0, 0x40, false), (0, 0x41, true)] {
        (gc_w(&mut v, 0x08, bpr), gc_w(&mut v, 0x04, pmr));
        assert_eq!((v.bus.gic.irq_pending(), v.bus.gic.can_signal_irq(41)), (preempts, preempts), "BPR {bpr} PMR {pmr:x}");
    }
    assert_eq!((gc(&mut v, 0x0c), gc(&mut v, 0x14), v.bus.gic.can_signal_irq(40)), (41, 0x40, false));
    gc_w(&mut v, 0x10, 41);
    assert_eq!(gc(&mut v, 0x14), 0x80);
    gc_w(&mut v, 0x10, 40);
    assert_eq!(gc(&mut v, 0x14), 0xff);
    // Snapshots round-trip; a restore with bits the hardware cannot hold is refused.
    let good: GicV2State = v.bus.gic.snapshot();
    let mut bad = [good.clone(), good.clone(), good.clone()];
    (bad[0].gicc_ctlr, bad[1].targets[40], bad[2].targets[3]) = (0x201, 2, 0);
    for state in bad {
        assert_eq!(v.bus.gic.restore(state), Err(SoftVmError::InvalidSnapshot("GICv2 state")));
    }
    assert_eq!((v.bus.gic.restore(good.clone()), v.bus.gic.snapshot()), (Ok(()), good));
    let timer: GenericTimerState = v.timer.snapshot(&v.cpu);
    let bad_timer = [
        GenericTimerState { insn_tick_rem: 8, ..timer.clone() },
        GenericTimerState { cntp_ctl_el0: 4, ..timer.clone() },
    ];
    for state in bad_timer {
        assert_eq!(v.timer.restore(&mut v.cpu, &state), Err(SoftVmError::InvalidSnapshot("timer state")));
    }
    assert_eq!(v.timer.restore(&mut v.cpu, &timer), Ok(()));

    // Deadline folding stops a spinning guest exactly when CNTV fires and takes the IRQ.
    let mut v = vm();
    gic_on(&mut v, &[27]);
    v.cpu.vbar_el1 = VBAR;
    words(&mut v, VBAR + 0x280, &[HLT]);
    words(&mut v, RAM_BASE, &[B_SELF]);
    (v.cpu.virtual_ticks, v.cpu.insn_tick_rem, v.cpu.cntv_cval_el0, v.cpu.cntv_ctl_el0) = (5000, 0, 5100, 1);
    (v.cpu.daif, v.cpu.esr_el1, v.cpu.far_el1) = (0, 0x1234, 0x5678);
    let retired = v.cpu.retired_insns;
    assert_eq!(v.timer.insns_until_next_deadline(&v.cpu), Some(800));
    assert_eq!(run_at(&mut v, RAM_BASE, 1_000_000), StepOutcome::Halted);
    assert_eq!((v.cpu.retired_insns - retired, v.cpu.virtual_ticks), (801, 5100));
    assert_eq!((v.cpu.pc, v.cpu.elr_el1, v.cpu.spsr_el1, v.cpu.daif), (VBAR + 0x284, RAM_BASE, 5, 0x3c0));
    assert_eq!((v.cpu.esr_el1, v.cpu.far_el1, v.bus.gic.hppir()), (0x1234, 0x5678, 27));
    // With PSTATE.I set the fired timer is not folded again: the guest keeps running.
    assert_eq!(v.timer.insns_until_next_deadline(&v.cpu), None);
    assert_eq!(run_at(&mut v, RAM_BASE, 100_000), StepOutcome::BudgetExhausted { retired: 100_000 });

    // WFI wakes on a pending interrupt even while PSTATE.I masks it.
    let mut v = vm();
    gic_on(&mut v, &[27]);
    words(&mut v, RAM_BASE, &[WFI, HLT]);
    (v.cpu.virtual_ticks, v.cpu.insn_tick_rem, v.cpu.cntv_cval_el0, v.cpu.cntv_ctl_el0) = (0, 0, 50, 1);
    let wake = |ticks| StepOutcome::WaitingForInterrupt { wake_in_ns: Some(ticks_to_ns_sat(ticks)) };
    assert_eq!(run_at(&mut v, RAM_BASE, 100), wake(50));
    v.advance_idle_clock_exact(10);
    assert_eq!((v.cpu.wfi, v.run(100, &RUN)), (true, wake(40)));
    v.cpu.cntv_ctl_el0 = 3;
    assert_eq!(v.run(100, &RUN), StepOutcome::WaitingForInterrupt { wake_in_ns: None });
    // A fired timer whose PPI the GIC holds back never wakes the CPU: no deadline, alone or beside a
    // physical timer that can; a far-future deadline saturates instead of wrapping.
    let asleep = |wake_in_ns| StepOutcome::WaitingForInterrupt { wake_in_ns };
    (gd_w(&mut v, 0x180, 4, 1 << 27), gd_w(&mut v, 0x100, 4, 1 << 30));
    (v.cpu.cntv_ctl_el0, v.cpu.cntv_cval_el0) = (1, 0);
    assert_eq!((v.run(100, &RUN), v.timer.next_wake_in_ns(&v.cpu)), (asleep(None), Some(0)));
    (v.cpu.cntp_ctl_el0, v.cpu.cntp_cval_el0) = (1, v.cpu.virtual_ticks + 30);
    assert_eq!(v.run(100, &RUN), wake(30));
    v.cpu.cntp_cval_el0 = u64::MAX;
    assert_eq!(v.run(100, &RUN), asleep(Some(u64::MAX)));
    (v.cpu.cntp_ctl_el0, v.cpu.cntv_cval_el0) = (0, 50);
    gd_w(&mut v, 0x100, 4, 1 << 27);
    assert_eq!((v.advance_idle_clock(1), v.cpu.wfi), (24_000, false));
    assert_eq!((v.run(100, &RUN), v.cpu.pc, v.cpu.daif), (StepOutcome::Halted, RAM_BASE + 8, 0x3c0));

    // IRQ vectors from EL1t, EL1h and EL0 leave ESR and FAR alone; VBAR 0 hands the IRQ to the host.
    let mut v = vm();
    gic_on(&mut v, &[40]);
    gd_w(&mut v, 0x204, 4, 1 << 8);
    v.cpu.vbar_el1 = VBAR;
    for (el, sel, offset, mode) in [(1, 0, 0x080, 4), (1, 1, 0x280, 5), (0, 0, 0x480, 0)] {
        words(&mut v, VBAR + offset, &[HLT]);
        v.cpu.switch_el_sp(el, sel);
        (v.cpu.daif, v.cpu.esr_el1, v.cpu.far_el1, v.cpu.exclusive.active) = (0, 0xe5, 0xfa, true);
        assert_eq!(run_at(&mut v, RAM_BASE, 100), StepOutcome::Halted);
        assert_eq!((v.cpu.pc, v.cpu.elr_el1, v.cpu.spsr_el1 & 31), (VBAR + offset + 4, RAM_BASE, mode));
        assert_eq!((v.cpu.esr_el1, v.cpu.far_el1, v.cpu.el, v.cpu.sp_sel), (0xe5, 0xfa, 1, 1));
        assert!(!v.cpu.exclusive.active);
    }
    // Taking the IRQ costs one unit of budget and retires nothing.
    (v.cpu.daif, v.cpu.retired_insns) = (0, 0);
    let charged = (StepOutcome::BudgetExhausted { retired: 0 }, VBAR + 0x280, 0);
    assert_eq!((run_at(&mut v, RAM_BASE, 1), v.cpu.pc, v.cpu.retired_insns), charged);
    v.cpu.vbar_el1 = 0;
    (v.cpu.daif, v.cpu.spsr_el1, v.cpu.exclusive.active) = (0, 0x3c5, true);
    assert_eq!(run_at(&mut v, RAM_BASE, 100), StepOutcome::Trapped { ec: 0xff, iss: 40, pc: RAM_BASE });
    assert_eq!((v.cpu.elr_el1, v.cpu.spsr_el1, v.cpu.daif, v.cpu.el), (RAM_BASE, 0x3c5, 0, 1));
    assert!(!v.cpu.exclusive.active);
    v.cpu.daif = 0x80;
    words(&mut v, RAM_BASE, &[HLT]);
    assert_eq!(run_at(&mut v, RAM_BASE, 100), StepOutcome::Halted, "masked IRQ is not taken");
}

#[test]
fn pl011_psci_unknown_smccc_and_fdt_two_virtio_roundtrip() {
    let mut v = vm();
    v.cpu.set_x(1, PL011_BASE);
    for byte in *b"Hi" {
        v.cpu.set_x(2, u64::from(byte) | 0xff00);
        one(&mut v, scaled(Transfer::Strb, 2, 1, 0));
    }
    assert_eq!(v.bus.uart.drain_tx(), b"Hi");
    assert_eq!((uart(&mut v, 0x18), uart(&mut v, 0x3c), uart(&mut v, 0x40)), (0x90, 0x20, 0));
    assert!(v.bus.write(PL011_BASE + 0x38, 4, 0x30).unwrap());
    assert_eq!((uart(&mut v, 0x38), uart(&mut v, 0x40), v.bus.uart.irq_asserted()), (0x30, 0x20, true));
    assert!(v.bus.write(PL011_BASE + 0x44, 4, 0x20).unwrap());
    assert_eq!((uart(&mut v, 0x3c), v.bus.uart.irq_asserted()), (0, false));
    // Receive raises SPI 33 until the ring drains.
    gic_on(&mut v, &[33]);
    v.bus.uart.push_rx(b"ok");
    assert_eq!((uart(&mut v, 0x18), uart(&mut v, 0x3c), uart(&mut v, 0x40)), (0x80, 0x10, 0x10));
    assert_eq!((v.bus.gic.irq_pending(), v.bus.gic.hppir()), (true, 33), "a UART access updates SPI 33");
    // Draining RX through UARTDR drops SPI 33 at once: a GICD_ISPENDR1 load in the same slice sees it.
    let ldrb = |rt| scaled(Transfer::Ldrb, rt, 1, 0);
    let ispendr1 = |rt| scaled(Transfer::LdrW, rt, 5, 0x204 / 4);
    v.cpu.set_x(5, GICD_BASE);
    words(&mut v, RAM_BASE, &[ldrb(3), ispendr1(4), ldrb(7), ispendr1(6), ldrb(8), HLT]);
    assert_eq!(run_at(&mut v, RAM_BASE, 256), StepOutcome::Halted);
    assert_eq!([3, 7, 8, 4, 6].map(|r| v.cpu.x(r)), [u64::from(b'o'), u64::from(b'k'), 0, 2, 0]);
    assert!(!v.bus.gic.irq_pending() && uart(&mut v, 0x3c) == 0);
    (v.cpu.vbar_el1, v.cpu.daif) = (VBAR, 0);
    words(&mut v, VBAR + 0x280, &[HLT]);
    v.bus.uart.push_rx(b"x");
    words(&mut v, RAM_BASE, &[NOP, HLT]);
    assert_eq!(run_at(&mut v, RAM_BASE, 100), StepOutcome::Halted);
    assert_eq!((v.cpu.pc, v.cpu.elr_el1, v.bus.gic.hppir()), (VBAR + 0x284, RAM_BASE, 33));
    // Both rings stop at 64 KiB and count what they drop.
    for _ in 0..=PL011_RING_CAP { v.bus.write(PL011_BASE, 1, 0x41).unwrap(); }
    v.bus.uart.push_rx(&vec![7; PL011_RING_CAP + 4]);
    assert_eq!((v.bus.uart.tx_len(), v.bus.uart.tx_dropped), (PL011_RING_CAP, 1));
    assert_eq!((v.bus.uart.rx_len(), v.bus.uart.rx_dropped, uart(&mut v, 0x18)), (PL011_RING_CAP, 5, 0xc0));
    assert_eq!(v.bus.uart.drain_tx().len(), PL011_RING_CAP);
    let ids: Vec<u64> = (0..8).map(|i| uart(&mut v, 0xfe0 + 4 * i)).collect();
    assert_eq!(ids, [0x11, 0x10, 0x14, 0x00, 0x0d, 0xf0, 0x05, 0xb1]);
    assert_eq!(ids[4..].iter().rev().fold(0, |acc, &b| (acc << 8) | b), 0xb105_f00d);
    // Bus transactions are 1, 2, 4 or 8 bytes; anything else is a bus fault, never a panic.
    for (pa, len) in [(GICD_BASE + 0x400, 16), (PL011_BASE, 3), (GICC_BASE, 0)] {
        assert_eq!(v.bus.read(pa, len), Err(SoftVmError::BusFault { pa, len, write: false }));
        assert_eq!(v.bus.write(pa, len, 0), Err(SoftVmError::BusFault { pa, len, write: true }));
    }
    v.bus.gic.write_dist(0x400, 16, u64::MAX);
    assert_eq!((v.bus.gic.read_dist(0x400, 16), v.bus.gic.read_dist(0x400, 8)), (0, 0));

    // PSCI and SMCCC through HVC #0; unknown IDs return NOT_SUPPORTED.
    let (mut v, hvc0) = (vm(), exception(Exception::Hvc, 0));
    for (fid, arg, ret) in [
        // Linux's discovery: PSCI_FEATURES(SMCCC_VERSION), then SMCCC_VERSION.
        (PSCI_FEATURES, u64::from(SMCCC_VERSION), 0), (SMCCC_VERSION, 0, 0x1_0001),
        (SMCCC_ARCH_FEATURES, u64::from(SMCCC_VERSION), 0),
        (SMCCC_ARCH_FEATURES, u64::from(SMCCC_ARCH_FEATURES), 0), (SMCCC_ARCH_FEATURES, 0x8000_8000, NOT_SUPPORTED),
        (PSCI_VERSION, 0, 0x1_0000), (PSCI_FEATURES, u64::from(PSCI_CPU_ON_64), 0),
        (PSCI_FEATURES, u64::from(PSCI_SYSTEM_RESET), 0), (PSCI_FEATURES, 0xc400_0001, NOT_SUPPORTED),
        (PSCI_MIGRATE_INFO_TYPE, 0, 2), (PSCI_AFFINITY_INFO_64, 0, 0), (PSCI_AFFINITY_INFO_64, 1, INVALID_PARAMETERS),
        (PSCI_CPU_ON_64, 0, ALREADY_ON), (PSCI_CPU_ON_64, 0x100, INVALID_PARAMETERS), (PSCI_CPU_OFF, 0, DENIED),
        (0x8600_ff01, 0, u64::MAX), (0xc200_0000, 0, u64::MAX),
    ] {
        v.cpu.set_x(0, 0xffff_ffff_0000_0000 | u64::from(fid));
        v.cpu.set_x(1, arg);
        v.cpu.exclusive.active = true;
        one(&mut v, hvc0);
        assert_eq!((v.cpu.x(0), v.cpu.exclusive.active), (ret, false), "function {fid:x}");
    }
    for (fid, outcome) in [(PSCI_SYSTEM_OFF, StepOutcome::Shutdown), (PSCI_SYSTEM_RESET, StepOutcome::Reset)] {
        v.cpu.set_x(0, u64::from(fid));
        assert_eq!(execute(&mut v, hvc0), outcome);
        assert_eq!((v.cpu.pc, v.cpu.x(0)), (RAM_BASE + 4, 0));
    }
    assert_eq!(execute(&mut v, exception(Exception::Hvc, 1)), StepOutcome::Trapped { ec: 0x16, iss: 1, pc: RAM_BASE });
    v.cpu.switch_el_sp(0, 0);
    trap(&mut v, hvc0, 0, 0);

    // The device tree round-trips through the core parser with exactly two virtio slots.
    let seed = [0x5a; 64];
    let (initrd, ram_size, bootargs) = ((RAM_BASE + 0x60_0000, RAM_BASE + 0x61_0000), 256 << 20, "console=ttyAMA0");
    let params = FdtParams { ram_base: RAM_BASE, ram_size, bootargs, initrd: Some(initrd), rng_seed: Some(&seed) };
    let dtb = build_fdt(&params).unwrap();
    let view = DtbView::parse(&dtb).unwrap();
    assert_eq!((view.total_size(), exact_fdt_len(&params)), (dtb.len(), Some(dtb.len())));
    let header = |at: usize| u32::from_be_bytes([dtb[at], dtb[at + 1], dtb[at + 2], dtb[at + 3]]);
    assert_eq!([0, 4, 20, 24].map(header), [0xd00d_feed, dtb.len() as u32, 17, 16], "magic, totalsize, version 17");
    let cpus = view.top_level("cpus").unwrap();
    assert_eq!(["#address-cells", "#size-cells"].map(|p| cpus.prop(p).and_then(|p| p.as_u32())), [Some(1), Some(0)]);
    assert!(view.machine_is("linux,dummy-virt"));
    assert_eq!((view.chosen_bootargs(), view.chosen_stdout_path()), (Some(bootargs), Some("/pl011@9000000")));
    assert_eq!(view.chosen_initrd(), Some(initrd));
    assert_eq!(view.top_level("chosen").and_then(|c| c.prop("rng-seed")).map(|p| p.value), Some(&seed[..]));
    assert_eq!(view.memory_regions().as_slice(), [DtbMemRegion { base: RAM_BASE, size: ram_size }]);
    let mut mpidrs = [u64::MAX; 4];
    assert_eq!((view.collect_cpu_mpidrs(&mut mpidrs), mpidrs[0]), (1, 0));
    let cpu = view.find_node(|n| n.name == "cpu").unwrap();
    assert_eq!(cpu.prop("enable-method").and_then(|p| p.as_str()), Some("psci"));
    let gic = view.find_by_compatible("arm,cortex-a15-gic").unwrap();
    assert_eq!((gic.reg(0), gic.reg(1), gic.phandle()), (Some((GICD_BASE, 0x1_0000)), Some((GICC_BASE, 0x1_0000)), Some(1)));
    assert!(gic.prop("interrupt-controller").is_some());
    let timer = view.find_by_compatible("arm,armv8-timer").unwrap();
    let ppis: Vec<_> = view.interrupts(&timer).map(|s| (s.gic_intid(), s.gic_flags())).collect();
    assert_eq!(ppis, [29, 30, 27, 26].map(|id| (Some(id), Some(0x104))));
    let uart_node = view.find_by_compatible("arm,pl011").unwrap();
    assert!(uart_node.is_compatible("arm,primecell"));
    assert_eq!(uart_node.reg(0), Some((PL011_BASE, 0x1000)));
    assert_eq!(view.interrupts(&uart_node).map(|s| s.gic_intid()).collect::<Vec<_>>(), [Some(33)]);
    assert_eq!(uart_node.prop("clocks").map(|p| p.value), Some(&[0, 0, 0, 2, 0, 0, 0, 2][..]));
    assert_eq!(uart_node.prop("clock-names").map(|p| p.strings().collect::<Vec<_>>()), Some(vec!["uartclk", "apb_pclk"]));
    let clock = view.find_by_phandle(2).unwrap();
    assert!(clock.is_compatible("fixed-clock"));
    assert_eq!(clock.prop("clock-frequency").and_then(|p| p.as_u32()), Some(24_000_000));
    let psci = view.top_level("psci").unwrap();
    assert!(psci.is_compatible("arm,psci-1.0") && psci.is_compatible("arm,psci-0.2"));
    assert_eq!(psci.prop("method").and_then(|p| p.as_str()), Some("hvc"));
    let mut virtio = Vec::new();
    view.find_node(|n| {
        if n.is_compatible("virtio,mmio") {
            let irq = view.interrupts(n).next().and_then(|s| s.gic_intid());
            virtio.push((n.reg(0), irq, n.prop("dma-coherent").is_some()));
        }
        false
    });
    assert_eq!(virtio, [(Some((0x0a00_0000, 0x1000)), Some(48), true), (Some((0x0a00_1000, 0x1000)), Some(49), true)]);
    let bare = build_fdt(&FdtParams { initrd: None, rng_seed: None, ..params }).unwrap();
    let bare = DtbView::parse(&bare).unwrap();
    assert!(bare.chosen_initrd().is_none() && bare.top_level("chosen").unwrap().prop("rng-seed").is_none());
}

fn image(len: usize, image_size: u64, text_offset: u64, flags: u64) -> Vec<u8> {
    let mut bytes = vec![0x11; len];
    bytes[..64].copy_from_slice(&ImageHeader { code0: HLT, text_offset, image_size, flags }.encode());
    bytes
}

struct NoEntropy;
impl EntropySource for NoEntropy {
    fn fill_bytes(&mut self, _: &mut [u8]) -> bool { false }
}

fn guest_bytes(v: &SoftVm, pa: u64, len: usize) -> Vec<u8> {
    let mut bytes = vec![0; len];
    v.ram.read_bytes(pa, &mut bytes).unwrap();
    bytes
}

#[test]
fn boot_loader_text_offset_zero_and_bad_image_rejection() {
    let mut v = vm();
    let kernel = image(0x2000, 0x30_1000, 0, IMAGE_FLAGS_4K_ANYWHERE);
    let initrd = vec![0x77; 5000];
    let generation = v.cpu.tlb_gen;
    v.cpu.switch_el_sp(0, 0);
    (v.cpu.halted, v.cpu.wfi, v.cpu.pstate_il, v.cpu.sctlr_el1, v.cpu.daif) = (true, true, true, SCTLR_EL1_MMU_OFF | 1, 0);
    v.cpu.set_x(3, 9);
    let layout = v.load_linux_image(&kernel, Some(&initrd)).unwrap();
    let initrd_pa = RAM_BASE + 0x60_0000;
    let (dtb_len, kernel_end) = (layout.dtb_len, KERNEL_PA + 0x30_1000);
    let initrd_at = Some((initrd_pa, initrd_pa + 5000));
    let expected = BootLayout { dtb_pa: RAM_BASE, dtb_len, kernel_pa: RAM_BASE + 0x20_0000, kernel_end, initrd: initrd_at };
    assert_eq!(layout, expected);
    assert_eq!((guest_bytes(&v, KERNEL_PA, kernel.len()), guest_bytes(&v, initrd_pa, initrd.len())), (kernel, initrd));
    // The BSS and the gap before the initrd stay shared zero pages.
    let zero_page = v.ram.read_page(usize::MAX).as_ptr();
    for pa in [KERNEL_PA + 0x2000, KERNEL_PA + 0x30_0000, initrd_pa - 0x1000] {
        assert_eq!(v.ram.read_page(((pa - RAM_BASE) >> 12) as usize).as_ptr(), zero_page, "page {pa:x}");
    }
    let c = &v.cpu;
    assert_eq!((c.pc, c.x(0), c.x(1), c.x(2), c.x(3)), (KERNEL_PA, DTB_PA, 0, 0, 0));
    assert_eq!((c.el, c.sp_sel, c.daif, c.sctlr_el1, c.tlb_gen), (1, 1, 0x3c0, SCTLR_EL1_MMU_OFF, generation + 1));
    assert!(!c.halted && !c.wfi && !c.pstate_il);
    let dtb = guest_bytes(&v, DTB_PA, layout.dtb_len as usize);
    assert_eq!(u32::from_be_bytes([dtb[4], dtb[5], dtb[6], dtb[7]]), layout.dtb_len as u32, "dtb_len is totalsize");
    let view = DtbView::parse(&dtb).unwrap();
    assert_eq!((view.chosen_bootargs(), view.chosen_initrd()), (Some(DEFAULT_CMDLINE), layout.initrd));
    assert_eq!(view.top_level("chosen").and_then(|c| c.prop("rng-seed")).map(|p| p.value.len()), Some(64));
    assert_eq!(view.memory_regions().as_slice(), [DtbMemRegion { base: RAM_BASE, size: RAM_MIN }]);
    assert_eq!(v.run(256, &RUN), StepOutcome::Halted);
    assert_eq!(v.cpu.pc, KERNEL_PA + 4);
    // A second load starts from fresh RAM: the first kernel and initrd do not show through.
    let pfn = |pa: u64| ((pa - RAM_BASE) >> 12) as usize;
    let small = image(0x1000, 0x30_1000, 0, IMAGE_FLAGS_4K_ANYWHERE);
    let reload = v.load_linux_image(&small, None).unwrap();
    assert_eq!(reload.initrd, None);
    for pa in [KERNEL_PA + 0x1000, initrd_pa] {
        assert_eq!(v.ram.read_page(pfn(pa)).as_ptr(), zero_page, "page {pa:x} after reload");
    }
    // A reload that fails leaves RAM and the CPU as they were.
    v.cpu.set_x(5, 0x55);
    let (pc, kernel_page) = (v.cpu.pc, v.ram.read_page(pfn(KERNEL_PA)).as_ptr());
    let too_big = vec![1; RAM_MIN as usize];
    let refused = Err(SoftVmError::InvalidImage("initrd does not fit in guest RAM"));
    assert_eq!(v.load_linux_image(&small, Some(&too_big)), refused);
    assert_eq!((v.cpu.pc, v.cpu.x(5), v.ram.read_page(pfn(KERNEL_PA)).as_ptr()), (pc, 0x55, kernel_page));
    // So does one that fails while staging, after the new DTB is already in the fresh RAM.
    let (live_dtb, live_kernel) = (guest_bytes(&v, DTB_PA, reload.dtb_len as usize), guest_bytes(&v, KERNEL_PA, small.len()));
    let (mut other, generation) = (small.clone(), v.cpu.tlb_gen);
    other[64..].fill(0x22);
    let failed = v.load_linux_image_with(&other, Some(&[7; 64]), |ram: &GuestRam| {
        assert_eq!(ram.try_read_u32(DTB_PA).unwrap(), 0xedfe_0dd0, "the new DTB is staged");
        Err(SoftVmError::OutOfMemory)
    });
    assert_eq!(failed, Err(SoftVmError::OutOfMemory));
    assert_eq!((guest_bytes(&v, DTB_PA, live_dtb.len()), guest_bytes(&v, KERNEL_PA, small.len())), (live_dtb, live_kernel));
    assert_eq!((v.cpu.pc, v.cpu.x(5), v.cpu.tlb_gen), (pc, 0x55, generation));

    // A CONFIG_EFI_STUB Image starts with "MZ" yet is a plain Image; no initrd, no entropy, own cmdline.
    let config = SoftVmConfig { cmdline: "init=/sbin/agent".into(), ..SoftVmConfig::for_tests(RAM_MIN) };
    let mut v = SoftVm::new_with_entropy(config, alloc::boxed::Box::new(NoEntropy)).unwrap();
    let mut stub = image(0x1000, 0, 0, 2);
    stub[..4].copy_from_slice(b"MZ@\xfa");
    let layout = v.load_linux_image(&stub, Some(&[])).unwrap();
    assert_eq!((layout.kernel_end, layout.initrd), (KERNEL_PA + 0x1000, None));
    let dtb = guest_bytes(&v, DTB_PA, layout.dtb_len as usize);
    let view = DtbView::parse(&dtb).unwrap();
    assert_eq!(view.chosen_bootargs(), Some("init=/sbin/agent"));
    assert!(view.top_level("chosen").unwrap().prop("rng-seed").is_none());
    // The largest device tree that fits its 2 MiB slot loads. Four more bytes of bootargs are refused
    // before anything input-sized is allocated or written, and the VM keeps its RAM and CPU state.
    // The bootargs value is padded to 4 bytes ("init=/sbin/agent" takes 20); the blob's total is not.
    let fits = ((DTB_MAX_BYTES - layout.dtb_len) as usize + 20) / 4 * 4 - 1;
    v.config.cmdline = "a".repeat(fits);
    let largest = v.load_linux_image(&stub, None).unwrap().dtb_len;
    assert!(largest <= DTB_MAX_BYTES && largest + 4 > DTB_MAX_BYTES, "largest fitting tree: {largest:#x}");
    v.config.cmdline.push('a');
    let (pc, dtb_page) = (v.cpu.pc, v.ram.read_page(0).as_ptr());
    let refused = Err(SoftVmError::InvalidImage("device tree larger than its 2 MiB slot"));
    assert_eq!(v.load_linux_image(&stub, None), refused);
    assert_eq!((v.cpu.pc, v.ram.read_page(0).as_ptr()), (pc, dtb_page));

    let good = image(0x1000, 0x1000, 0, IMAGE_FLAGS_4K_ANYWHERE);
    let patched = |at: usize, with: &[u8]| {
        let mut bytes = good.clone();
        bytes[at..at + with.len()].copy_from_slice(with);
        bytes
    };
    let (fits_but_no_initrd, any) = (RAM_MIN - 0x30_0000, IMAGE_FLAGS_4K_ANYWHERE);
    for (bytes, initrd, case) in [
        (vec![0; 63], None, "short"), (patched(0, &[0x1f, 0x8b]), None, "gzip"), (patched(0, b"\x7fELF"), None, "ELF"),
        (patched(0, b"MZ\0\0zimg"), None, "EFI zboot"), (patched(0x38, &[0; 4]), None, "missing magic"),
        (image(0x1000, 0x1000, 0x8_0000, any), None, "text_offset"), (image(0x1000, 0x1000, 0, any | 1), None, "big-endian"),
        (image(0x1000, 0x1000, 0, 4), None, "16K pages"), (image(0x1000, 0x1000, 0, 6), None, "64K pages"),
        (image(0x1000, u64::MAX, 0, any), None, "image_size overflow"),
        (image(0x1000, RAM_MIN, 0, any), None, "image_size past RAM"),
        (image(0x1000, fits_but_no_initrd, 0, any), Some(&[1u8][..]), "initrd past RAM"),
    ] {
        let pc = v.cpu.pc;
        assert!(matches!(v.load_linux_image(&bytes, initrd), Err(SoftVmError::InvalidImage(_))), "{case}");
        assert_eq!(v.cpu.pc, pc, "{case} left the CPU alone");
    }
    assert_eq!(validate_image(&image(0x1000, fits_but_no_initrd, 0, any)), Ok(fits_but_no_initrd));
}
