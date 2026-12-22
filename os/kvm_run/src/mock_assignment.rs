// SPDX-License-Identifier: MIT OR Apache-2.0
//! Synthetic PCI assignment peer. Only the monitor owns these registers.
//! Both queued invalidations and device requests use guest RAM, including
//! all levels of the translation walk. See docs/hw-specs/x86-pci-assignment.md.
#![forbid(unsafe_code)]

use crate::mock_r8125::{GuestMem, MsiSink};
use makepad_os_core::pci::{
    ecam_offset, MSIX_CTRL_ENABLE, MSIX_CTRL_FUNCTION_MASK, MSIX_ENTRY_CTRL_MASKED,
    PCI_CMD_BUS_MASTER, PCI_CMD_INTX_DISABLE, PCI_CMD_MEM_SPACE,
};

// A separate 1 MiB bridge window beyond the other mock PCI functions.
pub const BAR0_PHYS: u64 = 0xc810_0000;
pub const BAR0_LEN: u64 = 0x4000;
pub const VTD_PHYS: u64 = 0xc820_0000;
const ROOT: u64 = ecam_offset(0, 0, 5, 0);
const CARD: u64 = ecam_offset(0, 1, 0, 0);
const RID: u64 = 0x100;
const TABLE: u32 = 0x2000;
const PBA: u32 = 0x3000;
const PAGE: u64 = 4096;
const ADDR: u64 = (1 << 48) - PAGE;
const MSI: u64 = 0xfee0_0000;
const TE: u32 = 1 << 31;
const SRTP: u32 = 1 << 30;
const QIE: u32 = 1 << 26;
const IRE: u32 = 1 << 25;
const SIRTP: u32 = 1 << 24;
const ACTIVE: u32 = QIE | TE | IRE;
const POINTERS: u32 = SRTP | SIRTP;
const MASTER: u16 = PCI_CMD_BUS_MASTER | PCI_CMD_MEM_SPACE;

/// One explicit endpoint scope rooted at bus 0 via device 5 and device 0.
pub fn dmar_body() -> [u8; 38] {
    let mut body = [0; 38];
    body[0] = 47;
    body[1] = 1;
    body[14] = 26;
    body[20..28].copy_from_slice(&VTD_PHYS.to_le_bytes());
    body[28..].copy_from_slice(&[1, 10, 0, 0, 0, 0, 5, 0, 0, 0]);
    body
}

#[derive(Default)]
struct Stats {
    flr: u64,
    irq: u64,
    denied: u64,
    dma: u64,
    drains: u64,
    illegal_irq: u64,
    illegal_dma: u64,
    faults: u64,
}

fn word(mem: &impl GuestMem, address: u64) -> Option<u64> {
    let mut bytes = [0; 8];
    mem.read(address, &mut bytes).then(|| u64::from_le_bytes(bytes))
}

fn page(pointer: u64, flags: u64) -> Option<u64> {
    (pointer & !ADDR == flags && pointer & ADDR != 0).then_some(pointer & ADDR)
}

/// Coherent legacy mode. A completed publication fence permits translation.
/// A second fence must see the withdrawn context and interrupt entries before
/// the guest can turn the unit off and reclaim any backing.
#[derive(Default)]
struct Remapper {
    status: u32,
    fault: u32,
    root: u64,
    irta: u64,
    queue: u64,
    completion: u64,
    head: u64,
    tail: u64,
    published: bool,
    drained: bool,
}

impl Remapper {
    fn read(&self, reg: u64) -> u64 {
        match reg {
            0 => 0x10,
            0x08 => 3 << 54 | 47 << 16 | 1 << 10, // both drains, 48-bit, four levels
            0x10 => 0x10 << 8 | 0x1b, // IOTLB at 0x108, coherent QI, IR and EIM
            0x1c => u64::from(self.status),
            0x20 => self.root,
            0x34 => u64::from(self.fault),
            0x80 => self.head,
            0x88 => self.tail,
            0x90 => self.queue,
            0xb8 => self.irta,
            _ => 0,
        }
    }

    fn live(&self) -> bool {
        self.status == ACTIVE | POINTERS && self.published && !self.drained && self.fault == 0
    }

    fn context(&self, mem: &impl GuestMem) -> Option<u64> {
        let root = page(self.root, 0)? + (RID >> 8) * 16;
        if word(mem, root + 8)? != 0 { return None }
        Some(page(word(mem, root)?, 1)? + (RID & 255) * 16)
    }

    fn walk_root(&self, mem: &impl GuestMem, context: u64) -> Option<u64> {
        let hi = word(mem, context + 8)?;
        // AW=2, with a nonzero 16-bit domain and no other fields set.
        if hi & !0xffff00 != 2 || hi >> 8 == 0 { return None }
        page(word(mem, context)?, 1)
    }

    fn translate(&self, mem: &impl GuestMem, gpa: u32) -> Option<u64> {
        let address = u64::from(gpa);
        if !self.live() || address % 4 != 0 || (MSI..MSI + (1 << 20)).contains(&address) { return None }
        let context = self.context(mem)?;
        let mut table = self.walk_root(mem, context)?;
        let control = [self.root, context & ADDR, self.queue, self.completion, self.irq_page()?];
        let mut walked = [0; 4];
        // The supported profile uses ordinary read/write pages at every level.
        for (i, shift) in [39, 30, 21, 12].into_iter().enumerate() {
            if control.contains(&table) || walked.contains(&table) { return None }
            walked[i] = table;
            let at = table + ((address >> shift) & 511) * 8;
            table = page(word(mem, at)?, 3)?;
        }
        // A mistaken identity map of the remapper's own metadata must not
        // allow a device write to change subsequent translations or drains.
        if control.contains(&table) || walked.contains(&table) { return None }
        Some(table | (address & (PAGE - 1)))
    }

    fn irq_page(&self) -> Option<u64> {
        page(self.irta, 7 | (self.irta & (1 << 11)))
    }

    fn interrupt(&self, mem: &impl GuestMem, message: [u32; 4]) -> Option<u32> {
        let [lo, hi, data, mask] = message;
        let address = u64::from(lo) | u64::from(hi) << 32;
        // Remappable format without subhandles. IRTA exposes 256 entries.
        if !self.live() || address & !(0xff << 5) != MSI | 0x10 || data != 0 || mask != 0 { return None }
        let handle = address >> 5 & 255;
        let at = self.irq_page()? + handle * 16;
        let route = word(mem, at)?;
        if word(mem, at + 8)? != (1 << 18) | RID || route & !(255 << 16) != 1 { return None }
        // Physical, fixed, edge-triggered and addressed to the boot APIC (0)
        // in either APIC mode. Deliver only in the kernel's MSI-X vector bank.
        let vector = (route >> 16) as u32;
        (0x60..0x80).contains(&vector).then_some(vector)
    }

    fn command(&mut self, value: u32) -> bool {
        let prior = self.status & ACTIVE;
        let pointers = self.status & POINTERS;
        let on = QIE | TE;
        match (prior, value) {
            (0, QIE) if self.queue != 0 && self.head == 0 && self.tail == 0 => {
                self.published = false;
                self.drained = false;
                self.status = QIE;
            }
            (QIE, v) if v == QIE | SRTP && self.root != 0 => self.status |= SRTP,
            (QIE, v) if v == QIE | SIRTP && self.irq_page().is_some() => self.status |= SIRTP,
            (QIE, v) if v == on && pointers == POINTERS && self.published => self.status |= TE,
            (p, ACTIVE) if p == on && self.published && !self.drained => self.status |= IRE,
            (ACTIVE, v) if v == on && self.drained => self.status &= !IRE,
            (p, QIE) if p == on && self.drained => self.status &= !TE,
            (QIE, 0) if self.drained && self.head == self.tail => {
                self.status = 0;
                self.head = 0;
            }
            _ => return false,
        }
        true
    }

    fn submit(&mut self, mem: &impl GuestMem, tail: u64) -> Option<()> {
        // The kernel submits one global context, IOTLB (read and write
        // drains), interrupt entry cache and fenced completion per batch.
        let base = page(self.queue, 0)?;
        if self.status & POINTERS != POINTERS || tail != (self.head + 64) % PAGE { return None }
        let mut at = self.head;
        for command in [0x11, 0xd2, 4] {
            if word(mem, base + at)? != command || word(mem, base + at + 8)? != 0 { return None }
            at = (at + 16) % PAGE;
        }
        let wait = word(mem, base + at)?;
        let finish = word(mem, base + at + 8)?;
        let ticket = (wait >> 32) as u32;
        let ctx = self.context(mem)?;
        let irq = self.irq_page()?;
        if wait as u32 != 0x65 || ticket == 0 || finish & !ADDR != 0 || finish == 0
            || [self.root, ctx & ADDR, irq, base].contains(&finish) || word(mem, finish)? != 0 {
            return None;
        }
        let withdrawing = self.status & ACTIVE == ACTIVE;
        if withdrawing {
            if !self.live() || self.completion != finish || word(mem, ctx)? != 0
                || word(mem, irq)? != 0 || word(mem, irq + 16)? != 0 {
                return None;
            }
        } else {
            if self.status & ACTIVE != QIE || self.published { return None }
            self.walk_root(mem, ctx)?;
        }
        if !mem.write(finish, &ticket.to_le_bytes()) { return None }
        self.completion = if withdrawing { 0 } else { finish };
        self.drained = withdrawing;
        self.published = !withdrawing;
        self.head = tail;
        Some(())
    }

    fn write(&mut self, reg: u64, value: u64, mem: &impl GuestMem, stats: &mut Stats) {
        let state = self.status & ACTIVE;
        let idle = state == 0;
        let accepted = match reg {
            0x18 => self.command(value as u32),
            0x20 if idle && value == 0 || state == QIE && page(value, 0).is_some() => {
                self.root = value;
                true
            }
            0xb8 if idle && value == 0 || state == QIE && page(value, 7 | value & (1 << 11)).is_some() => {
                self.irta = value;
                true
            }
            0x90 if idle && (value == 0 || page(value, 0).is_some()) => {
                self.queue = value;
                true
            }
            0x88 if idle && value == 0 => {
                self.tail = 0;
                true
            }
            0x88 if state & QIE != 0 => {
                self.tail = value;
                if self.submit(mem, value).is_some() {
                    stats.drains += 1;
                    true
                } else { false }
            }
            _ => false,
        };
        if !accepted {
            self.fault |= 1 << 4;
            stats.faults += 1;
        }
    }
}

fn root_config(at: u64) -> u32 {
    match at {
        0 => 0x4d42_1b36,
        4 => 0x0010_0000 | u32::from(MASTER),
        8 => 0x0604_0001,
        0x0c => 1 << 16, // type 1, single function
        0x18 => 0x0001_0100,
        0x1c => 0xf0, // I/O closed
        0x20 => BAR0_PHYS as u32 | (BAR0_PHYS >> 16) as u32,
        0x24 => 0xfff0, // prefetch window closed
        0x34 => 0x40,
        0x40 => 0x0042_0010, // PCIe root port
        0x100 => 0x0001_000d,
        0x104 => 0x001f_001f, // ACS source validation, translation blocking and redirects
        _ => 0,
    }
}

struct Card {
    command: u16,
    bar: u32,
    control: u16,
    table: [[u32; 4]; 2],
    pending: bool,
    gpa: u32,
    status: u32,
}

impl Default for Card {
    fn default() -> Self {
        Self {
            command: 0, bar: 0, control: 0, table: [[0, 0, 0, MSIX_ENTRY_CTRL_MASKED]; 2],
            pending: false, gpa: 0, status: 0,
        }
    }
}

impl Card {
    fn config(&self, at: u64) -> u32 {
        match at {
            0 => 0x4d47_1b36,
            4 => 0x0010_0000 | u32::from(self.command),
            8 => 0x0302_0001,
            0x10 => self.bar,
            0x2c => 0x4d50_4144,
            0x34 => 0x40,
            0x40 => 0x0001_6011 | u32::from(self.control) << 16,
            0x44 => TABLE,
            0x48 => PBA,
            0x60 => 0x0002_0010,
            0x64 => 1 << 28, // FLR
            _ => 0,
        }
    }

    fn quiet(&self) -> bool {
        self.command & PCI_CMD_BUS_MASTER == 0 && self.control & MSIX_CTRL_ENABLE == 0
            && self.table.iter().all(|slot| slot[3] == MSIX_ENTRY_CTRL_MASKED)
    }
}

struct Model {
    unit: Remapper,
    card: Card,
    stats: Stats,
}

impl Model {
    fn new() -> Self {
        Self {
            unit: Remapper::default(), stats: Stats::default(),
            card: Card { bar: BAR0_PHYS as u32, ..Card::default() },
        }
    }

    fn configure(&mut self, at: u64, value: u32) {
        let c = &mut self.card;
        match at {
            4 => {
                let mut command = value as u16 & (MASTER | PCI_CMD_INTX_DISABLE);
                if command & PCI_CMD_BUS_MASTER != 0 && !self.unit.live() {
                    self.stats.illegal_dma += 1;
                    command &= !PCI_CMD_BUS_MASTER;
                }
                c.command = command;
            }
            0x10 if c.command & PCI_CMD_MEM_SPACE == 0 => c.bar = value & !(BAR0_LEN as u32 - 1),
            0x40 => {
                let control = (value >> 16) as u16 & (MSIX_CTRL_ENABLE | MSIX_CTRL_FUNCTION_MASK);
                if control == MSIX_CTRL_ENABLE && !self.unit.live() {
                    self.stats.illegal_irq += 1;
                    return;
                }
                c.control = control;
            }
            0x68 if value & (1 << 15) != 0 => {
                if !c.quiet() || c.command & PCI_CMD_INTX_DISABLE == 0 || self.unit.published {
                    self.stats.faults += 1;
                }
                self.stats.flr += 1;
                *c = Card::default();
            }
            _ => {}
        }
    }

    fn dma(&mut self, mem: &impl GuestMem, value: u32) {
        let c = &mut self.card;
        c.status = 2;
        if c.command & PCI_CMD_BUS_MASTER == 0 || !self.unit.live() {
            self.stats.illegal_dma += 1;
        } else if let Some(physical) = self.unit.translate(mem, c.gpa) {
            if mem.write(physical, &value.to_le_bytes()) {
                c.status = 1;
                c.pending = true;
                self.stats.dma += 1;
            } else {
                self.stats.illegal_dma += 1;
            }
        } else {
            self.stats.denied += 1;
        }
    }

    fn flush(&mut self, mem: &impl GuestMem, irq: &impl MsiSink) {
        let c = &mut self.card;
        if !c.pending || c.command & PCI_CMD_BUS_MASTER == 0 || c.control != MSIX_CTRL_ENABLE
            || c.table[0][3] & MSIX_ENTRY_CTRL_MASKED != 0 { return }
        if let Some(vector) = self.unit.interrupt(mem, c.table[0]) {
            irq.msi(MSI, vector);
            self.stats.irq += 1;
        } else {
            self.stats.illegal_irq += 1;
        }
        c.pending = false;
    }

    fn bar(&mut self, mem: &impl GuestMem, at: u32, write: Option<u32>) -> u32 {
        if u64::from(self.card.bar) != BAR0_PHYS || self.card.command & PCI_CMD_MEM_SPACE == 0 {
            return u32::MAX;
        }
        match at {
            0 => 0x4d50_4755,
            4 => {
                if let Some(gpa) = write { self.card.gpa = gpa; }
                self.card.gpa
            }
            8 => {
                if let Some(value) = write { self.dma(mem, value); }
                0
            }
            12 => self.card.status,
            PBA => u32::from(self.card.pending),
            x if (TABLE..TABLE + 32).contains(&x) => {
                let n = (x - TABLE) as usize / 4;
                let entry = &mut self.card.table[n / 4][n % 4];
                if let Some(value) = write {
                    *entry = if n % 4 == 3 { value & MSIX_ENTRY_CTRL_MASKED } else { value };
                }
                *entry
            }
            _ => 0,
        }
    }

    // The kernel uses naturally aligned DWORDs for config and device
    // registers, and single, aligned QWORD accesses for wide VT-d registers.
    fn mmio(&mut self, mem: &impl GuestMem, irq: &impl MsiSink, ecam: u64,
        addr: u64, is_write: bool, data: &mut [u8]) -> bool {
        let root = ecam + ROOT;
        let card = ecam + CARD;
        let wide = (VTD_PHYS..VTD_PHYS + PAGE).contains(&addr);
        if !wide && !(root..root + PAGE).contains(&addr) && !(card..card + PAGE).contains(&addr)
            && !(BAR0_PHYS..BAR0_PHYS + BAR0_LEN).contains(&addr) { return false }
        let reg = addr & (PAGE - 1);
        let len = if wide && !matches!(reg, 0 | 0x18 | 0x1c | 0x34) { 8 } else { 4 };
        if data.len() != len || addr % len as u64 != 0 {
            self.stats.faults += 1;
            if !is_write { data.fill(0xff); }
            return true;
        }
        let mut bytes = [0; 8];
        bytes[..len].copy_from_slice(data);
        let value = u64::from_le_bytes(bytes);
        let reply = if wide {
            if is_write {
                if reg == 0x88 && self.unit.live() && !self.card.quiet() { self.stats.faults += 1; }
                self.unit.write(reg, value, mem, &mut self.stats);
            }
            self.unit.read(reg)
        } else if (root..root + PAGE).contains(&addr) {
            u64::from(root_config(reg))
        } else if (card..card + PAGE).contains(&addr) {
            if is_write { self.configure(reg, value as u32); }
            u64::from(self.card.config(reg))
        } else {
            u64::from(self.bar(mem, (addr - BAR0_PHYS) as u32, is_write.then_some(value as u32)))
        };
        if is_write { self.flush(mem, irq); }
        else { data.copy_from_slice(&reply.to_le_bytes()[..len]); }
        true
    }

    fn report(&self) -> (String, bool) {
        let s = &self.stats;
        let line = format!("flr={} irq={} denied={} dma={} drains={} illegal_irq={} illegal_dma={} faults={}",
            s.flr, s.irq, s.denied, s.dma, s.drains, s.illegal_irq, s.illegal_dma, s.faults);
        let r = &self.unit;
        let clean = self.card.quiet() && !self.card.pending && r.status == 0 && r.fault == 0
            && [r.root, r.irta, r.queue, r.completion, r.head, r.tail].iter().all(|&x| x == 0)
            && s.illegal_irq == 0 && s.illegal_dma == 0 && s.faults == 0;
        (line, clean)
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub use host::MockAssignment;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod host {
    use super::*;
    use crate::{mock_nv::ECAM_PHYS, mock_r8125::Msi, virtio_mmio::GuestRam};
    use std::sync::Mutex;

    pub struct MockAssignment {
        model: Mutex<Model>,
        ram: GuestRam,
        irq: Msi,
    }

    impl MockAssignment {
        pub fn new(ram: GuestRam, vm_fd: i32) -> Self {
            Self { model: Mutex::new(Model::new()), ram, irq: Msi { vm_fd } }
        }

        pub fn mmio(&self, addr: u64, is_write: bool, data: &mut [u8]) -> bool {
            self.model.lock().unwrap().mmio(&self.ram, &self.irq, ECAM_PHYS, addr, is_write, data)
        }

        pub fn report(&self) -> (String, bool) {
            self.model.lock().unwrap().report()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_core::pci::{assignment, describe, reset::Reset, ConfigAccess, PciAddr, PciDeviceDesc};
    use std::cell::RefCell;

    const ECAM: u64 = 0xb000_0000;
    const GPU: u64 = ECAM + CARD;
    const DEVICE: u64 = BAR0_PHYS;
    const SLOT: u64 = DEVICE + TABLE as u64;
    const PENDING: u64 = DEVICE + PBA as u64;
    const QUIET: u32 = (PCI_CMD_MEM_SPACE | PCI_CMD_INTX_DISABLE) as u32;

    struct Bench {
        model: RefCell<Model>,
        ram: RefCell<Vec<u8>>,
        sent: RefCell<Vec<(u64, u32)>>,
    }

    impl GuestMem for Bench {
        fn read(&self, gpa: u64, out: &mut [u8]) -> bool {
            let Ok(at) = usize::try_from(gpa) else { return false };
            let mem = self.ram.borrow();
            let Some(data) = mem.get(at..at.saturating_add(out.len())) else { return false };
            out.copy_from_slice(data);
            true
        }

        fn write(&self, gpa: u64, data: &[u8]) -> bool {
            let Ok(at) = usize::try_from(gpa) else { return false };
            let mut mem = self.ram.borrow_mut();
            let Some(out) = mem.get_mut(at..at.saturating_add(data.len())) else { return false };
            out.copy_from_slice(data);
            true
        }
    }

    impl MsiSink for Bench {
        fn msi(&self, addr: u64, data: u32) { self.sent.borrow_mut().push((addr, data)); }
    }

    struct Ecam<'a>(&'a Bench, u64);
    impl ConfigAccess for Ecam<'_> {
        fn read32(&self, offset: u16) -> u32 { self.0.read32(self.1 + u64::from(offset)) }
        fn write32(&self, offset: u16, value: u32) { self.0.write32(self.1 + u64::from(offset), value); }
    }

    impl Bench {
        fn new() -> Self {
            Self { model: RefCell::new(Model::new()), ram: RefCell::new(vec![0; 65536]), sent: RefCell::default() }
        }

        fn access(&self, address: u64, write: bool, data: &mut [u8]) {
            assert!(self.model.borrow_mut().mmio(self, self, ECAM, address, write, data));
        }

        fn read32(&self, address: u64) -> u32 {
            let mut data = [0; 4];
            self.access(address, false, &mut data);
            u32::from_le_bytes(data)
        }

        fn write32(&self, address: u64, value: u32) {
            self.access(address, true, &mut value.to_le_bytes());
        }

        fn reg(&self, offset: u64) -> u64 {
            let mut data = [0; 8];
            self.access(VTD_PHYS + offset, false, &mut data);
            u64::from_le_bytes(data)
        }

        fn set(&self, offset: u64, value: u64) {
            self.access(VTD_PHYS + offset, true, &mut value.to_le_bytes());
        }

        fn put(&self, address: u64, value: u64) {
            assert!(self.write(address, &value.to_le_bytes()));
        }

        fn change(&self, cmd: u32, status: u32) {
            self.write32(VTD_PHYS + 0x18, cmd);
            assert_eq!(self.read32(VTD_PHYS + 0x34), 0);
            assert_eq!(self.read32(VTD_PHYS + 0x1c), status);
        }

        fn reset(&self) {
            self.write32(GPU + 4, QUIET);
            self.write32(GPU + 0x40, u32::from(MSIX_CTRL_FUNCTION_MASK) << 16);
            for offset in [12, 28] { self.write32(SLOT + offset, 1); }
            let cfg = Ecam(self, GPU);
            let reset = Reset::select(&cfg, false, None).unwrap();
            assert_eq!(reset, Reset::Function);
            reset.run(&cfg, None, |delay| { assert_eq!(delay, 100_000); true }).unwrap();
            assert_eq!(self.read32(DEVICE), 0x4d50_4755);
            assert_eq!((self.read32(DEVICE + 4), self.read32(DEVICE + 12)), (0, 0));
            assert_eq!((self.read32(SLOT), self.read32(SLOT + 12), self.read32(PENDING)), (0, 1, 0));
        }

        fn prepare(&self, frame: u64, extended: bool) {
            self.reset();
            for (addr, word) in [
                (0x1010, 0x2001), (0x2000, 0x3001), (0x2008, 0x102),
                (0x3000, 0x4003), (0x4000, 0x5003), (0x5000, 0x6003), (0x6100, frame | 3),
                (0x7000, 0x60_0001), (0x7008, 0x40100), (0x7010, 0x61_0001), (0x7018, 0x40100),
            ] { self.put(addr, word); }
            self.set(0x88, 0);
            self.set(0x90, 0x8000);
            self.change(QIE, QIE);
            self.set(0x20, 0x1000);
            self.change(QIE | SRTP, QIE | SRTP);
            self.set(0xb8, if extended { 0x7807 } else { 0x7007 });
            self.change(QIE | SIRTP, QIE | POINTERS);
        }

        fn queue(&self, offset: u64) {
            self.put(0x9000, 0);
            let ticket = offset / 16 + 1;
            for (i, value) in [0x11, 0, 0xd2, 0, 4, 0, ticket << 32 | 0x65, 0x9000].into_iter().enumerate() {
                self.put(0x8000 + offset + i as u64 * 8, value);
            }
        }

        fn fence(&self, offset: u64) {
            self.queue(offset);
            self.set(0x88, offset + 64);
            assert_eq!(self.reg(0x80), offset + 64);
            assert_eq!(word(self, 0x9000), Some(offset / 16 + 1));
        }

        fn enable(&self) {
            self.fence(0);
            self.change(QIE | TE, QIE | TE | POINTERS);
            self.change(ACTIVE, ACTIVE | POINTERS);
            self.write32(SLOT, 0xfee0_0010);
            self.write32(SLOT + 12, 0);
            self.write32(GPU + 0x40, u32::from(MSIX_CTRL_ENABLE) << 16);
            self.write32(GPU + 4, QUIET | u32::from(PCI_CMD_BUS_MASTER));
        }

        fn release(&self) {
            self.write32(GPU + 4, QUIET);
            self.write32(GPU + 0x40, u32::from(MSIX_CTRL_FUNCTION_MASK) << 16);
            self.write32(SLOT + 12, 1);
            for addr in [0x2000, 0x7000, 0x7010] { self.put(addr, 0); }
            self.fence(64);
            self.reset();
            self.write32(GPU + 4, u32::from(PCI_CMD_INTX_DISABLE));
            self.change(QIE | TE, QIE | TE | POINTERS);
            self.change(QIE, QIE | POINTERS);
            self.change(0, 0);
            assert_eq!(self.reg(0x80), 0);
            for offset in [0x88, 0x90, 0x20, 0xb8] {
                self.set(offset, 0);
                assert_eq!(self.reg(offset), 0);
            }
            assert!(self.model.borrow().report().1);
        }

        fn dma(&self, gpa: u32, value: u32) -> u32 {
            self.write32(DEVICE + 4, gpa);
            self.write32(DEVICE + 8, value);
            self.read32(DEVICE + 12)
        }
    }

    #[test]
    fn assignment_peer_pci_admission_and_firmware_scope() {
        let board = Bench::new();
        let card = Ecam(&board, GPU);
        let port = Ecam(&board, ECAM + ROOT);
        let desc = describe(&card, PciAddr::new(0, 1, 0, 0));
        assert_eq!((desc.vendor_id, desc.device_id, desc.class, desc.subclass, desc.rev_id), (0x1b36, 0x4d47, 3, 2, 1));
        assert_eq!((desc.bars[0].phys, desc.bars[0].size), (BAR0_PHYS, BAR0_LEN));
        assert_eq!((desc.msix_table_size, desc.msix_table_offset, desc.msix_pba_offset), (2, TABLE, PBA));
        assert_eq!(card.read32(0x2c), 0x4d50_4144);
        assignment::check_endpoint(&card, &desc).unwrap();
        assignment::check_root(&port, &desc).unwrap();
        let root = describe(&port, PciAddr::new(0, 0, 5, 0));
        let kvm = makepad_os_core::abi::BOOT_FLAG_KVM;
        let qualified = |flags, device: &PciDeviceDesc| assignment::qualified_handoff(flags, &root, device, card.read32(0x2c));
        assert!(qualified(kvm, &desc), "{desc:?}");
        assert!(!qualified(0, &desc));
        assert!(!qualified(kvm, &PciDeviceDesc { vendor_id: 0x10de, ..desc }));
        assert!(!qualified(kvm, &PciDeviceDesc { msix_table_offset: 0x1000, ..desc }));
        let mut alias = desc;
        alias.bars[1] = alias.bars[0];
        assert!(!qualified(kvm, &alias));
        assert_eq!(assignment::layout(&desc, 4 << 30..8 << 30).unwrap().bars[0].phys, 0xc000_0000);
        let table = dmar_body();
        assert_eq!(&table[12..20], &[0, 0, 26, 0, 0, 0, 0, 0]);
        assert_eq!(&table[20..28], &VTD_PHYS.to_le_bytes());
        assert_eq!(&table[28..], &[1, 10, 0, 0, 0, 0, 5, 0, 0, 0]);
        assert!(!board.model.borrow_mut().mmio(&board, &board, ECAM, GPU + PAGE, false, &mut [0; 4]));
    }

    #[test]
    fn assignment_peer_withdraw_reset_and_rebind_to_different_frame() {
        let board = Bench::new();
        for (frame, value, extended) in [(0xa000, 41, false), (0xb000, 42, true)] {
            board.prepare(frame, extended);
            board.enable();
            board.write32(SLOT + 12, 1);
            assert_eq!(board.dma(0x20000, value), 1);
            assert_eq!(word(&board, frame), Some(u64::from(value)));
            assert_eq!(board.read32(PENDING), 1);
            let before = board.sent.borrow().len();
            board.write32(GPU + 0x40, u32::from(MSIX_CTRL_ENABLE | MSIX_CTRL_FUNCTION_MASK) << 16);
            board.write32(SLOT + 12, 0);
            assert_eq!(board.sent.borrow().len(), before);
            board.write32(GPU + 0x40, u32::from(MSIX_CTRL_ENABLE) << 16);
            assert_eq!(board.sent.borrow().len(), before + 1);
            assert_eq!(board.read32(PENDING), 0);
            let snapshot = board.ram.borrow().clone();
            assert_eq!(board.dma(0x400000, 99), 2);
            assert_eq!(*board.ram.borrow(), snapshot);
            assert_eq!(board.sent.borrow().len(), before + 1);
            board.release();
        }
        assert_eq!(word(&board, 0xa000), Some(41));
        assert_eq!(word(&board, 0xb000), Some(42));
        assert_eq!(&*board.sent.borrow(), &[(MSI, 0x60), (MSI, 0x60)]);
        assert_eq!(board.model.borrow().report().0,
            "flr=4 irq=2 denied=2 dma=2 drains=4 illegal_irq=0 illegal_dma=0 faults=0");
    }

    #[test]
    fn assignment_peer_honors_requester_permissions_and_masks() {
        let board = Bench::new();
        board.prepare(0xa000, false);
        assert_eq!(board.dma(0x20000, 1), 2);
        assert_eq!(board.model.borrow().stats.illegal_dma, 1);
        board.enable();
        for (addr, bad) in [(0x1010, 0), (0x2008, 0x101), (0x3000, 0x4001), (0x6100, 0xa001)] {
            let saved = word(&board, addr).unwrap();
            board.put(addr, bad);
            assert_eq!(board.dma(0x20000, 1), 2);
            board.put(addr, saved);
        }
        for page in 1..=9 {
            board.put(0x6100, page * PAGE | 3);
            let snapshot = board.ram.borrow().clone();
            assert_eq!(board.dma(0x20000, 1), 2);
            assert_eq!(*board.ram.borrow(), snapshot);
        }
        board.put(0x6100, 0xa003);
        assert_eq!(word(&board, 0xa000), Some(0));
        assert!(board.sent.borrow().is_empty());
        board.put(0x7008, 0x40101); // function 1, not this requester
        assert_eq!(board.dma(0x20000, 2), 1);
        assert_eq!(word(&board, 0xa000), Some(2));
        assert!(board.sent.borrow().is_empty());
        assert_eq!(board.model.borrow().stats.illegal_irq, 1);
        assert!(!board.model.borrow().report().1);
    }

    #[test]
    fn assignment_peer_cannot_ack_missing_drain_or_live_context() {
        for withdraw in [false, true] {
            let board = Bench::new();
            board.prepare(0xa000, false);
            let offset = if withdraw {
                board.enable();
                board.write32(GPU + 4, QUIET);
                board.write32(GPU + 0x40, u32::from(MSIX_CTRL_FUNCTION_MASK) << 16);
                board.write32(SLOT + 12, 1);
                board.put(0x7000, 0);
                board.put(0x7010, 0);
                64
            } else { 0 };
            board.queue(offset);
            if !withdraw { board.put(0x8010, 0x12); }
            board.set(0x88, offset + 64);
            assert_eq!(board.reg(0x80), offset);
            assert_eq!(word(&board, 0x9000), Some(0));
            assert_ne!(board.read32(VTD_PHYS + 0x34), 0);
            assert_eq!(board.model.borrow().stats.faults, 1);
        }
    }
}
