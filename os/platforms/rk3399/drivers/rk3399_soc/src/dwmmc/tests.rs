use super::*;
use crate::mmio::{MockDevice, MockMmio, MockRegs};
use makepad_os_core::store::{workspace_len, Store};
use std::collections::{BTreeMap, VecDeque};

const B: u64 = SDMMC_BASE;

/// An SDHC card (sparse contents) behind a DW-MMC FIFO of `FIFO_WORDS` words.
pub(crate) struct Card {
    pub(crate) sectors: BTreeMap<u64, [u8; 512]>,
    total_sectors: u64,
    high_capacity: bool,
    v2: bool,
    acmd41_polls_left: u32,
    app: bool,
    rca: u16,
    four_bit: bool,
    pub(super) log: Vec<u8>,
    fifo: VecDeque<u32>,
    pending_read: VecDeque<u32>,
    write: Option<(u64, usize, Vec<u8>)>,
    pub(crate) torn_writes_left: usize,
    pub(crate) written_runs: Vec<(u64, usize)>,
    pub(super) fail_next_read_crc: bool,
    fail_write_at: Option<u64>,
    pub(super) hcon: u32,
    pub(super) dma_ram: Option<test_dma::Ram>,
    pub(super) ccc: u16,
    pub(super) switch_check: [u8; SWITCH_STATUS_BYTES],
    pub(super) switch_set: [u8; SWITCH_STATUS_BYTES],
    pub(super) cmd6_error: bool,
    pub(super) clock_update_error: bool,
    pub(super) fail_clock_updates_until_reset: bool,
    pub(super) stuck_resets_after_fbe: usize,
    pub(super) parm_after_hs_reset: Option<[u8; SECTOR]>,
    hs_selected: bool,
    pub(super) hs_bus_dcrc_left: usize,
}

impl Card {
    pub(crate) fn new(total_sectors: u64) -> Self {
        let mut status = [0; SWITCH_STATUS_BYTES];
        status[1] = 100;
        status[13] = 2;
        status[16] = 1;
        status[17] = 1;
        Self {
            sectors: BTreeMap::new(),
            total_sectors,
            high_capacity: true,
            v2: true,
            acmd41_polls_left: 3,
            app: false,
            rca: 0xB368,
            four_bit: false,
            log: Vec::new(),
            fifo: VecDeque::new(),
            pending_read: VecDeque::new(),
            write: None,
            torn_writes_left: 0,
            written_runs: Vec::new(),
            fail_next_read_crc: false,
            fail_write_at: None,
            hcon: 1 << 7, dma_ram: None, ccc: CCC_CLASS_SWITCH,
            switch_check: status, switch_set: status, cmd6_error: false, hs_selected: false,
            hs_bus_dcrc_left: 0,
            clock_update_error: false, fail_clock_updates_until_reset: false, stuck_resets_after_fbe: 0, parm_after_hs_reset: None,
        }
    }
    pub(crate) fn sector(&self, lba: u64) -> [u8; 512] {
        self.sectors.get(&lba).copied().unwrap_or([0; 512])
    }
    pub(crate) fn write_bytes(&mut self, lba: u64, data: &[u8]) {
        for (i, chunk) in data.chunks(SECTOR).enumerate() {
            self.sectors.entry(lba + i as u64).or_insert([0; SECTOR])[..chunk.len()].copy_from_slice(chunk);
        }
    }
    fn refill(&mut self) {
        while self.fifo.len() < FIFO_WORDS as usize {
            match self.pending_read.pop_front() {
                Some(w) => self.fifo.push_back(w),
                None => break,
            }
        }
    }
    fn command(&mut self, regs: &mut MockRegs, cmd: u32) {
        let index = (cmd & 0x3F) as u8;
        let arg = regs.get(B + CMDARG);
        let app = core::mem::take(&mut self.app);
        self.log.push(index);
        let mut resp = [0u32; 4];
        let mut st = INT_CMD_DONE;
        let lba = |a: u32| if self.high_capacity { u64::from(a) } else { u64::from(a) / 512 };
        match (app, index) {
            (_, 0) => {
                if self.hs_selected {
                    if let Some(parm) = self.parm_after_hs_reset.take() {
                        self.sectors.insert(dho900_card::PARM_LBA, parm);
                    }
                }
                self.hs_selected = false;
            }
            (false, 8) if self.v2 => resp[0] = arg & 0xFFF,
            (false, 8) => st = INT_RTO,
            (_, 55) => {
                self.app = true;
                resp[0] = 1 << 5;
            }
            (true, 41) => {
                if self.acmd41_polls_left > 0 {
                    self.acmd41_polls_left -= 1;
                    resp[0] = 0x00FF_8000;
                } else {
                    resp[0] = 0x00FF_8000 | (1 << 31) | if self.high_capacity && arg & (1 << 30) != 0 { 1 << 30 } else { 0 };
                }
            }
            (_, 2) => resp = [0x1122_3344, 0x5566_7788, 0x99AA_BBCC, 0x0353_4453],
            (_, 3) => resp[0] = u32::from(self.rca) << 16,
            (_, 9) => {
                assert_eq!(arg >> 16, u32::from(self.rca), "CMD9 to the card's RCA");
                let c_size = (self.total_sectors / 1024 - 1) as u128;
                let csd: u128 = (1u128 << 126) | (u128::from(self.ccc) << 84) | (c_size << 48) | 1;
                resp = [csd as u32, (csd >> 32) as u32, (csd >> 64) as u32, (csd >> 96) as u32];
            }
            (_, 7) | (_, 16) | (_, 12) => {}
            (true, 6) => self.four_bit = arg & 3 == 2,
            (false, 6) => {
                assert_ne!(cmd & CMD_DATA_EXPECTED, 0);
                assert_eq!(cmd & (CMD_WRITE | CMD_SEND_AUTO_STOP), 0);
                assert_eq!((regs.get(B + BLKSIZ), regs.get(B + BYTCNT)), (64, 64));
                assert_eq!(regs.get(B + CTRL) & (CTRL_DMA_ENABLE | CTRL_USE_IDMAC), 0);
                if self.cmd6_error {
                    st |= INT_DCRC;
                } else {
                    let status = match arg {
                        SWITCH_CHECK_HS => self.switch_check,
                        SWITCH_SET_HS => {
                            self.hs_selected = self.switch_set[16] & 15 == 1;
                            self.switch_set
                        }
                        _ => panic!("unexpected CMD6 argument {arg:#x}"),
                    };
                    self.fifo.extend(status.chunks_exact(4).map(|w| u32::from_le_bytes(w.try_into().unwrap())));
                }
            }
            (_, 17 | 18) if self.hs_bus_dcrc_left != 0 && self.hs_selected && regs.get(B + CLKDIV) == 0 => {
                self.hs_bus_dcrc_left -= 1;
                st |= INT_DCRC;
            }
            (_, 17 | 18) if regs.get(B + CTRL) & CTRL_USE_IDMAC != 0 => {
                st |= test_dma::device_read(self, regs, lba(arg));
            }
            (_, 17) | (_, 18) => {
                let count = regs.get(B + BYTCNT) as u64 / 512;
                for s in 0..count {
                    let data = self.sector(lba(arg) + s);
                    for w in data.chunks(4) {
                        self.pending_read.push_back(u32::from_le_bytes([w[0], w[1], w[2], w[3]]));
                    }
                }
                if core::mem::take(&mut self.fail_next_read_crc) {
                    self.pending_read.clear();
                    st |= INT_DCRC;
                }
                self.refill();
            }
            (_, 24) | (_, 25) if self.fail_write_at == Some(lba(arg)) => {
                self.fail_write_at = None;
                st |= INT_DCRC;
            }
            (_, 24 | 25) if regs.get(B + CTRL) & CTRL_USE_IDMAC != 0 => {
                st |= test_dma::device_write(self, regs, lba(arg));
            }
            (_, 24) | (_, 25) => self.write = Some((lba(arg), regs.get(B + BYTCNT) as usize, Vec::new())),
            _ => st = INT_RTO,
        }
        for (i, r) in resp.iter().enumerate() {
            regs.set(B + RESP0 + i as u64 * 4, *r);
        }
        regs.set(B + RINTSTS, regs.get(B + RINTSTS) | st);
    }
}

impl MockDevice for Card {
    fn read(&mut self, regs: &mut MockRegs, addr: u64) -> Option<u32> {
        match addr - B {
            STATUS => Some((self.fifo.len() as u32) << 17 | if self.fifo.is_empty() { STATUS_FIFO_EMPTY } else { 0 }),
            CDETECT => Some(0),
            HCON => Some(self.hcon),
            DATA => {
                let w = self.fifo.pop_front().unwrap_or(0xDEAD_DEAD);
                self.refill();
                if self.fifo.is_empty() && self.pending_read.is_empty() {
                    regs.set(B + RINTSTS, regs.get(B + RINTSTS) | INT_DTO);
                }
                Some(w)
            }
            RINTSTS => {
                let mut v = regs.get(B + RINTSTS);
                if !self.fifo.is_empty() {
                    v |= INT_RXDR;
                }
                if self.write.as_ref().is_some_and(|w| w.2.len() < w.1) {
                    v |= INT_TXDR;
                }
                Some(v)
            }
            _ => None,
        }
    }
    fn write(&mut self, regs: &mut MockRegs, addr: u64, v: u32) -> bool {
        match addr - B {
            CMD if v & CMD_START != 0 => {
                regs.set(addr, v & !CMD_START);
                if v & CMD_UPDATE_CLOCK_ONLY == 0 {
                    self.command(regs, v);
                } else if self.clock_update_error || (self.fail_clock_updates_until_reset && self.hs_selected) {
                    regs.set(B + RINTSTS, regs.get(B + RINTSTS) | INT_HLE);
                }
                true
            }
            CTRL => {
                if v & CTRL_RESET != 0 && self.hs_selected {
                    self.fail_clock_updates_until_reset = false;
                }
                if v & CTRL_FIFO_RESET != 0 {
                    self.fifo.clear();
                    self.pending_read.clear();
                }
                regs.set(addr, v & !CTRL_ALL_RESETS);
                true
            }
            BMOD if v & BMOD_SWR != 0 => {
                let stuck = regs.get(B + IDSTS) & IDSTS_FBE != 0 && self.stuck_resets_after_fbe > 0;
                if stuck { self.stuck_resets_after_fbe -= 1; }
                regs.set(addr, if stuck { BMOD_SWR } else { 0 });
                true
            }
            RINTSTS | IDSTS => {
                regs.set(addr, regs.get(addr) & !v);
                true
            }
            DATA => {
                let (lba, total, buf) = self.write.as_mut().expect("DATA written outside a write command");
                buf.extend_from_slice(&v.to_le_bytes());
                if buf.len() >= *total {
                    let (lba, mut buf) = (*lba, core::mem::take(buf));
                    self.written_runs.push((lba, buf.len() / SECTOR));
                    if self.torn_writes_left > 0 {
                        self.torn_writes_left -= 1;
                        *buf.last_mut().unwrap() ^= 1;
                    }
                    for (i, s) in buf.chunks(512).enumerate() {
                        self.sectors.insert(lba + i as u64, s.try_into().unwrap());
                    }
                    self.write = None;
                    regs.set(B + RINTSTS, regs.get(B + RINTSTS) | INT_DTO);
                }
                true
            }
            _ => false,
        }
    }
}

pub(crate) fn stock_card() -> MockMmio<Card> {
    let mut card = Card::new(32 * 1024 * 1024);
    let text = concat!(
        "FIRMWARE_VER: 7.1.2\r\nMACHINE_MODEL:rk3399_rigol\r\nMACHINE_ID: 007\r\nMANUFACTURER: RK3399\r\n",
        "MAGIC: 0x5041524B\r\nCHECK_MASK: 0x80\r\nPWR_HLD: 0,0,A,0,1\r\n",
        "#KERNEL_IMG: 0x00280000\r\n#FDT_NAME: rk-kernel.dtb\r\n#RECOVER_KEY: 1,1,0,20,0\r\n",
        "#in section, per section 512(0x200) bytes\r\n",
        "CMDLINE: androidboot.baseband=N/A androidboot.selinux=disabled androidboot.hardware=rk30board ",
        "androidboot.console=ttyFIQ0 init=/init mtdparts=rk29xxnand:",
        "0x00002000@0x00000000(parameter),0x00002000@0x00002000(uboot),0x00002000@0x00004000(trust),",
        "0x00002000@0x00006000(misc),0x00008000@0x00008000(resource),0x0000C000@0x00010000(kernel),",
        "0x00010000@0x0001C000(boot),0x00020000@0x0002C000(recovery),0x00038000@0x0004C000(backup),",
        "0x00040000@0x00084000(cache),0x00400000@0x000C4000(system),0x00008000@0x004C4000(metadata),",
        "0x00000040@0x004CC000(verity_mode),0x00002000@0x004CC040(baseparamer),0x00000400@0x004CE040(frp),",
        "0x000FA000@0x004CE440(rigol),-@0x00600000(userdata)\r\n"
    );
    assert_eq!(text.len(), 930);
    let mut parm = Vec::from(*b"PARM");
    parm.extend_from_slice(&930u32.to_le_bytes());
    parm.extend_from_slice(text.as_bytes());
    card.write_bytes(dho900_card::PARM_LBA, &parm);
    MockMmio::with_device(card)
}

pub(crate) fn stock_host(m: &MockMmio<Card>) -> DwMmc<&MockMmio<Card>> {
    let mut host = DwMmc::new(m, B, 50_000_000);
    host.init_card(25_000_000).unwrap();
    host
}

#[test]
fn init_card_at_25mhz_ciu_writes_clkdiv_zero() {
    let m = stock_card();
    let mut host = DwMmc::new(&m, B, 25_000_000);
    host.init_card(25_000_000).unwrap();
    assert_eq!(m.writes_to(B + CLKDIV), [32, 0]);
    assert_eq!(m.get(B + CLKENA), 1);
    host.disable_clock().unwrap();
    assert_eq!(m.get(B + CLKENA), 0);
}

// Stretch the intervals between FIFO services or the card's final programming
// interval on a virtual clock. The backing card still processes real commands.
#[derive(Clone, Copy)]
enum Timing { ReadGap(u64), WriteBusy, FullFifo }
struct TimedCard {
    card: MockMmio<Card>,
    timing: Timing,
    ready_at: core::cell::Cell<u64>,
    pauses: core::cell::Cell<u32>,
}

impl TimedCard {
    fn new(timing: Timing) -> Self {
        Self { card: stock_card(), timing, ready_at: core::cell::Cell::new(0), pauses: core::cell::Cell::new(0) }
    }
}

impl MmioSpace for TimedCard {
    fn read32(&self, addr: u64) -> u32 {
        let value = self.card.read32(addr);
        let waiting = self.now_us() < self.ready_at.get();
        match (self.timing, addr - B) {
            (Timing::ReadGap(_), RINTSTS) if waiting => value & !(INT_RXDR | INT_DTO),
            (Timing::WriteBusy, STATUS) if waiting => value | STATUS_DATA_BUSY,
            (Timing::FullFifo, STATUS) if self.card.dev.borrow().write.is_some() => {
                // Advance even if a buggy driver spins on TXDR without delaying.
                self.card.delay_us(100_000);
                assert!(self.now_us() < 4 * WRITE_BUSY_TIMEOUT_US, "unbounded TXDR spin");
                FIFO_WORDS << 17
            }
            _ => value,
        }
    }
    fn write32(&self, addr: u64, value: u32) {
        self.card.write32(addr, value);
        match (self.timing, addr - B, value) {
            (Timing::ReadGap(us), RINTSTS, INT_RXDR) => self.ready_at.set(self.now_us() + us),
            (Timing::WriteBusy, RINTSTS, bits) if bits == INT_DTO | INT_ACD => {
                self.ready_at.set(self.now_us() + 2_000_000);
            }
            _ => {}
        }
    }
    fn pause_us(&self, us: u64) {
        self.pauses.set(self.pauses.get() + 1);
        self.delay_us(us);
    }
    fn delay_us(&self, us: u64) { self.card.delay_us(if us == 1 { 100_000 } else { us }); }
    fn now_us(&self) -> u64 { self.card.now_us() }
}

#[test]
fn read_chunk_timeout_is_stall_based() {
    let m = TimedCard::new(Timing::ReadGap(400_000));
    let mut host = DwMmc::new(&m, B, 25_000_000);
    host.init_card(25_000_000).unwrap();
    let start = m.now_us();
    let mut buf = [0; 8 * SECTOR];
    host.read_sectors(dho900_card::PARM_LBA, &mut buf).unwrap();
    assert_eq!(&buf[..4], b"PARM");
    assert!(m.now_us() - start > DATA_STALL_US);
    assert!(host.last_error.is_none());

    let m = TimedCard::new(Timing::ReadGap(2 * DATA_STALL_US));
    let mut host = DwMmc::new(&m, B, 25_000_000);
    host.init_card(25_000_000).unwrap();
    assert_eq!(host.read_sectors(0, &mut buf), Err(SocError::Timeout));
    assert!(host.last_error.unwrap().off < buf.len());
}

#[test]
fn write_busy_waits_past_one_second() {
    let m = TimedCard::new(Timing::WriteBusy);
    let mut host = DwMmc::new(&m, B, 25_000_000);
    host.init_card(25_000_000).unwrap();
    let start = m.now_us();
    host.write_sectors(123, &[9; SECTOR]).unwrap();
    assert!(m.now_us() >= start + 2_000_000);
    // Ever longer pauses, not a look each microsecond.
    assert!((2_000..2_100).contains(&m.pauses.get()), "{}", m.pauses.get());
    assert!(host.last_error.is_none());
    assert_eq!(m.card.dev.borrow().sector(123), [9; SECTOR]);
}

#[test]
fn write_chunk_sticky_zero_room_txdr_times_out() {
    let m = TimedCard::new(Timing::FullFifo);
    let mut host = DwMmc::new(&m, B, 25_000_000);
    host.init_card(25_000_000).unwrap();
    assert_eq!(host.write_sectors(123, &[9; SECTOR]), Err(SocError::Timeout));
    let diag = host.last_error.unwrap();
    assert_eq!((diag.cmd, diag.lba, diag.len, diag.off), (24, 123, SECTOR, 0));
    assert_ne!(diag.rintsts & INT_TXDR, 0);
    assert_eq!(status_fifo_count(diag.status), FIFO_WORDS);
    assert_eq!(m.card.dev.borrow().log.iter().filter(|&&c| c == 24).count(), 3);
}

#[test]
fn write_sectors_splits_64k_and_retries_failed_chunk() {
    let m = stock_card();
    let mut host = stock_host(&m);
    let first = 1000;
    m.dev.borrow_mut().fail_write_at = Some(first + 128);
    let data: Vec<_> = (0..257 * SECTOR).map(|i| (i / SECTOR + i) as u8).collect();
    host.write_sectors(first, &data).unwrap();
    assert_eq!(m.dev.borrow().written_runs, [(first, 128), (first + 128, 128), (first + 256, 1)]);
    assert!(m.dev.borrow().log.ends_with(&[25, 25, 12, 25, 24]));
    let diag = host.last_error.unwrap();
    assert_eq!((diag.cmd, diag.lba, diag.len), (25, first + 128, 64 << 10));
    assert_ne!(diag.rintsts & INT_DCRC, 0);
    let mut back = std::vec![0; data.len()];
    host.read_sectors(first, &mut back).unwrap();
    assert_eq!(back, data);
}

#[test]
fn boot_control_writes_disjoint_from_store() {
    use crate::boot_control::*;
    let m = stock_card();
    let mut host = stock_host(&m);
    let mut table = host.read_parm_table().unwrap();
    // Replacement-card layout: a dedicated store before the pinned-file partition.
    let first = table.find("userdata").unwrap().lba;
    table.parts.iter_mut().find(|p| p.name == "userdata").unwrap().lba += 2048;
    table.parts.push(ParmPartition { name: "makepad".into(), lba: first, sectors: Some(2048) });
    let mut sector = [0; SECTOR];
    sector[..4].copy_from_slice(&KRNL_MAGIC);
    sector[4..8].copy_from_slice(&0x10000u32.to_le_bytes());
    for at in [dho900_card::BOOT_LBA, dho900_card::BACKUP_LBA] { m.dev.borrow_mut().write_bytes(at, &sector); }
    activate_makepad_boot(&mut host, &table, 3, 0).unwrap();
    begin_boot_attempt(&mut host, &table, 1).unwrap();
    commit_boot_stable(&mut host, &table, 21_500, 2, 0, 2).unwrap();
    revert_to_stock_android(&mut host, &table, BootReason::UserRequestedRevert, 3).unwrap();
    let allowed = [dho900_card::BOOT_LBA, dho900_card::MISC_LBA + MISC_STRIKE_SLOT_A_REL_SECTOR,
        dho900_card::MISC_LBA + MISC_STRIKE_SLOT_B_REL_SECTOR];
    for &(at, count) in &m.dev.borrow().written_runs {
        assert!(allowed.contains(&at) && count == 1 && at < first, "unexpected write {at}/{count}");
    }
    assert!(allowed.iter().all(|lba| m.dev.borrow().written_runs.contains(&(*lba, 1))));
}

#[test]
fn parm_table_reads_real_930_byte_dho924s_layout() {
    let m = stock_card();
    let mut host = stock_host(&m);
    let table = host.read_parm_table().unwrap();
    table.verify_dho900().unwrap();
    assert_eq!(table.parts.len(), 17);
    for (name, lba) in [
        ("parameter", 8_192), ("uboot", 16_384), ("trust", 24_576), ("misc", 32_768),
        ("resource", 40_960), ("kernel", 73_728), ("boot", 122_880), ("recovery", 188_416),
        ("backup", 319_488), ("cache", 548_864), ("system", 811_008), ("metadata", 5_005_312),
        ("verity_mode", 5_038_080), ("baseparamer", 5_038_144), ("frp", 5_046_336),
        ("rigol", 5_047_360), ("userdata", 6_299_648),
    ] {
        assert_eq!(table.find(name).unwrap().lba, lba, "{name}");
    }
    let mut first = [0; SECTOR];
    host.read_sectors(dho900_card::PARM_LBA, &mut first).unwrap();
    assert_eq!(ParmTable::parse(&first, dho900_card::PARM_LBA), Err(SocError::Corrupt));
}

pub(super) fn parm_block(text: &str) -> [u8; 512] {
    let mut b = [0u8; 512];
    b[..4].copy_from_slice(b"PARM");
    b[4..8].copy_from_slice(&(text.len() as u32).to_le_bytes());
    b[8..8 + text.len()].copy_from_slice(text.as_bytes());
    b
}

const PARM_TEXT: &str = "FIRMWARE_VER:6.0.1\nMACHINE_MODEL:DHO900\nCMDLINE: console=ttyFIQ0 mtdparts=rk29xxnand:0x00002000@0x00002000(uboot),0x00002000@0x00004000(trust),0x00002000@0x00006000(misc),0x00008000@0x00014000(resource),0x00008000@0x0000c000(kernel),0x00010000@0x0001c000(boot),0x00020000@0x0002c000(recovery),0x00040000@0x0006c000(makepad),0x00100000@0x004ce440(rigol),-@0x005ce440(userdata:grow)\n";

#[test]
fn dwmmc_helpers_cmd_flags_clock_csd_and_idmac() {
    assert_eq!(clk_div(50_000_000, 400_000), Ok(63), "50 MHz / 126 = 397 kHz");
    assert_eq!(clk_div(50_000_000, 25_000_000), Ok(1));
    assert_eq!(clk_div(50_000_000, 50_000_000), Ok(0), "bypass");
    assert!(clk_div(400_000_000, 100_000).is_err(), "divider is 8 bits");

    let read_multi = cmd_flags(18, Resp::R1, Some(true), true);
    assert_eq!(read_multi & 0x3F, 18);
    assert!(read_multi & CMD_DATA_EXPECTED != 0 && read_multi & CMD_WRITE == 0 && read_multi & CMD_SEND_AUTO_STOP != 0, "multi read with auto-stop");
    let write = cmd_flags(24, Resp::R1, Some(false), false);
    assert!(write & CMD_WRITE != 0 && write & CMD_SEND_AUTO_STOP == 0, "single write");
    assert_eq!(cmd_flags(41, Resp::R3, None, false) & CMD_CHECK_CRC, 0, "R3 has no CRC");
    assert!(cmd_flags(9, Resp::R2, None, false) & CMD_LONG_RESP != 0, "R2 is long");
    assert!(cmd_flags(0, Resp::None, None, false) & CMD_SEND_INIT != 0, "CMD0 sends the init clocks");
    assert!(cmd_flags(12, Resp::R1b, None, false) & CMD_STOP_ABORT != 0, "CMD12 aborts");

    let c_size: u128 = 15_159; // a 7.4 GiB SDHC card
    assert_eq!(csd_sectors((1 << 126) | (c_size << 48)), Ok((15_159 + 1) * 1024), "CSD v2");
    // CSD v1: 2 GiB = (4095 + 1) * 2^(7 + 2) * 2^10.
    let v1: u128 = (4095u128 << 62) | (7u128 << 47) | (10u128 << 80);
    assert_eq!(csd_sectors(v1), Ok(2 * 1024 * 1024 * 1024 / 512), "CSD v1");
    assert_eq!(csd_sectors(3 << 126), Err(SocError::Corrupt), "reserved CSD structure");

    let mut descs = [IdmacDesc::default(); 4];
    assert_eq!(idmac_chain(0x1000_0000, 10_000, 0x2000_0000, &mut descs), Ok(3));
    assert_eq!(descs[0].des0 & (IDMAC_OWN | IDMAC_FS | IDMAC_CH), IDMAC_OWN | IDMAC_FS | IDMAC_CH, "first: owned, first segment");
    assert_eq!(descs[2].des0 & (IDMAC_LD | IDMAC_DIC), IDMAC_LD, "last: last descriptor, interrupts on");
    assert_eq!([descs[0].des1, descs[1].des1, descs[2].des1], [4096, 4096, 10_000 - 8192], "sizes");
    assert_eq!([descs[0].des2, descs[1].des2, descs[2].des2], [0x1000_0000, 0x1000_1000, 0x1000_2000], "buffers");
    assert_eq!([descs[0].des3, descs[1].des3], [0x2000_0010, 0x2000_0020], "chained to the next descriptor");
    assert_eq!(idmac_chain(0x1000_0000, 20_000, 0x2000_0000, &mut descs), Err(SocError::InvalidArg), "too few descriptors");
    assert_eq!(idmac_chain(0xFFFF_F000, 8192, 0, &mut descs), Err(SocError::InvalidArg), "buffer crosses 4 GiB");
}

#[test]
fn parm_table_parses_and_verifies_dho900_layout() {
    let t = ParmTable::parse(&parm_block(PARM_TEXT), dho900_card::PARM_LBA).unwrap();
    assert_eq!(t.parts.len(), 10, "every partition");
    assert_eq!(t.find("boot"), Some(&ParmPartition { name: "boot".into(), lba: 122_880, sectors: Some(0x1_0000) }));
    assert_eq!(t.find("recovery").unwrap().lba, 188_416);
    assert_eq!(t.find("misc").unwrap().lba, 32_768);
    assert_eq!(t.find("rigol").unwrap().lba, 5_047_360);
    assert_eq!(t.find("userdata"), Some(&ParmPartition { name: "userdata".into(), lba: 0x5ce440 + 8192, sectors: None }), ":grow stripped");
    assert_eq!(t.verify_dho900(), Ok(()), "stock layout");

    let moved = PARM_TEXT.replace("0x00020000@0x0002c000(recovery)", "0x00020000@0x0002e000(recovery)");
    let t2 = ParmTable::parse(&parm_block(&moved), dho900_card::PARM_LBA);
    assert!(t2.is_err() || t2.unwrap().verify_dho900().is_err(), "a moved recovery is not the stock card");
    let shrunk = PARM_TEXT.replace("0x00010000@0x0001c000(boot)", "0x00008000@0x0001c000(boot)");
    assert_eq!(ParmTable::parse(&parm_block(&shrunk), 8192).unwrap().verify_dho900(), Err(SocError::Corrupt), "a resized boot");
    let overlap = PARM_TEXT.replace("0x00040000@0x0006c000(makepad)", "0x00040000@0x0002c000(makepad)");
    assert_eq!(ParmTable::parse(&parm_block(&overlap), 8192), Err(SocError::Corrupt), "overlapping partitions");
    let mut bad = parm_block(PARM_TEXT);
    bad[0] = b'X';
    assert_eq!(ParmTable::parse(&bad, 8192), Err(SocError::Corrupt), "bad magic");
    assert_eq!(ParmTable::parse(&parm_block("CMDLINE: console=ttyS2"), 8192), Err(SocError::Corrupt), "no mtdparts");
}

#[test]
fn dwmmc_brings_up_sdhc_reads_writes_and_hosts_a_store() {
    let total = 16 * 1024 * 1024 * 2; // a 16 GiB card, stored sparsely
    let mut card = Card::new(total);
    card.sectors.insert(dho900_card::PARM_LBA, parm_block(PARM_TEXT));
    let m = MockMmio::with_device(card);
    let mut host = DwMmc::new(&m, SDMMC_BASE, 50_000_000);
    let info = host.init_card(25_000_000).unwrap();
    assert_eq!(info, CardInfo { rca: 0xB368, high_capacity: true, v2: true, sectors: total, cid: info.cid, ccc: CCC_CLASS_SWITCH }, "card info");
    assert_eq!(&m.dev.borrow().log[..6], &[0, 8, 55, 41, 55, 41], "CMD0, CMD8, then ACMD41 polled");
    assert!(m.dev.borrow().log.ends_with(&[2, 3, 9, 7, 55, 6]), "CID, RCA, CSD, select, 4-bit bus");
    assert!(m.dev.borrow().four_bit, "card switched to 4 bits");
    assert_eq!(m.get(B + CTYPE), 1, "host switched to 4 bits");
    assert_eq!(m.get(B + CLKDIV), 1, "25 MHz transfer clock");
    assert_eq!(m.get(B + CLKENA), 1);

    // Single and multi-sector reads, across the FIFO size.
    let mut one = [0u8; 512];
    host.read_sectors(dho900_card::PARM_LBA, &mut one).unwrap();
    assert_eq!(&one[..4], b"PARM", "CMD17 read the PARM block");
    let table = ParmTable::parse(&one, dho900_card::PARM_LBA).unwrap();
    table.verify_dho900().unwrap();

    let pattern: Vec<u8> = (0..8 * 512).map(|i| (i * 31 % 251) as u8).collect();
    host.write_sectors(1_000, &pattern).unwrap();
    let mut back = std::vec![0u8; 8 * 512];
    host.read_sectors(1_000, &mut back).unwrap();
    assert_eq!(back, pattern, "CMD25 then CMD18 round trip");
    assert!(m.dev.borrow().log.contains(&25) && m.dev.borrow().log.contains(&18), "multi-block commands used");
    assert_eq!(host.read_sectors(total - 1, &mut back), Err(SocError::InvalidArg), "read past the end refused");
    assert_eq!(host.read_sectors(0, &mut [0u8; 100]), Err(SocError::InvalidArg), "partial sector refused");

    m.dev.borrow_mut().fail_next_read_crc = true;
    host.read_sectors(1_000, &mut one).unwrap();
    assert_ne!(host.last_error.unwrap().rintsts & INT_DCRC, 0, "CRC captured before recovery");
    assert_eq!(&one[..], &pattern[..512], "the host recovers after an error");

    // The boot partition is read-only, whatever is asked.
    let boot = SdBlockDevice::open(DwMmc { card: host.card, ..DwMmc::new(&m, SDMMC_BASE, 50_000_000) }, &table, "boot", true).unwrap();
    assert!(!boot.is_writable(), "boot never writable");
    let mut boot = boot;
    assert_eq!(boot.write_blocks(0, &[0u8; 4096]), Err(HalError::Unsupported), "write to boot refused");
    assert_eq!(boot.block_count(), 0x1_0000 / 8);

    // The makepad partition hosts a store: format, put, commit, remount, get.
    let dev = SdBlockDevice::open(host, &table, "makepad", true).unwrap();
    assert!(dev.is_writable());
    let blocks = dev.block_count();
    assert_eq!(blocks, 0x4_0000 / 8, "128 MiB partition in 4 KiB blocks");
    let mut ws = std::vec![0u8; workspace_len(blocks)];
    let mut store = Store::format(dev, &mut ws).unwrap();
    store.put_kv(b"drivers/rk3399_soc", b"loaded").unwrap();
    let dev = store.into_device();
    let mut ws2 = std::vec![0u8; workspace_len(blocks)];
    let mut store = Store::mount(dev, &mut ws2).unwrap();
    let mut out = [0u8; 16];
    let n = store.get_kv(b"drivers/rk3399_soc", &mut out).unwrap();
    assert_eq!(&out[..n], b"loaded", "the store round-trips through the SD host");
    let first = 0x6c000 + 8192;
    assert!(m.dev.borrow().sectors.keys().any(|&s| s >= first), "store data landed in the makepad partition");
    assert!(m.dev.borrow().sectors.keys().all(|&s| s == dho900_card::PARM_LBA || s == 1_000 || (1_000..1_008).contains(&s) || s >= first), "nothing else on the card was written");
}

#[test]
fn sd_block_device_writable_bounds_check() {
    // DHO900 layout with explicit `uboot`, `boot`, `recovery`, `system`, `makepad`, `rigol`, `userdata`.
    const FULL_PARM: &str = "FIRMWARE_VER:6.0.1\nMACHINE_MODEL:DHO900\nCMDLINE: console=ttyFIQ0 mtdparts=rk29xxnand:0x00002000@0x00002000(uboot),0x00002000@0x00004000(trust),0x00002000@0x00006000(misc),0x00008000@0x0000c000(kernel),0x00008000@0x00014000(resource),0x00010000@0x0001c000(boot),0x00020000@0x0002c000(recovery),0x00020000@0x0004c000(system),0x00040000@0x0006c000(makepad),0x00100000@0x004ce440(rigol),-@0x005ce440(userdata:grow)\n";
    let total = 16 * 1024 * 1024 * 2; // 16 GiB card
    let mut card = Card::new(total);
    card.sectors.insert(dho900_card::PARM_LBA, parm_block(FULL_PARM));
    let m = MockMmio::with_device(card);
    let mut host = DwMmc::new(&m, SDMMC_BASE, 50_000_000);
    host.init_card(25_000_000).unwrap();

    let mut parm = [0u8; 512];
    host.read_sectors(dho900_card::PARM_LBA, &mut parm).unwrap();
    let table = ParmTable::parse(&parm, dho900_card::PARM_LBA).unwrap();
    table.verify_dho900().unwrap();

    // 1. Every stock partition MUST reject writes even when `allow_write = true`.
    let block = [0xA5u8; STORE_BLOCK_SIZE];
    for stock in ["uboot", "trust", "misc", "kernel", "resource", "boot", "recovery", "system", "rigol", "userdata"] {
        let h = DwMmc { card: host.card, ..DwMmc::new(&m, SDMMC_BASE, 50_000_000) };
        let mut dev = SdBlockDevice::open(h, &table, stock, true).expect(stock);
        assert!(!dev.is_writable(), "stock partition `{stock}` must never be writable");
        assert_eq!(dev.write_blocks(0, &block), Err(HalError::Unsupported), "write to `{stock}` block 0 must fail");
        let last = dev.block_count() - 1;
        assert_eq!(dev.write_blocks(last, &block), Err(HalError::Unsupported), "write to `{stock}` last block must fail");
    }

    // Even a synthetic partition named `PARM` must never be writable.
    let mut parm_table = table.clone();
    parm_table.parts.push(ParmPartition { name: String::from("PARM"), lba: dho900_card::PARM_LBA, sectors: Some(8) });
    let mut parm_dev = SdBlockDevice::open(
        DwMmc { card: host.card, ..DwMmc::new(&m, SDMMC_BASE, 50_000_000) },
        &parm_table,
        "PARM",
        true,
    )
    .unwrap();
    assert!(!parm_dev.is_writable(), "PARM must never be writable");
    assert_eq!(parm_dev.write_blocks(0, &block), Err(HalError::Unsupported));

    // 2. `makepad` opened with `allow_write = false` rejects writes.
    let mut ro_dev = SdBlockDevice::open(
        DwMmc { card: host.card, ..DwMmc::new(&m, SDMMC_BASE, 50_000_000) },
        &table,
        dho900_card::MAKEPAD_PARTITION,
        false,
    )
    .unwrap();
    assert!(!ro_dev.is_writable());
    assert_eq!(ro_dev.write_blocks(0, &block), Err(HalError::Unsupported));

    // 3. `makepad` opened with `allow_write = true` allows writes strictly inside its LBA range
    //    and hard-rejects every out-of-bounds / overflow / unaligned write.
    let mut rw_dev = SdBlockDevice::open(host, &table, dho900_card::MAKEPAD_PARTITION, true).unwrap();
    assert!(rw_dev.is_writable());
    let (lba_start, lba_end) = rw_dev.lba_range();
    let blocks = rw_dev.block_count();
    assert_eq!(lba_start, 0x0006_c000 + dho900_card::PARM_LBA);
    assert_eq!(lba_end - lba_start, 0x0004_0000);
    assert_eq!(blocks, 0x0004_0000 / 8);

    // First block and last block succeed and round-trip.
    let first_pat = [0x11u8; STORE_BLOCK_SIZE];
    let last_pat = [0x22u8; STORE_BLOCK_SIZE];
    assert_eq!(rw_dev.write_blocks(0, &first_pat), Ok(()));
    assert_eq!(rw_dev.write_blocks(blocks - 1, &last_pat), Ok(()));
    let mut rd = [0u8; STORE_BLOCK_SIZE];
    rw_dev.read_blocks(0, &mut rd).unwrap();
    assert_eq!(rd, first_pat);
    rw_dev.read_blocks(blocks - 1, &mut rd).unwrap();
    assert_eq!(rd, last_pat);

    // Out-of-bounds, straddling, overflow, and unaligned writes are hard-rejected.
    assert_eq!(rw_dev.write_blocks(blocks, &block), Err(HalError::InvalidArg));
    assert_eq!(rw_dev.write_blocks(blocks + 100, &block), Err(HalError::InvalidArg));
    assert_eq!(rw_dev.write_blocks(u64::MAX, &block), Err(HalError::InvalidArg));
    let two_blocks = [0x33u8; STORE_BLOCK_SIZE * 2];
    assert_eq!(rw_dev.write_blocks(blocks - 1, &two_blocks), Err(HalError::InvalidArg));
    assert_eq!(rw_dev.write_blocks(0, &[0u8; 512]), Err(HalError::InvalidArg));

    // Verify strictly ZERO sectors outside `[lba_start..lba_end)` (other than the initial PARM block) were touched.
    let written_sectors: Vec<u64> = m.dev.borrow().sectors.keys().copied().collect();
    for s in written_sectors {
        assert!(
            s == dho900_card::PARM_LBA || (s >= lba_start && s < lba_end),
            "unexpected write to sector {s} outside makepad range {lba_start}..{lba_end}"
        );
    }
}

#[test]
fn pio_transfers_reject_active_idmac_and_incomplete_resets() {
    let m = stock_card();
    let card = stock_host(&m).card;
    for (reg, bits) in [(CTRL, CTRL_USE_IDMAC), (CTRL, CTRL_DMA_ENABLE), (BMOD, BMOD_DE),
        (CTRL, CTRL_RESET), (CTRL, CTRL_DMA_RESET), (CTRL, CTRL_FIFO_RESET), (BMOD, BMOD_SWR), (IDSTS, 1 << 13)] {
        let mut host = DwMmc::new(&m, B, SD_DS_HZ);
        host.card = card;
        m.set(B + reg, bits);
        m.clear_writes();
        let mut buf = [0xAC; SECTOR];
        assert_eq!(host.read_sectors(42, &mut buf), Err(SocError::Io));
        assert_eq!(host.write_sectors(42, &buf), Err(SocError::Io));
        assert!(m.writes().is_empty(), "fresh host with {reg:#x}={bits:#x} issued a write");
        m.set(B + reg, 0);
    }
}

#[test]
fn pio_fast_path_skips_idmac_reset_when_clean() {
    let m = stock_card();
    let mut host = stock_host(&m);
    m.clear_writes();
    host.read_sectors(0, &mut [0; SECTOR]).unwrap();
    host.write_sectors(42, &[9; SECTOR]).unwrap();
    assert!(m.writes_to(B + BMOD).is_empty());
    assert!(m.writes_to(B + IDSTS).is_empty());
    assert_eq!(m.writes_to(B + CTRL), [CTRL_FIFO_RESET; 2]);
}

#[test]
fn init_card_reads_ccc_and_resets_idmac() {
    let m = stock_card();
    m.dev.borrow_mut().ccc = 0xD36;
    m.set(B + IDSTS, IDSTS_CLEAR);
    let host = stock_host(&m);
    assert_eq!(host.card.unwrap().ccc, 0xD36);
    assert_eq!(m.writes_to(B + BMOD), [0, BMOD_SWR]);
    assert_eq!(m.get(B + IDSTS), 0);
    assert_eq!(m.writes_to(B + IDINTEN), [0]);
}

#[test]
fn switch_function_reads_64_byte_status() {
    let m = stock_card();
    let mut host = stock_host(&m);
    let (mem, ram) = test_dma::window(&m);
    host.attach_dma(Box::new(mem)).unwrap();
    m.clear_writes();
    assert_eq!(host.switch_function(SWITCH_CHECK_HS).unwrap(), SwitchStatus::parse(&m.dev.borrow().switch_check));
    assert_eq!(m.writes_to(B + BLKSIZ), [64]);
    assert_eq!(m.writes_to(B + BYTCNT), [64]);
    assert_eq!(m.writes_to(B + CMD), [cmd_flags(6, Resp::R1, Some(true), false)]);
    assert_eq!(m.writes_to(B + CMDARG), [SWITCH_CHECK_HS]);
    assert_eq!(ram.lock().unwrap().copies, 0);

    m.dev.borrow_mut().cmd6_error = true;
    m.clear_writes();
    assert_eq!(host.switch_function(SWITCH_SET_HS), Err(SocError::Crc));
    let cmds: Vec<_> = m.writes_to(B + CMD).iter().map(|c| c & 63).collect();
    assert_eq!(cmds, [6, 12]);
    let diag = host.last_error.unwrap();
    assert_eq!((diag.cmd, diag.len, diag.off, diag.dma), (6, 64, 0, false));
    assert_ne!(diag.rintsts & INT_DCRC, 0);
}

#[test]
fn switch_status_parse_offsets() {
    let mut b = [0xEE; SWITCH_STATUS_BYTES];
    b[..2].copy_from_slice(&0x1345u16.to_be_bytes());
    b[12..14].copy_from_slice(&0x4202u16.to_be_bytes());
    b[16] = 0x91;
    b[17] = 1;
    b[28..30].copy_from_slice(&0x2802u16.to_be_bytes());
    let s = SwitchStatus::parse(&b);
    assert_eq!(s, SwitchStatus { max_current_ma: 0x1345, group1_support: 0x4202,
        group1_selected: 1, version: 1, group1_busy: 0x2802 });
    assert!(s.supports_high_speed() && s.selected_high_speed() && s.busy_high_speed());
    b[17] = 0;
    assert!(!SwitchStatus::parse(&b).busy_high_speed());
}

#[test]
fn bus_fault_at_50mhz_demotes_to_25mhz() {
    let m = stock_card();
    let mut host = stock_host(&m);
    host.set_clock(SD_HS_HZ).unwrap();
    m.dev.borrow_mut().fail_next_read_crc = true;
    let mut buf = [0; SECTOR];
    host.read_sectors(dho900_card::PARM_LBA, &mut buf).unwrap();
    assert_eq!(&buf[..4], b"PARM");
    let stats = host.stats();
    assert_eq!((stats.faults, stats.hs_demoted, stats.pio_chunks), (1, 1, 1));
    let diag = stats.last_fault.unwrap();
    assert_eq!((diag.card_hz, diag.dma, diag.cmd), (SD_HS_HZ, false, 17));
    assert_eq!(host.card_hz(), SD_DS_HZ);
    assert!(!host.fast_path_active());
}

#[test]
fn write_fault_demotes_hs_but_keeps_dma() {
    let m = stock_card();
    let mut host = stock_host(&m);
    let (mem, _) = test_dma::window(&m);
    host.attach_dma(Box::new(mem)).unwrap();
    host.set_clock(SD_HS_HZ).unwrap();
    m.dev.borrow_mut().fail_write_at = Some(42);
    host.write_sectors(42, &[0xA6; SECTOR]).unwrap();
    let diag = host.stats().last_fault.unwrap();
    assert_eq!((diag.cmd, diag.lba, diag.dma, diag.card_hz), (24, 42, true, SD_HS_HZ));
    assert_eq!((host.stats().dma_retired, host.stats().hs_demoted), (0, 1));
    assert!(host.dma_attached());
    assert_eq!(host.card_hz(), SD_DS_HZ);
    assert_eq!(m.dev.borrow().sector(42), [0xA6; SECTOR]);
    assert_eq!(host.demote_to_baseline(), Ok(true));
    assert_eq!(host.stats().dma_retired, 1);
    assert_eq!(host.demote_to_baseline(), Ok(false));
}

#[test]
fn failed_baseline_clock_update_stops_the_transfer() {
    let m = stock_card();
    let mut host = stock_host(&m);
    host.set_clock(SD_HS_HZ).unwrap();
    let (mem, ram) = test_dma::window(&m);
    host.attach_dma(Box::new(mem)).unwrap();
    m.dev.borrow_mut().clock_update_error = true;
    assert_eq!(host.demote_to_baseline(), Err(SocError::Io));
    assert!(ram.lock().unwrap().retired);
    assert_eq!(host.stats().hs_demoted, 0);

    m.dev.borrow_mut().clock_update_error = false;
    host.init_card(SD_HS_HZ).unwrap();
    m.dev.borrow_mut().clock_update_error = true;
    m.dev.borrow_mut().fail_next_read_crc = true;
    m.clear_writes();
    assert_eq!(host.read_sectors(42, &mut [0; SECTOR]), Err(SocError::Io));
    let data_commands = m.writes_to(B + CMD).into_iter().filter(|v| v & CMD_DATA_EXPECTED != 0).count();
    assert_eq!(data_commands, 1, "failed clock demotion must suppress the retry");
    assert_eq!(host.stats().hs_demoted, 0);
}
