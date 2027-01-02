use super::*;
use core::cell::{Cell, RefCell};
use std::rc::Rc;
use std::vec;
use std::vec::Vec;

const MAC: [u8; 6] = crate::abi::NET_GUEST_MAC;

/// The registers as plain bytes, with the three behaviours `start` waits on: the reset bit
/// clears itself, the identity bits are read-only, and the PHY answers every access.
struct Chip {
    bytes: RefCell<Vec<u8>>,
    tx_polls: Cell<u32>,
    phy_reads: Cell<u32>,
    advertisement: Cell<u16>,
    bmcr: Cell<u16>,
    tx_format: Cell<u16>,
}

impl Chip {
    fn new(xid: u16, mac: [u8; 6], backup: [u8; 6]) -> Self {
        let mut bytes = vec![0u8; 0x2000];
        bytes[reg::TX_CONFIG as usize..][..4].copy_from_slice(&(u32::from(xid) << XID_SHIFT).to_le_bytes());
        bytes[reg::IDR0 as usize..][..6].copy_from_slice(&mac);
        bytes[reg::IDR_BACKUP as usize..][..6].copy_from_slice(&backup);
        bytes[reg::PHY_STATUS as usize..][..2].copy_from_slice(&(PHY_STATUS_LINK | PHY_STATUS_FULL_DUPLEX | PHY_STATUS_2500M).to_le_bytes());
        Self { bytes: RefCell::new(bytes), tx_polls: Cell::new(0), phy_reads: Cell::new(0), advertisement: Cell::new(0), bmcr: Cell::new(0), tx_format: Cell::new(7) }
    }
    fn get(&self, off: u32, len: usize) -> u64 {
        let mut le = [0u8; 8];
        le[..len].copy_from_slice(&self.bytes.borrow()[off as usize..][..len]);
        u64::from_le_bytes(le)
    }
    fn put(&self, off: u32, len: usize, v: u64) {
        let v = match off {
            reg::CHIP_CMD => {
                if v == u64::from(CMD_RESET) {
                    assert_ne!(self.get(reg::MISC, 4) & (1 << 19), 0, "gate before reset");
                    assert_eq!(self.get(reg::INT_CFG0, 1), 0, "single-vector mask before reset");
                } else if v & u64::from(CMD_RX_ENABLE) != 0 {
                    assert_eq!(self.get(reg::MISC, 4) & (1 << 19), 0, "ungate before RX enable");
                }
                v & !u64::from(CMD_RESET)
            }
            reg::TX_CONFIG => (v & !u64::from(XID_MASK << XID_SHIFT)) | (self.get(off, 4) & u64::from(XID_MASK << XID_SHIFT)),
            reg::MAC_OCP => {
                assert_eq!(((v as u32 & !OCP_FLAG) >> 15) & !1, 0xeb58);
                if v & u64::from(OCP_FLAG) != 0 { self.tx_format.set(v as u16); }
                u64::from(self.tx_format.get())
            }
            reg::GPHY_OCP => {
                let word = match ((v as u32 & !OCP_FLAG) >> 15) & !1 {
                    OCP_ADV_2500 => &self.advertisement,
                    OCP_BMCR => &self.bmcr,
                    other => panic!("unexpected PHY access to {other:#x}"),
                };
                if v & u64::from(OCP_FLAG) != 0 {
                    word.set(v as u16);
                    0
                } else { u64::from(OCP_FLAG) | u64::from(word.get()) }
            }
            reg::INTR_STATUS => 0,
            reg::PHY_STATUS => return,
            reg::TX_POLL => {
                self.tx_polls.set(self.tx_polls.get() + 1);
                0
            }
            _ => v,
        };
        self.bytes.borrow_mut()[off as usize..][..len].copy_from_slice(&v.to_le_bytes()[..len]);
    }
}

impl Mmio for &Chip {
    fn r8(&self, off: u32) -> u8 {
        self.get(off, 1) as u8
    }
    fn r16(&self, off: u32) -> u16 {
        if off == reg::PHY_STATUS {
            self.phy_reads.set(self.phy_reads.get() + 1);
        }
        self.get(off, 2) as u16
    }
    fn r32(&self, off: u32) -> u32 {
        self.get(off, 4) as u32
    }
    fn w8(&self, off: u32, v: u8) {
        self.put(off, 1, u64::from(v))
    }
    fn w16(&self, off: u32, v: u16) {
        self.put(off, 2, u64::from(v))
    }
    fn w32(&self, off: u32, v: u32) {
        self.put(off, 4, u64::from(v))
    }
}

struct Buf {
    bus: u64,
    bytes: RefCell<Vec<u8>>,
}

impl DmaMem for Buf {
    fn bus(&self) -> u64 {
        self.bus
    }
    fn len(&self) -> usize {
        self.bytes.borrow().len()
    }
    fn read(&self, off: usize, dst: &mut [u8]) {
        dst.copy_from_slice(&self.bytes.borrow()[off..off + dst.len()])
    }
    fn write(&self, off: usize, src: &[u8]) {
        self.bytes.borrow_mut()[off..off + src.len()].copy_from_slice(src)
    }
    fn r32(&self, off: usize) -> u32 {
        let mut le = [0u8; 4];
        self.read(off, &mut le);
        u32::from_le_bytes(le)
    }
    fn w32(&self, off: usize, v: u32) {
        self.write(off, &v.to_le_bytes())
    }
    fn r64(&self, off: usize) -> u64 {
        let mut le = [0u8; 8];
        self.read(off, &mut le);
        u64::from_le_bytes(le)
    }
    fn w64(&self, off: usize, v: u64) {
        self.write(off, &v.to_le_bytes())
    }
}

/// Buffers above 4 GiB, so both halves of a ring address are seen; refuses once `left`
/// buffers were handed out.
struct Dma {
    next_bus: u64,
    left: usize,
    live: Rc<Cell<i32>>,
}

impl Dma {
    fn new(left: usize) -> Self {
        Self { next_bus: 0x1_2340_0000, left, live: Rc::new(Cell::new(0)) }
    }
}

impl DmaAlloc for Dma {
    type Buf = Buf;
    fn alloc(&mut self, bytes: usize, _below_4g: bool) -> Result<Buf, HalError> {
        if self.left == 0 {
            return Err(HalError::OutOfMemory);
        }
        self.left -= 1;
        self.live.set(self.live.get() + 1);
        let bus = self.next_bus;
        self.next_bus += bytes.next_multiple_of(16384) as u64;
        Ok(Buf { bus, bytes: RefCell::new(vec![0u8; bytes]) })
    }
    fn free(&mut self, _buf: Buf) {
        self.live.set(self.live.get() - 1);
    }
}

/// Time passes only as the driver looks at it or waits.
struct Ticks(Cell<u64>);

impl Clock for Ticks {
    fn now_ns(&self) -> u64 {
        self.0.set(self.0.get() + 1_000);
        self.0.get()
    }
    fn wait(&self, ns: u64) {
        self.0.set(self.0.get() + ns);
    }
}

#[test]
fn r8125_register_offsets_match_literals() {
    let offsets = [
        (reg::IDR0, 0x00),
        (reg::MAR0, 0x08),
        (reg::TNPDS_LO, 0x20),
        (reg::TNPDS_HI, 0x24),
        (reg::CHIP_CMD, 0x37),
        (reg::INTR_MASK, 0x38),
        (reg::INTR_STATUS, 0x3C),
        (reg::TX_CONFIG, 0x40),
        (reg::RX_CONFIG, 0x44),
        (reg::CFG9346, 0x50),
        (reg::PHY_STATUS, 0x6C),
        (reg::TX_POLL, 0x90),
        (reg::GPHY_OCP, 0xB8),
        (reg::RX_MAX_SIZE, 0xDA),
        (reg::CPLUS_CMD, 0xE0),
        (reg::INTR_MITIGATE, 0xE2),
        (reg::RDSAR_LO, 0xE4),
        (reg::RDSAR_HI, 0xE8),
        (reg::IDR_BACKUP, 0x19E0),
    ];
    for (i, (name, literal)) in offsets.into_iter().enumerate() {
        assert_eq!(name, literal, "register {i} of the table moved");
    }
    assert_eq!((CMD_RESET, CMD_RX_ENABLE, CMD_TX_ENABLE), (0x10, 0x08, 0x04), "the command bits");
    assert_eq!(
        INTR_RX_OK | INTR_RX_ERR | INTR_TX_OK | INTR_TX_ERR | INTR_RX_DESC_UNAVAIL | INTR_LINK_CHG | INTR_SYS_ERR,
        INTR_ENABLED,
        "the interrupt mask is the seven status bits the driver knows"
    );
    assert_eq!(INTR_ENABLED, 0x803F);
    assert_eq!(TX_CONFIG_VALUE, 0x0300_0700, "DMA burst 7, interframe gap 3");
    assert_eq!(RX_CONFIG_VALUE, 0x4000_070E, "my address, multicast and broadcast; DMA burst 7; fetch 8");
    assert_eq!((CFG9346_UNLOCK, CFG9346_LOCK), (0xC0, 0x00));
    assert_eq!((OCP_BMCR, OCP_ADV_2500, ADV_2500_FULL), (0xA400, 0xA5D4, 0x80), "standard PHY register 0, and the 2.5 Gb/s advertisement");
    assert_eq!((PHY_STATUS_FULL_DUPLEX, PHY_STATUS_LINK, PHY_STATUS_10M, PHY_STATUS_100M, PHY_STATUS_1000M, PHY_STATUS_2500M), (1, 2, 4, 8, 16, 1024));
    assert_eq!(MMIO_LEN, 0x19E6, "the mapped block reaches the backup station address");
}

#[test]
fn r8125_desc_layout_and_ring_end() {
    assert_eq!((size_of::<Desc>(), offset_of!(Desc, opts1), offset_of!(Desc, opts2), offset_of!(Desc, addr)), (16, 0, 4, 8), "the descriptor is the device's 16 bytes");
    let desc = Desc { opts1: 0x8000_0800, opts2: 0x1122_3344, addr: 0x0102_0304_0506_0708 };
    let bytes = desc.to_le_bytes();
    assert_eq!(bytes, [0x00, 0x08, 0x00, 0x80, 0x44, 0x33, 0x22, 0x11, 8, 7, 6, 5, 4, 3, 2, 1], "little-endian on the wire");
    assert_eq!(Desc::from_le_bytes(bytes), desc, "the bytes read back as the descriptor");
    assert_eq!((DESC_OWN, RING_END, FIRST_FRAG, LAST_FRAG, RX_RES), (1 << 31, 1 << 30, 1 << 29, 1 << 28, 1 << 21));

    let chip = Chip::new(0x641, MAC, MAC);
    let mut dma = Dma::new(4);
    let mut nic = Nic::start(&chip, &mut dma, &Ticks(Cell::new(0))).expect("a known chip with a station address starts");
    assert_eq!(dma.live.get(), 4, "two rings and two buffer areas");
    assert_eq!((nic.mac(), nic.link()), (MAC, Link { up: true, mbps: 2500, full_duplex: true }));
    for slot in 0..RING_LEN {
        let d = slot * DESC_LEN;
        let end = if slot == RING_LEN - 1 { RING_END } else { 0 };
        assert_eq!(nic.rx_ring.r32(d), DESC_OWN | end | 2048, "receive descriptor {slot} is the device's, with a 2048-byte buffer");
        assert_eq!(nic.rx_ring.r64(d + 8), nic.rx_bufs.bus() + (slot * BUF_LEN) as u64, "receive descriptor {slot} names its own buffer");
        assert_eq!(nic.tx_ring.r32(d), end, "transmit descriptor {slot} is the driver's");
        assert_eq!(nic.tx_ring.r64(d + 8), nic.tx_bufs.bus() + (slot * BUF_LEN) as u64, "transmit descriptor {slot} names its own buffer");
    }
    assert_eq!(chip.get(reg::TNPDS_LO, 8), nic.tx_ring.bus(), "the transmit ring address, both halves");
    assert_eq!(chip.get(reg::RDSAR_LO, 8), nic.rx_ring.bus(), "the receive ring address, both halves");
    assert_eq!(chip.get(reg::INTR_MASK, 4), u64::from(INTR_ENABLED), "interrupts are on last");
    assert_eq!(chip.get(reg::CHIP_CMD, 1), u64::from(CMD_RX_ENABLE | CMD_TX_ENABLE));
    assert_eq!((chip.get(reg::RX_MAX_SIZE, 2), chip.get(reg::CFG9346, 1), chip.get(reg::MAR0, 8)), (1522, 0, u64::MAX), "frame limit, lock, multicast filter");
    assert_eq!(chip.get(reg::TX_CONFIG, 4), u64::from(TX_CONFIG_VALUE | 0x641 << XID_SHIFT), "the identity bits stay as the chip has them");

    // A short frame goes out padded to 60 bytes, in the descriptor after the last one sent.
    for round in 0..RING_LEN + 1 {
        let slot = round % RING_LEN;
        assert!(nic.send(&[0xAB; 42]), "frame {round} is taken");
        let opts1 = nic.tx_ring.r32(slot * DESC_LEN);
        assert_eq!(opts1, DESC_OWN | FIRST_FRAG | LAST_FRAG | if slot == RING_LEN - 1 { RING_END } else { 0 } | 60, "frame {round} is one whole 60-byte frame in descriptor {slot}");
        let mut sent = [0xFFu8; 60];
        nic.tx_bufs.read(slot * BUF_LEN, &mut sent);
        assert!(sent[..42] == [0xAB; 42] && sent[42..] == [0; 18], "frame {round} is padded with zeros");
        assert!(!nic.tx_idle(), "the device holds frame {round}");
        nic.tx_ring.w32(slot * DESC_LEN, opts1 & !DESC_OWN); // the device sent it
        assert!(nic.tx_idle(), "frame {round} came back");
    }
    assert_eq!(chip.tx_polls.get(), RING_LEN as u32 + 1, "one transmit poll per frame");
    assert!(!nic.send(&[]) && !nic.send(&[0; ETH_MAX_FRAME + 1]), "an empty or oversized frame is refused");
}

#[test]
fn r8125_timed_rx_drain_and_tx_pressure_have_independent_masks() {
    let chip = Chip::new(0x641, MAC, MAC);
    let ticks = Ticks(Cell::new(0));
    let mut nic = Nic::start(&chip, &mut Dma::new(4), &ticks).unwrap();
    let mask = || chip.get(reg::INTR_MASK, 4) as u32;
    nic.enable_moderation();
    assert_eq!(mask(), INTR_ENABLED & !INTR_TX_OK);
    let reads = chip.phy_reads.get();
    chip.bytes.borrow_mut()[reg::INTR_STATUS as usize] = INTR_RX_OK as u8;
    assert_eq!(nic.recv(&mut [0; 64]), None);
    assert_eq!(nic.take_events(), INTR_RX_OK);
    assert_eq!(nic.recv(&mut [0; 64]), None);
    assert_eq!(chip.phy_reads.get(), reads);
    nic.moderate_rx(true);
    assert_eq!(mask(), INTR_ENABLED & !(INTR_TX_OK | INTR_RX_OK));
    for i in 0..RING_LEN {
        assert!(nic.send(&[0xAA; 64]));
        if i < RING_LEN * 7 / 8 {
            assert_eq!(mask() & INTR_TX_OK, 0);
        }
    }
    assert!(!nic.send(&[0xBB; 64]));
    assert_eq!(mask(), INTR_ENABLED & !INTR_RX_OK);
    nic.moderate_rx(false);
    assert_eq!(mask(), INTR_ENABLED);
    nic.tx_ring.w32(0, 0);
    assert!(!nic.tx_idle());
    assert_eq!(mask(), INTR_ENABLED, "reclaiming a single slot retains the TX wake");
    nic.moderate_rx(true);
    for slot in 1..RING_LEN {
        nic.tx_ring.w32(slot * DESC_LEN, 0);
    }
    assert!(nic.tx_idle());
    assert_eq!(mask(), INTR_ENABLED & !(INTR_TX_OK | INTR_RX_OK));
    nic.moderate_rx(false);
    assert_eq!(mask(), INTR_ENABLED & !INTR_TX_OK);
    assert!(nic.send(&[0xCC; 64]));
    nic.stop(&ticks).unwrap();
    nic.moderate_rx(false);
    assert_eq!(mask(), 0);
}

#[test]
fn link_up_resumes_the_owned_rings_without_resetting_them() {
    let chip = Chip::new(0x641, MAC, MAC);
    let mut nic = Nic::start(&chip, &mut Dma::new(4), &Ticks(Cell::new(0))).unwrap();
    assert!(nic.mac_state().rings_match);
    assert!(nic.send(&[1; 60]));
    let link_event = || {
        chip.put(reg::CHIP_CMD, 1, 0);
        chip.bytes.borrow_mut()[reg::INTR_STATUS as usize] = INTR_LINK_CHG as u8;
    };
    link_event();
    assert_eq!(nic.recv(&mut [0; 64]), None);
    assert_eq!(nic.take_events(), INTR_LINK_CHG);
    assert_eq!(nic.queue_status(), (1, 0, CMD_RX_ENABLE | CMD_TX_ENABLE, 0));
    assert_eq!(chip.tx_polls.get(), 2, "kick the descriptor queued before link-up");
    assert_eq!(chip.get(reg::CFG9346, 1), 0);
    chip.put(reg::RDSAR_LO, 4, chip.get(reg::RDSAR_LO, 4) ^ 0x1000);
    link_event();
    assert_eq!(nic.recv(&mut [0; 64]), None);
    assert_eq!(chip.get(reg::CHIP_CMD, 1), 0, "never enable DMA with a different ring");
    assert_eq!(chip.tx_polls.get(), 2);
}

#[test]
fn r8125_start_refuses_unknown_xid_and_bad_mac() {
    let clock = Ticks(Cell::new(0));
    let start = |chip: &Chip, buffers: usize| {
        let mut dma = Dma::new(buffers);
        let live = dma.live.clone();
        (Nic::start(chip, &mut dma, &clock).map(|nic| nic.mac()), live.get())
    };

    let unknown = Chip::new(0x688, MAC, MAC);
    assert_eq!(start(&unknown, 4), (Err(HalError::Unsupported), 0), "a chip outside the list is not driven");
    assert_eq!(xid(&&unknown), 0x688, "the refused chip can be named");
    assert_eq!(unknown.get(reg::CHIP_CMD, 1), 0, "a refused chip is not touched");

    for (bad, what) in [([0u8; 6], "all zero"), ([0x01, 0, 0x5E, 0, 0, 1], "multicast"), ([0xFF; 6], "broadcast")] {
        let chip = Chip::new(0x609, bad, bad);
        assert_eq!(start(&chip, 4), (Err(HalError::Corrupt), 0), "a station address that is {what} and no backup: no start, no memory kept");
        assert_eq!((chip.get(reg::CHIP_CMD, 1), chip.get(reg::INTR_MASK, 4), chip.get(reg::CFG9346, 1)), (0, 0, 0), "the refused chip is silent and locked");
    }

    let from_backup = Chip::new(0x609, [0; 6], MAC);
    assert_eq!(start(&from_backup, 4), (Ok(MAC), 4), "a chip without a station address takes its factory one");
    assert_eq!(from_backup.get(reg::IDR0, 6), from_backup.get(reg::IDR_BACKUP, 6), "the factory address is the one the chip filters on");

    let good = Chip::new(0x641, MAC, [0; 6]);
    assert_eq!(start(&good, 3), (Err(HalError::OutOfMemory), 0), "when the fourth buffer is refused, the three taken go back");
    assert_eq!(good.get(reg::CHIP_CMD, 1), 0, "and neither direction was switched on");

    // A chip that never finishes its reset: bounded, then refused.
    let stuck = Chip::new(0x641, MAC, MAC);
    struct Stuck<'a>(&'a Chip);
    impl Mmio for Stuck<'_> {
        fn r8(&self, off: u32) -> u8 {
            if off == reg::CHIP_CMD {
                CMD_RESET
            } else {
                (&self.0).r8(off)
            }
        }
        fn r16(&self, off: u32) -> u16 {
            (&self.0).r16(off)
        }
        fn r32(&self, off: u32) -> u32 {
            (&self.0).r32(off)
        }
        fn w8(&self, off: u32, v: u8) {
            (&self.0).w8(off, v)
        }
        fn w16(&self, off: u32, v: u16) {
            (&self.0).w16(off, v)
        }
        fn w32(&self, off: u32, v: u32) {
            (&self.0).w32(off, v)
        }
    }
    let before = clock.0.get();
    let mut dma = Dma::new(4);
    assert_eq!(Nic::start(Stuck(&stuck), &mut dma, &clock).err(), Some(HalError::Io), "a reset that does not end is an error");
    assert!(clock.0.get() - before >= RESET_NS && clock.0.get() - before < 2 * RESET_NS, "the reset wait is bounded at 100 ms");
    assert_eq!(dma.live.get(), 0, "no memory was taken for it");
}

#[test]
fn r8127_10gbe_xid_phy_adv_rxdv_ungate_and_adt_mac() {
    let chip = Chip::new(0x6C9, [0; 6], [0; 6]);
    chip.bytes.borrow_mut()[0x6c..0x6e].copy_from_slice(&0x2003u16.to_le_bytes());
    chip.put(0x34, 1, 0xff);
    chip.put(0xd8, 1, 0x82);
    chip.put(0xe0, 2, 0x60);
    chip.put(0xf0, 4, 0x80);
    chip.advertisement.set(2);
    let mut dma = Dma::new(4);
    let mut nic = Nic::start_with_mac(&chip, &mut dma, &Ticks(Cell::new(0)), Some(MAC)).unwrap();
    assert_eq!(nic.chip_kind(), ChipKind::R8127);
    assert_eq!(nic.link(), Link { up: true, mbps: 10000, full_duplex: true });
    assert_eq!((read_mac(&&chip, 0), NetDevice::mac(&nic)), (MAC, MAC));
    assert_eq!(NetDevice::link(&nic), NetLink { up: true, speed_mbps: 10000, full_duplex: true });
    assert_eq!(chip.advertisement.get(), 0x1182, "advertise all three multigig speeds; retain unrelated bits");
    assert_eq!((chip.get(0xd8, 1), chip.tx_format.get(), chip.get(0xe0, 2)), (0x80, 4, 0), "legacy descriptors and raw frames");
    assert_eq!((chip.get(0x34, 1), chip.get(0xec, 1), chip.get(0xf0, 4)), (0, 0x3b, 0x80));
    assert_eq!((nic.tx_ring.bus() % 16384, nic.rx_ring.bus() % 16384), (0, 0));

    let frame = [0x5a; 100];
    assert!(NetDevice::send(&mut nic, &frame));
    assert!(!NetDevice::tx_idle(&mut nic));
    let mut wire = [0; 100];
    let tx_len = nic.tx_ring.r32(0) & RX_LEN_MASK;
    assert_eq!(tx_len as usize, wire.len());
    nic.tx_bufs.read(0, &mut wire);
    nic.tx_ring.w32(0, nic.tx_ring.r32(0) & !DESC_OWN);
    nic.rx_bufs.write(0, &wire);
    nic.rx_ring.w32(0, FIRST_FRAG | LAST_FRAG | (tx_len + 4));
    let mut received = [0; 104];
    assert_eq!(NetDevice::recv(&mut nic, &mut received), Some(100));
    assert_eq!(&received[..100], &frame);
    assert!(NetDevice::tx_idle(&mut nic));
    assert_eq!(NetDevice::rx_bad(&nic), 0);
}

#[test]
fn r8126_5gbe_link_and_existing_r8125_regressions() {
    let chip = Chip::new(0x649, MAC, [0; 6]);
    chip.bytes.borrow_mut()[0x6c..0x6e].copy_from_slice(&0x1003u16.to_le_bytes());
    chip.advertisement.set(ADV_10000_FULL);
    let ticks = Ticks(Cell::new(0));
    let nic = Nic::start_with_mac(&chip, &mut Dma::new(4), &ticks, Some([0xff; 6])).unwrap();
    assert_eq!((nic.chip_kind(), nic.mac(), nic.link().mbps), (ChipKind::R8126, MAC, 5000));
    assert_eq!(chip.advertisement.get(), 0x0180, "offer only 2.5G and 5G");
    assert_ne!(chip.bmcr.get() & BMCR_RESTART_AUTONEG, 0);
    for id in XID_ACCEPTED { assert_eq!(ChipKind::from_xid(id), Some(ChipKind::R8125)); }
    for id in [0x649, 0x64A, 0x64B] { assert_eq!(ChipKind::from_xid(id), Some(ChipKind::R8126)); }
    for id in XID_RTL8127 { assert_eq!(ChipKind::from_xid(id), Some(ChipKind::R8127)); }
    assert_eq!(ChipKind::from_xid(0x688), None);

    let other = Chip::new(0x641, MAC, MAC);
    let mut dma = Dma::new(4);
    dma.next_bus += 1;
    assert_eq!(Nic::start(&other, &mut dma, &ticks).err(), Some(HalError::UnalignedAddress));
    assert_eq!((dma.live.get(), other.get(reg::CHIP_CMD, 1)), (0, 0));
}
