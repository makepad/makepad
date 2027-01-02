#![forbid(unsafe_code)]
use super::*;
use alloc::{vec, vec::Vec};
use core::cell::{Cell, RefCell};
use makepad_os_core::{gpt::LbaWrite, store::{workspace_len, Store}};

const TABLE_PA: u64 = 0x2_0120_0000;

#[derive(Default)]
struct MockPlatform {
    time: Cell<u64>,
    table: Vec<u8>,
    payload: Vec<u8>,
    quarantined: bool,
}

impl Clock for MockPlatform {
    fn now_ns(&self) -> u64 {
        self.wait(100_000);
        self.time.get()
    }
    fn wait(&self, ns: u64) { self.time.set(self.time.get() + ns); }
}

impl Platform for MockPlatform {
    fn reserve(&mut self) -> Option<u64> { Some(TABLE_PA) }
    fn publish(&mut self, table: &[u8], data: &Data<'_>) {
        self.table = table.to_vec();
        if let Data::Write(src) = data { self.payload = src.to_vec(); }
    }
    fn receive(&mut self, dst: &mut [u8]) { dst.fill(0x5c); }
    fn quarantine(&mut self) { self.quarantined = true; }
    fn interrupts(&self) -> Option<u32> { None }
    fn sleep(&self, _: u32, _: u64) -> Wake { unreachable!("no interrupt line") }
    fn detach_irq(&self) { unreachable!("no interrupt line") }
}

/// How the card takes CMD6.
#[derive(Clone, Copy, PartialEq)]
enum Switch {
    /// No command class 10.
    Unknown,
    DefaultOnly,
    Busy,
    Refuses,
    Works,
    /// Accepts high speed, then fails the first block at 50 MHz.
    FailsProof,
    /// Passes the proof, then fails every real transfer at 50 MHz.
    FailsData,
}

struct Registers {
    bytes: RefCell<[u8; 256]>,
    commands: RefCell<Vec<(u16, u32, u16, u16)>>,
    clocks: RefCell<Vec<u16>>,
    words: Cell<usize>,
    tx: RefCell<Vec<u32>>,
    sdsc: bool,
    bad_echo: bool,
    ocr_busy: bool,
    stuck_reset: Cell<bool>,
    data_error: Cell<bool>,
    stall: Cell<bool>,
    switch: Cell<Switch>,
    function: Cell<u8>,
    answer: RefCell<Option<[u8; 64]>>,
}

impl Registers {
    fn new(version: u16, adma: bool) -> Self {
        let regs = Self {
            bytes: RefCell::new([0; 256]),
            commands: RefCell::new(vec![]),
            clocks: RefCell::new(vec![]),
            words: Cell::new(0),
            tx: RefCell::new(vec![]),
            sdsc: false,
            bad_echo: false,
            ocr_busy: false,
            stuck_reset: Cell::new(false),
            data_error: Cell::new(false),
            stall: Cell::new(false),
            switch: Cell::new(Switch::Unknown),
            function: Cell::new(0),
            answer: RefCell::new(None),
        };
        regs.w16(VERSION, version);
        regs.w32(STATE, 1 << 16);
        let caps = if adma { (1 << 19) | (1 << 28) } else { 0 };
        regs.w32(CAPABILITIES, (1 << 24) | (200 << 8) | caps);
        regs
    }

    fn set(&self, off: u32, b: &[u8]) {
        self.bytes.borrow_mut()[off as usize..][..b.len()].copy_from_slice(b);
    }

    fn signal(&self, bits: u32) {
        self.set(STATUS, &(self.r32(STATUS) | bits).to_le_bytes());
    }

    fn finish_word(&self, ready: u32) -> u32 {
        let n = self.words.get() + 1;
        self.words.set(n);
        let block = self.r16(BLOCK_SIZE) as usize;
        if n * 4 % block == 0 {
            self.signal(if n * 4 == self.r16(BLOCK_COUNT) as usize * block { TRANSFER_COMPLETE } else { ready });
        }
        match *self.answer.borrow() {
            Some(answer) => u32::from_le_bytes(answer[4 * n - 4..4 * n].try_into().unwrap()),
            None => n as u32,
        }
    }

    fn high_speed(switch: Switch) -> Self {
        let regs = Self::new(3, true);
        regs.w32(CAPABILITIES, regs.r32(CAPABILITIES) | CAN_HIGH_SPEED);
        regs.switch.set(switch);
        regs
    }

    fn is_fast(&self) -> bool { self.r8(CONTROL) & HIGH_SPEED != 0 }

    fn switches(&self) -> Vec<u32> {
        self.commands.borrow().iter().filter(|c| c.0 == 0x63a).map(|c| c.1).collect()
    }

    fn answer_switch(&self, arg: u32) {
        assert_eq!((self.r16(BLOCK_SIZE), self.r16(TRANSFER_MODE)), (64, 1 << 4));
        self.words.set(0);
        let switch = self.switch.get();
        if switch == Switch::FailsProof && self.is_fast() { return self.signal((1 << 15) | (1 << 21)); }
        let can = switch != Switch::DefaultOnly;
        let picked = match arg & 15 {
            15 => self.function.get(),
            1 if !can || (arg >> 31 != 0 && switch == Switch::Refuses) => 15,
            f => f as u8,
        };
        if arg >> 31 != 0 && picked != 15 { self.function.set(picked); }
        let mut status = [0; 64];
        status[13] = 1 | u8::from(can) << 1;
        status[16] = 0xf0 | picked;
        status[17] = 1;
        status[29] = u8::from(switch == Switch::Busy) << 1;
        *self.answer.borrow_mut() = Some(status);
        self.signal(READ_READY);
    }

    fn issue(&self, cmd: u16) {
        let mode = self.r16(TRANSFER_MODE);
        self.commands.borrow_mut().push((cmd, self.r32(ARGUMENT), mode, self.r16(BLOCK_COUNT)));
        *self.answer.borrow_mut() = None;
        match cmd >> 8 {
            0 => self.function.set(0),
            6 if cmd & (1 << 5) != 0 => self.answer_switch(self.r32(ARGUMENT)),
            8 if self.sdsc => return self.signal(CMD_TIMEOUT | (1 << 15)),
            8 => self.w32(RESPONSE, if self.bad_echo { 0x1bb } else { 0x1aa }),
            41 => {
                let ready = self.commands.borrow().len() > 4 && !self.ocr_busy;
                self.w32(RESPONSE, (u32::from(ready) << 31) | (u32::from(!self.sdsc) << 30));
            }
            3 => self.w32(RESPONSE, 0x9384_0500),
            9 => {
                let csd: u128 = if self.sdsc {
                    (10 << 80) | (4095 << 62) | (7 << 47)
                } else {
                    let class_10 = u128::from(self.switch.get() != Switch::Unknown) << 94;
                    (1 << 126) | class_10 | (0x12345 << 48)
                };
                self.set(RESPONSE, &(csd >> 8).to_le_bytes());
            }
            7 => self.signal(TRANSFER_COMPLETE),
            17 | 18 | 24 | 25 => {
                self.words.set(0);
                let too_fast = self.switch.get() == Switch::FailsData && self.is_fast();
                if self.data_error.get() || too_fast { return self.signal((1 << 15) | (1 << 25)); }
                if !self.stall.get() {
                    self.signal(if mode & 1 != 0 { TRANSFER_COMPLETE } else if mode & 16 != 0 { READ_READY } else { WRITE_READY });
                }
            }
            _ => self.w32(RESPONSE, 0),
        }
        self.signal(CMD_COMPLETE);
    }
}

impl Mmio for Registers {
    fn r8(&self, off: u32) -> u8 { self.bytes.borrow()[off as usize] }
    fn r16(&self, off: u32) -> u16 {
        u16::from_le_bytes(self.bytes.borrow()[off as usize..][..2].try_into().unwrap())
    }
    fn r32(&self, off: u32) -> u32 {
        if off == FIFO { return self.finish_word(READ_READY); }
        u32::from_le_bytes(self.bytes.borrow()[off as usize..][..4].try_into().unwrap())
    }
    fn w8(&self, off: u32, value: u8) {
        self.set(off, &[if off == RESET && !self.stuck_reset.get() { 0 } else { value }]);
    }
    fn w16(&self, off: u32, value: u16) {
        let v = if off == CLOCK {
            self.clocks.borrow_mut().push(value);
            value | 2
        } else { value };
        self.set(off, &v.to_le_bytes());
        if off == COMMAND { self.issue(value); }
    }
    fn w32(&self, off: u32, value: u32) {
        match off {
            STATUS => self.set(STATUS, &(self.r32(STATUS) & !value).to_le_bytes()),
            FIFO => {
                self.tx.borrow_mut().push(value);
                self.finish_word(WRITE_READY);
            }
            _ => self.set(off, &value.to_le_bytes()),
        }
    }
}

fn init(regs: &Registers) -> Card<&Registers, MockPlatform> {
    Card::init(regs, MockPlatform::default(), 0).unwrap()
}

#[test]
fn identify_response_framing_bus_and_divider() {
    let regs = Registers::new(2, false);
    let card = init(&regs);
    assert_eq!(card.sectors, 0x12346 * 1024);
    assert!(card.block_addressed);
    assert_eq!(regs.r8(POWER), 15);
    assert_eq!(regs.r8(CONTROL), 2);
    assert_eq!(regs.r8(TIMEOUT), 14);
    assert_eq!(regs.r32(STATUS_ENABLE), u32::MAX);
    assert_eq!(regs.r32(SIGNAL_ENABLE), 0);
    assert_eq!(&*regs.clocks.borrow(), &[0, 0xfa01, 0xfa05, 0, 0x401, 0x405]);
    assert_eq!(divider(204_800_001, 400_000), Ok(0x140));
    assert_eq!(divider(400_000, 400_000), Ok(0));
    assert_eq!(divider(819_200_000, 400_000), Err(HalError::Unsupported));
    assert_eq!(divider(0, 400_000), Err(HalError::InvalidArg));
    let log: Vec<_> = regs.commands.borrow().iter().map(|&(cmd, arg, _, _)| (cmd, arg)).collect();
    assert_eq!(log, [
        (0, 0), (0x81a, 0x1aa), (0x371a, 0), (0x2902, 0x40ff_8000), (0x371a, 0), (0x2902, 0x40ff_8000),
        (0x209, 0), (0x31a, 0), (0x909, 0x9384_0000), (0x71b, 0x9384_0000), (0x371a, 0x9384_0000), (0x61a, 2),
    ]);
}

#[test]
fn sdsc_byte_addressing_and_pio_fifo_order() {
    let mut regs = Registers::new(2, false);
    regs.sdsc = true;
    let mut card = init(&regs);
    assert_eq!(card.sectors, 2 * 1024 * 1024 * 1024 / 512);
    assert!(regs.commands.borrow().contains(&(0x101a, 512, 0, 0)));
    assert!(regs.commands.borrow().contains(&(0x2902, 0x00ff_8000, 0, 0)));
    let mut buf = [0; 2 * SECTOR];
    card.read(5, &mut buf).unwrap();
    assert_eq!(&buf[..4], &1u32.to_le_bytes());
    assert_eq!(&buf[1020..], &256u32.to_le_bytes());
    assert_eq!(regs.commands.borrow().last(), Some(&(0x123a, 2560, 0x36, 2)));
    card.transfer(7, Data::Write(&buf[..SECTOR])).unwrap();
    assert_eq!(regs.commands.borrow().last(), Some(&(0x183a, 3584, 2, 1)));
    assert_eq!(&*regs.tx.borrow(), &(1..=128).collect::<Vec<_>>());
    assert_eq!(regs.r32(STATUS), 0);
}

#[test]
fn reject_bad_identification_and_stalled_hardware() {
    let mut regs = Registers::new(2, false);
    regs.bad_echo = true;
    assert!(matches!(Card::init(&regs, MockPlatform::default(), 0), Err(HalError::Io)));
    regs.bad_echo = false;
    regs.ocr_busy = true;
    assert!(matches!(Card::init(&regs, MockPlatform::default(), 0), Err(HalError::Io)));
    regs.stuck_reset.set(true);
    assert!(matches!(Card::init(&regs, MockPlatform::default(), 0), Err(HalError::Io)));
    assert_eq!(capacity(1 << 126, false), Err(HalError::Corrupt));
    assert_eq!(capacity(2 << 126, true), Err(HalError::Corrupt));
}

#[test]
fn adma2_preserves_high_pa_and_selects_descriptor_stride() {
    for version in [2, 3] {
        let regs = Registers::new(version, true);
        let mut card = init(&regs);
        assert!(card.fast_path_active());
        assert_eq!(regs.r8(CONTROL), 0x1a);
        let stride = if version == 2 { 12 } else { 16 };
        let src = vec![0x42; 65536 + SECTOR];
        card.transfer(9, Data::Write(&src)).unwrap();
        assert_eq!(regs.commands.borrow().last(), Some(&(0x193a, 9, 0x27, 129)));
        assert_eq!(regs.r64(ADMA_ADDRESS), TABLE_PA);
        assert_eq!(card.platform.payload, src);
        let records = &card.platform.table;
        assert_eq!(records.len(), 2 * stride);
        assert_eq!(&records[..4], &[0x21, 0, 0, 0]);
        assert_eq!(&records[4..12], &(TABLE_PA + 512).to_le_bytes());
        assert_eq!(&records[stride..stride + 4], &[0x23, 0, 0, 2]);
        assert_eq!(&records[stride + 4..stride + 12], &(TABLE_PA + 512 + 65536).to_le_bytes());
        assert!(records[12..stride].iter().all(|&b| b == 0));
        let mut dst = vec![0; BATCH + SECTOR];
        card.read(3, &mut dst).unwrap();
        assert_eq!(regs.commands.borrow().last(), Some(&(0x113a, 3 + (BATCH / SECTOR) as u32, 0x13, 1)));
        assert!(dst.iter().all(|&b| b == 0x5c));
    }
}

#[test]
fn failed_transfer_cannot_reuse_dma_or_update_caller() {
    for reset_stuck in [false, true] {
        let regs = Registers::new(2, true);
        let mut card = init(&regs);
        regs.stall.set(reset_stuck);
        regs.stuck_reset.set(reset_stuck);
        regs.data_error.set(!reset_stuck);
        let mut dst = [7; SECTOR];
        assert_eq!(card.read(3, &mut dst), Err(HalError::Io));
        assert!(!card.fast_path_active());
        assert_eq!(dst, [7; SECTOR]);
        assert_eq!(card.platform.quarantined, reset_stuck);
        let count = regs.commands.borrow().len();
        assert_eq!(card.transfer(5, Data::Write(&dst)), Err(HalError::Io));
        assert_eq!(regs.commands.borrow().len(), count);
    }
}

#[test]
fn check_card_and_whole_request_before_issuing_commands() {
    let regs = Registers::new(2, false);
    let mut card = init(&regs);
    let before = regs.commands.borrow().len();
    assert_eq!(card.read(card.sectors - 1, &mut [0; 2 * SECTOR]), Err(HalError::InvalidArg));
    assert_eq!(card.read(3, &mut []), Err(HalError::InvalidArg));
    assert_eq!(card.transfer(5, Data::Write(&[1; SECTOR + 1])), Err(HalError::InvalidArg));
    regs.w32(STATE, 0);
    assert_eq!(card.transfer(5, Data::Write(&[1; SECTOR])), Err(HalError::NotFound));
    regs.w32(STATE, 1 << 16);
    assert_eq!(card.read(5, &mut [0; SECTOR]), Err(HalError::Io));
    assert_eq!(regs.commands.borrow().len(), before);
}

#[test]
fn high_speed_is_negotiated_before_the_clock_is_raised() {
    let regs = Registers::high_speed(Switch::Works);
    let mut card = init(&regs);
    assert!(card.high_speed && card.fast_path_active());
    assert_eq!(regs.switches(), [ASK_HIGH_SPEED, SET_HIGH_SPEED, ASK_CURRENT]);
    assert_eq!(regs.r8(CONTROL), BUS_4BIT | HIGH_SPEED | ADMA2_64BIT);
    // 400 kHz, 25 MHz and 50 MHz from 200 MHz, each from a stopped clock.
    assert_eq!(regs.clocks.borrow()[3..], [0, 0x401, 0x405, 0, 0, 0x201, 0x205]);
    card.read(5, &mut [0; SECTOR]).unwrap();
    assert_eq!(regs.r16(BLOCK_SIZE), 512);
}

#[test]
fn default_speed_stays_without_high_speed_on_both_sides() {
    for (switch, asked) in [(Switch::Unknown, 0), (Switch::DefaultOnly, 1), (Switch::Busy, 1), (Switch::Refuses, 2)] {
        let regs = Registers::high_speed(switch);
        let mut card = init(&regs);
        assert!(!card.high_speed && !regs.is_fast());
        assert_eq!(regs.switches().len(), asked);
        assert_eq!(regs.clocks.borrow().last(), Some(&0x405));
        card.read(5, &mut [0; SECTOR]).unwrap();
    }
    let regs = Registers::high_speed(Switch::Works);
    regs.w32(CAPABILITIES, regs.r32(CAPABILITIES) & !CAN_HIGH_SPEED);
    assert!(!init(&regs).high_speed);
    assert!(regs.switches().is_empty());
}

#[test]
fn failed_proof_identifies_the_card_again_at_default_speed() {
    let regs = Registers::high_speed(Switch::FailsProof);
    let mut card = init(&regs);
    assert!(!card.high_speed && !card.failed && !regs.is_fast());
    assert_eq!(regs.function.get(), 0);
    assert_eq!(regs.commands.borrow().iter().filter(|c| c.0 == 0).count(), 2);
    assert_eq!(regs.clocks.borrow().last(), Some(&0x405));
    card.read(5, &mut [0; SECTOR]).unwrap();
}

#[test]
fn a_failed_read_is_recovered_at_default_speed_and_a_failed_write_never() {
    for write in [false, true] {
        let regs = Registers::high_speed(Switch::Works);
        let host = init(&regs);
        let blocks = host.sectors / PER_BLOCK;
        let mut part = Partition { host, window: Window::Mbr { first: 0, blocks } };
        let mut block = vec![0; STORE_BLOCK_SIZE];
        regs.data_error.set(true);
        let failed = if write { part.write_blocks(0, &block) } else { part.read_blocks(0, &mut block) };
        assert_eq!(failed, Err(HalError::Io));
        regs.data_error.set(false);
        assert_eq!(part.read_blocks(0, &mut block), Err(HalError::Io), "nothing goes on by itself");
        assert_eq!(part.recover().is_ok(), !write);
        assert_eq!(part.read_blocks(0, &mut block).is_ok(), !write);
        assert_eq!(part.is_writable(), !write);
        assert!(write || part.clock_mhz() == 25);
        part.host.failed = true;
        part.host.sectors += 1;
        assert_eq!(part.recover(), Err(HalError::Io), "another card");
        assert!(!part.is_writable());
    }
}

#[test]
fn discovery_errors_at_high_speed_are_retried_once_at_default_speed() {
    // The mock's sectors hold no partition table, so discovery ends in NotFound once it can read.
    let regs = Registers::high_speed(Switch::FailsData);
    assert!(matches!(open(&regs, MockPlatform::default(), 0), Err(HalError::NotFound)));
    assert!(!regs.is_fast());
    let reads: Vec<_> = regs.commands.borrow().iter().filter(|c| c.0 == 0x123a).map(|c| c.1).collect();
    assert_eq!(reads, [0, 0]);
    let regs = Registers::high_speed(Switch::Unknown);
    regs.data_error.set(true);
    assert!(matches!(open(&regs, MockPlatform::default(), 0), Err(HalError::Io)));
    assert_eq!(regs.commands.borrow().iter().filter(|c| c.0 == 0).count(), 1);
}

/// What happens while the thread sleeps on a transfer.
#[derive(Clone, Copy, PartialEq)]
enum Sleep {
    Completes,
    Fails,
    /// The event comes, its interrupt does not.
    LosesInterrupt,
    IsCancelled,
    /// Nothing at all.
    Hangs,
}

struct Interrupts<'a> {
    inner: MockPlatform,
    regs: &'a Registers,
    sleep: Cell<Sleep>,
    /// False while interrupts are masked, as in early boot or a panic.
    enabled: Cell<bool>,
    slept: Cell<u32>,
    detached: Cell<bool>,
}

impl Clock for Interrupts<'_> {
    fn now_ns(&self) -> u64 {
        // A transfer that is polled for completes by itself.
        if !self.enabled.get() || self.detached.get() { self.finish(TRANSFER_COMPLETE); }
        self.inner.now_ns()
    }
    fn wait(&self, ns: u64) { self.inner.wait(ns); }
}

impl Interrupts<'_> {
    fn finish(&self, event: u32) {
        if self.regs.stall.get() && self.sleep.get() != Sleep::Hangs { self.regs.signal(event); }
    }
}

impl Platform for Interrupts<'_> {
    fn reserve(&mut self) -> Option<u64> { self.inner.reserve() }
    fn publish(&mut self, table: &[u8], data: &Data<'_>) { self.inner.publish(table, data); }
    fn receive(&mut self, dst: &mut [u8]) { self.inner.receive(dst); }
    fn quarantine(&mut self) { self.inner.quarantine(); }
    fn interrupts(&self) -> Option<u32> {
        (self.enabled.get() && !self.detached.get()).then(|| self.slept.get())
    }
    fn sleep(&self, seen: u32, ns: u64) -> Wake {
        assert_eq!(seen, self.slept.get());
        assert!((1..=SLEEP_NS).contains(&ns));
        let armed = self.regs.r32(SIGNAL_ENABLE);
        assert_eq!(armed, TRANSFER_COMPLETE | ERROR);
        self.slept.set(seen + 1);
        match self.sleep.get() {
            Sleep::Completes | Sleep::Fails => {
                self.inner.wait(200_000);
                let failed = self.sleep.get() == Sleep::Fails;
                self.finish(if failed { (1 << 15) | (1 << 21) } else { TRANSFER_COMPLETE });
                assert_ne!(self.regs.r32(STATUS) & armed, 0);
                silence(self.regs);
                Wake::Interrupt
            }
            Sleep::LosesInterrupt => {
                self.inner.wait(ns);
                self.finish(TRANSFER_COMPLETE);
                Wake::Timeout
            }
            Sleep::IsCancelled => {
                self.enabled.set(false);
                Wake::Cancelled
            }
            Sleep::Hangs => {
                self.inner.wait(ns);
                Wake::Timeout
            }
        }
    }
    fn detach_irq(&self) { assert!(!self.detached.replace(true)); }
}

fn sleeping(regs: &Registers, sleep: Sleep) -> Card<&Registers, Interrupts<'_>> {
    let platform = Interrupts {
        inner: MockPlatform::default(), regs, sleep: Cell::new(sleep), enabled: Cell::new(false),
        slept: Cell::new(0), detached: Cell::new(false),
    };
    let card = Card::init(regs, platform, 0).unwrap();
    // Identification ran before the line was attached.
    assert_eq!(card.platform.slept.get(), 0);
    card.platform.enabled.set(true);
    regs.stall.set(true);
    card
}

#[test]
fn transfers_sleep_until_the_interrupt_and_leave_the_line_down() {
    let regs = Registers::new(3, true);
    let mut card = sleeping(&regs, Sleep::Completes);
    let mut buf = [0; SECTOR];
    for n in 1..=5 {
        card.read(n.into(), &mut buf).unwrap();
        assert_eq!(card.platform.slept.get(), n);
        assert_eq!((regs.r32(SIGNAL_ENABLE), regs.r32(STATUS)), (0, 0));
    }
    assert_eq!(buf, [0x5c; SECTOR]);
    // Masked interrupts: the same card polls.
    card.platform.enabled.set(false);
    card.transfer(3, Data::Write(&buf)).unwrap();
    assert_eq!(card.platform.slept.get(), 5);
    card.platform.enabled.set(true);
    card.platform.sleep.set(Sleep::IsCancelled);
    card.read(3, &mut buf).unwrap();
    assert_eq!((card.platform.slept.get(), regs.r32(SIGNAL_ENABLE)), (6, 0));
}

#[test]
fn error_interrupts_and_silence_end_a_sleeping_transfer() {
    for (sleep, sleeps) in [(Sleep::Fails, 1), (Sleep::Hangs, (DATA_NS / SLEEP_NS) as u32)] {
        let regs = Registers::new(3, true);
        let mut card = sleeping(&regs, sleep);
        let mut buf = [7; SECTOR];
        assert_eq!(card.read(3, &mut buf), Err(HalError::Io));
        assert_eq!(buf, [7; SECTOR]);
        // Each look at the mock's clock costs time as well, so a few slices fewer fit.
        assert!((sleeps * 9 / 10..=sleeps).contains(&card.platform.slept.get()));
        assert!(!card.platform.detached.get());
        assert_eq!(regs.r32(SIGNAL_ENABLE), 0);
    }
}

#[test]
fn lost_interrupts_cost_three_sleeps_and_then_the_card_polls() {
    let regs = Registers::new(3, true);
    let mut card = sleeping(&regs, Sleep::LosesInterrupt);
    let mut buf = [0; SECTOR];
    for n in 1..=6 {
        card.read(n, &mut buf).unwrap();
        assert_eq!(card.platform.slept.get(), (n as u32).min(3));
        assert_eq!(card.platform.detached.get(), n >= 3);
    }
    // One interrupt in between starts the count again.
    let regs = Registers::new(3, true);
    let mut card = sleeping(&regs, Sleep::LosesInterrupt);
    for n in 0..8 {
        card.platform.sleep.set(if n % 3 == 2 { Sleep::Completes } else { Sleep::LosesInterrupt });
        card.read(n, &mut buf).unwrap();
    }
    assert!(!card.platform.detached.get());
}

struct Image(Vec<u8>);

impl LbaRead for Image {
    fn read(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), HalError> {
        buf.copy_from_slice(&self.0[lba as usize * SECTOR..][..buf.len()]);
        Ok(())
    }
}

impl LbaWrite for Image {
    fn write(&mut self, lba: u64, buf: &[u8]) -> Result<(), HalError> {
        self.0[lba as usize * SECTOR..][..buf.len()].copy_from_slice(buf);
        Ok(())
    }
}

#[test]
fn gpt_store_is_partition_relative_and_crc_checked() {
    let ns = gpt::NsGeometry { lba_count: 512, lba_shift: 9 };
    let mut disk = Image(vec![0; 512 * SECTOR]);
    let entry = gpt::GptEntry { type_guid: gpt::MAKEPADOS_STORE_TYPE_GUID, unique_guid: [2; 16],
        first_lba: 64, last_lba: 191, attrs: 0 };
    gpt::write_table(&mut disk, &ns, [1; 16], &[entry]).unwrap();
    let window = discover(&mut disk, ns.lba_count).unwrap();
    let regs = Registers::new(2, false);
    let mut store = Partition { host: init(&regs), window };
    assert!(store.is_writable());
    assert_eq!(store.first_lba(), 64);
    assert_eq!(store.block_count(), 16);
    let mut buf = [0; STORE_BLOCK_SIZE];
    store.read_blocks(0, &mut buf).unwrap();
    store.write_blocks(15, &buf).unwrap();
    store.flush().unwrap();
    assert_eq!(regs.commands.borrow().last(), Some(&(0x193a, 184, 0x26, 8)));
    assert_eq!(store.write_blocks(16, &buf), Err(HalError::InvalidArg));
    assert_eq!(store.read_blocks(u64::MAX, &mut buf), Err(HalError::InvalidArg));
    disk.0[2 * SECTOR + 16] ^= 1;
    assert!(matches!(discover(&mut disk, ns.lba_count), Err(HalError::Corrupt)));
}

#[test]
fn mbr_requires_unique_disjoint_store_with_valid_superblock() {
    let mut disk = Image(vec![0; 512 * SECTOR]);
    disk.0[510..512].copy_from_slice(&[0x55, 0xaa]);
    for (i, start) in [64u32, 192].into_iter().enumerate() {
        let rec = &mut disk.0[gpt::MBR_RECORDS_AT + i * gpt::MBR_RECORD_LEN..];
        rec[4] = 7;
        rec[8..12].copy_from_slice(&start.to_le_bytes());
        rec[12..16].copy_from_slice(&128u32.to_le_bytes());
    }
    let mut ws = vec![0; workspace_len(16)];
    Store::format(&mut disk.0[192 * SECTOR..320 * SECTOR], &mut ws).unwrap();
    let win = discover(&mut disk, 512).unwrap();
    assert_eq!(win.first_lba(), 192);
    assert_eq!(win.lba(15, STORE_BLOCK_SIZE), Ok(312));
    assert_eq!(win.lba(16, STORE_BLOCK_SIZE), Err(HalError::InvalidArg));
    disk.0[200 * SECTOR + 8] ^= 1;
    assert!(matches!(discover(&mut disk, 512), Err(HalError::NotFound)));
    disk.0[200 * SECTOR + 8] ^= 1;
    Store::format(&mut disk.0[64 * SECTOR..192 * SECTOR], &mut ws).unwrap();
    assert!(matches!(discover(&mut disk, 512), Err(HalError::Corrupt)));
    disk.0[gpt::MBR_RECORDS_AT + 12] = 129;
    assert!(matches!(discover(&mut disk, 512), Err(HalError::Corrupt)));
    disk.0[gpt::MBR_RECORDS_AT + 4] = gpt::MBR_TYPE_PROTECTIVE;
    assert!(matches!(discover(&mut disk, 512), Err(HalError::Corrupt)));
}
