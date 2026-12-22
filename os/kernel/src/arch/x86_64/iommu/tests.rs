// SPDX-License-Identifier: MIT OR Apache-2.0
//! Deterministic, host-only firmware and remapper model. The observed writes
//! and physical walks below are decoded independently of the table builder.
#![forbid(unsafe_code)]

use super::*;
use firmware::{Refusal, Unit};
use makepad_os_core::{
    acpi::checksum8, hal::PhysAddr, hv::NestedRange, paging::PTE_ADDR_MASK,
    pci::{PciAddr, PciBar, PCI_CLASS_DISPLAY},
};
use std::{cell::{Cell, RefCell}, collections::BTreeMap, rc::{Rc, Weak}};

const RID: u16 = 0x71a;
const BASE: u64 = 0xfed8_0000;
const IDLE_AMD: u64 = 1 << 22 | 1 << 10;
const INTEL_CAP: u64 = 3 << 54 | 47 << 16 | 3 << 9 | 1 << 4;
const INTEL_ECAP: u64 = 0x10 << 8 | 0x1b;
const VECTORS: [u8; 3] = [72, 81, 93];

fn device() -> PciDeviceDesc {
    let mut d = PciDeviceDesc {
        addr: PciAddr::new(0, 7, 3, 2), vendor_id: 0x1234,
        class: PCI_CLASS_DISPLAY, msix_table_size: 4, msix_cap: 0x40, ..Default::default()
    };
    d.bars[0] = PciBar { phys: 0xc000_0000, size: 1 << 20, ..Default::default() };
    d
}

fn path() -> [PciDeviceDesc; 2] {
    [PciAddr::new(0, 0, 5, 0), PciAddr::new(0, 2, 1, 0)].map(|addr|
        PciDeviceDesc { addr, class: 6, subclass: 4, ..Default::default() })
}

fn seal(table: &mut [u8]) {
    let len = table.len() as u32;
    table[4..8].copy_from_slice(&len.to_le_bytes());
    table[9] = 0;
    table[9] = 0u8.wrapping_sub(checksum8(table));
}

fn dmar() -> Vec<u8> {
    let mut t = vec![0; 48];
    t[..4].copy_from_slice(b"DMAR");
    t[36] = 47;
    t[37] = 1;
    t.extend([0, 0, 28, 0, 0, 0, 0, 0]);
    t.extend(BASE.to_le_bytes());
    t.extend([1, 12, 0, 0, 0, 0, 5, 0, 1, 0, 3, 2]);
    t.extend([0, 0, 16, 0, 1, 0, 0, 0]);
    t.extend((BASE + 4096).to_le_bytes());
    seal(&mut t);
    t
}

fn ivrs(entries: &[u8]) -> Vec<u8> {
    let mut t = vec![0; 48 + 24];
    t[..4].copy_from_slice(b"IVRS");
    t[48] = 0x10;
    t[56..64].copy_from_slice(&BASE.to_le_bytes());
    // An explicit model-only boundary. No assumption about the byte origin
    // of real IVHD entries is encoded in the driver or the test fixture.
    t.extend(b"TEST");
    t.extend(entries);
    let len = (t.len() - 48) as u16;
    t[50..52].copy_from_slice(&len.to_le_bytes());
    seal(&mut t);
    t
}

fn model_layout(block: &[u8]) -> Result<amd::Layout<'_>, Refusal> {
    let marker = block.windows(4).position(|w| w == b"TEST").ok_or(Refusal::Malformed)?;
    Ok(amd::Layout { segment: 0, entries: &block[marker + 4..], host_bits: 48, guest_bits: 48, off_control: IDLE_AMD })
}

fn unit(table: &[u8]) -> Result<Unit, Refusal> {
    firmware::find(table, &device(), &path(), 46, false, model_layout)
}

#[test]
fn protected_registers_exclude_assignment_and_overflowing_bar_aliases() {
    use makepad_os_core::{abi::BootInfo, acpi::{HpetInfo, MadtInfo, McfgInfo}};
    let mut bi = BootInfo::zeroed();
    bi.fb.present = 1;
    bi.fb.phys_base = 0xa000_0000;
    bi.fb.size = 0x10_0000;
    bi.virtio_mmio[0].phys_base = 0xd000_0000;
    let mut pci = McfgInfo { count: 1, ..Default::default() };
    pci.entries[0].base = 0xe000_0000;
    let mut irq = MadtInfo::empty();
    irq.lapic_phys_addr = 0xfee0_0000;
    irq.ioapic_count = 1;
    irq.ioapics[0].phys_addr = 0xfec0_0000;
    let spans = firmware::reserved(&bi, &pci, &irq, Some(HpetInfo { phys_addr: 0xfed0_0000 })).unwrap();
    let clear = |d: &PciDeviceDesc| firmware::bars_clear(d, |start, end| firmware::disjoint(&spans, start, end));
    let mut d = device();
    assert!(clear(&d));
    assert!(firmware::disjoint(&spans, BASE, BASE + 4096));
    d.bars[0].size = 4096;
    for base in [0xa000_0000, 0xd000_0000, 0xe00f_f000, 0xfec0_0000, 0xfed0_0000, 0xfeef_f000, u64::MAX - 4095] {
        d.bars[0].phys = base;
        assert!(!clear(&d));
    }
    pci.truncated = true;
    assert!(firmware::reserved(&bi, &pci, &irq, None).is_err());
}

#[test]
fn explicit_dmar_path_precedes_catch_all_and_rejects_malformed_or_shared_units() {
    let original = dmar();
    let u = unit(&original).unwrap();
    assert_eq!((u.base, u.requester, u.host_bits), (BASE, RID, 46));
    for (offset, bad) in [
        (0, 0), (36, 255), (37, 0), (50, 0), (52, 1), (56, 1),
        (64, 2), (65, 0), (65, 11), (69, 4), (70, 7), (72, 32), (75, 4), (78, 20),
    ] {
        let mut t = original.clone();
        t[offset] = bad;
        seal(&mut t);
        assert!(unit(&t).is_err(), "offset {offset}");
    }
    let mut t = original.clone();
    t[37] |= 2;
    seal(&mut t);
    assert!(firmware::find(&t, &device(), &path(), 46, true, model_layout).is_err());
    let mut t = original.clone();
    t[84..92].copy_from_slice(&BASE.to_le_bytes());
    seal(&mut t);
    assert!(unit(&t).is_err());
    let mut t = original.clone();
    t.splice(76..76, [1, 8, 0, 0, 0, 7, 3, 1]);
    t[50] += 8;
    seal(&mut t);
    assert!(unit(&t).is_err());
    let mut t = original.clone();
    t.extend([1, 0, 4, 0]);
    seal(&mut t);
    assert!(unit(&t).is_err());
    let mut path = path();
    path[1].addr.bus = 0;
    assert_eq!(firmware::find(&original, &device(), &path, 46, false, model_layout), Err(Refusal::Malformed));
}

#[test]
fn ivrs_requires_confirmed_entry_origin_no_alias_policy_ranges_or_ivmd() {
    let t = ivrs(&[2, 0x1a, 7, 0]);
    let u = unit(&t).unwrap();
    assert_eq!((u.base, u.requester), (BASE, RID));
    let reason = Refusal::Unknown("unverified IVHD entry origin");
    assert_eq!(firmware::find(&t, &device(), &path(), 46, false, |_| Err(reason)), Err(reason));
    for entry in [&[2, 0x1a, 7][..], &[2, 0x1a, 7, 1], &[2, 0x1a, 8, 0],
        &[3, 0x1a, 7, 0, 4, 0xff, 7, 0], &[0x42, 0x1a, 7, 0, 0, 1, 0, 0],
        &[0x48, 0x1a, 7, 0, 0, 0, 0, 0]] {
        assert!(unit(&ivrs(entry)).is_err());
    }
    for (offset, bad) in [(48, 0x11), (48, 0x40), (50, 0), (50, 0xff), (56, 3)] {
        let mut bad_table = t.clone();
        bad_table[offset] = bad;
        seal(&mut bad_table);
        assert!(unit(&bad_table).is_err());
    }
    let mut reserved = t.clone();
    reserved.extend([0x21, 0, 4, 0]);
    seal(&mut reserved);
    assert!(unit(&reserved).is_err());
    for mut bytes in [t, dmar()] {
        for end in 0..bytes.len() { assert!(unit(&bytes[..end]).is_err()); }
        bytes[9] ^= 0x80;
        assert_eq!(unit(&bytes), Err(Refusal::Malformed));
    }
}

type Words = Vec<Cell<u64>>;
struct Block(u64, Rc<Words>);

impl Page for Block {
    fn pa(&self) -> u64 { self.0 }
    fn read(&self, off: usize) -> u64 { assert_eq!(off % 8, 0); self.1[off / 8].get() }
    fn write(&self, off: usize, value: u64) { assert_eq!(off % 8, 0); self.1[off / 8].set(value); }
}

#[derive(Default)]
struct Model {
    amd: bool,
    regs: RefCell<BTreeMap<u32, u64>>,
    writes: RefCell<Vec<(u32, u64)>>,
    commands: RefCell<Vec<[u64; 2]>>,
    pages: RefCell<BTreeMap<u64, Weak<Words>>>,
    next: Cell<u64>,
    oom_at: Cell<usize>,
    stall: Cell<bool>,
    stale: Cell<bool>,
    halt: Cell<bool>,
    clock: Cell<u64>,
}

#[derive(Clone)]
struct Mock(Rc<Model>);

impl Mock {
    fn new(amd: bool) -> Self {
        let p = Self(Rc::new(Model { amd, ..Default::default() }));
        p.0.next.set(0x10_0000_0000);
        if amd {
            p.set(8, 8 << 56);
            p.set(0x18, IDLE_AMD);
            p.set(0x30, 1 << 16 | 2 << 18);
            for i in 0..4 { p.set(0x60 + i * 8, 1 << 17); }
        } else {
            p.set(8, INTEL_CAP);
            p.set(0x10, INTEL_ECAP);
            p.set(0x1c, 1 << 23);
        }
        p
    }

    fn set(&self, reg: u32, value: u64) { self.0.regs.borrow_mut().insert(reg, value); }

    fn locate(&self, pa: u64) -> (Block, usize) {
        let pages = self.0.pages.borrow();
        let (&start, words) = pages.range(..=pa).next_back().unwrap();
        (Block(start, words.upgrade().expect("DMA to released page")), (pa - start) as usize)
    }

    fn word(&self, pa: u64) -> u64 {
        let (block, offset) = self.locate(pa);
        block.read(offset)
    }

    fn live(&self) -> usize {
        self.0.pages.borrow().values().filter(|v| v.strong_count() != 0).count()
    }

    fn fetch(&self, tail: u64) {
        let (base, head) = if self.0.amd { (self.r64(8) & PTE_ADDR_MASK, 0x2000) } else { (self.r64(0x90), 0x80) };
        let mut offset = self.r64(head);
        for _ in 0..256 {
            if offset == tail { break; }
            let a = self.word(base + offset);
            let b = self.word(base + offset + 8);
            self.0.commands.borrow_mut().push([a, b]);
            let wait = if self.0.amd { a >> 60 == 1 } else { a & 15 == 5 };
            if wait && !self.0.stall.get() {
                let (address, value) = if self.0.amd { (a & 0x000f_ffff_ffff_fff8, b) } else { (b, a >> 32) };
                let (block, slot) = self.locate(address);
                block.write(slot, if self.0.stale.get() { 1 } else { value });
            }
            offset = (offset + 16) % 4096;
        }
        assert_eq!(offset, tail);
        self.set(head, offset);
        if self.0.halt.get() {
            if self.0.amd { self.set(0x2020, 0); } else { self.set(0x34, 1 << 4); }
        }
    }

    fn candidate(&self) -> Result<engine::Candidate<Self>, Refusal> {
        let t = if self.0.amd { ivrs(&[2, 0x1a, 7, 0]) } else { dmar() };
        engine::Candidate::new(self.clone(), unit(&t)?, &device())
    }

    fn domain(&self) -> engine::Domain<Self> {
        self.candidate().unwrap().prepare(&ram(), 6, &VECTORS).unwrap()
    }
}

impl Mmio for Mock {
    fn r8(&self, _: u32) -> u8 { panic!("unexpected byte access") }
    fn r16(&self, _: u32) -> u16 { panic!("unexpected word access") }
    fn w8(&self, _: u32, _: u8) { panic!("unexpected byte access") }
    fn w16(&self, _: u32, _: u16) { panic!("unexpected word access") }
    fn r32(&self, reg: u32) -> u32 { self.r64(reg) as u32 }
    fn r64(&self, reg: u32) -> u64 { self.0.regs.borrow().get(&reg).copied().unwrap_or(0) }

    fn w32(&self, reg: u32, value: u32) {
        self.0.writes.borrow_mut().push((reg, u64::from(value)));
        assert_eq!(reg, 0x18);
        if self.0.amd {
            self.set(reg, u64::from(value));
        } else {
            let sticky = self.r32(0x1c) & (1 << 30 | 1 << 24);
            self.set(0x1c, u64::from(sticky | value));
            if value & (1 << 26) == 0 { self.set(0x80, 0); }
        }
    }

    fn w64(&self, reg: u32, value: u64) {
        self.0.writes.borrow_mut().push((reg, value));
        self.set(reg, value);
        match (self.0.amd, reg) {
            (true, 8) => { self.set(0x2000, 0); self.set(0x2008, 0); }
            (true, 0x18) => self.set(0x2020, if value & 0x1001 == 0x1001 { 0x10 } else { 0 }),
            (true, 0x2008) | (false, 0x88) if value != 0 => self.fetch(value),
            _ => {}
        }
    }
}

impl Platform for Mock {
    type Block = Block;
    type Registers = Self;
    fn regs(&self) -> &Self { self }
    fn is_ram(&self, start: u64, end: u64) -> bool { start >= 4096 && end <= 1 << 46 && start != BASE }
    fn now_ns(&self) -> u64 { self.0.clock.get() }
    fn spin(&self) { self.0.clock.set(self.now_ns() + 1_000_000_000); }
    fn alloc(&self, order: usize, _: u64) -> Result<Block, HalError> {
        if self.0.oom_at.get() == self.live() + 1 { return Err(HalError::OutOfMemory); }
        let base = self.0.next.get();
        self.0.next.set(base + (4096 << order));
        let words = Rc::new(vec![Cell::new(0); 512 << order]);
        self.0.pages.borrow_mut().insert(base, Rc::downgrade(&words));
        Ok(Block(base, words))
    }
}

fn range(gpa: u64, hpa: u64, len: u64) -> NestedRange {
    NestedRange { gpa, hpa: PhysAddr(hpa), len }
}

fn ram() -> [NestedRange; 4] {
    [
        range(0, 0x3_0000_1000, 4096),
        range(0x1f_f000, 0x1_0000_0000, 8192),
        range(0x20_2000, 0x4_0000_0000, 4096),
        range(1 << 32, 0x2_0000_0000, 4096),
    ]
}

impl Mock {
    fn directory(&self, id: u16) -> u64 {
        if self.0.amd { return (self.r64(0) & PTE_ADDR_MASK) + u64::from(id) * 32; }
        let root = self.word(self.r64(0x20) + u64::from(id >> 8) * 16);
        assert_eq!(root & 1, 1);
        (root & PTE_ADDR_MASK) + u64::from(id & 255) * 16
    }

    fn translate(&self, id: u16, gpa: u64) -> Option<u64> {
        let context = self.directory(id);
        let entry = self.word(context);
        let levels = if self.0.amd {
            if entry & 3 != 3 || entry >> 61 & 3 != 3 { return None; }
            entry >> 9 & 7
        } else {
            if entry & 15 != 1 { return None; }
            (self.word(context + 8) & 7) + 2
        };
        let mut table = entry & PTE_ADDR_MASK;
        for level in (0..levels).rev() {
            let at = table + (gpa >> (12 + level * 9) & 511) * 8;
            let value = self.word(at);
            if value == 0 { return None; }
            let flags = if self.0.amd { 3 << 61 | level << 9 | 1 } else { 3 };
            assert_eq!(value & !PTE_ADDR_MASK, flags);
            table = value & PTE_ADDR_MASK;
        }
        Some(table | gpa & 4095)
    }
}

#[test]
fn private_walk_exact_interrupt_routes_invalidation_and_detach() {
    for amd in [false, true] {
        let p = Mock::new(amd);
        for _ in 0..2 {
            p.0.commands.borrow_mut().clear();
            p.0.writes.borrow_mut().clear();
            let mut domain = p.domain();
            assert!(p.0.writes.borrow().is_empty());
            assert!(domain.message(3).is_err());
            domain.enable().unwrap();
            assert!(domain.enable().is_err());
            assert!(domain.detach().is_err());
            for run in ram() {
                for offset in [0, run.len - 1] {
                    assert_eq!(p.translate(RID, run.gpa + offset), Some(run.hpa.0 + offset));
                }
            }
            for bad in [4096, 0x20_1000, 0xc000_0000, 0xfee0_0000, 0x1_0000_1000] {
                assert_eq!(p.translate(RID, bad), None);
            }
            assert_eq!(p.translate(RID + 1, 0), None);
            let d = p.directory(RID);
            let wait;
            if amd {
                assert_eq!(p.word(d + 8), 1);
                assert_eq!(p.word(d + 16) & !PTE_ADDR_MASK, 2 << 60 | 5);
                assert_eq!(p.word(d + 24), 0);
                assert_eq!(p.word(p.directory(RID + 1)), 1);
                assert_eq!(p.word(p.directory(RID + 1) + 16), 1);
                let table = p.word(d + 16) & PTE_ADDR_MASK;
                for (i, &v) in VECTORS.iter().enumerate() {
                    assert_eq!(domain.message(i), Ok((0xfee0_0000, i as u32)));
                    let value = p.word(table + (i / 2 * 8) as u64) >> (i % 2 * 32);
                    assert_eq!(value as u32, u32::from(v) << 16 | 0x601);
                }
                assert_eq!(p.word(table + 8) >> 32, 0);
                let commands = p.0.commands.borrow();
                assert_eq!(commands[..3], [[0x2000_0000_0000_071a, 0],
                    [0x3000_0001_0000_0000, 0x7fff_ffff_ffff_f003], [0x5000_0000_0000_071a, 0]]);
                wait = commands[3][0] & PTE_ADDR_MASK;
                assert_eq!(commands[3], [1 << 60 | wait | 5, 1]);
                assert_eq!(p.r64(0x2008), 64);
            } else {
                assert_eq!(p.word(d + 8), 0x102);
                assert_eq!(p.r64(0xb8) & 4095, 7);
                let table = p.r64(0xb8) & PTE_ADDR_MASK;
                for (i, &v) in VECTORS.iter().enumerate() {
                    assert_eq!(domain.message(i), Ok((0xfee0_0010 + (i as u64) * 32, 0)));
                    assert_eq!(p.word(table + i as u64 * 16), 6 << 40 | u64::from(v) << 16 | 1);
                    assert_eq!(p.word(table + i as u64 * 16 + 8), 0x4_071a);
                }
                assert_eq!(p.word(table + 48), 0);
                let commands = p.0.commands.borrow();
                assert_eq!(commands[..3], [[0x11, 0], [0xd2, 0], [4, 0]]);
                wait = commands[3][1];
                assert_eq!(commands[3], [0x1_0000_0065, wait]);
                assert_eq!(p.r64(0x88), 64);
                let controls: Vec<_> = p.0.writes.borrow().iter().filter_map(|&(reg, v)| (reg == 0x18).then_some(v)).collect();
                assert_eq!(controls, [0, 1 << 26, 0x4400_0000, 0x0500_0000, 0x8400_0000, 0x8600_0000]);
            }
            assert_eq!(p.word(wait), 1);
            domain.block().unwrap();
            domain.block().unwrap();
            assert!(domain.message(0).is_err());
            assert_eq!(p.translate(RID, 0), None);
            assert_eq!(p.word(wait), 5);
            assert_eq!(p.0.commands.borrow().len(), 8);
            if amd {
                assert_eq!(p.word(d) & 3, 3);
                assert_eq!(p.word(d + 16) >> 60, 0);
                assert_eq!(p.word(d + 16) & 1, 1);
            } else {
                assert_eq!(p.word(p.r64(0xb8) & PTE_ADDR_MASK), 0);
            }
            assert!(p.live() > 0);
            domain.detach().unwrap();
            domain.detach().unwrap();
            assert_eq!(p.live(), 0);
            if amd {
                assert_eq!(p.r64(0x18), IDLE_AMD);
                assert_eq!(p.r64(0x2020), 0);
            } else {
                assert_eq!(p.r32(0x1c) & 0x8680_0000, 1 << 23);
            }
        }
    }
}

#[test]
fn malformed_or_aliased_dma_and_invalid_vectors_never_publish() {
    for amd in [false, true] {
        let p = Mock::new(amd);
        for target in [0, 1, 1 << 46, u64::MAX - 4095, 0xfee0_0000, 0xc000_0000, BASE, p.0.next.get()] {
            assert!(p.candidate().unwrap().prepare(&[range(0, target, 4096)], 0, &VECTORS).is_err());
        }
        for r in [range(1, 4096, 4096), range(0, 4096, 1), range(0, 4096, 0),
            range(0xfee0_0000, 4096, 4096), range(1 << 48, 4096, 4096), range(u64::MAX - 4095, 4096, 4096)] {
            assert!(p.candidate().unwrap().prepare(&[r], 0, &VECTORS).is_err());
        }
        for r in [range(0, 12288, 4096), range(8192, 4096, 4096)] {
            assert!(p.candidate().unwrap().prepare(&[range(0, 4096, 8192), r], 0, &VECTORS).is_err());
        }
        for vectors in [&[][..], &[8], &[255], &[62, 62], &[32, 33, 34, 35, 36]] {
            assert!(p.candidate().unwrap().prepare(&ram(), 0, vectors).is_err());
        }
        assert!(p.candidate().unwrap().prepare(&ram(), 255, &VECTORS).is_err());
        p.0.oom_at.set(5);
        assert!(matches!(p.candidate().unwrap().prepare(&ram(), 6, &VECTORS), Err(HalError::OutOfMemory)));
        assert_eq!(p.live(), 0);
        assert!(p.0.writes.borrow().is_empty());
    }
}

#[test]
fn off_state_qi_support_capacity_and_smi_policy_are_required_before_writes() {
    for (amd, reg, bad) in [
        (false, 8, INTEL_CAP & !(1 << 54)), (false, 0x10, INTEL_ECAP & !1),
        (false, 0x10, INTEL_ECAP & !2), (false, 0x10, INTEL_ECAP & !8), (false, 0x1c, 1 << 31),
        (false, 0x20, 4096), (false, 0x28, 1 << 63), (false, 0x108, 1 << 63),
        (false, 0x34, 1 << 4), (false, 0x410, 1), (false, 0x410, 2), (true, 0, 4096), (true, 0x18, IDLE_AMD | 1),
        (true, 0x18, 0), (true, 0x30, 0), (true, 0x30, 1 << 16 | 5 << 18),
        (true, 0x60, 0), (true, 0x78, 3 << 16 | u64::from(RID)), (true, 0x2020, 1 << 4),
    ] {
        let p = Mock::new(amd);
        if reg == 0x410 { p.set(8, INTEL_CAP | 1 << 61); }
        p.set(reg, bad);
        assert!(p.candidate().is_err(), "reg {reg:#x}");
        assert!(p.0.writes.borrow().is_empty());
        assert_eq!(p.live(), 0);
    }
    let p = Mock::new(false);
    p.set(8, INTEL_CAP & !(1 << 10));
    let unit = firmware::find(&dmar(), &device(), &path(), 46, true, model_layout).unwrap();
    let candidate = || engine::Candidate::new(p.clone(), unit, &device());
    p.set(0x10, INTEL_ECAP & !(1 << 4));
    assert!(candidate().is_err());
    p.set(0x10, INTEL_ECAP);
    assert!(candidate().unwrap().prepare(&[range(1 << 39, 4096, 4096)], 6, &VECTORS).is_err());
    let mut domain = candidate().unwrap().prepare(&ram(), 6, &VECTORS).unwrap();
    domain.enable().unwrap();
    assert_eq!(p.r64(0xb8) & 4095, 0x807);
    assert_eq!(p.word(p.r64(0xb8) & PTE_ADDR_MASK) >> 32, 6);
    assert_eq!(p.translate(RID, 0), Some(ram()[0].hpa.0));
    domain.block().unwrap();
    domain.detach().unwrap();
}

#[test]
fn completion_faults_omitted_teardown_and_lost_units_keep_backing_pinned() {
    for amd in [false, true] {
        for phase in 0..5 {
            let p = Mock::new(amd);
            let mut domain = p.domain();
            let live = p.live();
            match phase {
                0 => {
                    p.0.stall.set(true);
                    assert_eq!(domain.enable(), Err(HalError::Io));
                }
                1 | 2 => {
                    domain.enable().unwrap();
                    p.0.stale.set(phase == 1);
                    p.0.halt.set(phase == 2);
                    assert_eq!(domain.block(), Err(HalError::Io));
                }
                3 => {
                    domain.enable().unwrap();
                    domain.block().unwrap();
                    if amd { p.set(0x2020, 0); } else { p.set(0x34, 2); }
                }
                _ => {
                    domain.enable().unwrap();
                    drop(domain);
                    assert_eq!(p.live(), live);
                    continue;
                }
            }
            assert_eq!(domain.detach(), Err(HalError::Io));
            assert_eq!(domain.block(), Err(HalError::Io));
            drop(domain);
            assert_eq!(p.live(), live);
        }
        let p = Mock::new(amd);
        let mut fresh = p.domain();
        if amd { p.set(0x18, 0); } else { p.set(0x1c, 1 << 31); }
        assert!(fresh.enable().is_err());
        assert!(p.0.writes.borrow().is_empty());
        fresh.block().unwrap();
        fresh.detach().unwrap();
        assert_eq!(p.live(), 0);
    }
}

#[test]
fn identity_boot_does_not_reprogram_an_idle_amd_unit() {
    let p = Mock::new(true);
    assert_eq!(translation_off(&p), Translation::WasOff);
    assert!(p.0.writes.borrow().is_empty());
    p.set(0x18, IDLE_AMD | 1);
    assert_eq!(translation_off(&p), Translation::SwitchedOff);
    assert_eq!(p.r64(0x18), IDLE_AMD);
}
