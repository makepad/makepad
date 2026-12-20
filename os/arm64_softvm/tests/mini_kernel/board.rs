use alloc::vec::Vec;
use super::asm::*;
use crate::test_asm::{Transfer::*, *};
use makepad_os_arm64_softvm::{
    bus::*, dev::timer::CNTFRQ_HZ, RAM_BASE, RAM_MIN,
};

// Read a big-endian cell from the device tree into a W register.
fn cell(c: &mut Code, dest: u8, base: u8, index: u16) {
    c.emit(scaled(LdrW, dest, base, index));
    c.emit(unary(Width::W, Unary::RevWord, dest, dest));
}

fn align_cursor(c: &mut Code) {
    c.add(1, 1, 3);
    c.emit(logical_imm(Width::X, Logic::And, 1, 1, true, 62, 61));
}

/// Walk FDT_BEGIN_NODE/FDT_END_NODE/FDT_PROP/NOP/END. Resolve each property's
/// name in the strings block. Verify the RAM, PL011, GIC and both VirtIO reg
/// tuples, including their sizes, before touching the first device.
pub fn discover(c: &mut Code) {
    cell(c, 3, 0, 0);
    c.expect(3, 0xd00d_feed);
    cell(c, 1, 0, 2);
    cell(c, 2, 0, 3);
    cell(c, 8, 0, 9);
    for reg in [1, 2] {
        c.emit(add_shift(Width::X, AddSub::Add, reg, 0, reg, Shift::Lsl, 0));
    }
    c.emit(add_shift(Width::X, AddSub::Add, 8, 8, 1, Shift::Lsl, 0));
    c.imm(15, 0);
    let (token, node, prop, end, skip) = (c.label(), c.label(), c.label(), c.label(), c.label());
    c.bind(token);
    c.cmp(1, 8);
    c.branch(Relative::Cond(2), c.fail); // cursor >= end
    cell(c, 3, 1, 0);
    c.add(1, 1, 4);
    for (n, label) in [(1, node), (2, token), (3, prop), (4, token), (9, end)] {
        c.emit(add_imm(Width::W, AddSub::Subs, 31, 3, n, false));
        c.branch(Relative::Cond(0), label);
    }
    c.branch(Relative::B, c.fail);
    c.bind(node);
    c.emit(scaled(Ldrb, 3, 1, 0));
    c.add(1, 1, 1);
    c.branch(Relative::Compare { width: Width::W, nonzero: true, rt: 3 }, node);
    align_cursor(c);
    c.branch(Relative::B, token);
    c.bind(prop);
    cell(c, 4, 1, 0); // value length
    cell(c, 5, 1, 1); // nameoff
    c.emit(add_shift(Width::X, AddSub::Add, 5, 2, 5, Shift::Lsl, 0));
    c.emit(scaled(LdrW, 5, 5, 0));
    c.add(1, 1, 8);
    c.imm(11, u32::from_le_bytes(*b"reg\0") as u64);
    c.cmp(5, 11);
    c.branch(Relative::Cond(1), skip);
    c.emit(add_imm(Width::X, AddSub::Subs, 31, 4, 16, false));
    c.branch(Relative::Cond(3), skip); // shorter CPU reg
    cell(c, 6, 1, 1);
    let devices = [(RAM_BASE, RAM_MIN), (GICD_BASE, GICD_SIZE), (PL011_BASE, PL011_SIZE),
        (VIRTIO_CONSOLE_BASE, VIRTIO_SLOT_SIZE), (VIRTIO_FS_BASE, VIRTIO_SLOT_SIZE)];
    for (i, (base, size)) in devices.into_iter().enumerate() {
        let next = c.label();
        c.imm(11, base);
        c.cmp(6, 11);
        c.branch(Relative::Cond(1), next);
        for (index, wanted) in [(0, 0), (2, 0), (3, size)] {
            cell(c, 7, 1, index);
            c.expect(7, wanted);
        }
        if base == GICD_BASE {
            c.expect(4, 32);
            cell(c, 7, 1, 5);
            c.expect(7, GICC_BASE);
            cell(c, 7, 1, 7);
            c.expect(7, GICC_SIZE);
        }
        c.imm(11, 1 << i);
        c.emit(logical_shift(Width::X, Logic::Orr, false, 15, 15, 11, Shift::Lsl, 0));
        c.branch(Relative::B, skip);
        c.bind(next);
    }
    c.bind(skip);
    c.emit(add_shift(Width::X, AddSub::Add, 1, 1, 4, Shift::Lsl, 0));
    align_cursor(c);
    c.branch(Relative::B, token);
    c.bind(end);
    c.expect(15, 31);
    for byte in BANNER { c.write(PL011_BASE, StrW, u64::from(*byte)); }
}

pub fn mmu_and_el0(c: &mut Code) {
    // L1[0] covers MMIO. L1[1] selects the low RAM L2. L2[2]
    // uses 4 KiB leaves. Remaining mapped RAM uses 2 MiB blocks.
    c.write(L1, StrX, (1 << 10) | 1);
    c.write(L1 + 8, StrX, L2 | 3);
    for index in [0, 1, 3, 4] {
        let flags = if index < 2 { BLOCK_FLAGS & !(1 << 6) } else { BLOCK_FLAGS };
        c.write(L2 + index * 8, StrX, (RAM_BASE + (index << 21)) | flags);
    }
    c.write(L2 + 16, StrX, L3 | 3);
    c.write(L3, StrX, RO_PAGE | PAGE_FLAGS | (1 << 7));
    c.write(L3 + 8, StrX, (RO_PAGE + 4096) | PAGE_FLAGS);
    c.sysreg((3, 0, 12, 0, 0), VECTORS);
    c.sysreg((3, 0, 1, 0, 2), 3 << 20);
    c.sysreg((3, 0, 10, 2, 0), 0xff04);
    c.sysreg((3, 0, 2, 0, 0), L1);
    c.sysreg((3, 0, 2, 0, 1), L1 | (0x23 << 48));
    c.sysreg((3, 0, 2, 0, 2), 25 | (25 << 16) | (1 << 22) | (2 << 30) | (2 << 32));
    c.sysreg((3, 0, 1, 0, 0), makepad_os_core::arm64::SCTLR_EL1_MMU_OFF | 1);
    c.write(BLOCK + 4096, StrX, 41);
    c.write(OTHER_BLOCK + 4096, StrX, 42);
    c.write(RO_PAGE + 4096, StrX, 10);
    let el0 = c.label();
    c.branch(Relative::Adr(9), el0);
    c.emit(msr((3, 0, 4, 0, 1), 9));
    c.sysreg((3, 0, 4, 0, 0), 0x3c0); // EL0t
    c.emit(ERET);
    c.bind(el0);
    c.imm(1, RO_PAGE + 4096);
    c.imm(3, 7);
    c.emit(lse(3, Lse::Add, true, true, 3, 4, 1));
    c.expect(4, 10);
    c.emit(scaled(LdrX, 4, 1, 0));
    c.expect(4, 17);
    // FMOV S1,W1; DUP V1.4S,V1.S[0]; FADD V0.4S,V1.4S,V1.4S.
    c.imm(1, 0x3fc0_0000);
    c.emit(0x1e27_0021);
    c.emit(0x4e04_0421);
    c.emit(0x4e21_d420);
    c.read(BLOCK + 4096, LdrX, 7);
    c.expect(7, 41);
    c.write(RO_PAGE, StrX, 99); // stage-1 permission abort, retried by handler
    c.read(RO_PAGE, LdrX, 7);
    c.expect(7, 99);
    c.read(BLOCK + 4096, LdrX, 7);
    c.expect(7, 42); // warmed translation invalidated by TLBI at block base
    c.emit(exception(Exception::Svc, 5));
    c.emit(mrs(7, (3, 0, 4, 2, 2)));
    c.expect(7, 4); // EL1
}

pub fn lower_sync() -> Vec<u8> {
    let mut c = Code::new();
    let svc = c.label();
    // The abort returns to the faulting STR. Preserve its address and value.
    for r in 9..=11 { c.add(r + 16, r, 0); }
    c.emit(mrs(12, (3, 0, 5, 2, 0)));
    c.emit(bitfield(Width::X, Bitfield::Ubfm, 13, 12, 26, 31));
    c.imm(11, 0x15);
    c.cmp(13, 11);
    c.branch(Relative::Cond(0), svc);
    c.expect(12, (0x24 << 26) | (1 << 25) | (1 << 6) | 0xf);
    c.emit(mrs(12, (3, 0, 6, 0, 0)));
    c.expect(12, RO_PAGE);
    c.store(RECORD, StrX, 12);
    c.write(L3, StrX, RO_PAGE | PAGE_FLAGS);
    c.write(L2 + 24, StrX, OTHER_BLOCK | BLOCK_FLAGS);
    for va in [RO_PAGE, BLOCK] {
        c.imm(9, va >> 12);
        c.emit(sys(0, 8, 3, 3, 9)); // VAAE1IS
    }
    for r in 9..=11 { c.add(r, r + 16, 0); }
    c.emit(ERET);
    c.bind(svc);
    c.expect(12, (0x15 << 26) | (1 << 25) | 5);
    c.sysreg((3, 0, 4, 0, 0), 0x3c5);
    c.emit(ERET);
    c.finish(VECTORS + 0x400)
}

pub fn timer(c: &mut Code) {
    c.write(GICD_BASE, StrW, 1);
    c.write(GICC_BASE + 4, StrW, 255);
    c.write(GICC_BASE, StrW, 1);
    c.write(GICD_BASE + 0x100, StrW, 1 << TIMER_VIRT_IRQ);
    c.sysreg((3, 3, 14, 3, 0), CNTFRQ_HZ / 1000);
    c.sysreg((3, 3, 14, 3, 1), 1);
    c.emit(daifclr(2));
    c.emit(WFI);
    c.read(RECORD + 8, LdrW, 7);
    c.expect(7, TIMER_VIRT_IRQ.into());
}

pub fn irq() -> Vec<u8> {
    let mut c = Code::new();
    c.read(GICC_BASE + 0x0c, LdrW, 12);
    c.expect(12, TIMER_VIRT_IRQ.into());
    c.store(RECORD + 8, StrW, 12);
    c.sysreg((3, 3, 14, 3, 1), 0);
    c.store(GICC_BASE + 0x10, StrW, 12);
    c.emit(ERET);
    c.finish(VECTORS + 0x280)
}
