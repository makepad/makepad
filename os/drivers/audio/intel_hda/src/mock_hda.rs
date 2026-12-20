//! Register-level device model. The device fetches verbs and PCM by bus address.
//! Codec responses describe hardware; all paths, tags, BDLs and DIP bytes come from the driver.
use crate::{regs::*, *};
use makepad_os_core::{
    driver::{parse_driver_manifest, DriverCap, HardwareMatch, LoadStage},
    drv::{Clock, DmaAlloc, DmaMem, Mmio},
    hal::HalError,
    pci::ConfigAccess,
};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    rc::Rc,
};

#[derive(Clone)]
struct Buffer {
    addr: u64,
    data: Rc<RefCell<Vec<u8>>>,
}
impl DmaMem for Buffer {
    fn bus(&self) -> u64 {
        self.addr
    }
    fn len(&self) -> usize {
        self.data.borrow().len()
    }
    fn read(&self, off: usize, out: &mut [u8]) {
        out.copy_from_slice(&self.data.borrow()[off..off + out.len()]);
    }
    fn write(&self, off: usize, bytes: &[u8]) {
        self.data.borrow_mut()[off..off + bytes.len()].copy_from_slice(bytes);
    }
    fn r32(&self, off: usize) -> u32 {
        let mut b = [0; 4];
        self.read(off, &mut b);
        u32::from_le_bytes(b)
    }
    fn w32(&self, off: usize, v: u32) {
        self.write(off, &v.to_le_bytes());
    }
    fn r64(&self, off: usize) -> u64 {
        let mut b = [0; 8];
        self.read(off, &mut b);
        u64::from_le_bytes(b)
    }
    fn w64(&self, off: usize, v: u64) {
        self.write(off, &v.to_le_bytes());
    }
}
type Memory = Rc<RefCell<BTreeMap<u64, Buffer>>>;
struct Allocator {
    mem: Memory,
    limit: usize,
    next: u64,
}
impl DmaAlloc for Allocator {
    type Buf = Buffer;
    fn alloc(&mut self, bytes: usize, below_4g: bool) -> Result<Buffer, HalError> {
        if self.mem.borrow().len() == self.limit {
            return Err(HalError::OutOfMemory);
        }
        let addr = self.next + if below_4g { 0 } else { 1 << 32 };
        self.next += bytes.next_multiple_of(4096) as u64;
        let buf = Buffer { addr, data: Rc::new(RefCell::new(vec![0; bytes])) };
        self.mem.borrow_mut().insert(addr, buf.clone());
        Ok(buf)
    }
    fn free(&mut self, b: Buffer) {
        assert!(self.mem.borrow_mut().remove(&b.addr).is_some(), "double DMA free");
    }
}
#[derive(Default)]
struct Timer(Cell<u64>);
impl Clock for Timer {
    fn now_ns(&self) -> u64 {
        self.0.get()
    }
    fn wait(&self, ns: u64) {
        self.0.set(self.0.get() + ns);
    }
}
struct Config {
    device_ctl: Cell<u16>,
    cmd: Cell<u16>,
}
impl ConfigAccess for Config {
    fn read32(&self, off: u16) -> u32 {
        match off {
            4 => (1 << 20) | u32::from(self.cmd.get()),
            0x34 => 0x40,
            0x40 => 0x10,
            0x48 => 0x000f_0000 | u32::from(self.device_ctl.get()),
            _ => 0,
        }
    }
    fn write32(&self, off: u16, val: u32) {
        assert_eq!(val >> 16, 0, "PCI write acknowledged unrelated status bits");
        match off {
            4 => self.cmd.set(val as u16),
            0x48 => self.device_ctl.set(val as u16),
            _ => panic!("unexpected PCI write"),
        }
    }
}

fn display_eld() -> Vec<u8> {
    let mut b = vec![0; 48];
    b[0] = 2 << 3;
    b[2] = 11;
    b[4] = 0x60 | 12;
    b[5] = 0x24;
    b[8..16].copy_from_slice(&0x0102_0304_0506_0708u64.to_le_bytes());
    b[16..20].copy_from_slice(&[0x1e, 0x6d, 0x34, 0x12]);
    b[20..32].copy_from_slice(b"LG ULTRAGEAR");
    b[32..38].copy_from_slice(&[0x09, 0x04, 0x01, 0x0f, 0x14, 0x05]);
    b
}

struct Hardware {
    regs: [u8; 0x800],
    mem: Memory,
    presence: u16,
    handshake: Vec<u16>,
    commands: Vec<u32>,
    hp: bool,
    monitor: bool,
    eld: Vec<u8>,
    inject: Option<(u8, u32)>,
    silent: bool,
    ignored_write: Option<(u32, u32)>,
    stall_fetch: bool,
    stuck_reset: bool,
    stall_stream: bool,
    first_status_at: Option<u64>,
}

impl Hardware {
    fn read(&self, off: u32, n: usize) -> u32 {
        let mut b = [0; 4];
        b[..n].copy_from_slice(&self.regs[off as usize..off as usize + n]);
        u32::from_le_bytes(b)
    }
    fn put(&mut self, off: u32, v: u32, n: usize) {
        self.regs[off as usize..off as usize + n].copy_from_slice(&v.to_le_bytes()[..n]);
    }
    fn addr(&self, off: u32) -> u64 {
        u64::from(self.read(off, 4)) | u64::from(self.read(off + 4, 4)) << 32
    }
    fn resolve(&self, addr: u64) -> (Buffer, usize) {
        let map = self.mem.borrow();
        let (base, b) = map.range(..=addr).next_back().expect("unmapped bus address");
        let off = (addr - base) as usize;
        assert!(off < b.len(), "DMA fell outside programmed buffer");
        (b.clone(), off)
    }
    fn put_reply(&mut self, ex: u8, response: u32) {
        assert_ne!(self.read(0x5c, 1) & 2, 0);
        let entries = [2, 16, 256][(self.read(0x5e, 1) & 3) as usize];
        let wp = (self.read(0x58, 2) + 1) % entries;
        let (b, off) = self.resolve(self.addr(0x50) + u64::from(wp) * 8);
        b.w64(off, (u64::from(ex) << 32) | u64::from(response));
        self.put(0x58, wp, 2);
        self.put(0x5d, self.read(0x5d, 1) | 1, 1);
    }
    fn doorbell(&mut self, wp: u32) {
        assert_eq!(self.handshake, [0x8000, 0], "CORBRP must be latched then cleared");
        assert_ne!(self.read(0x4c, 1) & 2, 0);
        let (b, off) = self.resolve(self.addr(0x40) + u64::from(wp) * 4);
        let cmd = b.r32(off);
        self.commands.push(cmd);
        self.put(0x4a, wp, 2);
        if self.silent {
            return;
        }
        if let Some((ex, resp)) = self.inject.take() {
            self.put_reply(ex, resp);
        }
        let cad = (cmd >> 28) as u8;
        let nid = ((cmd >> 20) & 255) as u8;
        let verb = ((cmd >> 8) & 0xfff) as u16;
        let param = cmd as u8;
        let reply = match cad {
            0 => self.realtek(nid, verb, param),
            3 => self.nvidia(nid, verb, param),
            _ => panic!("absent codec {cad}"),
        };
        self.put_reply(cad, reply);
    }

    fn realtek(&self, n: u8, v: u16, p: u8) -> u32 {
        let pin = 4 << 20;
        let conn = 1 << 8;
        match (n, v, p) {
            (0, 0xf00, 0) => 0x10ec_1220,
            (0, 0xf00, 4) => 0x10001,
            (1, 0xf00, 5) => 1,
            (1, 0xf00, 4) => 0x2001a,
            (1, 0xf00, 0x12) => 0x24,
            (1, 0xf00, 0x0d) => 0x10,
            (_, 0xf00, 9) => match n {
                2 => 5,
                8 => (1 << 20) | conn | 3,
                12 => (2 << 20) | conn | 7,
                13 => (3 << 20) | conn,
                0x14 | 0x1b => pin | conn | 0x8c,
                0x18 => pin | 0x82,
                0x1a => pin | conn,
                _ => 15 << 20,
            },
            (0x14, 0xf00, 0x0c) => 0x10010,
            (0x1b, 0xf00, 0x0c) => 0x1c,
            (0x18, 0xf00, 0x0c) => 0x1024,
            (0x1a, 0xf00, 0x0c) => 0x10,
            (0x14, 0xf1c, _) => 0x8010_0010,
            (0x1b, 0xf1c, _) => 0x0020_0020,
            (0x18, 0xf1c, _) => 0x00a0_0030,
            (0x1a, 0xf1c, _) => 1 << 30,
            (0x1b, 0xf09, _) => u32::from(self.hp) << 31,
            (0x18, 0xf09, _) => 1 << 31,
            (0x14 | 0x1a | 0x0d | 8, 0xf00, 0x0e) => 1,
            (0x1b | 0x0c, 0xf00, 0x0e) => 2,
            (0x14 | 0x1a | 0x0d, 0xf02, 0) => 12,
            (8, 0xf02, 0) => 0x18,
            (0x1b, 0xf02, 0) => 0x0c0d,
            (0x0c, 0xf02, 0) => 0x020d,
            (0x14 | 0x1b, 0xf00, 0x12) => 0x17,
            (0x14, 0xf0c, _) => 1,
            _ => 0,
        }
    }

    fn nvidia(&self, n: u8, v: u16, p: u8) -> u32 {
        match (n, v, p) {
            (0, 0xf00, 0) => 0x10de_00ab,
            (0, 0xf00, 4) => 0x10001,
            (1, 0xf00, 5) => 1,
            (1, 0xf00, 4) => 0x20008,
            (2..=5, 0xf00, 9) => 0x201,
            (6..=9, 0xf00, 9) => (4 << 20) | 0x381,
            (6..=9, 0xf00, 0x0c) => (1 << 24) | 0x94,
            (6..=9, 0xf1c, _) => 0x0050_0010,
            (6..=9, 0xf00, 0x0e) => 0x82,
            (6..=9, 0xf02, 0) => 0x8005_0002, // long-form range [2 .. 5]
            (6, 0xf09, _) if self.monitor => 3 << 30,
            (6, 0xf2e, 8) => self.eld.len() as u32 - 1,
            (6, 0xf2f, _) => 0x8000_0000 | u32::from(self.eld[usize::from(p)]),
            _ => 0,
        }
    }

    fn write(&mut self, off: u32, v: u32, n: usize) {
        if self.ignored_write == Some((off, v)) {
            return;
        }
        match off {
            0x08 if self.stuck_reset => return,
            0x08 if v & 1 == 0 => {
                assert_eq!((self.read(0x4c, 1) | self.read(0x5c, 1)) & 2, 0, "rings running at reset");
                for sd in 0..5 {
                    assert_eq!(self.read(0x80 + sd * 32, 2) & 2, 0, "stream running at reset");
                }
            }
            0x08 if v & 1 != 0 && self.read(off, 4) & 1 == 0 => self.put(0x0e, self.presence.into(), 2),
            0x4a => {
                assert_eq!(self.read(0x4c, 1) & 2, 0, "CORB running during pointer reset");
                self.resolve(self.addr(0x40));
                self.handshake.push(v as u16);
            }
            0x58 if v == 0x8000 => {
                self.put(0x58, 0, 2);
                return;
            }
            0x4e | 0x5e => {
                self.put(off, (self.read(off, 1) & 0xf0) | v, 1);
                return;
            }
            0x4d | 0x5d | 0x0e => {
                self.put(off, self.read(off, n) & !v, n);
                return;
            }
            0x48 if !self.stall_fetch && self.read(0x4c, 1) & 2 != 0 => self.doorbell(v),
            _ if off >= 0x80 => match (off - 0x80) % 0x20 {
                0 => {
                    assert_eq!(n, 2, "SD_CTL write clobbers SD_STS");
                    if self.stall_stream && v == 1 {
                        return;
                    }
                }
                2 => assert_eq!(n, 1, "tag must not touch status"),
                3 => {
                    assert_eq!(n, 1);
                    self.put(off, self.read(off, 1) & !v, 1);
                    return;
                }
                _ => (),
            },
            _ => (),
        }
        self.put(off, v, n);
    }

    fn period(&self, sd: u8, index: usize) -> (Buffer, usize, usize) {
        let base = 0x80 + u32::from(sd) * 0x20;
        assert_ne!(self.read(base, 2) & 2, 0, "DMA on stopped stream");
        assert_eq!(self.read(base + 0x0c, 2), 3);
        assert_eq!(self.read(base + 0x08, 4), 4096);
        let bdl = self.addr(base + 0x18);
        assert_eq!(bdl % 128, 0);
        let (b, off) = self.resolve(bdl + index as u64 * 16);
        let addr = b.r64(off);
        let size = b.r32(off + 8) as usize;
        assert_eq!((addr % 128, size, b.r32(off + 12)), (0, 1024, 1));
        let (pcm, off) = self.resolve(addr);
        (pcm, off, size)
    }
    fn advance(&mut self, sd: u8, pos: u32) {
        let base = 0x80 + u32::from(sd) * 0x20;
        self.put(base + 4, pos, 4);
        self.put(base + 3, self.read(base + 3, 1) | 4, 1);
        let dpl = self.addr(0x70);
        if dpl & 1 != 0 {
            let (b, off) = self.resolve((dpl & !127) + u64::from(sd) * 8);
            b.w32(off, pos);
        }
    }
}

struct Device {
    hw: RefCell<Hardware>,
    timer: Timer,
    cfg: Config,
}
impl Device {
    fn new(presence: u16, wide: bool) -> (Self, Allocator) {
        let mem = Memory::default();
        let mut hw = Hardware {
            regs: [0; 0x800],
            mem: mem.clone(),
            presence,
            handshake: vec![],
            commands: vec![],
            hp: false,
            monitor: true,
            eld: display_eld(),
            inject: None,
            silent: false,
            ignored_write: None,
            stall_fetch: false,
            stuck_reset: false,
            stall_stream: false,
            first_status_at: None,
        };
        hw.put(0, (4 << 12) | (1 << 8) | u32::from(wide), 2);
        hw.put(0x4e, 0x70, 1);
        hw.put(0x5e, 0x70, 1);
        hw.put(8, 1, 4);
        (
            Self {
                hw: RefCell::new(hw),
                timer: Timer::default(),
                cfg: Config { device_ctl: Cell::new(0x8a5), cmd: Cell::new(0) },
            },
            Allocator { mem, limit: usize::MAX, next: 0x1000 },
        )
    }
    fn probe(&self, dma: &mut Allocator) -> Result<HdaController<&Self, Allocator>, HdaError> {
        HdaController::probe_and_init(7, self, &self.cfg, dma, &self.timer)
    }
    fn command(&self, cmd: Verb) -> bool {
        self.hw.borrow().commands.contains(&cmd.0)
    }
}
impl Mmio for Device {
    fn r8(&self, o: u32) -> u8 {
        self.hw.borrow().read(o, 1) as u8
    }
    fn r16(&self, o: u32) -> u16 {
        let mut h = self.hw.borrow_mut();
        if o == 0x0e {
            h.first_status_at.get_or_insert(self.timer.now_ns());
        }
        h.read(o, 2) as u16
    }
    fn r32(&self, o: u32) -> u32 {
        let h = self.hw.borrow();
        if o == 0x24 {
            let mut ints = if h.read(0x5d, 1) != 0 { 1 << 30 } else { 0 };
            for sd in 0..5 {
                if h.read(0x83 + sd * 0x20, 1) & 0x1c != 0 {
                    ints |= 1 << sd;
                }
            }
            return if ints != 0 { ints | 1 << 31 } else { 0 };
        }
        h.read(o, 4)
    }
    fn w8(&self, o: u32, v: u8) {
        self.hw.borrow_mut().write(o, v.into(), 1)
    }
    fn w16(&self, o: u32, v: u16) {
        self.hw.borrow_mut().write(o, v.into(), 2)
    }
    fn w32(&self, o: u32, v: u32) {
        if o == 8 {
            assert_eq!(self.cfg.device_ctl.get() & 0x800, 0, "No Snoop cleared before BAR access");
        }
        self.hw.borrow_mut().write(o, v, 4)
    }
}

#[test]
fn hda_stream_format_encoding_48k_44k_16b_24b_stereo_and_errors() {
    let base = StreamFormat::PCM_48KHZ_S16_STEREO;
    for (rate, bits, ch, expected, bytes) in [
        (48_000, 16, 2, 0x0011, 4),
        (44_100, 16, 2, 0x4011, 4),
        (96_000, 20, 1, 0x0820, 4),
        (192_000, 24, 8, 0x1837, 32),
        (48_000, 32, 16, 0x004f, 64),
    ] {
        let f = StreamFormat { sample_rate_hz: rate, bits_per_sample: bits, channels: ch };
        assert_eq!((f.encode(), f.frame_bytes()), (Ok(expected), bytes));
    }
    for f in [
        StreamFormat { channels: 0, ..base },
        StreamFormat { channels: 17, ..base },
        StreamFormat { bits_per_sample: 17, ..base },
        StreamFormat { sample_rate_hz: 50_000, ..base },
    ] {
        assert_eq!(f.encode(), Err(HdaError::InvalidFormat));
    }
}

#[test]
fn hda_corb_rirb_reset_verb_roundtrip_and_unsol_queue() {
    let (dev, mut dma) = Device::new(1, true);
    let mut rings = CorbRirb::init(&dev, &mut dma, &dev.timer, false).unwrap();
    assert_eq!(dev.r8(0x4e) & 3, 2);
    assert_eq!(dev.r8(0x5e) & 3, 2);
    let verb = Verb::short(0, 0, 0xf00, 0);
    for i in 0..260 {
        if i == 254 || i == 255 {
            dev.hw.borrow_mut().inject = Some((0x13, (41 << 26) | i));
        }
        assert_eq!(rings.exec(&dev, &dev.timer, verb), Ok(0x10ec_1220));
    }
    assert_eq!((dev.r16(0x48), dev.r16(0x58)), (4, 6), "both ring pointers wrapped");
    let mut slot = [UnsolEvent::default()];
    for i in [254, 255] {
        assert_eq!(rings.drain_unsolicited(&dev, &mut slot), 1);
        assert_eq!(slot[0], UnsolEvent { cad: 3, tag: 41, payload: i });
    }
    assert_eq!(rings.drain_unsolicited(&dev, &mut slot), 0);
    dev.hw.borrow_mut().put(0x5d, 4, 1);
    assert_eq!(rings.exec(&dev, &dev.timer, verb), Err(HdaError::RirbOverrun));
    rings.shutdown(&dev, &mut dma);
    assert!(dma.mem.borrow().is_empty());

    // The smallest legal RIRB can receive a jack event and the solicited
    // response together, leaving WP at exactly the old read position.
    let (dev, mut dma) = Device::new(1, false);
    dev.hw.borrow_mut().put(0x5e, 0x10, 1);
    let mut rings = CorbRirb::init(&dev, &mut dma, &dev.timer, true).unwrap();
    dev.hw.borrow_mut().inject = Some((16, (3 << 26) | 11));
    assert_eq!(rings.exec(&dev, &dev.timer, verb), Ok(0x10ec_1220));
    assert_eq!(rings.drain_unsolicited(&dev, &mut slot), 1);
    assert_eq!(slot[0], UnsolEvent { cad: 0, tag: 3, payload: 11 });
    dev.hw.borrow_mut().put(0x5d, 1, 1);
    assert_eq!(rings.drain_unsolicited(&dev, &mut slot), 0, "stale status must not replay entries");
    rings.shutdown(&dev, &mut dma);
    assert!(dma.mem.borrow().is_empty());
}

#[test]
fn hda_realtek_alc1220_topology_output_mic_and_jack_sense() {
    let (dev, mut dma) = Device::new(1, false);
    // A previous firmware driver left a stream and both command engines running.
    dev.hw.borrow_mut().put(0xa0, 2, 2);
    dev.hw.borrow_mut().put(0x4c, 2, 1);
    dev.hw.borrow_mut().put(0x5c, 2, 1);
    let mut h = dev.probe(&mut dma).unwrap();
    assert_eq!(dev.cfg.device_ctl.get(), 0xa5);
    assert_eq!(dev.cfg.cmd.get() & 6, 6);
    assert!(dev.hw.borrow().first_status_at.unwrap() >= 1_100_000);
    assert_eq!(dev.r32(REG_GCTL) & 0x101, 0x101);
    assert_eq!(h.endpoints().len(), 3, "unwired pin excluded");
    let index = |pin| h.endpoints().iter().position(|e| e.pin_nid == pin).unwrap();
    let (spk, hp, mic) = (index(0x14), index(0x1b), index(0x18));
    assert_eq!(h.endpoints()[hp].path_nids, [2, 12, 0x1b], "shortest path through cyclic mixer graph");
    assert_eq!(h.endpoints()[mic].path_nids, [0x18, 8]);
    assert!(h.endpoints()[spk].connected);
    assert!(!h.endpoints()[hp].connected);
    let mut tag = h.open_output(spk, &mut dma, &dev.timer).unwrap();
    assert!(dev.command(Verb::short(0, 0x14, 0x70c, 3)), "preserve EAPD BTL bit");
    assert!(dev.command(Verb::long(0, 12, 3, 0x7110)), "unmute selected mixer input");
    assert!(dev.command(Verb::long(0, 2, 3, 0xb024)), "inherit AFG zero-dB offset");
    assert!(dev.command(Verb::long(0, 0x14, 3, 0xb017)), "per-widget amp override");
    assert_eq!(h.open_output(hp, &mut dma, &dev.timer), Err(HdaError::NoAudioPath), "occupied DAC");
    h.close_stream(tag, &mut dma, &dev.timer).unwrap();
    tag = h.open_output(hp, &mut dma, &dev.timer).unwrap();
    assert!(dev.command(Verb::short(0, 0x1b, 0x701, 1)), "pin selector");
    assert!(dev.command(Verb::short(0, 0x1b, 0x707, 0xc0)), "headphone amp");
    let input = h.open_input(mic, &mut dma, &dev.timer).unwrap();
    assert_ne!(input, tag);
    assert!(dev.command(Verb::long(0, 0x18, 3, 0x7010)), "mic pin input amp");
    assert!(dev.command(Verb::short(0, 0x18, 0x707, 0x24)), "mic bias");
    assert!(dev.command(Verb::short(0, 8, 0x706, input << 4)), "capture tag");
    assert!(dma.mem.borrow().keys().all(|&a| a < (1 << 32)));
    let unsol = h.endpoints()[hp].unsol_tag;
    assert!(dev.command(Verb::short(0, 0x1b, 0x708, 0x80 | unsol)));
    for plugged in [true, false] {
        dev.hw.borrow_mut().hp = plugged;
        dev.hw.borrow_mut().put_reply(16, u32::from(unsol) << 26);
        assert_eq!(h.poll_events(&dev.timer), Ok(true));
        assert_eq!(h.endpoints()[hp].connected, plugged);
        assert_eq!(h.poll_events(&dev.timer), Ok(false));
    }
    h.shutdown(&mut dma, &dev.timer);
    assert!(dma.mem.borrow().is_empty());
}

#[test]
fn hda_nvidia_gb202_hdmi_dp_eld_v2_and_dip_setup() {
    let (dev, mut dma) = Device::new(1 << 3, true);
    let mut h = dev.probe(&mut dma).unwrap();
    assert_eq!(h.endpoints().len(), 4);
    let ep = &h.endpoints()[0];
    assert_eq!((ep.controller_idx, ep.cad, ep.pin_nid, ep.jack_kind), (7, 3, 6, JackKind::DisplayPort));
    assert!(ep.default_device_name.contains("LG ULTRAGEAR"));
    let eld = ep.eld.as_ref().unwrap();
    assert_eq!(
        (eld.version, eld.conn_type, eld.manufacturer_id, eld.product_id, eld.port_id),
        (2, EldConnType::DisplayPort, 0x1e6d, 0x1234, 0x0102_0304_0506_0708)
    );
    assert_eq!(
        eld.sads,
        [
            ShortAudioDesc { format_code: 1, max_channels: 2, sample_rates: 4, bit_depths: 1 },
            ShortAudioDesc { format_code: 1, max_channels: 8, sample_rates: 0x14, bit_depths: 5 }
        ]
    );
    let unsol = ep.unsol_tag;
    let tag = h.open_output(0, &mut dma, &dev.timer).unwrap();
    assert!(dev.command(Verb::short(3, 2, 0x70d, 1)));
    assert!(dev.command(Verb::short(3, 2, 0x706, tag << 4)));
    assert!(dev.command(Verb::short(3, 6, 0x734, 0x11)));
    let assert_dip = |prefix: [u8; 5]| {
        let hw = dev.hw.borrow();
        let start = hw.commands.iter().rposition(|v| *v == Verb::short(3, 6, 0x732, 0).0).unwrap() + 1;
        let mut packet = [0; 14];
        packet[..5].copy_from_slice(&prefix);
        assert_eq!(packet.iter().copied().fold(0u8, u8::wrapping_add), 0);
        let mut expected: Vec<_> = packet.iter().map(|&b| Verb::short(3, 6, 0x731, b).0).collect();
        expected.extend([Verb::short(3, 6, 0x730, 0).0, Verb::short(3, 6, 0x732, 0xc0).0]);
        assert_eq!(hw.commands[start..start + expected.len()], expected);
    };
    assert_dip([0x84, 0x1b, 0x44, 0x1c, 1]);
    h.open_output(1, &mut dma, &dev.timer).unwrap();
    assert_eq!(
        h.endpoints()[1].converter_nid,
        3,
        "second pin selects an available DAC from a long-form range"
    );
    assert!(dev.command(Verb::short(3, 7, 0x701, 1)));
    dev.hw.borrow_mut().monitor = false;
    dev.hw.borrow_mut().put_reply(0x13, u32::from(unsol) << 26);
    assert!(h.poll_events(&dev.timer).unwrap());
    assert!(!h.endpoints()[0].connected);
    assert!(h.endpoints()[0].eld.is_none());
    dev.hw.borrow_mut().monitor = true;
    dev.hw.borrow_mut().eld[5] = 0x20;
    dev.hw.borrow_mut().put_reply(0x13, u32::from(unsol) << 26);
    assert!(h.poll_events(&dev.timer).unwrap());
    assert_eq!(h.endpoints()[0].jack_kind, JackKind::Hdmi);
    assert!(h.endpoints()[0].default_device_name.contains("HDMI"));
    assert_dip([0x84, 1, 10, 0x70, 1]);
    h.shutdown(&mut dma, &dev.timer);
    assert!(dma.mem.borrow().is_empty());

    let good = display_eld();
    for len in 0..good.len() {
        assert_eq!(parse_eld(&good[..len]), Err(HdaError::EldMalformed));
    }
    for (idx, value) in [(0, 1 << 3), (2, 2), (4, 31), (5, 0xf4)] {
        let mut bad = good.clone();
        bad[idx] = value;
        assert_eq!(parse_eld(&bad), Err(HdaError::EldMalformed));
    }
}

fn tone(frame: usize) -> i16 {
    // Triangle at 440 Hz, integer phase accumulator expressed in 48 kHz ticks.
    let phase = ((frame * 440) % 48_000) as i32;
    (phase.min(48_000 - phase) * 2 - 24_000) as i16
}

#[test]
fn hda_bdl_circular_dma_playback_and_capture_16_periods() {
    let (dev, mut dma) = Device::new(1, true);
    let mut h = dev.probe(&mut dma).unwrap();
    let spk = h.endpoints().iter().position(|e| e.jack_kind == JackKind::Speaker).unwrap();
    let mic = h.endpoints().iter().position(|e| e.jack_kind == JackKind::MicIn).unwrap();
    let output = h.open_output(spk, &mut dma, &dev.timer).unwrap();
    let input = h.open_input(mic, &mut dma, &dev.timer).unwrap();
    assert!(dma.mem.borrow().keys().all(|a| a >> 32 != 0), "upper DMA bases must be programmed");
    assert_eq!(h.pump_output(output, |_| panic!("active period rendered")), 0);
    for tick in 0..20 {
        let period = tick % 4;
        let next = (((tick + 1) % 4) * 1024) as u32;
        {
            let mut hw = dev.hw.borrow_mut();
            let (out, offset, size) = hw.period(1, period);
            let mut data = vec![0; size];
            out.read(offset, &mut data);
            let (cap, offset, _) = hw.period(0, period);
            cap.write(offset, &data);
            hw.advance(1, next);
            hw.advance(0, next);
            // Capture and output positions come from the DPL; poison both LPIBs.
            hw.put(0x84, 0, 4);
            hw.put(0xa4, 0, 4);
        }
        assert_eq!(h.poll_events(&dev.timer), Ok(false));
        assert_eq!((dev.r8(0x83), dev.r8(0xa3)), (0, 0), "completion IRQs acknowledged");
        assert_eq!(
            h.pump_output(output, |s| {
                assert_eq!(s.len(), 512);
                for (i, pair) in s.chunks_exact_mut(2).enumerate() {
                    let v = tone(tick * 256 + i);
                    pair.copy_from_slice(&[v, -v]);
                }
            }),
            1
        );
        assert_eq!(
            h.pump_input(input, |s| {
                for (i, pair) in s.chunks_exact(2).enumerate() {
                    let v = if tick < 4 { 0 } else { tone((tick - 4) * 256 + i) };
                    assert_eq!(pair, [v, -v], "sample {i} after DMA period {tick}");
                }
            }),
            1
        );
        assert_eq!(h.pump_input(input, |_| panic!("duplicate period")), 0);
    }
    h.close_stream(input, &mut dma, &dev.timer).unwrap();
    h.close_stream(output, &mut dma, &dev.timer).unwrap();
    assert_eq!(dma.mem.borrow().len(), 3, "only rings and position buffer remain");
    h.shutdown(&mut dma, &dev.timer);
    assert!(dma.mem.borrow().is_empty());
}

#[test]
fn hda_lpib_catchup_wrap_and_active_period_ownership() {
    let (dev, mut dma) = Device::new(1, false);
    let mut s =
        HdaStream::open(&dev, &mut dma, &dev.timer, 1, 7, StreamFormat::PCM_48KHZ_S16_STEREO, 256, 4, true)
            .unwrap();
    s.start(&dev);
    for (pos, expected) in [(12, 0), (3100, 3), (1000, 1), (1024, 1)] {
        dev.hw.borrow_mut().advance(1, pos);
        let mut count = 0;
        assert_eq!(
            s.pump_output(&dev, None, |buf| {
                buf.fill(3);
                count += 1;
            }),
            expected
        );
        assert_eq!(count, expected);
    }
    dev.hw.borrow_mut().advance(1, 2048);
    assert_eq!(
        s.pump_output(&dev, None, |_| dev.hw.borrow_mut().advance(1, 1024)),
        0,
        "cursor caught renderer"
    );
    s.close(&dev, &mut dma, &dev.timer);
    assert!(dma.mem.borrow().is_empty());
}

#[test]
fn hda_reset_transport_faults_and_partial_allocations() {
    let (dev, mut dma) = Device::new(0, true);
    assert_eq!(dev.probe(&mut dma).err(), Some(HdaError::NoCodecs));
    let (dev, mut dma) = Device::new(1, true);
    dev.hw.borrow_mut().stuck_reset = true;
    assert_eq!(dev.probe(&mut dma).err(), Some(HdaError::ResetTimeout));
    for limit in 0..3 {
        let (dev, mut dma) = Device::new(1, true);
        dma.limit = limit;
        assert_eq!(dev.probe(&mut dma).err(), Some(HdaError::Dma(HalError::OutOfMemory)));
        assert!(dma.mem.borrow().is_empty(), "probe allocation {limit} leaked");
    }
    let (dev, mut dma) = Device::new(1, true);
    let mut h = dev.probe(&mut dma).unwrap();
    dma.limit = 4;
    assert_eq!(h.open_output(0, &mut dma, &dev.timer), Err(HdaError::Dma(HalError::OutOfMemory)));
    assert_eq!(dma.mem.borrow().len(), 3);
    dma.limit = usize::MAX;
    dev.hw.borrow_mut().stall_stream = true;
    assert_eq!(h.open_output(0, &mut dma, &dev.timer), Err(HdaError::StreamResetTimeout));
    assert_eq!(dma.mem.borrow().len(), 3);
    h.shutdown(&mut dma, &dev.timer);
    assert!(dma.mem.borrow().is_empty());
    let verb = Verb::short(0, 0, 0xf00, 0);
    let timeout = HdaError::CorbTimeout {
        phase: CorbPhase::Reply(verb), corbwp: 1, corbrp: 1, rirbwp: 0,
        corbctl: 3, rirbctl: 7, corbsts: 0, rirbsts: 0,
    };
    for (silent, want) in [(true, timeout), (false, HdaError::CorbMemoryError)] {
        let (dev, mut dma) = Device::new(1, true);
        let mut rings = CorbRirb::init(&dev, &mut dma, &dev.timer, false).unwrap();
        dev.hw.borrow_mut().silent = silent;
        if !silent {
            dev.hw.borrow_mut().put(0x4d, 1, 1);
        }
        assert_eq!(rings.exec(&dev, &dev.timer, verb), Err(want));
        dev.hw.borrow_mut().silent = false;
        dev.hw.borrow_mut().put_reply(0, 0x1234);
        assert_eq!(rings.exec(&dev, &dev.timer, verb), Err(want), "a late reply cannot satisfy a new verb");
        rings.shutdown(&dev, &mut dma);
        assert!(dma.mem.borrow().is_empty());
    }
}

#[test]
fn hda_ring_handshake_timeouts_do_not_post_commands_or_leak_dma() {
    for (reg, value, phase, rp, corb, rirb) in [
        (0x4c, 0, CorbPhase::Stop, 0, 2, 0),
        (0x4a, 0x8000, CorbPhase::ResetAssert, 0, 0, 0),
        (0x4a, 0, CorbPhase::ResetRelease, 0x8000, 0, 0),
        (0x4c, 3, CorbPhase::Start, 0, 0, 7),
        (0x5c, 7, CorbPhase::Start, 0, 3, 0),
    ] {
        let (dev, mut dma) = Device::new(1, true);
        dev.hw.borrow_mut().put(0x4c, 2, 1);
        dev.hw.borrow_mut().ignored_write = Some((reg, value));
        assert_eq!(
            CorbRirb::init(&dev, &mut dma, &dev.timer, false).err(),
            Some(HdaError::CorbTimeout {
                phase, corbwp: 0, corbrp: rp, rirbwp: 0, corbctl: corb,
                rirbctl: rirb, corbsts: 0, rirbsts: 0,
            })
        );
        assert!(dev.hw.borrow().commands.is_empty());
        assert!(dma.mem.borrow().is_empty());
        if phase != CorbPhase::Stop {
            assert_eq!(dev.r8(0x4c) | dev.r8(0x5c), 0);
        }
    }
}

#[test]
fn hda_probe_preserves_fetch_state_and_codec_verb_before_reset() {
    for stall in [true, false] {
        let (dev, mut dma) = Device::new(8, true);
        dev.hw.borrow_mut().stall_fetch = stall;
        dev.hw.borrow_mut().silent = true;
        assert_eq!(
            dev.probe(&mut dma).err(),
            Some(HdaError::CorbTimeout {
                phase: CorbPhase::Reply(Verb::short(3, 0, 0xf00, 0)),
                corbwp: 1, corbrp: u16::from(!stall), rirbwp: 0,
                corbctl: 3, rirbctl: 7, corbsts: 0, rirbsts: 0,
            })
        );
        assert_eq!(dev.hw.borrow().commands.len(), usize::from(!stall));
        assert_eq!(dev.r8(0x4c) | dev.r8(0x5c), 0);
        assert!(dma.mem.borrow().is_empty());
    }
}

#[test]
fn hda_manifest_matches_audio_class_and_capabilities() {
    let m = parse_driver_manifest(include_str!("../driver.toml"), "/drivers/intel_hda").unwrap();
    assert_eq!(m.name, "intel_hda");
    assert_eq!(m.root_src, "/drivers/intel_hda/src/lib.rs");
    assert_eq!(m.matches, [HardwareMatch::PciClass { class: 4, subclass: 3 }]);
    assert_eq!(m.capabilities, [DriverCap::Pci, DriverCap::Mmio, DriverCap::Dma, DriverCap::Irq]);
    assert_eq!(m.load_stage, LoadStage::Both);
    assert!(!m.allow_unsafe);
}
