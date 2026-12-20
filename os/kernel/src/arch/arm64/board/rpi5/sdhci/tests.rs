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
        if n % (SECTOR / 4) == 0 {
            self.signal(if n * 4 == self.r16(BLOCK_COUNT) as usize * SECTOR { TRANSFER_COMPLETE } else { ready });
        }
        n as u32
    }

    fn issue(&self, cmd: u16) {
        let mode = self.r16(TRANSFER_MODE);
        self.commands.borrow_mut().push((cmd, self.r32(ARGUMENT), mode, self.r16(BLOCK_COUNT)));
        match cmd >> 8 {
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
                    (1 << 126) | (0x12345 << 48)
                };
                self.set(RESPONSE, &(csd >> 8).to_le_bytes());
            }
            7 => self.signal(TRANSFER_COMPLETE),
            17 | 18 | 24 | 25 => {
                self.words.set(0);
                if self.data_error.get() { return self.signal((1 << 15) | (1 << 25)); }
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
