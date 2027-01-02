use super::*;
use crate::mac::H2cPacket;
use crate::phy::Path;
use core::cell::Cell;
use makepad_os_core::abi::crc32_ieee;
use makepad_os_core::usb::{DeviceDesc, UsbSpeed};
use std::collections::{BTreeMap, VecDeque};

const STATION: [u8; 6] = [0x02, 0, 0, 0, 0, 0x11];
const FALLBACK: [u8; 6] = [0x02, 0, 0, 0, 0, 0x22];
const AP: [u8; 6] = [0x02, 0, 0, 0, 0, 0x33];
const RFE: u8 = 3;
const CUT: u8 = 3;
const GRANTS_AT_POWER_ON: u32 = 0x5a00_88f1;

/// Time passes by waiting, and a little with every look at the clock.
#[derive(Default)]
struct TestClock(Cell<u64>);

impl Clock for TestClock {
    fn now_ns(&self) -> u64 {
        self.0.set(self.0.get() + 100);
        self.0.get()
    }
    fn wait(&self, ns: u64) {
        self.0.set(self.0.get() + ns);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Op {
    Read(u16, usize),
    Write(u16, Vec<u8>),
    Bulk(u8, Vec<u8>),
}

/// A register file with the documented side effects of the blocks the driver waits for.
struct Chip {
    config: Vec<u8>,
    speed: UsbSpeed,
    regs: Vec<u8>,
    efuse: Vec<u8>,
    log: Vec<Op>,
    incoming: VecDeque<Result<Vec<u8>, UsbError>>,
    /// The last reserved page, and what the on-chip DMA copied where.
    page: Vec<u8>,
    memory: Vec<(u32, Vec<u8>)>,
    corrupt: bool,
    reject_key: bool,
    radio_dead: bool,
    /// The arbiter's words behind their window, lost by the reset of a firmware download.
    arbiter: BTreeMap<u16, u32>,
    arbiter_dead: bool,
    grants_stuck: bool,
    stalls_cleared: u32,
}

fn endpoint(address: u8, mps: u16) -> [u8; 7] {
    let mps = mps.to_le_bytes();
    [7, 5, address, 2, mps[0], mps[1], 0]
}

fn config(outputs: usize, speed: UsbSpeed) -> Vec<u8> {
    let superspeed = speed == UsbSpeed::Super;
    let mps = if superspeed { 1024 } else { 512 };
    // A Bluetooth function first, as combination parts have.
    let mut body = vec![9, 4, 0, 0, 1, 0xe0, 1, 1, 0];
    body.extend(endpoint(0x81, 64));
    body.extend([9, 4, 1, 0, outputs as u8 + 1, 0xff, 0xff, 0xff, 0]);
    for address in [0x84, 5, 6, 8, 9].into_iter().take(outputs + 1) {
        body.extend(endpoint(address, mps));
        if superspeed {
            body.extend([6, 0x30, 3, 0, 0, 0]);
        }
    }
    let total = (body.len() + 9) as u16;
    let mut out = vec![9, 2, total as u8, (total >> 8) as u8, 2, 1, 0, 0x80, 250];
    out.extend(body);
    out
}

/// Packs a logical map the way the array stores it.
fn pack(map: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for (block, bytes) in map.chunks_exact(8).enumerate() {
        let used = |w: &usize| bytes[w * 2..w * 2 + 2] != [0xff; 2];
        let enables = (0..4).filter(|w| !used(w)).fold(0, |e, w| e | 1 << w);
        if enables == 15 {
            continue;
        }
        if block < 16 {
            out.push((block as u8) << 4 | enables);
        } else {
            out.extend([(block as u8 & 7) << 5 | 0x0f, (block >> 3 << 4) as u8 | enables]);
        }
        for w in (0..4).filter(used) {
            out.extend(&bytes[w * 2..w * 2 + 2]);
        }
    }
    out
}

fn board() -> Vec<u8> {
    let mut map = vec![0xff; 768];
    map[0x010..0x010 + 84].fill(0x20);
    for record in [0x010, 0x010 + 42] {
        // OFDM 2 above the base, HT20 1 below it.
        map[record + 11] = 0xf2;
        map[record + 32] = 0xf2;
    }
    map[0x0b9] = 0x21;
    map[0x0ca] = RFE;
    map[0x107..0x10d].copy_from_slice(&STATION);
    map
}

impl Chip {
    fn new(outputs: usize, speed: UsbSpeed) -> Self {
        let mut chip = Self {
            config: config(outputs, speed),
            speed,
            regs: vec![0; 0x1_0000],
            efuse: pack(&board()),
            log: Vec::new(),
            incoming: VecDeque::new(),
            page: Vec::new(),
            memory: Vec::new(),
            corrupt: false,
            reject_key: false,
            radio_dead: false,
            arbiter: BTreeMap::from([(0x38, GRANTS_AT_POWER_ON), (0xa0, 0xabcd_0000), (0xa4, 0x1234_0000)]),
            arbiter_dead: false,
            grants_stuck: false,
            stalls_cleared: 0,
        };
        chip.put32(0x1700, 1 << 29);
        chip.put32(0x00f0, 1 << 27 | u32::from(CUT) << 12);
        chip.put32(0x00fc, 0x0a);
        chip.regs[0x0100] = 0xea;
        chip
    }

    fn get32(&self, at: u16) -> u32 {
        u32::from_le_bytes(self.regs[at as usize..][..4].try_into().unwrap())
    }
    fn put32(&mut self, at: u16, v: u32) {
        self.regs[at as usize..][..4].copy_from_slice(&v.to_le_bytes());
    }

    fn written(&mut self, at: u16, len: usize) {
        let touches = |reg: u16| (at..at + len as u16).contains(&reg);
        match at {
            // A request bit clears when its transition is done.
            0x0005 => self.regs[5] &= !3,
            0x0030 => {
                let v = self.get32(0x0030);
                let byte = self.efuse.get((v >> 8) as usize & 0x3ff).copied().unwrap_or(0xff);
                self.put32(0x0030, v & !0xff | 1 << 31 | u32::from(byte));
            }
            // Writing 1 clears the page flag.
            0x0204 => self.regs[0x0205] &= 0x7f,
            0x0208 => self.regs[0x0208] &= !1,
            0x0230 | 0x0234 | 0x0238 | 0x023c | 0x0240 => {
                self.regs.copy_within(at as usize..at as usize + 2, at as usize + 2)
            }
            // The platform reset of a firmware download.
            0x1082 if self.regs[0x1082] & 1 == 0 => {
                self.arbiter.insert(0x38, 0);
            }
            0x1700 => {
                let command = self.get32(0x1700);
                let word = command as u16;
                match command >> 16 {
                    0x800f => self.put32(0x1708, self.arbiter[&word]),
                    0xc00f if self.grants_stuck && word == 0x38 => {}
                    0xc00f => {
                        self.arbiter.insert(word, self.get32(0x1704));
                    }
                    _ => panic!("arbiter command {command:x}"),
                }
                self.put32(0x1700, if self.arbiter_dead { 0 } else { 1 << 29 });
            }
            0x0c90 | 0x0e90 if !self.radio_dead => {
                let v = self.get32(at);
                let window = if at == 0x0c90 { 0x2800 } else { 0x2c00 };
                self.put32(window + 4 * (v >> 20) as u16, v & 0xf_ffff);
            }
            0x1208 if self.get32(0x1208) >> 31 == 1 => {
                let v = self.get32(0x1208);
                assert_eq!(self.get32(0x1200), 0x1878_0000 + TX_DESC_LEN as u32);
                let data = self.page[TX_DESC_LEN..][..v as usize & 0x3_ffff].to_vec();
                self.memory.push((self.get32(0x1204), data));
                self.put32(0x1208, v & !(1 << 31) | u32::from(self.corrupt) << 27);
            }
            _ => {}
        }
        if touches(0x001d) && self.regs[0x001d] & 1 == 1 && self.regs[0x0081] & 0x40 != 0 {
            if self.reject_key {
                self.put32(0x10fc, 0xfaaa_aa07);
            } else {
                self.regs[0x0080..0x0082].copy_from_slice(&0xc078u16.to_le_bytes());
            }
        }
        self.regs[6] |= 1 << 1;
    }

    fn writes(&self, reg: u16) -> Vec<u32> {
        let wide = |b: &Vec<u8>| b.iter().rev().fold(0, |v, &b| v << 8 | u32::from(b));
        self.log.iter().filter_map(|op| matches!(op, Op::Write(r, _) if *r == reg).then(|| match op {
            Op::Write(_, b) => wide(b),
            _ => 0,
        })).collect()
    }
    fn bulk(&self) -> impl Iterator<Item = (u8, &[u8])> {
        self.log.iter().filter_map(|op| if let Op::Bulk(ep, b) = op { Some((*ep, &b[..])) } else { None })
    }
    fn position(&self, wanted: Op) -> usize {
        self.log.iter().position(|op| *op == wanted).unwrap_or_else(|| panic!("no {wanted:x?}"))
    }
}

impl UsbDeviceCap for Chip {
    fn device_desc(&self) -> DeviceDesc {
        DeviceDesc { usb_bcd: 0x0210, class: 0, max_packet0: 64, vendor: 0x2357, product: 0x012d, configs: 1 }
    }
    fn speed(&self) -> UsbSpeed {
        self.speed
    }
    fn config_desc(&self) -> &[u8] {
        &self.config
    }
    fn control_transfer(&mut self, setup: SetupPacket, data: &mut [u8], _: u32) -> Result<usize, UsbError> {
        let (at, len) = (setup.value, data.len());
        assert_eq!(usize::from(setup.length), len);
        if setup.request_type == 0x80 {
            data.fill(0);
            data[12..14].copy_from_slice(&0x0210u16.to_le_bytes());
            return Ok(len);
        }
        assert_eq!((setup.request, setup.index), (0x05, 0));
        if setup.request_type == 0xc0 {
            data.copy_from_slice(&self.regs[at as usize..][..len]);
            self.log.push(Op::Read(at, len));
        } else {
            self.regs[at as usize..][..len].copy_from_slice(data);
            self.log.push(Op::Write(at, data.to_vec()));
            self.written(at, len);
        }
        Ok(len)
    }
    fn bulk_in(&mut self, ep: u8, data: &mut [u8], _: u32) -> Result<usize, UsbError> {
        assert_eq!(ep, 0x84);
        let bytes = self.incoming.pop_front().unwrap_or(Err(UsbError::Timeout))?;
        data[..bytes.len()].copy_from_slice(&bytes);
        Ok(bytes.len())
    }
    fn bulk_out(&mut self, ep: u8, data: &[u8], _: u32) -> Result<usize, UsbError> {
        self.log.push(Op::Bulk(ep, data.to_vec()));
        if data.len() > TX_DESC_LEN {
            match data[5] & 31 {
                16 => {
                    self.page = data.to_vec();
                    self.regs[0x0205] |= 0x80;
                }
                19 if data[TX_DESC_LEN + 2] == 0x0e => self.put32(0x2800 + 4 * 8, 0xabcde),
                _ => {}
            }
        }
        Ok(data.len())
    }
    fn interrupt_in(&mut self, _: u8, _: &mut [u8], _: u32) -> Result<usize, UsbError> {
        Err(UsbError::PermissionDenied)
    }
    fn reset_endpoint(&mut self, _: u8) -> Result<(), UsbError> {
        self.stalls_cleared += 1;
        Ok(())
    }
    fn is_connected(&self) -> bool {
        true
    }
}

fn firmware(dmem: usize, imem: usize) -> Vec<u8> {
    let mut file = vec![0; 64];
    let mut put = |at: usize, v: u32| file[at..at + 4].copy_from_slice(&v.to_le_bytes());
    put(0x20, 0x8020_0000);
    put(0x24, dmem as u32);
    put(0x30, imem as u32);
    put(0x3c, 0x8000_1000);
    file.extend((0..dmem + 8).map(|i| i as u8));
    file.extend((0..imem + 8).map(|i| (i * 7) as u8));
    file
}

/// One 12-byte profile record.
fn record(op: u8, width: u8, address: u16, mask: u32, value: u32) -> Vec<u8> {
    let mut out = vec![op, width];
    out.extend(address.to_le_bytes());
    out.extend(mask.to_le_bytes());
    out.extend(value.to_le_bytes());
    out
}

fn section(kind: u8, path: u8, records: &[Vec<u8>]) -> Vec<u8> {
    let mut out = vec![kind, path];
    out.extend((1u16 << CUT).to_le_bytes());
    out.extend((1u32 << RFE).to_le_bytes());
    out.extend([3, 7, 1, 177]);
    out.extend((records.len() as u32).to_le_bytes());
    out.extend(records.concat());
    out
}

fn container(sections: &[Vec<u8>]) -> Vec<u8> {
    let body = sections.concat();
    let mut out = b"MPRTPHY1".to_vec();
    out.extend(0x8822u16.to_le_bytes());
    out.extend(32u16.to_le_bytes());
    out.extend((sections.len() as u32).to_le_bytes());
    out.extend((32 + body.len() as u32).to_le_bytes());
    out.resize(32, 0);
    out.extend(body);
    let crc = crc32_ieee(&out);
    out[20..24].copy_from_slice(&crc.to_le_bytes());
    out
}

/// Made-up values in the documented container.
fn profile() -> Vec<u8> {
    container(&[
        section(4, 0, &[record(2, 0, 0x42, 0xf_ffff, 0x12345)]),
        section(2, 0xff, &[record(1, 4, 0x0900, u32::MAX, 0xcafe), record(3, 0, 0, 0, 50)]),
        section(5, 0, &[record(2, 0, 0xbe, 7 << 15, 5 << 15)]),
        section(1, 0xff, &[record(1, 2, 0x06a2, 0xffff, 0x1234), record(1, 1, 0x0606, 0xff, 0x77)]),
    ])
}

type Adapter = Rtl8822bu<Chip, TestClock>;

fn probed(chip: Chip) -> Adapter {
    usb_wifi_rtl8822bu_probe(chip, TestClock::default()).ok().unwrap()
}

fn running(profile: Option<&[u8]>) -> Adapter {
    let mut wifi = probed(Chip::new(3, UsbSpeed::High));
    wifi.bring_up(&firmware(100, 60), profile, FALLBACK).unwrap();
    wifi
}

fn tuned(channel: u8) -> Adapter {
    let mut wifi = running(Some(&profile()));
    wifi.tune(Channel::twenty(channel).unwrap()).unwrap();
    wifi.bus.dev.log.clear();
    wifi
}

fn mpdu(kind: u8, len: usize) -> Vec<u8> {
    let mut out = vec![0; len];
    out[0] = kind;
    out[4..10].copy_from_slice(&AP);
    out[10..16].copy_from_slice(&STATION);
    out[22..24].copy_from_slice(&(0x123u16 << 4).to_le_bytes());
    out
}

/// A received packet: descriptor, PHY status page, payload with FCS.
fn packet(word0: u32, word2: u32, info: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut out = (word0 | payload.len() as u32 | (info.len() as u32 / 8) << 16).to_le_bytes().to_vec();
    out.extend([0; 4]);
    out.extend(word2.to_le_bytes());
    out.resize(RX_DESC_LEN, 0);
    out.extend(info);
    out.extend(payload);
    out.resize(out.len().next_multiple_of(8), 0);
    out
}

#[test]
fn discovery_reads_the_live_descriptors() {
    for (outputs, speed, map, public, mode) in [
        (2, UsbSpeed::High, 0xfea0, 1867, 0x1e),
        (3, UsbSpeed::High, 0xf5a0, 1803, 0x1e),
        (4, UsbSpeed::Super, 0xc5a0, 1739, 0x0e),
    ] {
        let mut wifi = probed(Chip::new(outputs, speed));
        let f = wifi.function().clone();
        assert_eq!((f.interface, f.input.address, f.outputs.len()), (1, 0x84, outputs));
        assert_eq!((f.queue_map(), f.pages().public), (map, public));
        assert_eq!(f.endpoint(Queue::High).address, 5);
        assert_eq!(f.endpoint(Queue::Voice).address, 6);
        wifi.bring_up(&firmware(16, 16), None, FALLBACK).unwrap();
        assert_eq!(wifi.bus.dev.regs[0x0290], mode);
        assert_eq!(wifi.bus.dev.writes(0x0240), [public.into()]);
    }
    for outputs in [1, 5] {
        let mut chip = Chip::new(4, UsbSpeed::High);
        chip.config = config(outputs.min(4), UsbSpeed::High);
        if outputs == 5 {
            chip.config.extend(endpoint(0x0a, 512));
            let total = chip.config.len() as u16;
            chip.config[2..4].copy_from_slice(&total.to_le_bytes());
        }
        assert!(matches!(usb_wifi_rtl8822bu_probe(&mut chip, TestClock::default()), Err(Error::Unsupported(_))));
    }
    assert!(supports(0x0bda, 0xb812) && !supports(0x0bda, 0x8812));
}

#[test]
fn an_unknown_revision_is_reported_without_a_write() {
    for word in [0, u32::MAX, 0xeaea_eaea, 3 << 12] {
        let mut chip = Chip::new(3, UsbSpeed::High);
        chip.put32(0x00f0, word);
        let Err(Error::Unsupported(revision)) = usb_wifi_rtl8822bu_probe(&mut chip, TestClock::default()) else {
            panic!("{word:x} was accepted")
        };
        assert_eq!((revision.vendor, revision.product, revision.bcd_device), (0x2357, 0x012d, 0x0210));
        assert_eq!(revision.chip.word, word);
        assert!(chip.log.iter().all(|op| matches!(op, Op::Read(..) | Op::Write(0x04e0, _))));
    }
}

#[test]
fn only_the_always_on_ranges_get_the_companion_write() {
    let mut bus = Bus { dev: Chip::new(3, UsbSpeed::High), clock: TestClock::default() };
    for (reg, companion) in
        [(0x0000, true), (0x00fc, true), (0x0100, false), (0x0ffc, false), (0x1000, true), (0x10fc, true), (0x1100, false), (0xfe58, false)]
    {
        bus.dev.log.clear();
        bus.write32(reg, 0x4433_2211).unwrap();
        bus.read16(reg).unwrap();
        let low = bus.dev.regs[usize::from(reg)];
        let mut wanted = vec![Op::Write(reg, vec![0x11, 0x22, 0x33, 0x44]), Op::Read(reg, 2)];
        if companion {
            wanted.insert(1, Op::Write(0x04e0, vec![0x11]));
            wanted.push(Op::Write(0x04e0, vec![low]));
        }
        assert_eq!(bus.dev.log, wanted, "{reg:x}");
    }
    assert_eq!(bus.read32(0x0102), Err(Error::Usb(UsbError::InvalidArg)));
}

#[test]
fn a_running_chip_is_switched_off_before_power_on() {
    let off = Op::Write(0x0007, vec![0x20]);
    let on = Op::Write(0xff1a, vec![0]);
    for (cr, cut) in [(0xea, 3), (0xff, 2)] {
        let mut chip = Chip::new(3, UsbSpeed::High);
        chip.regs[0x0100] = cr;
        let mut bus = Bus { dev: chip, clock: TestClock::default() };
        bus.power_on(cut).unwrap();
        let warm = cr != 0xea;
        assert_eq!(bus.dev.log.contains(&off), warm);
        if warm {
            assert!(bus.dev.position(off.clone()) < bus.dev.position(on.clone()));
        }
        let cut_c = [0x10a8, 0x10a9, 0x10aa].map(|reg| bus.dev.writes(reg));
        assert_eq!(cut_c, if cut == 2 { [vec![0], vec![0xef], vec![0x0c]] } else { [vec![], vec![], vec![]] });
    }
}

#[test]
fn efuse_records_decode_within_their_bounds() {
    let read = |bytes: &[u8]| {
        let mut last = 0;
        let map = efuse::decode(|at| {
            last = at;
            Ok::<_, ()>(bytes.get(usize::from(at)).copied().unwrap_or(0xff))
        });
        (map.unwrap(), last)
    };
    let (map, _) = read(&pack(&board()));
    let map = map.unwrap();
    assert_eq!((map.mac(), map.rfe_type(), map.crystal_cap(), map.channel_plan()), (Some(STATION), Some(RFE), 0x21, 0x7f));
    assert_eq!(map.power_record(1)[11], 0xf2);

    let (map, last) = read(&[]);
    let map = map.unwrap();
    assert_eq!((map.mac(), map.rfe_type(), map.crystal_cap(), last), (None, None, 0, 0));
    for bad in [[0; 6], [0xff; 6], [0x03, 0, 0, 0, 0, 1]] {
        let mut board = board();
        board[0x107..0x10d].copy_from_slice(&bad);
        assert_eq!(read(&pack(&board)).0.unwrap().mac(), None);
    }
    // Block 96 is past the map. A full array without a marker is valid, a cut record is not.
    assert!(read(&[0x0f, 12 << 4 | 0x0e, 1, 2]).0.is_none());
    let full = [0x1e, 0xaa, 0xbb, 0xcc].repeat(2)[..].to_vec();
    assert!(read(&full).0.is_some());
    let (cut, last) = read(&[0x00; 928]);
    assert_eq!((cut.is_none(), last), (true, 927));
}

#[test]
fn firmware_layout_is_checked_before_the_chip_sees_it() {
    let good = firmware(100, 60);
    let image = Firmware::parse(&good).unwrap();
    assert_eq!(image.sections.iter().map(|s| (s.address, s.bytes.len())).collect::<Vec<_>>(), [(0x20_0000, 108), (0x1000, 68)]);
    let mut extended = good.clone();
    extended[0x18] |= 1 << 4;
    let mut huge = good.clone();
    huge[0x24..0x28].fill(0xff);
    for bad in [&good[..63], &good[..good.len() - 1], &[&good[..], &[0]].concat(), &extended, &huge, &firmware(0, 60)] {
        let mut wifi = probed(Chip::new(3, UsbSpeed::High));
        wifi.bus.dev.log.clear();
        assert_eq!(wifi.bring_up(bad, None, FALLBACK), Err(Error::Firmware(FirmwareError::Malformed)));
        assert!(wifi.bus.dev.log.is_empty());
    }
    extended[0x34] = 4;
    extended.extend([0; 12]);
    assert_eq!(Firmware::parse(&extended).unwrap().sections.len(), 3);
}

#[test]
fn firmware_arrives_in_chunks_that_never_end_on_a_packet() {
    // 4096 + 400 + 8 checksum bytes; 464 with the descriptor is one whole packet.
    let file = firmware(4096 + 400, 456);
    let mut wifi = probed(Chip::new(3, UsbSpeed::High));
    wifi.bring_up(&file, None, FALLBACK).unwrap();
    let dev = &wifi.bus.dev;
    let pages: Vec<_> = dev.bulk().filter(|(_, b)| b[5] & 31 == 16).collect();
    assert_eq!(pages.iter().map(|(_, b)| b.len()).collect::<Vec<_>>(), [48 + 4096, 48 + 408, 48 + 464 + 1]);
    assert!(pages.iter().all(|(ep, b)| *ep == 5 && usize::from(u16::from_le_bytes([b[0], b[1]])) == b.len() - 48));
    assert_eq!(dev.memory.iter().map(|(at, d)| (*at, d.len())).collect::<Vec<_>>(), [(0x20_0000, 4096), (0x20_1000, 408), (0x1000, 464)]);
    assert_eq!(dev.memory.iter().flat_map(|(_, d)| d.clone()).collect::<Vec<_>>(), file[64..]);
    let continued: Vec<_> = dev.writes(0x1208).into_iter().filter(|v| v >> 31 == 1).map(|v| v >> 24 & 1).collect();
    assert_eq!(continued, [0, 1, 0]);
}

#[test]
fn a_failed_download_powers_the_chip_off() {
    for (corrupt, reject_key, error) in [(true, false, FirmwareError::Checksum), (false, true, FirmwareError::KeyRejected)] {
        let mut chip = Chip::new(3, UsbSpeed::High);
        (chip.corrupt, chip.reject_key) = (corrupt, reject_key);
        let mut wifi = probed(chip);
        assert_eq!(wifi.bring_up(&firmware(16, 16), None, FALLBACK), Err(Error::Firmware(error)));
        assert!(wifi.bus.dev.log.contains(&Op::Write(0x0007, vec![0x20])));
    }
}

#[test]
fn bring_up_reports_the_board_to_the_firmware() {
    let wifi = running(None);
    let packets: Vec<_> = wifi.bus.dev.bulk().filter(|(_, b)| b[5] & 31 == 19).collect();
    assert_eq!(packets.len(), 2);
    let (endpoint, general) = packets[0];
    assert_eq!((endpoint, general.len()), (5, 80));
    assert_eq!(general[48..60], [1, 0xff, 0x0d, 0, 12, 0, 0, 0, 0, 0, 48, 0]);
    assert_eq!(packets[1].1[48..60], [1, 0xff, 0x11, 0, 16, 0, 1, 0, RFE, 2, CUT, 0x33]);
    assert_eq!(H2cPacket::IqCalibration.encode(7)[..8], [1, 0xff, 0x0e, 0, 9, 0, 7, 0]);
    assert_eq!(wifi.mac_address(), STATION);
    assert_eq!(wifi.bus.dev.regs[0x0610..0x0616], STATION);

    let mut chip = Chip::new(3, UsbSpeed::High);
    chip.efuse.clear();
    let mut wifi = probed(chip);
    wifi.bring_up(&firmware(16, 16), Some(&profile()), FALLBACK).unwrap();
    assert_eq!((wifi.mac_address(), wifi.radio()), (FALLBACK, Err(PhyError::UnknownFrontEnd)));
}

#[test]
fn the_board_is_known_without_firmware() {
    let mut wifi = probed(Chip::new(3, UsbSpeed::High));
    assert_eq!((wifi.efuse().rfe_type(), wifi.read_board()), (None, Ok(())));
    assert_eq!((wifi.efuse().rfe_type(), wifi.efuse().mac()), (Some(RFE), Some(STATION)));
    assert_eq!(wifi.bus.dev.bulk().count(), 0);
    wifi.bring_up(&firmware(16, 16), None, FALLBACK).unwrap();
}

#[test]
fn no_fitting_profile_means_no_transmitter() {
    let other_board = {
        let mut s = section(4, 0, &[record(2, 0, 0, 0xf_ffff, 0)]);
        s[4..8].copy_from_slice(&1u32.to_le_bytes());
        container(&[s])
    };
    let mut damaged = profile();
    damaged[60] ^= 1;
    for (file, error) in
        [(None, PhyError::Missing), (Some(&other_board), PhyError::NoMatch), (Some(&damaged), PhyError::Checksum)]
    {
        let mut wifi = running(file.map(|f| &f[..]));
        assert_eq!(wifi.radio(), Err(error));
        assert_eq!(wifi.tune(Channel::twenty(1).unwrap()), Err(Error::Phy(error)));
        let sent = wifi.bus.dev.bulk().count();
        assert_eq!(wifi.transmit(&mpdu(0x40, 40)), Err(Error::Phy(error)));
        assert_eq!(wifi.bus.dev.bulk().count(), sent);
        assert!(wifi.bus.dev.writes(0x0100).iter().all(|cr| cr & 0x40 == 0));
    }
}

#[test]
fn a_profile_cannot_reach_other_registers() {
    let check = |records: &[Vec<u8>]| PhyProfile::parse(&container(&[section(4, 0, records)]), CUT, RFE).err();
    assert_eq!(check(&[record(1, 1, 0x0454, 0x80, 0x80)]), None);
    for (address, width) in [(0x0100, 1), (0x0030, 4), (0x0080, 2), (0x03ff, 1), (0x1000, 4), (0x1208, 4), (0x2800, 4), (0xfe58, 1)] {
        assert_eq!(check(&[record(1, width, address, 1, 1)]), Some(PhyError::ForbiddenAddress), "{address:x}");
    }
    assert_eq!(check(&[record(2, 0, 0x100, 1, 1)]), Some(PhyError::ForbiddenAddress));
    for bad in [record(1, 4, 0x0902, 1, 1), record(1, 1, 0x0900, 0x1ff, 0), record(1, 1, 0x0900, 1, 2), record(3, 0, 0, 0, 100_001), record(4, 0, 0, 0, 0)] {
        assert_eq!(check(&[bad]), Some(PhyError::Malformed));
    }
    let mut long = profile();
    long.push(0);
    assert_eq!(PhyProfile::parse(&long, CUT, RFE), Err(PhyError::Malformed));
}

#[test]
fn tuning_programs_the_radio_with_both_directions_off() {
    let mut wifi = running(Some(&profile()));
    assert_eq!(wifi.bus.dev.regs[0x0100], 0x3f);
    assert_eq!(wifi.bus.dev.get32(0x0900), 0xcafe);
    wifi.bus.dev.log.clear();
    wifi.tune(Channel::twenty(6).unwrap()).unwrap();
    let dev = &wifi.bus.dev;
    assert_eq!(dev.writes(0x0100), [0x3f, 0xff]);
    // All sixteen bits, both times.
    let pauses: Vec<_> = dev.log.iter().filter(|op| matches!(op, Op::Write(0x0522 | 0x0523, _))).cloned().collect();
    assert_eq!(pauses, [Op::Write(0x0522, vec![0xff, 0]), Op::Write(0x0522, vec![0, 0])]);
    // The gain restarts, then the receive paths.
    assert_eq!((dev.writes(0x0c50).len(), &dev.writes(0x0808)[dev.writes(0x0808).len() - 2..]), (2, &[0, 0x33][..]));
    assert!(dev.position(Op::Write(0x0100, vec![0x3f])) < dev.log.iter().position(|op| matches!(op, Op::Write(0x0c90, _))).unwrap());
    for window in [0x2800, 0x2c00] {
        assert_eq!(dev.get32(window + 4 * 0x18) & 0xffff, 3 << 10 | 6);
    }
    // CCK at its base, OFDM 2 above and HT20 1 below the other base.
    assert_eq!((dev.regs[0x1d00], dev.regs[0x1d04], dev.regs[0x1d8c]), (0x20, 0x22, 0x1f));

    wifi.tune(Channel::twenty(149).unwrap()).unwrap();
    assert_eq!(wifi.bus.dev.get32(0x2800 + 4 * 0x18) & 0x7_ffff, 1 << 16 | 1 << 8 | 3 << 10 | 2 << 17 | 149);
    assert_eq!(wifi.bus.dev.get32(0x2800 + 4 * 0xbe), 5 << 15);
    wifi.calibrate().unwrap();

    wifi.bus.dev.radio_dead = true;
    assert_eq!(wifi.tune(Channel::twenty(1).unwrap()), Err(Error::Radio("RF channel readback")));
    assert_eq!((wifi.bus.dev.regs[0x0100] & 0xc0, wifi.channel()), (0, None));
    assert_eq!(wifi.transmit(&mpdu(0x40, 40)), Err(Error::NotTuned));
}

#[test]
fn the_profiles_table_has_the_last_word_over_the_mac() {
    let with = running(Some(&profile()));
    let dev = &with.bus.dev;
    assert_eq!((dev.writes(0x06a2), dev.writes(0x0606)), (vec![0x0fff, 0x1234], vec![0x30, 0x77]));
    // The radio is out of reset by then, and its own tables come next.
    let table = dev.position(Op::Write(0x06a2, vec![0x34, 0x12]));
    assert!(dev.position(Op::Write(0x001f, vec![7])) < table && table < dev.position(Op::Write(0x0900, vec![0xfe, 0xca, 0, 0])));
    // Without a profile the MAC starts all the same, and the front end stays parked.
    let without = running(None);
    assert_eq!(without.bus.dev.writes(0x06a2), [0x0fff]);
    assert_eq!(without.bus.dev.arbiter[&0x38], GRANTS_AT_POWER_ON, "no grant without a radio");
    for reg in [0x0c08, 0x0c90, 0x0974, 0x1990, 0x0cb0] {
        assert!(without.bus.dev.writes(reg).is_empty(), "{reg:x}");
    }
    for wifi in [with, without] {
        let dev = &wifi.bus.dev;
        let words = [
            (0x04c8, 0x2020_08ff), (0x0514, 0x1010_0e0a), (0x0544, 0x001b_0005), (0x0540, 0x6404), (0x07d8, 0xb081_0041),
            (0x07d4, 0x98), (0x0608, 0xf410_400e),
        ];
        for (reg, value) in words {
            assert_eq!(dev.get32(reg), value, "{reg:x}");
        }
        let bytes = [
            (0x0455, 0x70), (0x045e, 4), (0x04ce, 1), (0x04cf, 8), (0x1448, 6), (0x144a, 6), (0x144c, 6), (0x144e, 6),
            (0x055e, 0x30), (0x055f, 0x30), (0x0550, 8), (0x0558, 4), (0x0559, 2), (0x0605, 0x30),
        ];
        for (reg, value) in bytes {
            assert_eq!(dev.regs[reg], value, "{reg:x}");
        }
        assert_eq!(dev.position(Op::Write(0x0522, vec![0, 0])), dev.log.iter().position(|op| matches!(op, Op::Write(0x0522, _))).unwrap());
    }
    // Bits that only clear.
    let mut bus = Bus { dev: Chip::new(3, UsbSpeed::High), clock: TestClock::default() };
    bus.dev.regs[0x0400..0x0800].fill(0xff);
    bus.start_mac(STATION).unwrap();
    let regs = &bus.dev.regs;
    assert_eq!((regs[0x04bc], regs[0x05b4], regs[0x0521], regs[0x07d5]), (0xbf, 0x8f, 0xef, 0xfc));
}

#[test]
fn the_radio_paths_and_the_front_end_start_with_a_profile() {
    let mut chip = Chip::new(3, UsbSpeed::High);
    let set = [0x080c, 0x093c, 0x0940, 0x0a04, 0x0a2c, 0x0c08, 0x0e08, 0x0974, 0x0cbc, 0x1990];
    for reg in set {
        chip.put32(reg, u32::MAX);
    }
    chip.regs[0x004f] = 0xff;
    chip.regs[0x004e] = 0xff;
    let mut wifi = probed(chip);
    wifi.bring_up(&firmware(16, 16), Some(&profile()), FALLBACK).unwrap();
    let dev = &wifi.bus.dev;
    let wanted = [
        0xdfff_ff33, 0x001f_ffff, 0xffff_043f, 0x80ff_ffff, 0xffbb_ffff, 0xffff_3231, 0xffff_3231, u32::MAX, 0xfff7_feff, 0xffff_fcf0,
    ];
    for (reg, value) in set.into_iter().zip(wanted) {
        assert_eq!(dev.get32(reg), value, "{reg:x}");
    }
    assert_eq!([0x1904, 0x0800, 0x0850, 0x1c94].map(|reg| dev.get32(reg)), [1 << 16, 1 << 28, 1 << 23, 0xafff_afff]);
    assert_eq!(dev.regs[0x0808], 0x33);
    // The antenna switch: bit 24 alone of 26:23. The pins to WLAN.
    assert_eq!((dev.get32(0x004c) >> 23 & 0xf, dev.get32(0x0064) >> 28 & 3, dev.regs[0x0040] & 4), (2, 3, 4));
    let rf: Vec<_> = dev.writes(0x0c90).into_iter().map(|v| (v >> 20, v & 0xf_ffff)).skip_while(|&(at, _)| at != 0xef).collect();
    let open = [(0xef, 0x80000), (0x33, 1)];
    assert_eq!(rf, [&open[..], &open, &[(0x3e, 0x34), (0x3f, 0x4080c), (0xef, 0), (0xef, 0)]].concat());

    let mut chip = Chip::new(3, UsbSpeed::High);
    chip.radio_dead = true;
    let mut wifi = probed(chip);
    assert_eq!(wifi.bring_up(&firmware(16, 16), Some(&profile()), FALLBACK), Err(Error::Radio("RF mode table")));
    let dev = &wifi.bus.dev;
    assert_eq!(dev.writes(0x0c90).iter().filter(|&&v| v == 0x33 << 20 | 1).count(), 100);
    assert!(dev.log.contains(&Op::Write(0x0007, vec![0x20])), "off after the failure");
}

/// An adapter of a board type, whose profile has `records` for every channel besides the synthesizer's.
fn board_of(rfe: u8, records: &[Vec<u8>]) -> Adapter {
    let mut sections = [
        section(4, 0, &[record(2, 0, 0x42, 0xf_ffff, 0x12345)]),
        section(5, 0, &[record(2, 0, 0xbe, 7 << 15, 5 << 15)]),
        section(5, 0xff, records),
    ];
    for s in &mut sections {
        s[4..8].copy_from_slice(&(1u32 << rfe).to_le_bytes());
    }
    let mut chip = Chip::new(3, UsbSpeed::High);
    let mut map = board();
    map[0x0ca] = rfe;
    chip.efuse = pack(&map);
    let mut wifi = probed(chip);
    wifi.bring_up(&firmware(16, 16), Some(&container(&sections)), FALLBACK).unwrap();
    wifi
}

/// The arbiter's words written, in order.
fn arbiter_writes(dev: &Chip) -> Vec<(u16, u32)> {
    let mut data = 0;
    let mut out = Vec::new();
    for op in &dev.log {
        match op {
            Op::Write(0x1704, b) => data = u32::from_le_bytes(b[..].try_into().unwrap()),
            Op::Write(0x1700, b) if b[3] == 0xc0 => out.push((u16::from_le_bytes([b[0], b[1]]), data)),
            _ => {}
        }
    }
    out
}

#[test]
fn an_arbiter_access_waits_and_keeps_the_other_bits() {
    let mut bus = Bus { dev: Chip::new(3, UsbSpeed::High), clock: TestClock::default() };
    let word = bus.save_grants().unwrap();
    bus.restore_grants(0x0102_0304).unwrap();
    assert_eq!((word, bus.dev.arbiter[&0x38]), (GRANTS_AT_POWER_ON, 0x0102_0304));
    let read = [Op::Read(0x1700, 4), Op::Write(0x1700, vec![0x38, 0, 0x0f, 0x80]), Op::Read(0x1708, 4)];
    let write = [Op::Read(0x1700, 4), Op::Write(0x1704, vec![4, 3, 2, 1]), Op::Write(0x1700, vec![0x38, 0, 0x0f, 0xc0])];
    assert_eq!(bus.dev.log, [&read[..], &write].concat());

    // Never merged into a word that did not arrive.
    let mut bus = Bus { dev: Chip::new(3, UsbSpeed::High), clock: TestClock::default() };
    bus.dev.put32(0x1700, 0);
    assert_eq!(bus.grant_antenna(&Efuse::erased()), Err(Error::Timeout("antenna arbiter")));
    assert!(bus.dev.writes(0x1700).is_empty() && bus.dev.writes(0x1704).is_empty());
}

#[test]
fn the_download_keeps_the_arbiters_word() {
    let wifi = running(None);
    let dev = &wifi.bus.dev;
    assert_eq!(arbiter_writes(dev), [(0x38, GRANTS_AT_POWER_ON)]);
    let saved = dev.position(Op::Write(0x1700, vec![0x38, 0, 0x0f, 0x80]));
    let restored = dev.position(Op::Write(0x1700, vec![0x38, 0, 0x0f, 0xc0]));
    let held = dev.log.iter().position(|op| matches!(op, Op::Write(0x001d, b) if b[0] & 1 == 0)).unwrap();
    let released = dev.log.iter().rposition(|op| matches!(op, Op::Write(0x0003, b) if b[0] & 4 != 0)).unwrap();
    let ready = dev.log.iter().rposition(|op| *op == Op::Read(0x0080, 2)).unwrap();
    assert!(saved < held && held < released && released < restored && restored < ready);

    let mut chip = Chip::new(3, UsbSpeed::High);
    chip.arbiter_dead = true;
    let mut wifi = probed(chip);
    assert_eq!(wifi.bring_up(&firmware(16, 16), None, FALLBACK), Err(Error::Timeout("antenna arbiter")));
    assert!(wifi.bus.dev.log.contains(&Op::Write(0x0007, vec![0x20])), "off after the failure");
}

#[test]
fn wlan_alone_gets_the_antenna() {
    let mut wifi = board_of(RFE, &[]);
    let dev = &wifi.bus.dev;
    let base = GRANTS_AT_POWER_ON & !0x80;
    let low = base & !0xcc00 | 0x4400;
    let granted = low | 0x3300;
    assert_eq!(granted >> 8 & 0xff, 0x77);
    let words = [(0x38, GRANTS_AT_POWER_ON), (0x38, base), (0xa0, 0xabcd_ffff), (0xa4, 0x1234_ffff), (0x38, low), (0x38, granted)];
    assert_eq!(arbiter_writes(dev), words);
    // The path is WLAN's before the grants, and again after them.
    let grants = dev.log.iter().rposition(|op| matches!(op, Op::Write(0x1700, b) if b[3] == 0xc0)).unwrap();
    let owner: Vec<_> = dev.log.iter().enumerate().filter(|(_, op)| **op == Op::Write(0x0073, vec![4])).map(|(at, _)| at).collect();
    assert!(owner[0] < grants && *owner.last().unwrap() > grants);
    let bytes = [
        (0x0778, 1), (0x0790, 5), (0x04c6, 0x10), (0x0763, 0x10), (0x06cc, 0x18), (0x06cf, 0x08), (0x0cb4, 0x77), (0x0cbd, 2),
        (0x00aa, 3), (0x00ab, 0x80), (0xff1a, 0), (0x0041, 2), (0x0040, 0x24), (0x0550, 8),
    ];
    for (reg, value) in bytes {
        assert_eq!(dev.regs[reg], value, "{reg:x}");
    }
    assert!(dev.writes(0x06c0).is_empty(), "an antenna of its own");
    for (channel, position) in [(36, 1), (6, 2)] {
        wifi.tune(Channel::twenty(channel).unwrap()).unwrap();
        assert_eq!(wifi.bus.dev.regs[0x0cbd] & 3, position, "channel {channel}");
    }

    let mut map = board();
    map[0x0c3] = 1;
    map[0x0ca] = 0x12;
    let mut bus = Bus { dev: Chip::new(3, UsbSpeed::High), clock: TestClock::default() };
    let packed = pack(&map);
    let shared = efuse::decode(|at| Ok::<_, ()>(packed.get(usize::from(at)).copied().unwrap_or(0xff))).unwrap().unwrap();
    bus.grant_antenna(&shared).unwrap();
    assert_eq!([0x06c0, 0x06c4, 0x06c8].map(|reg| bus.dev.get32(reg)), [0x5555_5555, 0x5555_5555, 0xf0ff_ffff]);
    assert!(bus.dev.writes(0x0cbd).is_empty() && bus.dev.writes(0x004c).is_empty(), "no switch on this board");
    bus.dev.grants_stuck = true;
    bus.dev.arbiter.insert(0x38, 0);
    assert_eq!(bus.grant_antenna(&shared), Err(Error::Radio("antenna grant")));
}

#[test]
fn every_channel_sets_its_band_and_the_front_end_switch() {
    for rfe in [2, 3, 5] {
        let mut wifi = board_of(rfe, &[]);
        for (channel, f0958, f0860) in [
            (1, 0, 0x96a), (36, 1, 0x494), (48, 1, 0x494), (52, 1, 0x453), (64, 1, 0x453), (100, 2, 0x452), (116, 2, 0x452),
            (120, 2, 0x412), (144, 2, 0x412), (149, 3, 0x412), (14, 0, 0x96a), (13, 0, 0x96a),
        ] {
            for reg in (0x0ca0..0x0cc0).step_by(4) {
                wifi.bus.dev.put32(reg, u32::MAX);
                wifi.bus.dev.put32(reg + 0x200, u32::MAX);
            }
            wifi.bus.dev.put32(0x0838, 0);
            wifi.bus.dev.log.clear();
            wifi.tune(Channel::twenty(channel).unwrap()).unwrap();
            let (dev, five) = (&wifi.bus.dev, channel > 14);
            let what = format!("type {rfe}, channel {channel}");
            let fields = (dev.get32(0x0814) >> 10 & 0x3f, dev.get32(0x0958) & 0x1f, dev.get32(0x0860) >> 17 & 0xfff);
            assert_eq!(fields, (if five { 34 } else { 15 }, f0958, f0860), "{what}");
            let cck = (dev.writes(0x0a24), dev.writes(0x0a28));
            assert_eq!(cck, match channel {
                14 => (vec![0x6577], vec![0]),
                1..14 => (vec![0x384f_6577], vec![0x1525]),
                _ => (vec![], vec![]),
            }, "{what}");
            assert_eq!(dev.regs[0x0838], if (100..=144).contains(&channel) { 0x40 } else { 0 }, "{what}");
            let (pins, table, inverted) = match (rfe, five) {
                (2, false) => (0x70_5770, 0xa501, 1 << 4),
                (2, true) => (0x17_7517, 0xa501, 1 << 5),
                (_, false) => (0x74_5774, 0xa501, 0),
                (_, true) => (0x47_7547, 0xa5a5, 0),
            };
            let high = if five { 0xffff_75ff } else { 0xffff_57ff };
            // Path A alone has the band's field, bits 9:8.
            for (path, kept) in [(0, if five { 0xffff_f1c0 } else { 0xffff_f2c0 }), (0x200, 0xffff_f3c0)] {
                let seen = [0x0cb0, 0x0cb4, 0x0cb8, 0x0cbc, 0x0ca0].map(|reg| dev.get32(reg + path));
                assert_eq!(seen, [0xff00_0000 | pins, high, !inverted, kept, 0xffff_0000 | table], "{what}, path {path:x}");
            }
        }
    }

    let mut wifi = board_of(RFE, &[]);
    wifi.tune(Channel::new(42, 36, Width::Mhz80).unwrap()).unwrap();
    assert_eq!((wifi.bus.dev.get32(0x0840) >> 12 & 0xf, wifi.bus.dev.get32(0x08c8) >> 10 & 1), (6, 1));
}

#[test]
fn an_unlisted_front_end_needs_its_switch_from_the_profile() {
    let switch = |reg| record(1, 4, reg, 0xff_ffff, 0x12_3456);
    for (records, works) in [(vec![], false), (vec![switch(0x0cb0)], false), (vec![switch(0x0cb0), switch(0x0eb0)], true)] {
        let mut wifi = board_of(4, &records);
        let tuned = wifi.tune(Channel::twenty(6).unwrap());
        assert_eq!(tuned, if works { Ok(()) } else { Err(Error::Phy(PhyError::NoChannelData)) });
        assert_eq!(wifi.bus.dev.regs[0x0100] & 0x40 != 0, works, "the transmitter");
        assert_eq!(wifi.bus.dev.writes(0x0eb0), if works { vec![0x12_3456] } else { vec![] });
    }
}

#[test]
fn channels_and_their_radio_paths() {
    for bad in [0, 15, 34, 37, 68, 96, 148, 167, 169] {
        assert_eq!(Channel::twenty(bad), None);
    }
    assert!(Channel::new(42, 48, Width::Mhz80).is_some() && Channel::new(42, 52, Width::Mhz80).is_none());
    for (channel, passive) in [(1, false), (11, false), (12, true), (14, true), (48, false), (52, true), (144, true), (149, false)] {
        assert_eq!(Channel::twenty(channel).unwrap().passive(), passive);
    }
    assert_eq!([Path::A as u8, Path::B as u8], [0, 1]);
}

#[test]
fn descriptors_carry_software_ciphertext_untouched() {
    let words = |b: &[u8]| b.chunks_exact(4).map(|w| u32::from_le_bytes(w.try_into().unwrap())).collect::<Vec<_>>();
    for descriptor in [
        TxDescriptor::management(30, false, true),
        TxDescriptor::data(1500, true, false, 5, 0x123),
        TxDescriptor::reserved_page(4096),
        TxDescriptor::h2c_packet(32),
    ] {
        let bytes = descriptor.encode();
        let folded = bytes[..32].chunks_exact(2).fold(0, |x, b| x ^ u16::from_le_bytes([b[0], b[1]]));
        assert_eq!(folded, 0);
        // SEC_TYPE, word 1 bits 23:22.
        assert_eq!(words(&bytes)[1] >> 22 & 3, 0);
    }
    let w = words(&TxDescriptor::data(1500, true, false, 5, 0x123).encode());
    assert_eq!((w[0], w[1], w[4], w[9]), (1500 | 48 << 16 | 1 << 26, 5 << 8 | 7 << 16, 4, 0x123 << 12));
    let w = words(&TxDescriptor::management(30, false, true).encode());
    assert_eq!((w[0], w[1], w[8]), (30 | 48 << 16 | 1 << 24 | 1 << 26 | 1 << 31, 18 << 8 | 8 << 16, 1 << 15));
    assert_eq!(words(&TxDescriptor::h2c_packet(32).encode())[..2], [32, 19 << 8]);

    // Null and QoS-Null: numbered by hardware at the basic rate, on the queue of their data.
    for (kind, tid, endpoint) in [(0x48, 0, 8), (0xc8, 6, 6)] {
        let mut wifi = tuned(36);
        let mut frame = mpdu(kind, 26);
        frame[24] = tid;
        wifi.transmit(&frame).unwrap();
        let (ep, sent) = wifi.bus.dev.bulk().next().unwrap();
        let w = words(&sent[..TX_DESC_LEN]);
        assert_eq!((ep, w[0], w[1]), (endpoint, 26 | 48 << 16 | 1 << 26 | 1 << 31, u32::from(tid) << 8 | 7 << 16), "{kind:x}");
        assert_eq!((w[3], w[4], w[8], w[9]), (1 << 8 | 1 << 10, 4, 1 << 15, 0));
    }
}

#[test]
fn frames_leave_on_their_queue_whole() {
    let mut wifi = tuned(6);
    let mut protected = mpdu(0x88, 512 - 48);
    protected[1] = 0x41;
    protected[24] = 6;
    wifi.transmit(&protected).unwrap();
    wifi.transmit(&mpdu(0x40, 40)).unwrap();
    let sent: Vec<_> = wifi.bus.dev.bulk().map(|(ep, b)| (ep, b.len())).collect();
    // Voice, the empty packet that ends a whole one, then management.
    assert_eq!(sent, [(6, 512), (6, 0), (5, 88)]);
    assert_eq!(wifi.bus.dev.bulk().next().unwrap().1[48..], protected);
    for bad in [&mpdu(0xb4, 40)[..], &mpdu(0x08, 24)[..20], &mpdu(0x88, 24)] {
        assert_eq!(wifi.transmit(bad), Err(Error::Frame));
    }
}

#[test]
fn queued_frames_leave_before_the_radio_does() {
    // The pages of each queue at three endpoints: BE and BK data waits in the low ones.
    for reg in [0x0230, 0x0234, 0x0238, 0x0240] {
        let mut wifi = tuned(6);
        wifi.transmit(&mpdu(0x08, 40)).unwrap();
        wifi.bus.dev.regs[reg + 2] -= 1;
        let before = wifi.bus.clock.0.get();
        wifi.tune(Channel::twenty(1).unwrap()).unwrap();
        assert!(wifi.bus.clock.0.get() - before > 20_000_000, "{reg:x}");
        let dev = &wifi.bus.dev;
        assert!(dev.log.iter().rposition(|op| *op == Op::Read(reg as u16 + 2, 2)) < Some(dev.position(Op::Write(0x0522, vec![0xff, 0]))));
    }
}

#[test]
fn a_transfer_reuses_the_storage_of_the_one_before() {
    let mut wifi = tuned(6);
    wifi.transmit(&mpdu(0x40, 1500)).unwrap();
    let kept = (wifi.tx.as_ptr(), wifi.tx.capacity());
    for len in [40, 512 - 48, 1500, 30] {
        wifi.bus.dev.log.clear();
        let frame = mpdu(0x40, len);
        wifi.transmit(&frame).unwrap();
        let sent: Vec<_> = wifi.bus.dev.bulk().map(|(_, b)| b.len()).collect();
        let whole = (len + 48) % 512 == 0;
        assert_eq!(sent, if whole { vec![len + 48, 0] } else { vec![len + 48] }, "no bytes of a longer frame before it");
        assert_eq!(wifi.bus.dev.bulk().next().unwrap().1[48..], frame);
        assert_eq!((wifi.tx.as_ptr(), wifi.tx.capacity()), kept);
    }
}

#[test]
fn a_passive_channel_is_silent_until_the_access_point_is_heard() {
    let mut wifi = tuned(100);
    wifi.enter_join(AP).unwrap();
    assert_eq!(wifi.transmit(&mpdu(0xb0, 30)), Err(Error::PassiveChannel));
    let mut beacon = mpdu(0x80, 60);
    beacon[10..16].copy_from_slice(&AP);
    wifi.bus.dev.incoming.push_back(Ok(packet(0, 0, &[], &beacon)));
    wifi.receive(5, |_| {}).unwrap();
    wifi.transmit(&mpdu(0xb0, 30)).unwrap();
    assert_eq!(wifi.transmit(&mpdu(0x40, 40)), Err(Error::PassiveChannel));
    // Heard on its channel says nothing about the next one, also when it is heard there.
    wifi.tune(Channel::twenty(104).unwrap()).unwrap();
    wifi.bus.dev.incoming.push_back(Ok(packet(0, 0, &[], &beacon)));
    wifi.receive(5, |_| {}).unwrap();
    assert_eq!(wifi.transmit(&mpdu(0xb0, 30)), Err(Error::PassiveChannel));
    wifi.tune(Channel::twenty(100).unwrap()).unwrap();
    wifi.transmit(&mpdu(0xb0, 30)).unwrap();
}

#[test]
fn one_transfer_carries_frames_events_and_errors() {
    let frame = |mark: u8| [&mpdu(0x08, 30)[..], &[mark; 4]].concat();
    let status = |bytes: [u8; 3]| [&bytes[..], &[0; 29]].concat();
    let mut shifted = packet(1 << 24 | 1 << 26, 0, &status([1, 60, 70]), &[&[9][..], &frame(2)].concat());
    let len = u32::from_le_bytes(shifted[..4].try_into().unwrap()) - 1;
    shifted[..4].copy_from_slice(&len.to_le_bytes());
    let transfer = [
        packet(1 << 26, 0, &status([0, 50, 99]), &frame(1)),
        shifted,
        packet(0, 1 << 28, &[], &[0x36, 5, 1, 2, 3]),
        packet(1 << 14, 0, &[], &frame(3)),
        packet(0, 0, &[], &frame(4)),
        packet(200, 0, &[], &[0; 8]),
    ]
    .concat();
    let mut seen = Vec::new();
    let mut counters = RxCounters::default();
    parse_transfer(&transfer, true, &mut counters, |item| {
        seen.push(match item {
            RxItem::Frame { mpdu: m, rssi_dbm, .. } => {
                assert_eq!(m, mpdu(0x08, 30));
                rssi_dbm.map(i32::from)
            }
            RxItem::Event { id, sequence, payload } => {
                assert_eq!((id, sequence, payload), (0x36, 5, &[1, 2, 3][..]));
                Some(1)
            }
        })
    });
    assert_eq!(seen, [Some(-60), Some(-40), Some(1), None]);
    assert_eq!(counters, RxCounters { frames: 3, events: 1, crc_errors: 1, icv_errors: 0, malformed: 1 });
}

#[test]
fn receive_joins_long_transfers_and_survives_a_stall() {
    let mut wifi = tuned(6);
    let one = packet(0, 0, &[], &[&mpdu(0x08, 1460)[..], &[0; 4]].concat());
    let all = one.repeat(12);
    let (head, tail) = all.split_at(RX_CHUNK);
    wifi.bus.dev.incoming = [Ok(head.to_vec()), Ok(tail.to_vec()), Err(UsbError::Stall), Err(UsbError::Timeout)].into();
    let mut frames = 0;
    for _ in 0..3 {
        wifi.receive(5, |_| frames += 1).unwrap();
    }
    assert_eq!((frames, wifi.bus.dev.stalls_cleared), (12, 1));
    wifi.bus.dev.incoming.push_back(Err(UsbError::Disconnected));
    assert_eq!(wifi.receive(5, |_| {}), Err(Error::Usb(UsbError::Disconnected)));
}

#[test]
fn commands_rotate_through_the_boxes_extension_first() {
    let mut wifi = running(None);
    wifi.bus.dev.log.clear();
    for _ in 0..5 {
        wifi.command(H2cCommand::rate_adaptation(2, 9, 0xfff)).unwrap();
    }
    let posts: Vec<_> = wifi.bus.dev.log.iter().filter_map(|op| if let Op::Write(r, b) = op { Some((*r, b.len())) } else { None }).collect();
    let boxes = [0u16, 1, 2, 3, 0].map(|n| [(0x01f0 + 4 * n, 4), (0x01d0 + 4 * n, 4)]).concat();
    assert_eq!(posts, boxes);
    assert_eq!(wifi.bus.dev.regs[0x01d0..0x01d4], [0x40, 2, 9, 0x40]);
    wifi.bus.dev.regs[0x01cc] = 1 << 1;
    assert_eq!(wifi.command(H2cCommand::rssi(0, 50)), Err(Error::Timeout("mailbox")));
    wifi.bus.dev.regs[0x01cc] = 0;
    wifi.command(H2cCommand::media_status(3, true)).unwrap();
    assert_eq!(wifi.bus.dev.regs[0x01d4..0x01d8], [1, 1, 3, 0]);
}

#[test]
fn port_zero_follows_the_connection() {
    let mut wifi = tuned(6);
    let rcr = |w: &Adapter| w.bus.dev.get32(0x0608);
    wifi.enter_scan().unwrap();
    assert_eq!(rcr(&wifi) & 1 << 7, 0);
    wifi.enter_join(AP).unwrap();
    assert_eq!((rcr(&wifi) >> 7 & 1, wifi.bus.dev.regs[0x0102] & 3), (0, 0), "probe responses still arrive");
    wifi.enter_connected(0x123).unwrap();
    let dev = &wifi.bus.dev;
    assert_eq!((dev.regs[0x0102] & 3, dev.regs[0x0550] & 0x18, rcr(&wifi) & 0x8f), (2, 8, 0x8e));
    assert_eq!((&dev.regs[0x0618..0x061e], &dev.regs[0x06a8..0x06aa]), (&AP[..], &[0x23, 1][..]));
    assert_eq!(rcr(&wifi) >> 28 & 1, 1);
    wifi.enter_scan().unwrap();
    wifi.resume_connected().unwrap();
    assert_eq!(rcr(&wifi) >> 7 & 1, 1);
    wifi.enter_idle().unwrap();
    let dev = &wifi.bus.dev;
    assert_eq!((dev.regs[0x0550] & 0x18, rcr(&wifi) >> 7 & 1), (0x18, 0));
    assert_eq!((dev.regs[0x0102] & 3, &dev.regs[0x0618..0x061e], dev.regs[0x0100] & 0xc0), (0, &[0; 6][..], 0));
}
