#![forbid(unsafe_code)]

use core::cell::{Cell, RefCell};
use std::{collections::BTreeMap, rc::Rc};

use apple_dart::DART_PAGE_SIZE;
use makepad_os_core::drv::{Clock, DmaAlloc, DmaMem, Mmio};
use makepad_os_core::hal::HalError;
use makepad_os_core::pci::{ConfigAccess, PciAddr, PCI_CAP_ID_EXP, PCI_CAP_ID_MSI};

use crate::gpio::{pin_reg, T_PERST_CLK_NS, T_PVPERL_NS};
use crate::gen4::{apply_tunables_rw, disable_gen4_refclk, init_gen4_refclk, try_apply_tunables_rw, Tunable32};
use crate::regs::{core_rc, intr2axi, phy_glue::*, port, IOVA_NULL_GUARD_END, MSI_GUARD_END, MSI_GUARD_START};
use crate::{ApplePcie, DartDomain, IovaPool, PcieConfig, PciePlatform, PortState, RcGen, T8101Gpio};

#[test]
fn m3_iova_pool_with_window_1tib_stays_within_t8132_aperture() {
    let base = 0x100_0010_0000;
    let page = DART_PAGE_SIZE as usize;
    let oom = Err(HalError::OutOfMemory);
    for size in [0x3fe0_0000, 0x7fef_ffff] {
        let mut pool = IovaPool::with_window(base, size);
        assert_eq!(pool.alloc(1, true), oom);
        let end = (base + size) & !(DART_PAGE_SIZE - 1);
        for outside in [IOVA_NULL_GUARD_END, base - DART_PAGE_SIZE, end, 0x100_8000_0000] {
            pool.free(outside, page);
        }
        pool.free(end - DART_PAGE_SIZE, page + 1);
        assert!(pool.free_ranges().is_empty());

        let first = pool.alloc(1, false).unwrap();
        let second = pool.alloc(page + 1, false).unwrap();
        let third = pool.alloc(page, false).unwrap();
        let remaining = (end - base) as usize - 4 * page;
        let last = pool.alloc(remaining, false).unwrap();
        for (addr, len) in [first, second, third, last] {
            assert_eq!(addr >> 32, 0x100);
            assert_eq!(addr % DART_PAGE_SIZE, 0);
            assert!(addr >= base && addr + len as u64 <= end);
        }
        assert_eq!(last.0 + last.1 as u64, end);
        assert_eq!(pool.alloc(1, false), oom);
        // Free the middle last to exercise merging with both neighbours.
        for (addr, len) in [third, first, second] {
            pool.free(addr, len);
        }
        assert_eq!(pool.free_ranges(), &[(base, 4 * DART_PAGE_SIZE)]);
        assert_eq!(pool.alloc(1, true), oom, "free list must also respect below_4g");
        assert_eq!(pool.alloc(4 * page, false), Ok((base, 4 * page)));
    }

    // Both unaligned ends of a small window round inwards.
    let mut small = IovaPool::with_window(base + 1, 3 * DART_PAGE_SIZE - 2);
    assert_eq!(small.alloc(1, false), Ok((base + DART_PAGE_SIZE, page)));
    assert_eq!(small.alloc(1, false), oom);
}

#[test]
fn iova_windows_exclude_guards_and_handle_overflow() {
    let page = DART_PAGE_SIZE;
    let oom = Err(HalError::OutOfMemory);
    for (base, size) in [(0, IOVA_NULL_GUARD_END), (MSI_GUARD_START, page), (u64::MAX, page)] {
        let mut empty = IovaPool::with_window(base, size);
        assert_eq!(empty.alloc(1, false), oom);
    }
    let mut split = IovaPool::with_window(MSI_GUARD_START - page, 3 * page);
    assert_eq!(split.alloc(1, true), Ok((MSI_GUARD_START - page, page as usize)));
    assert_eq!(split.alloc(1, true), oom);
    assert_eq!(split.alloc(1, false), Ok((MSI_GUARD_END, page as usize)));
    split.free(MSI_GUARD_START, page as usize);
    assert_eq!(split.alloc(1, false), oom);

    let last = (u64::MAX & !(page - 1)) - page;
    let mut high = IovaPool::with_window(last, 3 * page);
    assert_eq!(high.alloc(1, false), Ok((last, page as usize)));
    assert_eq!(high.alloc(1, false), oom);
}

// Model just the PERST# register. An access to a neighbour or an invalid pin fails the test.
struct Pin(Cell<u32>);

impl Mmio for Pin {
    fn r32(&self, off: u32) -> u32 {
        assert_eq!(off, 0x294);
        self.0.get()
    }
    fn w32(&self, off: u32, value: u32) {
        assert_eq!(off, 0x294);
        assert_eq!(self.0.get() & (1 << 21), 0, "locked GPIO received a write");
        self.0.set(value);
    }
    fn r8(&self, _: u32) -> u8 { panic!("expected word read") }
    fn r16(&self, _: u32) -> u16 { panic!("expected word read") }
    fn w8(&self, _: u32, _: u8) { panic!("expected word write") }
    fn w16(&self, _: u32, _: u16) { panic!("expected word write") }
}

struct ResetClock<'a> {
    pin: &'a Pin,
    elapsed: Cell<u64>,
}

impl Clock for ResetClock<'_> {
    fn now_ns(&self) -> u64 { self.elapsed.get() }

    fn wait(&self, ns: u64) {
        assert_eq!(self.pin.0.get(), 0x0007_4a02, "PERST# must stay asserted during both waits");
        let elapsed = self.now_ns();
        let advance = match elapsed {
            0 => {
                assert_eq!(ns, 100_000_000);
                ns / 2 // wake early in the power-valid interval
            }
            50_000_000 => { assert_eq!(ns, 50_000_000); ns }
            100_000_000 => { assert_eq!(ns, 100_000); ns }
            _ => panic!("unexpected wait at {elapsed} ns"),
        };
        self.elapsed.set(elapsed + advance);
    }
}

#[test]
fn t8101_gpio_perst_preserves_pad_settings_and_holds_reset_through_both_delays() {
    let pin = 0xa5;
    assert_eq!(pin_reg(pin), Some(0x294));
    assert_eq!(pin_reg(1 << 30), None);
    let register = Pin(Cell::new(0x0007_4a02));
    let gpio = T8101Gpio::new(&register, pin + 1);
    gpio.deassert_perst(pin).unwrap();
    assert_eq!(gpio.read_raw(pin), Ok(0x0007_4a03));
    assert_eq!(gpio.read_level(pin), Ok(true));
    gpio.assert_perst(pin).unwrap();
    assert_eq!(gpio.read_raw(pin), Ok(0x0007_4a02));
    assert_eq!(gpio.read_level(pin), Ok(false));
    register.0.set(0x0007_487f); // mux selected, alternate mode, CFG_DONE clear
    gpio.set_output(pin, true).unwrap();
    assert_eq!(gpio.read_raw(pin), Ok(0x0007_4a03));
    assert_eq!(gpio.read_raw(pin + 1), Err(HalError::InvalidArg));
    assert_eq!(gpio.set_output(pin + 1, false), Err(HalError::InvalidArg));
    let clock = ResetClock { pin: &register, elapsed: Cell::new(0) };
    register.0.set(0x0007_4a03);
    gpio.release_perst_with_delays(pin, &clock).unwrap();
    assert_eq!(clock.now_ns(), T_PVPERL_NS + T_PERST_CLK_NS);
    assert_eq!(register.0.get(), 0x0007_4a03);
    register.0.set(0x0027_4a03);
    assert_eq!(gpio.set_output(pin, false), Err(HalError::Unsupported));
    assert_eq!(register.0.get(), 0x0027_4a03);
}

#[derive(Clone, Default)]
struct Ticks {
    elapsed: Rc<Cell<u64>>,
    waits: Rc<RefCell<Vec<u64>>>,
}

impl Clock for Ticks {
    fn now_ns(&self) -> u64 { self.elapsed.get() }
    fn wait(&self, ns: u64) {
        self.waits.borrow_mut().push(ns);
        self.elapsed.set(self.now_ns() + ns);
    }
}

type Words = BTreeMap<u32, u32>;

struct Bank {
    reads: RefCell<Vec<u32>>,
    link_up_misses: Cell<u32>,
    words: RefCell<Words>,
    writes: RefCell<Vec<(u32, u32)>>,
    // Each mapped device supplies its own hardware response to a register write.
    written: fn(&mut Words, u32, u32),
}

impl Bank {
    fn new(written: fn(&mut Words, u32, u32)) -> Self {
        Self { words: RefCell::default(), writes: RefCell::default(), reads: RefCell::default(), link_up_misses: Cell::new(0), written }
    }

    fn put(&self, reg: u32, value: u32) {
        self.words.borrow_mut().insert(reg, value);
    }
}

impl Mmio for Bank {
    fn r32(&self, reg: u32) -> u32 {
        assert_eq!(reg % 4, 0);
        self.reads.borrow_mut().push(reg);
        let value = self.words.borrow().get(&reg).copied().unwrap_or(0);
        if reg == port::LINKSTS && value & port::LINKSTS_UP != 0 && self.link_up_misses.get() != 0 {
            self.link_up_misses.set(self.link_up_misses.get() - 1);
            return value & !port::LINKSTS_UP;
        }
        value
    }
    fn w32(&self, reg: u32, value: u32) {
        assert_eq!(reg % 4, 0);
        self.writes.borrow_mut().push((reg, value));
        let mut words = self.words.borrow_mut();
        words.insert(reg, value);
        (self.written)(&mut words, reg, value);
    }
    fn r8(&self, _: u32) -> u8 { panic!("expected word read") }
    fn r16(&self, _: u32) -> u16 { panic!("expected word read") }
    fn w8(&self, _: u32, _: u8) { panic!("expected word write") }
    fn w16(&self, _: u32, _: u16) { panic!("expected word write") }
}

#[test]
fn gen4_refclk_enables_each_buffer_before_requesting_run() {
    let glue = Bank::new(|words, reg, value| {
        assert_eq!(reg, 0);
        words.insert(reg, value | ((value & 3) << 2)); // each buffer raises its own ready bit
    });
    glue.put(0, 0x8010);
    let clock = Ticks::default();
    init_gen4_refclk(&glue, &clock).unwrap();
    assert_eq!(clock.now_ns(), 1_000);
    assert_eq!(*glue.writes.borrow(), [(0, 0x8011), (0, 0x8017), (0, 0x800f), (0, 0x820f), (0, 0x860f)]);
    for initial in [0x860f, 0x8000_860f] {
        glue.put(REFCLK_CTL, initial);
        glue.writes.borrow_mut().clear();
        disable_gen4_refclk(&glue);
        assert_eq!(*glue.writes.borrow(), [
            (0, 0x860f), (0, 0x820f), (0, 0x800f), (0, 0x801f), (0, 0x801e), (0, 0x801c),
        ]);
    }

    for (ready, enabled) in [(0, REFCLK_EN_A), (REFCLK_RDY_A, REFCLK_EN_A | REFCLK_EN_B)] {
        let stuck = Bank::new(|_, _, _| {});
        stuck.put(REFCLK_CTL, REFCLK_CLKGATE | ready);
        let clock = Ticks::default();
        assert_eq!(init_gen4_refclk(&stuck, &clock), Err(HalError::Io));
        assert_eq!(clock.now_ns(), 10_000_000);
        assert!(clock.waits.borrow().iter().all(|&ns| ns == 1_000));
        assert_eq!(stuck.r32(REFCLK_CTL), REFCLK_CLKGATE | ready | enabled);
    }
}

#[test]
fn masked_tunables_skip_equal_bits_and_stop_on_access_failure() {
    let regs = Bank::new(|_, _, _| {});
    regs.put(4, 0xaaaa_4444);
    let table = [
        Tunable32 { offset: 4, mask: 0xff, value: 0xffff_0044 },
        Tunable32 { offset: 4, mask: 0xf0, value: 0xffff_ff81 },
        Tunable32 { offset: 4, mask: 0x0f, value: 0 },
    ];
    apply_tunables_rw(&table, |o| regs.r32(o), |o, v| regs.w32(o, v));
    assert_eq!(*regs.writes.borrow(), [(4, 0xaaaa_4484), (4, 0xaaaa_4480)]);
    let reads = Cell::new(0);
    let result = try_apply_tunables_rw(&table, |_| { reads.set(reads.get() + 1); Ok(0) }, |_, _| Err("abort"));
    assert_eq!(result, Err("abort"));
    assert_eq!(reads.get(), 1);
    assert_eq!(try_apply_tunables_rw(&table, |_| Err("abort"), |_, _| panic!("write after read abort")), Err("abort"));
}

struct Platform<'a> {
    port: &'a Bank,
    lane: Bank,
    intr2axi: Bank,
    clkreq: Result<(), HalError>,
    phy_ready: bool,
    events: Vec<&'static str>,
    writes_at_reset_events: Vec<usize>,
}

impl<'a> Platform<'a> {
    fn new(port: &'a Bank, phy_ready: bool, clkreq: Result<(), HalError>) -> Self {
        Self { port, lane: Bank::new(|_, _, _| {}), intr2axi: Bank::new(|_, _, _| {}), clkreq, phy_ready,
            events: Vec::new(), writes_at_reset_events: Vec::new() }
    }
}

impl PciePlatform for Platform<'_> {
    fn init_gen4_phy(&mut self) -> Result<(), HalError> {
        self.events.push("init PHY");
        Ok(())
    }
    fn power_on_port(&mut self, port: u8) -> Result<(), HalError> {
        assert_eq!(port, 2);
        self.events.push("power port");
        Ok(())
    }
    fn on_port_ready(&mut self, _: u8) {
        assert_ne!(self.port.r32(port::STATUS) & port::STATUS_READY, 0);
        self.events.push("ready");
    }
    fn enable_port_refclk(&mut self, _: u8) -> Result<(), HalError> {
        self.events.push("refclk on");
        Ok(())
    }
    fn discard_lane_read(&self, _: u8) {
        let _ = self.lane.r32(0);
        if self.phy_ready { self.port.put(port::LINKSTS, 0); }
    }
    fn on_linksts_busy_cleared(&mut self, _: u8, polls: u32, linksts: u32, id: u32, cap: u8) {
        assert_eq!((polls, linksts, id, cap), (1, 0, 0x100c_106b, 0x70));
        self.events.push("root visible");
    }
    fn port_config_tunables(&self, _: u8) -> &[Tunable32] {
        &[Tunable32 { offset: 0x140, mask: 1, value: 1 }]
    }
    fn rc_tunables(&self, _: u8) -> &[Tunable32] {
        &[Tunable32 { offset: 0x8c4, mask: 0xff, value: 7 },
          Tunable32 { offset: 0x1_08c4, mask: 0xff, value: 1 },
          Tunable32 { offset: 0x8c5, mask: 0xff, value: 2 }]
    }
    fn rc_gen3_shadow_tunables(&self, _: u8) -> &[Tunable32] {
        &[Tunable32 { offset: 0x8a8, mask: 0xf, value: 3 }]
    }
    fn rc_gen4_shadow_tunables(&self, _: u8) -> &[Tunable32] {
        &[Tunable32 { offset: 0x8a8, mask: 0xf, value: 4 }]
    }
    fn clkreq_wait_ns(&self, _: u8) -> u64 { if self.clkreq.is_err() { 1_000_000 } else { 0 } }
    fn enable_intr2axi(&mut self, _: u8) {
        assert_eq!(self.port.r32(port::GEN4_COUNTERS), 3);
        self.intr2axi.w32(intr2axi::ENABLE, 1);
        self.events.push("Intr2AXI");
    }
    fn apply_rp_tunables(&mut self, _: u8, cfg: &impl ConfigAccess) {
        self.events.push("tunables");
        assert_eq!(cfg.read32(0), 0x100c_106b);
        assert_eq!(cfg.read32(0x8bc) & 1, 1, "protected registers unlocked");
    }
    fn max_link_speed(&self, _: u8) -> u8 { if self.clkreq.is_err() { 3 } else { 1 } }
    fn appclk_auto_dis(&self, _: u8) -> bool { self.clkreq.is_err() }
    fn wait_clkreq(&mut self, _: u8) -> Result<(), HalError> {
        self.events.push("CLKREQ");
        self.clkreq
    }
    fn set_perst_gpio(&mut self, _: u8, asserted: bool) -> Result<(), HalError> {
        self.events.push(if asserted { "assert PERST" } else { "release PERST" });
        self.writes_at_reset_events.push(self.port.writes.borrow().len());
        Ok(())
    }
    fn on_quiesce_failed(&mut self, _: u8) { self.events.push("quiesce failed"); }
    fn disable_port_refclk(&mut self, _: u8) {
        self.events.push("refclk off");
        self.writes_at_reset_events.push(self.port.writes.borrow().len());
    }
}

fn cold_port() -> Bank {
    let bank = Bank::new(|words, reg, value| match reg {
        port::APPCLK => { words.insert(port::STATUS, value & port::APPCLK_EN); }
        port::LTSSMCTL if value & port::LTSSMCTL_START != 0 => { words.insert(port::LINKSTS, port::LINKSTS_UP); }
        _ => {}
    });
    bank.put(port::LINKSTS, port::LINKSTS_BUSY);
    bank
}

fn ecam() -> Bank {
    let bank = Bank::new(|words, reg, value| {
        if reg & 0xfff == 4 { words.insert(reg, value | 1 << 20); } // capability list is read-only
        if (0x10_0010..0x10_0028).contains(&reg) { words.insert(reg, 0); } // unimplemented endpoint BARs
    });
    let root = 2 << 15;
    for (base, id, header, cap) in [(root, 0x100c_106b, 1, PCI_CAP_ID_EXP), (1 << 20, 0x1682_14e4, 0, PCI_CAP_ID_MSI)] {
        let at = if header == 1 { 0x70 } else { 0x40 };
        for (reg, value) in [(0, id), (4, 1 << 20), (0xc, header << 16), (0x34, at), (at, u32::from(cap))] {
            bank.put(base + reg, value);
        }
    }
    for (off, value) in [(0xa0, 0xffff_caf4), (0x80, 0xf0ff_0001), (0x8bc, 0xa0), (0x890, 0x8300_0000)] {
        bank.put(root + off, value);
    }
    bank
}

// Binding a requester enables its stream without allocating or mapping any packet buffers.
struct Streams;
impl DartDomain for Streams {
    fn num_sids(&self) -> u16 { 32 } // let the RC, independently of the DART, reject SID 16
    fn va_bits(&self) -> u8 { 48 }
    fn enable_stream(&mut self, sid: u16) -> Result<(), HalError> {
        assert!((1..=15).contains(&sid));
        Ok(())
    }
    fn disable_stream(&mut self, _: u16) -> Result<(), HalError> { unreachable!() }
    fn map_pages(&mut self, _: u16, _: u64, _: u64, _: u64, _: apple_dart::IoProt) -> Result<(), HalError> { unreachable!() }
    fn unmap_pages(&mut self, _: u16, _: u64, _: u64) -> Result<(), HalError> { unreachable!() }
    fn take_fault(&self) -> Option<apple_dart::DartFault> { None }
}

struct NoBuffers;
impl DmaAlloc for NoBuffers {
    type Buf = &'static dyn DmaMem;
    fn alloc(&mut self, _: usize, _: bool) -> Result<Self::Buf, HalError> { unreachable!() }
    fn free(&mut self, _: Self::Buf) { unreachable!() }
}

#[test]
fn gen4_cold_probe_stream_binding_and_quiesce() {
    let rc = Bank::new(|words, reg, value| {
        if reg == core_rc::CTL && value & core_rc::CTL_RUN != 0 { words.insert(core_rc::STAT, core_rc::STAT_READY); }
    });
    let ecam = ecam();
    let port = cold_port();
    let clock = Ticks::default();
    port.link_up_misses.set(2);
    let mut platform = Platform::new(&port, true, Ok(()));
    let cfg = PcieConfig { gen: RcGen::Gen4, ..Default::default() };
    let mut host = ApplePcie::probe(cfg, &ecam, &rc, vec![(2, &port)], &[], &mut platform, clock.clone()).unwrap();

    assert_eq!(*rc.writes.borrow(), [(0x54, 0x140), (0x50, 1)]);
    assert_eq!(platform.events, ["init PHY", "power port", "ready", "root visible", "tunables", "Intr2AXI", "assert PERST", "refclk on", "release PERST"]);
    assert_eq!(*clock.waits.borrow(), [10_000, 1_000_000, 100_000, 100_000, 100_000, 99_800_000]);
    assert_eq!(*platform.lane.reads.borrow(), [0]);
    assert_eq!(*platform.intr2axi.writes.borrow(), [(0x80, 1)]);
    assert_eq!(host.port_state(2), PortState::LinkUp { secondary_bus: 1, subordinate_bus: 1, pre_trained: false });
    let root = 2 << 15;
    let protected: Vec<_> = ecam.writes.borrow().iter().filter(|(o, _)| (root + 0x70..root + 0x1000).contains(o))
        .map(|&(o, v)| (o - root, v)).collect();
    assert_eq!(protected, [(0x8bc, 0xa1), (0x8c4, 7), (0x890, 0x8000_0000), (0x8a8, 3),
        (0x890, 0x8100_0000), (0x8a8, 4), (0xa0, 0xcaf1), (0x710, 1 << 16), (0x80c, 1 << 8),
        (0x7c, 0x10), (0x8bc, 0xa0), (0x80, 0x401)]);
    assert!(ecam.reads.borrow().contains(&(root + 0x9c)), "read supported speeds");
    assert!(!port.reads.borrow().contains(&0xa8));
    assert!(port.writes.borrow().contains(&(0x100, port::INT_LINK_UP)));
    assert_eq!(port.r32(port::APPCLK) & port::GEN4_APPCLK_AUTO_DIS, 0);
    assert_eq!(port.r32(0x140), 0x11);
    assert_eq!(port.r32(0x82c), 1);
    assert_eq!(port.r32(port::MSICFG), 0x51);
    assert_eq!(port.r32(port::MSIADDR), cfg.msi_doorbell as u32);
    {
        let writes = port.writes.borrow();
        assert_eq!(&writes[..13], &[(0x88, 0x110), (0x100, u32::MAX), (0x148, u32::MAX), (0x210, u32::MAX),
            (0x80, 0), (0x84, 0), (0x104, 0xffff_fff0), (0x124, 0x100), (0x16c, 0), (0x13c, 0),
            (0x800, 0x0010_0100), (0x808, 0x0010_00ff), (0x82c, 0)]);
        let clear = (0x3000..0x3040).step_by(4).chain((0x3800..0x3c00).step_by(4));
        assert!(writes[13..13 + 272].iter().copied().eq(clear.map(|o| (o, 0))));
        assert_eq!(&writes[285..291], &[(0x130, 0x0302_0000), (0x140, 0x10), (0x144, 0x0025_3770),
            (0x21c, 0), (0x834, 0), (0x83c, 0)]);
    }
    assert!(!port.writes.borrow().iter().any(|(o, _)| (0x3040..0x3100).contains(o)));
    let idx = host.find_by_id(0x14e4, 0x1682).unwrap();
    let addr = host.endpoints()[idx].desc.addr;
    let window = Some((0x100_0010_0000, 0x4000));
    assert_eq!(host.attach_dma_with_window(idx, Streams, NoBuffers, 16, window).err(), Some(HalError::InvalidArg));
    for sid in 1..=15 {
        let dma = host.attach_dma_with_window(idx, Streams, NoBuffers, sid, window).unwrap();
        assert_eq!(dma.sid(), sid);
        assert_eq!(port.r32(0x3000), 0x8000_0100 | u32::from(sid) << 16);
    }
    assert_eq!(port.r32(0x828), 0, "Gen3 RID table untouched");
    assert_eq!(host.enable_msi(idx, None::<&Bank>), Ok((0, 0)));
    host.quiesce_port(2, &mut platform);
    assert_eq!(host.port_state(2), PortState::Disabled);
    assert_eq!(port.r32(port::LTSSMCTL), 0);
    assert!((0x3000..0x3040).step_by(4).all(|reg| port.r32(reg) == 0));
    assert_eq!(port.r32(0x82c), 0);
    assert_eq!(port.r32(port::APPCLK) & port::APPCLK_EN, 0);
    assert_eq!(platform.events[9..], ["assert PERST", "refclk off"]);
    assert!(!host.config(addr).is_open());
    let writes = port.writes.borrow().len();
    host.quiesce_port(2, &mut platform);
    host.quiesce_port(3, &mut platform);
    assert_eq!(port.writes.borrow().len(), writes);
    assert_eq!(platform.events.len(), 11);
    // A mutable borrow of the register file traps any ECAM access on detach.
    let _closed = ecam.words.borrow_mut();
    host.detach_endpoint(idx);
    assert_eq!(port.writes.borrow().len(), writes, "detach touched a clock-gated RID table");
}

#[test]
fn gen4_msi_takes_a_port_vector_and_returns_it_on_detach() {
    let rc = Bank::new(|_, _, _| {});
    rc.put(core_rc::CTL, core_rc::CTL_RUN);
    rc.put(core_rc::STAT, core_rc::STAT_READY);
    let ecam = ecam();
    let port = cold_port();
    let mut platform = Platform::new(&port, true, Ok(()));
    let cfg = PcieConfig { gen: RcGen::Gen4, msi_count: 0, ..Default::default() };
    let mut host = ApplePcie::probe(cfg, &ecam, &rc, vec![(2, &port)], &[], &mut platform, Ticks::default()).unwrap();
    let idx = host.find_by_id(0x14e4, 0x1682).unwrap();
    let cap = (1 << 20) + 0x40;
    let enabled = |ecam: &Bank| ecam.r32(cap) >> 16 & 1 != 0;

    // Port 2's lines are the third 32: a platform that describes fewer leaves everything alone.
    let (port_writes, cfg_writes) = (port.writes.borrow().len(), ecam.writes.borrow().len());
    assert_eq!(host.enable_gen4_msi(idx, 0x5e2, 32), Err(HalError::Unsupported));
    assert_eq!(host.enable_gen4_msi(idx, 0, 96), Err(HalError::Unsupported));
    assert_eq!((port.writes.borrow().len(), ecam.writes.borrow().len()), (port_writes, cfg_writes));

    for _ in 0..2 {
        assert_eq!(host.enable_gen4_msi(idx, 0x5e2, 96), Ok(0x5e2 + 64), "asking again keeps the vector");
    }
    let doorbell = cfg.msi_doorbell as u32;
    assert_eq!(&port.writes.borrow()[port_writes..port_writes + 5], &[(port::INTMSK, u32::MAX), (port::GEN4_MSIADDR, doorbell),
        (port::GEN4_MSIADDR_HI, 0), (0x3900, port::GEN4_MSIMAP_ENABLE | 0x40), (port::MSICFG, port::MSICFG_EN)]);
    assert!(enabled(&ecam));
    assert_eq!((ecam.r32(cap + 4), ecam.r32(cap + 8) & 0xffff), (doorbell, 0x40), "the message data counts over all ports");
    assert_eq!(host.gen4_msi_state(idx), Some([port.r32(port::INTSTAT), port::MSICFG_EN, doorbell, port::GEN4_MSIMAP_ENABLE | 0x40]));
    assert_eq!(host.config(host.endpoints()[idx].desc.addr).window().map(|(_, off)| off), Some(1 << 20));

    host.detach_endpoint(idx);
    assert!(!enabled(&ecam));
    assert_eq!(port.r32(0x3900), 0);
    assert_eq!(host.gen4_msi_state(idx), None);
    assert_eq!(host.enable_gen4_msi(idx, 0x5e2, 96), Ok(0x5e2 + 64), "the vector is free again");
    host.enable_gen4_polled_msi_sink(idx).unwrap();
    assert!(enabled(&ecam));
    assert_eq!((port.r32(0x3900), ecam.r32(cap + 8) & 0xffff), (port::GEN4_MSIMAP_ENABLE | 0x40, 0x40));
    assert_eq!(port.r32(0x3800), 0, "port 0's vector belongs to another function");

    // The port's clocks are off after this: detaching must not touch its map.
    host.quiesce_port(2, &mut platform);
    let writes = port.writes.borrow().len();
    host.detach_endpoint(idx);
    assert_eq!(port.writes.borrow().len(), writes);
}

#[test]
fn gen4_warm_kexec_restarts_gtb_when_ready_is_sticky() {
    let rc = Bank::new(|_, _, _| {});
    rc.put(core_rc::CTL, 0);
    rc.put(core_rc::STAT, core_rc::STAT_READY);
    let port = cold_port();
    let mut platform = Platform::new(&port, true, Ok(()));

    crate::gen4::init_gen4_rc(&rc, &mut platform, &Ticks::default()).unwrap();

    assert_eq!(*rc.writes.borrow(), [
        (core_rc::GEN4_GTB_CFG, core_rc::GEN4_GTB_CFG_DEFAULT),
        (core_rc::CTL, core_rc::CTL_RUN),
    ]);
    assert_eq!(rc.reads.borrow().last(), Some(&core_rc::STAT), "check readiness after setting RUN");
}

#[test]
fn gen4_preserves_a_trained_link_and_quiesces_a_missing_clkreq() {
    let cfg = PcieConfig { gen: RcGen::Gen4, msi_count: 0, ..Default::default() };
    let rc = Bank::new(|_, _, _| {});
    rc.put(core_rc::CTL, core_rc::CTL_RUN);
    rc.put(core_rc::STAT, core_rc::STAT_READY);
    let ecam = ecam();
    for trained in [true, false] {
        let port = cold_port();
        if trained {
            port.put(port::STATUS, port::STATUS_READY);
            port.put(port::LINKSTS, port::LINKSTS_UP);
        }
        port.put(0x303c, 0x8001_0100);
        let mut platform = Platform::new(&port, true, Err(HalError::Io));
        let host = ApplePcie::probe(cfg, &ecam, &rc, vec![(2, &port)], &[], &mut platform, Ticks::default()).unwrap();
        assert!(rc.writes.borrow().is_empty(), "ready core preserved");
        if trained {
            assert_eq!(host.port_state(2), PortState::LinkUp { secondary_bus: 1, subordinate_bus: 1, pre_trained: true });
            assert_eq!(platform.events, ["init PHY", "power port"]);
            assert_eq!(*port.writes.borrow(), [(0x100, u32::MAX), (0x303c, 0)]);
        } else {
            assert_eq!(host.port_state(2), PortState::NoLink);
            assert!(host.endpoints().is_empty());
            assert!(!host.config(PciAddr::new(0, 0, 2, 0)).is_open());
            assert!(platform.events.ends_with(&["CLKREQ", "assert PERST", "refclk off"]));
            assert_ne!(port.r32(port::APPCLK) & port::GEN4_APPCLK_AUTO_DIS, 0);
            assert_ne!(ecam.r32((2 << 15) + 0x80c) & (1 << 17), 0);
            assert_eq!(port.r32(port::APPCLK) & port::APPCLK_EN, 0);
        }
    }
}

#[test]
fn gen4_linksts_busy_timeout_quiesces_without_ecam_or_perst_release() {
    let cfg = PcieConfig { gen: RcGen::Gen4, msi_count: 0, ..Default::default() };
    let rc = Bank::new(|_, _, _| {});
    rc.put(core_rc::CTL, core_rc::CTL_RUN);
    rc.put(core_rc::STAT, core_rc::STAT_READY);
    let ecam = ecam();
    let port = cold_port();
    let mut platform = Platform::new(&port, false, Ok(()));
    // Keep ECAM borrowed mutably to prove probe never touches root-port config space while LINKSTS_BUSY is set.
    let _ecam_locked = ecam.words.borrow_mut();
    let mut host = ApplePcie::probe(cfg, &ecam, &rc, vec![(2, &port)], &[], &mut platform, Ticks::default()).unwrap();
    assert_eq!(host.port_state(2), PortState::NoLink);
    assert!(host.endpoints().is_empty());
    assert_eq!(platform.events, ["init PHY", "power port", "ready", "assert PERST", "refclk off"]);
    assert_eq!(port.r32(port::LTSSMCTL), 0);
    assert_eq!(port.r32(port::APPCLK) & port::APPCLK_EN, 0);
    {
        let reads = platform.lane.reads.borrow();
        assert_eq!(reads.len(), 50_000_000 / 10_000);
        assert!(reads.iter().all(|&offset| offset == 0));
    }
    // Handoff quiesce must not touch an already-quiesced NoLink port a second time.
    let writes_before = port.writes.borrow().len();
    let events_before = platform.events.len();
    host.quiesce_port(2, &mut platform);
    assert_eq!(host.port_state(2), PortState::Disabled);
    assert_eq!(port.writes.borrow().len(), writes_before);
    assert_eq!(platform.events.len(), events_before);
}

#[test]
fn gen4_missing_root_identity_or_capability_quiesces_before_protected_writes() {
    let cfg = PcieConfig { gen: RcGen::Gen4, msi_count: 0, ..Default::default() };
    let rc = Bank::new(|_, _, _| {});
    rc.put(core_rc::CTL, core_rc::CTL_RUN);
    rc.put(core_rc::STAT, core_rc::STAT_READY);
    for (offset, value) in [(0, 0x1234_ffff), (0x34, 0)] {
        let ecam = ecam();
        ecam.put((2 << 15) + offset, value);
        let port = cold_port();
        let mut platform = Platform::new(&port, true, Ok(()));
        let host = ApplePcie::probe(cfg, &ecam, &rc, vec![(2, &port)], &[], &mut platform, Ticks::default()).unwrap();
        assert_eq!(host.port_state(2), PortState::NoLink);
        assert!(ecam.writes.borrow().is_empty());
        assert_eq!(platform.events, ["init PHY", "power port", "ready", "assert PERST", "refclk off"]);
        assert!(platform.intr2axi.writes.borrow().is_empty());
    }
}

#[test]
fn gen4_quiesce_orders_reset_and_reports_a_port_that_stays_ready() {
    let port = Bank::new(|_, _, _| {});
    port.put(port::STATUS, port::STATUS_READY);
    port.put(port::GEN4_CFG_13C, 0x24);
    port.put(port::GEN4_PERST, port::GEN4_PERST_RET_PIPE | port::GEN4_PERST_OFF);
    port.put(port::APPCLK, 0x101);
    let mut platform = Platform::new(&port, true, Ok(()));
    let clock = Ticks::default();
    crate::gen4::quiesce_gen4_port(&port, 2, &mut platform, &clock);
    let writes = port.writes.borrow();
    assert_eq!(writes[0], (port::LTSSMCTL, 0));
    assert!(writes[1..17].iter().copied().eq((0x3000..0x3040).step_by(4).map(|reg| (reg, 0))));
    assert_eq!(&writes[17..], &[(0x13c, 0x124), (0x82c, 0x1_0000), (0x13c, 0x24), (0x800, 0x100)]);
    assert_eq!(platform.events, ["assert PERST", "refclk off", "quiesce failed"]);
    assert_eq!(platform.writes_at_reset_events, [17, 20], "GPIO after RID clears, refclk off before APPCLK");
    assert_eq!(port.reads.borrow().last(), Some(&port::STATUS));
    assert_eq!(clock.now_ns(), 20_000_000);
}
