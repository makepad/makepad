//! Host mock-MMIO/DMA/Clock unit tests for `makepad-os-driver-intel-nic`.

use crate::regs::{
    e1000e_reg, igc_reg, E1000eRxDesc, E1000eTxDesc, IgcRxWbDesc, IgcTxDesc, CTRL, CTRL_EXT,
    CTRL_EXT_DRV_LOAD, CTRL_EXT_IAME, CTRL_RST, DESC_LEN, E1000_RXD_STAT_DD, E1000_RXD_STAT_EOP,
    E1000_TXD_CMD_EOP, E1000_TXD_CMD_IFCS, E1000_TXD_CMD_RS, E1000_TXD_STAT_DD, EERD_ADDR_SHIFT,
    EERD_DATA_SHIFT, EERD_DONE, EERD_E1000E, EERD_START, EXTCNF_CTRL, EXTCNF_CTRL_SWFLAG,
    IGC_RXD_STAT_DD, IGC_RXD_STAT_EOP, IGC_STATUS_SPEED_2500, IGC_TXD_STAT_DD, RAH0, RAH_AV, RAL0,
    RCTL, RCTL_EN, STATUS, STATUS_FD, STATUS_LU, STATUS_SPEED_SHIFT, SWSM, SWSM_SMBI, TCTL,
    TCTL_EN, TIPG, TIPG_DEFAULT,
};
use crate::{
    lookup_device, IntelFamily, IntelNic, IrqEvents, LinkStatus, BUF_BYTES, DEVICES, MAX_FRAME,
    MIN_FRAME, RING_LEN, VENDOR_INTEL,
};
use core::cell::{Cell, RefCell};
use makepad_os_core::driver::{
    parse_driver_manifest, verify_driver_safety, DriverCap, DriverExecutionMode, HardwareMatch,
    LoadStage, SandboxPolicy,
};
use makepad_os_core::drv::{Clock, DmaAlloc, DmaMem, Mmio};
use makepad_os_core::hal::HalError;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::vec;
use std::vec::Vec;

const TEST_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];

/// Mock BAR0 MMIO modeling `igc` and `e1000e` register semantics.
struct MockChip {
    family: IntelFamily,
    regs: RefCell<BTreeMap<u32, u32>>,
    eeprom: [u16; 4],
    stuck_reset: bool,
    stuck_rxdctl: bool,
    stuck_txdctl: bool,
    swflag_busy_reads: Cell<u32>,
    swflag_acquired: Cell<bool>,
    swflag_released: Cell<bool>,
    touched_discrete_msix: Cell<bool>,
    status_reads: Cell<u32>,
}

impl MockChip {
    fn new(family: IntelFamily, mac_in_ral: Option<[u8; 6]>, eeprom_mac: [u8; 6]) -> Self {
        let mut regs = BTreeMap::new();
        if let Some(mac) = mac_in_ral {
            regs.insert(RAL0, u32::from_le_bytes([mac[0], mac[1], mac[2], mac[3]]));
            regs.insert(RAH0, u32::from(u16::from_le_bytes([mac[4], mac[5]])) | RAH_AV);
        }
        let eeprom = [
            u16::from_le_bytes([eeprom_mac[0], eeprom_mac[1]]),
            u16::from_le_bytes([eeprom_mac[2], eeprom_mac[3]]),
            u16::from_le_bytes([eeprom_mac[4], eeprom_mac[5]]),
            0,
        ];
        Self {
            family,
            regs: RefCell::new(regs),
            eeprom,
            stuck_reset: false,
            stuck_rxdctl: false,
            stuck_txdctl: false,
            swflag_busy_reads: Cell::new(0),
            swflag_acquired: Cell::new(false),
            swflag_released: Cell::new(false),
            touched_discrete_msix: Cell::new(false),
            status_reads: Cell::new(0),
        }
    }

    fn set_reg(&self, off: u32, v: u32) {
        self.regs.borrow_mut().insert(off, v);
    }

    fn reg(&self, off: u32) -> u32 {
        self.regs.borrow().get(&off).copied().unwrap_or(0)
    }
}

impl Mmio for &MockChip {
    fn r8(&self, off: u32) -> u8 {
        (self.r32(off & !3) >> ((off & 3) * 8)) as u8
    }

    fn r16(&self, off: u32) -> u16 {
        (self.r32(off & !3) >> ((off & 2) * 8)) as u16
    }

    fn r32(&self, off: u32) -> u32 {
        if off == STATUS {
            self.status_reads.set(self.status_reads.get() + 1);
        }
        if self.family == IntelFamily::E1000ePch
            && matches!(
                off,
                e1000e_reg::EIAC | e1000e_reg::IAM | e1000e_reg::IVAR | e1000e_reg::EITR0
            )
        {
            self.touched_discrete_msix.set(true);
        }
        let v = self.reg(off);
        match (self.family, off) {
            // Reading SWSM on 82574L atomically claims SMBI if it was 0.
            (IntelFamily::E1000eDiscrete, SWSM) => {
                if (v & SWSM_SMBI) == 0 {
                    self.set_reg(SWSM, v | SWSM_SMBI);
                }
                v
            }
            // Reading ICR on e1000e returns pending bits (W1C clears explicitly too).
            (IntelFamily::E1000eDiscrete | IntelFamily::E1000ePch, e1000e_reg::ICR) => v,
            _ => v,
        }
    }

    fn w8(&self, off: u32, v: u8) {
        let shift = (off & 3) * 8;
        let old = self.reg(off & !3);
        self.w32(off & !3, (old & !(0xFF << shift)) | (u32::from(v) << shift));
    }

    fn w16(&self, off: u32, v: u16) {
        let shift = (off & 2) * 8;
        let old = self.reg(off & !3);
        self.w32(off & !3, (old & !(0xFFFF << shift)) | (u32::from(v) << shift));
    }

    fn w32(&self, off: u32, v: u32) {
        if self.family == IntelFamily::E1000ePch
            && matches!(
                off,
                e1000e_reg::EIAC | e1000e_reg::IAM | e1000e_reg::IVAR | e1000e_reg::EITR0
            )
        {
            self.touched_discrete_msix.set(true);
        }

        match off {
            CTRL => {
                if (v & CTRL_RST) != 0 {
                    if self.stuck_reset {
                        self.set_reg(CTRL, v);
                    } else {
                        // Reset clears CTRL_RST and clears RAL0/RAH0 (driver must restore!).
                        self.set_reg(CTRL, v & !CTRL_RST);
                        self.set_reg(RAL0, 0);
                        self.set_reg(RAH0, 0);
                    }
                } else {
                    self.set_reg(CTRL, v);
                }
            }
            EERD_E1000E | crate::regs::EERD_IGC => {
                if (v & EERD_START) != 0 {
                    let addr = ((v >> EERD_ADDR_SHIFT) & 0xFF) as usize;
                    let word = self.eeprom.get(addr).copied().unwrap_or(0);
                    self.set_reg(off, EERD_DONE | (u32::from(word) << EERD_DATA_SHIFT));
                } else {
                    self.set_reg(off, v);
                }
            }
            EXTCNF_CTRL => {
                if (v & EXTCNF_CTRL_SWFLAG) != 0 {
                    let rem = self.swflag_busy_reads.get();
                    if rem > 0 {
                        self.swflag_busy_reads.set(rem - 1);
                        self.set_reg(EXTCNF_CTRL, v & !EXTCNF_CTRL_SWFLAG);
                    } else {
                        self.swflag_acquired.set(true);
                        self.set_reg(EXTCNF_CTRL, v);
                    }
                } else {
                    if self.swflag_acquired.get() {
                        self.swflag_released.set(true);
                    }
                    self.set_reg(EXTCNF_CTRL, v);
                }
            }
            igc_reg::RXDCTL0 if self.family == IntelFamily::Igc => {
                if self.stuck_rxdctl {
                    self.set_reg(off, v & !igc_reg::RXDCTL_ENABLE);
                } else {
                    self.set_reg(off, v);
                }
            }
            igc_reg::TXDCTL0 if self.family == IntelFamily::Igc => {
                if self.stuck_txdctl {
                    self.set_reg(off, v & !igc_reg::TXDCTL_ENABLE);
                } else {
                    self.set_reg(off, v);
                }
            }
            igc_reg::EIMC if self.family == IntelFamily::Igc => {
                self.set_reg(off, v);
                let cur = self.reg(igc_reg::EIMS);
                self.set_reg(igc_reg::EIMS, cur & !v);
            }
            igc_reg::EIMS if self.family == IntelFamily::Igc => {
                let cur = self.reg(igc_reg::EIMS);
                self.set_reg(igc_reg::EIMS, cur | v);
            }
            igc_reg::EICR if self.family == IntelFamily::Igc => {
                let cur = self.reg(igc_reg::EICR);
                self.set_reg(igc_reg::EICR, cur & !v);
            }
            igc_reg::IMC if self.family == IntelFamily::Igc => {
                self.set_reg(off, v);
                let cur = self.reg(igc_reg::IMS);
                self.set_reg(igc_reg::IMS, cur & !v);
            }
            igc_reg::IMS if self.family == IntelFamily::Igc => {
                let cur = self.reg(igc_reg::IMS);
                self.set_reg(igc_reg::IMS, cur | v);
            }
            igc_reg::ICR if self.family == IntelFamily::Igc => {
                let cur = self.reg(igc_reg::ICR);
                self.set_reg(igc_reg::ICR, cur & !v);
            }
            e1000e_reg::IMC if self.family != IntelFamily::Igc => {
                self.set_reg(off, v);
                let cur = self.reg(e1000e_reg::IMS);
                self.set_reg(e1000e_reg::IMS, cur & !v);
            }
            e1000e_reg::IMS if self.family != IntelFamily::Igc => {
                let cur = self.reg(e1000e_reg::IMS);
                self.set_reg(e1000e_reg::IMS, cur | v);
            }
            e1000e_reg::ICR if self.family != IntelFamily::Igc => {
                let cur = self.reg(e1000e_reg::ICR);
                self.set_reg(e1000e_reg::ICR, cur & !v);
            }
            _ => self.set_reg(off, v),
        }
    }
}

#[derive(Clone)]
struct MockBuf {
    bus: u64,
    bytes: Rc<RefCell<Vec<u8>>>,
}

impl DmaMem for MockBuf {
    fn bus(&self) -> u64 {
        self.bus
    }

    fn len(&self) -> usize {
        self.bytes.borrow().len()
    }

    fn read(&self, off: usize, dst: &mut [u8]) {
        dst.copy_from_slice(&self.bytes.borrow()[off..off + dst.len()]);
    }

    fn write(&self, off: usize, src: &[u8]) {
        self.bytes.borrow_mut()[off..off + src.len()].copy_from_slice(src);
    }

    fn r32(&self, off: usize) -> u32 {
        let mut le = [0u8; 4];
        self.read(off, &mut le);
        u32::from_le_bytes(le)
    }

    fn w32(&self, off: usize, v: u32) {
        self.write(off, &v.to_le_bytes());
    }

    fn r64(&self, off: usize) -> u64 {
        let mut le = [0u8; 8];
        self.read(off, &mut le);
        u64::from_le_bytes(le)
    }

    fn w64(&self, off: usize, v: u64) {
        self.write(off, &v.to_le_bytes());
    }
}

struct MockDma {
    next_bus: u64,
    remaining: usize,
    live: Rc<Cell<usize>>,
    bufs: Vec<MockBuf>,
}

impl MockDma {
    fn new(limit: usize) -> Self {
        // Place DMA buffers above 4 GiB to exercise both LO and HI ring address registers.
        Self {
            next_bus: 0x1_8000_0000,
            remaining: limit,
            live: Rc::new(Cell::new(0)),
            bufs: Vec::new(),
        }
    }
}

impl DmaAlloc for MockDma {
    type Buf = MockBuf;

    fn alloc(&mut self, bytes: usize, _below_4g: bool) -> Result<MockBuf, HalError> {
        if self.remaining == 0 {
            return Err(HalError::OutOfMemory);
        }
        self.remaining -= 1;
        self.live.set(self.live.get() + 1);
        let bus = self.next_bus;
        self.next_bus += bytes.next_multiple_of(4096) as u64;
        let buf = MockBuf { bus, bytes: Rc::new(RefCell::new(vec![0u8; bytes])) };
        self.bufs.push(buf.clone());
        Ok(buf)
    }

    fn free(&mut self, _buf: MockBuf) {
        self.live.set(self.live.get().saturating_sub(1));
    }
}

struct FakeClock(Cell<u64>);

impl FakeClock {
    fn new() -> Self {
        Self(Cell::new(0))
    }
}

impl Clock for FakeClock {
    fn now_ns(&self) -> u64 {
        let t = self.0.get() + 1_000;
        self.0.set(t);
        t
    }

    fn wait(&self, ns: u64) {
        self.0.set(self.0.get() + ns);
    }
}

#[test]
fn driver_manifest_parses_and_covers_igc_and_e1000e() {
    let raw = include_str!("../driver.toml");
    let manifest =
        parse_driver_manifest(raw, "/drivers/intel_nic").expect("driver.toml must parse cleanly");
    assert_eq!(manifest.name, "intel_nic");
    assert_eq!(manifest.version, "0.1.0");
    assert_eq!(manifest.root_src, "/drivers/intel_nic/src/lib.rs");
    assert_eq!(manifest.entry_probe, "intel_nic_probe");
    assert_eq!(manifest.entry_remove.as_deref(), Some("intel_nic_remove"));
    assert_eq!(manifest.load_stage, LoadStage::Boot);
    assert!(!manifest.allow_unsafe);
    assert!(manifest.matches.contains(&HardwareMatch::PciClass { class: 0x02, subclass: 0x00 }));
    for cap in [DriverCap::Pci, DriverCap::Mmio, DriverCap::Dma, DriverCap::Irq, DriverCap::Network]
    {
        assert!(manifest.has_cap(cap), "missing capability {cap:?}");
    }

    // Spot-check canonical I225-V, I226-V, 82574L, and I219-V IDs in both manifest and table.
    for (dev_id, expected_family) in [
        (0x15F3, IntelFamily::Igc),
        (0x125C, IntelFamily::Igc),
        (0x10D3, IntelFamily::E1000eDiscrete),
        (0x15B8, IntelFamily::E1000ePch),
    ] {
        assert!(
            manifest.matches_device(&HardwareMatch::PciId { vendor: VENDOR_INTEL, device: dev_id }),
            "manifest missing 8086:{dev_id:04x}"
        );
        let spec = lookup_device(VENDOR_INTEL, dev_id).expect("table missing device");
        assert_eq!(spec.family, expected_family);
    }
    assert!(lookup_device(0x10EC, 0x8125).is_none());

    // Every entry in `DEVICES` must be listed in `driver.toml`.
    for dev in DEVICES {
        assert!(
            manifest
                .matches_device(&HardwareMatch::PciId { vendor: VENDOR_INTEL, device: dev.device_id }),
            "driver.toml missing 8086:{:04x}",
            dev.device_id
        );
    }

    // All driver runtime sources must pass the safe-Rust sandbox scanner under EnforceSafe.
    let sources: [(&str, &[u8]); 4] = [
        ("src/lib.rs", include_bytes!("lib.rs")),
        ("src/regs.rs", include_bytes!("regs.rs")),
        ("src/igc.rs", include_bytes!("igc.rs")),
        ("src/e1000e.rs", include_bytes!("e1000e.rs")),
    ];
    assert_eq!(
        verify_driver_safety(SandboxPolicy::EnforceSafe, &manifest, &sources),
        Ok(DriverExecutionMode::SandboxedSafe)
    );
}

#[test]
fn igc_i225_i226_init_tx_rx_wraparound_and_halt() {
    let spec = lookup_device(VENDOR_INTEL, 0x125C).expect("I226-V");
    let chip = MockChip::new(IntelFamily::Igc, Some(TEST_MAC), [0; 6]);
    chip.set_reg(STATUS, STATUS_LU | STATUS_FD | (2 << STATUS_SPEED_SHIFT) | IGC_STATUS_SPEED_2500);

    let mut dma = MockDma::new(4);
    let clock = FakeClock::new();
    let mut nic = IntelNic::start(spec, &chip, &mut dma, &clock).expect("igc start");

    assert_eq!(dma.live.get(), 4);
    assert_eq!(nic.mac(), TEST_MAC);
    assert_eq!(nic.link(), LinkStatus { up: true, full_duplex: true, speed_mbps: 2500 });
    assert_ne!(chip.reg(CTRL_EXT) & CTRL_EXT_DRV_LOAD, 0);
    assert_ne!(chip.reg(RCTL) & RCTL_EN, 0);
    assert_ne!(chip.reg(TCTL) & TCTL_EN, 0);
    assert_ne!(chip.reg(igc_reg::RXDCTL0) & igc_reg::RXDCTL_ENABLE, 0);
    assert_ne!(chip.reg(igc_reg::TXDCTL0) & igc_reg::TXDCTL_ENABLE, 0);
    assert_eq!(chip.reg(igc_reg::RDT0), (RING_LEN - 1) as u32);
    assert_eq!(chip.reg(igc_reg::TDT0), 0);
    assert_eq!(chip.reg(igc_reg::IVAR0), igc_reg::IVAR0_RX0_VEC0);
    assert_eq!(chip.reg(0x1680), 64 << 2, "EITR0 interval with LLI disabled");
    assert_eq!(chip.reg(igc_reg::IVAR_MISC), igc_reg::IVAR_MISC_OTHER_VEC0);
    assert_eq!(chip.reg(igc_reg::EIMS), igc_reg::EIMS_ENABLE);
    assert_eq!(chip.reg(igc_reg::EIAC), 0);
    assert_eq!(chip.reg(igc_reg::IAM), 0);
    assert_eq!(
        u64::from(chip.reg(igc_reg::TDBAL0)) | (u64::from(chip.reg(igc_reg::TDBAH0)) << 32),
        dma.bufs[0].bus()
    );
    assert_eq!(
        u64::from(chip.reg(igc_reg::RDBAL0)) | (u64::from(chip.reg(igc_reg::RDBAH0)) << 32),
        dma.bufs[1].bus()
    );

    let (tx_ring, rx_ring, tx_bufs, rx_bufs) =
        (&dma.bufs[0], &dma.bufs[1], &dma.bufs[2], &dma.bufs[3]);

    // 300-frame TX + RX wraparound (verifies TDT0 and RDT0 wrap modulo 256).
    let mut rx_out = [0u8; 1600];
    for round in 0..300usize {
        let slot = round % RING_LEN;
        let payload = [(round & 0xFF) as u8; 64];
        assert!(nic.send(&payload), "tx round {round}");
        assert_eq!(chip.reg(igc_reg::TDT0), ((round + 1) % RING_LEN) as u32);
        assert!(!nic.tx_idle());

        let mut raw_desc = [0u8; DESC_LEN];
        tx_ring.read(slot * DESC_LEN, &mut raw_desc);
        let td = IgcTxDesc::from_le_bytes(raw_desc);
        assert_eq!(td.buf_addr, tx_bufs.bus() + (slot * BUF_BYTES) as u64);
        assert_eq!(td.olinfo_status, 64 << 14);
        // Simulate hardware completion (DD=1).
        tx_ring.w32(slot * DESC_LEN + 12, td.olinfo_status | IGC_TXD_STAT_DD);
        assert!(nic.tx_idle());

        // Simulate hardware RX write-back on the same slot.
        rx_bufs.write(slot * BUF_BYTES, &payload);
        rx_ring.w32(slot * DESC_LEN + 8, IGC_RXD_STAT_DD | IGC_RXD_STAT_EOP);
        rx_ring.w32(slot * DESC_LEN + 12, payload.len() as u32);
        let mut raw_rx = [0u8; DESC_LEN];
        rx_ring.read(slot * DESC_LEN, &mut raw_rx);
        let wb = IgcRxWbDesc::from_le_bytes(raw_rx);
        assert_eq!(wb.pkt_len as usize, payload.len());

        let got = nic.recv(&mut rx_out).expect("rx frame");
        assert_eq!(got, payload.len());
        assert_eq!(&rx_out[..got], &payload);
        assert_eq!(chip.reg(igc_reg::RDT0), slot as u32);
    }
    assert_eq!(chip.reg(igc_reg::TDT0), (300 % RING_LEN) as u32);
    assert_eq!(chip.reg(igc_reg::RDT0), (299 % RING_LEN) as u32);
    assert!(!nic.send(&[]) && !nic.send(&[0u8; MAX_FRAME + 1]));

    // Bad-CRC RX frame at slot 44 -> dropped and rx_bad incremented, followed by empty ring.
    let bad_slot = 300 % RING_LEN;
    rx_ring.w32(bad_slot * DESC_LEN + 8, IGC_RXD_STAT_DD | IGC_RXD_STAT_EOP | (1 << 31));
    rx_ring.w32(bad_slot * DESC_LEN + 12, 64);
    assert_eq!(nic.recv(&mut rx_out), None);
    assert_eq!(nic.rx_bad(), 1);
    assert_eq!(chip.reg(igc_reg::RDT0), bad_slot as u32);

    // Check link speeds (1000 / 100 / 10 / down) and EICR/ICR event reporting.
    chip.set_reg(STATUS, STATUS_LU | STATUS_FD | (2 << STATUS_SPEED_SHIFT));
    assert_eq!(nic.link().speed_mbps, 1000);
    chip.set_reg(STATUS, STATUS_LU | (1 << STATUS_SPEED_SHIFT));
    assert_eq!(nic.link(), LinkStatus { up: true, full_duplex: false, speed_mbps: 100 });
    chip.set_reg(STATUS, 0);
    assert_eq!(nic.link(), LinkStatus { up: false, full_duplex: false, speed_mbps: 0 });

    chip.set_reg(igc_reg::EICR, igc_reg::EICR_Q0 | igc_reg::EICR_OTHER);
    chip.set_reg(igc_reg::ICR, igc_reg::IMS_LSC);
    assert_eq!(nic.take_events(), IrqEvents { rx: true, tx: false, link_change: true });
    assert_eq!(chip.reg(igc_reg::EICR), 0);

    // Lock-free halt() quiesces RCTL, TCTL, and clears EIMS via EIMC.
    IntelNic::<&MockChip, MockBuf>::halt(IntelFamily::Igc, &&chip, &clock);
    assert_eq!(chip.reg(RCTL), 0);
    assert_eq!(chip.reg(TCTL), 0);
    assert_eq!(chip.reg(igc_reg::EIMS), 0);
    assert_eq!(chip.reg(igc_reg::EIMC), u32::MAX);
}

#[test]
fn e1000e_82574l_init_eerd_mac_tx_rx_and_short_pad() {
    let spec = lookup_device(VENDOR_INTEL, 0x10D3).expect("82574L");
    // RAL0/RAH0 empty -> forces EERD words 0..3 fallback.
    let chip = MockChip::new(IntelFamily::E1000eDiscrete, None, TEST_MAC);
    chip.set_reg(STATUS, STATUS_LU | STATUS_FD | (2 << STATUS_SPEED_SHIFT));
    chip.set_reg(CTRL_EXT, CTRL_EXT_IAME); // verify driver explicitly clears IAME

    let mut dma = MockDma::new(4);
    let clock = FakeClock::new();
    let mut nic = IntelNic::start(spec, &chip, &mut dma, &clock).expect("82574L start");

    assert_eq!(nic.mac(), TEST_MAC);
    assert_eq!(nic.link(), LinkStatus { up: true, full_duplex: true, speed_mbps: 1000 });
    assert_eq!(chip.reg(SWSM), 0, "SWSM semaphore must be released after start");
    assert_eq!(chip.reg(CTRL_EXT) & CTRL_EXT_IAME, 0, "CTRL_EXT.IAME must remain 0");
    assert_ne!(chip.reg(CTRL_EXT) & CTRL_EXT_DRV_LOAD, 0);
    assert_eq!(chip.reg(e1000e_reg::EIAC), 0);
    assert_eq!(chip.reg(e1000e_reg::IAM), 0);
    assert_eq!(chip.reg(e1000e_reg::EITR0), 250);
    assert_eq!(chip.reg(e1000e_reg::IVAR), e1000e_reg::IVAR_DISCRETE_VEC0);
    assert_eq!(chip.reg(e1000e_reg::IMS), e1000e_reg::IMS_DISCRETE);
    assert_eq!(chip.reg(TIPG), TIPG_DEFAULT);

    let (tx_ring, rx_ring, tx_bufs, rx_bufs) =
        (&dma.bufs[0], &dma.bufs[1], &dma.bufs[2], &dma.bufs[3]);

    // Short 42-byte frame is zero-padded to 60 bytes and reclaimed on DD=1.
    let short = [0xA5u8; 42];
    assert!(nic.send(&short));
    assert_eq!(chip.reg(e1000e_reg::TDT), 1);
    assert!(!nic.tx_idle());

    let mut sent = [0xFFu8; MIN_FRAME];
    tx_bufs.read(0, &mut sent);
    assert_eq!(&sent[..42], &short);
    assert_eq!(&sent[42..], &[0u8; MIN_FRAME - 42]);

    let mut raw_td = [0u8; DESC_LEN];
    tx_ring.read(0, &mut raw_td);
    let td = E1000eTxDesc::from_le_bytes(raw_td);
    assert_eq!(td.len as usize, MIN_FRAME);
    assert_eq!(td.cmd, E1000_TXD_CMD_EOP | E1000_TXD_CMD_IFCS | E1000_TXD_CMD_RS);

    tx_ring.w32(12, u32::from(E1000_TXD_STAT_DD));
    assert!(nic.tx_idle());

    // RX multi-descriptor skip (slot 0: DD without EOP; slot 1: DD|EOP tail fragment),
    // followed by a CRC-errored frame (slot 2), then a valid single-descriptor frame (slot 3).
    rx_ring.w32(8, 1500);
    rx_ring.w32(12, u32::from(E1000_RXD_STAT_DD)); // slot 0: non-EOP start of jumbo
    rx_ring.w32(DESC_LEN + 8, 200);
    rx_ring.w32(DESC_LEN + 12, u32::from(E1000_RXD_STAT_DD | E1000_RXD_STAT_EOP)); // slot 1: jumbo tail
    rx_ring.w32(2 * DESC_LEN + 8, 64);
    rx_ring.w32(
        2 * DESC_LEN + 12,
        u32::from(E1000_RXD_STAT_DD | E1000_RXD_STAT_EOP) | (0x01 << 8), // slot 2: CRC error
    );

    let good_frame = [0x3Cu8; 72];
    rx_bufs.write(3 * BUF_BYTES, &good_frame);
    rx_ring.w32(3 * DESC_LEN + 8, good_frame.len() as u32);
    rx_ring.w32(3 * DESC_LEN + 12, u32::from(E1000_RXD_STAT_DD | E1000_RXD_STAT_EOP));
    let mut raw_rd = [0u8; DESC_LEN];
    rx_ring.read(3 * DESC_LEN, &mut raw_rd);
    assert_eq!(E1000eRxDesc::from_le_bytes(raw_rd).len as usize, good_frame.len());

    let mut out = [0u8; 256];
    let n = nic.recv(&mut out).expect("valid frame after skipped bad frames");
    assert_eq!(n, good_frame.len());
    assert_eq!(&out[..n], &good_frame);
    assert_eq!(nic.rx_bad(), 2, "one multi-descriptor jumbo + one CRC-error frame skipped");
    assert_eq!(chip.reg(e1000e_reg::RDT), 3);

    // ICR read+W1C clearing in take_events().
    chip.set_reg(e1000e_reg::ICR, e1000e_reg::ICR_RXQ0 | e1000e_reg::ICR_LSC);
    assert_eq!(nic.take_events(), IrqEvents { rx: true, tx: false, link_change: true });
    assert_eq!(chip.reg(e1000e_reg::ICR), 0, "ICR must be cleared after take_events");
    chip.set_reg(e1000e_reg::ICR, e1000e_reg::ICR_TXDW);
    assert_eq!(nic.take_events(), IrqEvents { rx: false, tx: true, link_change: false });
    assert_eq!(chip.reg(e1000e_reg::ICR), 0);
}

#[test]
fn e1000e_i219_pch_swflag_semaphore_and_link_speeds() {
    let spec = lookup_device(VENDOR_INTEL, 0x15B8).expect("I219-V PCH");
    let chip = MockChip::new(IntelFamily::E1000ePch, Some(TEST_MAC), [0; 6]);
    // Contend EXTCNF_CTRL.SWFLAG twice before granting ownership.
    chip.swflag_busy_reads.set(2);
    chip.set_reg(STATUS, STATUS_LU | STATUS_FD | (2 << STATUS_SPEED_SHIFT));

    let mut dma = MockDma::new(4);
    let clock = FakeClock::new();
    let nic = IntelNic::start(spec, &chip, &mut dma, &clock).expect("I219 PCH start");

    assert_eq!(nic.mac(), TEST_MAC);
    assert!(chip.swflag_acquired.get(), "EXTCNF_CTRL.SWFLAG must be acquired");
    assert!(chip.swflag_released.get(), "EXTCNF_CTRL.SWFLAG must be released");
    assert_eq!(chip.reg(EXTCNF_CTRL) & EXTCNF_CTRL_SWFLAG, 0);
    assert!(!chip.touched_discrete_msix.get(), "PCH must never touch discrete 82574L 0x00DC..0x00E8");
    assert_eq!(chip.reg(e1000e_reg::IMS), e1000e_reg::IMS_PCH);
    assert_eq!(chip.reg(CTRL_EXT) & CTRL_EXT_IAME, 0);

    // Verify 10 / 100 / 1000 Mbps and link-down reporting.
    assert_eq!(nic.link(), LinkStatus { up: true, full_duplex: true, speed_mbps: 1000 });
    chip.set_reg(STATUS, STATUS_LU | STATUS_FD | (1 << STATUS_SPEED_SHIFT));
    assert_eq!(nic.link(), LinkStatus { up: true, full_duplex: true, speed_mbps: 100 });
    chip.set_reg(STATUS, STATUS_LU);
    assert_eq!(nic.link(), LinkStatus { up: true, full_duplex: false, speed_mbps: 10 });
    chip.set_reg(STATUS, 0);
    assert_eq!(nic.link(), LinkStatus { up: false, full_duplex: false, speed_mbps: 0 });
}

#[test]
fn intel_irq_pressure_reclaim_and_rx_rearm() {
    for id in [0x125C, 0x10D3, 0x15B8] {
        let spec = lookup_device(VENDOR_INTEL, id).unwrap();
        let chip = MockChip::new(spec.family, Some(TEST_MAC), [0; 6]);
        let mut dma = MockDma::new(4);
        let mut nic = IntelNic::start(spec, &chip, &mut dma, &FakeClock::new()).unwrap();
        let (cause, rx_irq) = if spec.family == IntelFamily::Igc {
            (igc_reg::EICR, igc_reg::EICR_Q0)
        } else {
            assert_eq!(chip.reg(e1000e_reg::ITR), 250);
            assert_eq!(chip.reg(e1000e_reg::IMS) & (e1000e_reg::ICR_TXDW | e1000e_reg::ICR_TXQ0), 0);
            (e1000e_reg::ICR, e1000e_reg::ICR_RXT0)
        };
        let check_mask = |tx| match spec.family {
            IntelFamily::Igc => {
                assert_eq!(chip.reg(igc_reg::EIMS), igc_reg::EIMS_ENABLE);
                assert_eq!(chip.reg(igc_reg::IVAR0), if tx { 0x8080 } else { 0x80 });
            }
            IntelFamily::E1000eDiscrete => {
                let bits = if tx { e1000e_reg::ICR_TXDW | e1000e_reg::ICR_TXQ0 } else { 0 };
                assert_eq!(chip.reg(e1000e_reg::IMS), e1000e_reg::IMS_DISCRETE | bits);
            }
            IntelFamily::E1000ePch => {
                assert!(!chip.touched_discrete_msix.get());
                let bits = if tx { e1000e_reg::ICR_TXDW } else { 0 };
                assert_eq!(chip.reg(e1000e_reg::IMS), e1000e_reg::IMS_PCH | bits);
            }
        };
        check_mask(false);
        let reads = chip.status_reads.get();
        let mut buf = [0; 64];
        chip.set_reg(cause, rx_irq);
        assert_eq!(nic.recv(&mut buf), None);
        assert_eq!(chip.reg(cause), 0);
        chip.set_reg(cause, rx_irq);
        assert_eq!(nic.take_latched_events(), IrqEvents { rx: true, tx: false, link_change: false });
        assert_eq!(chip.reg(cause), rx_irq, "the next burst still has its IRQ");
        assert_eq!(chip.status_reads.get(), reads);
        for i in 0..RING_LEN - 1 {
            assert!(nic.send(&buf));
            if i < RING_LEN * 7 / 8 {
                check_mask(false);
            }
        }
        assert!(!nic.send(&buf));
        check_mask(true);
        if spec.family == IntelFamily::Igc {
            chip.set_reg(igc_reg::ICR, igc_reg::IMS_LSC);
        } else {
            chip.set_reg(cause, rx_irq | e1000e_reg::ICR_LSC | e1000e_reg::ICR_TXDW);
        }
        assert_eq!(nic.recv(&mut buf), None);
        assert_eq!(nic.take_latched_events(), IrqEvents { rx: true, tx: true, link_change: true });
        dma.bufs[0].w32(12, 1);
        assert!(!nic.tx_idle());
        check_mask(true);
        for slot in 1..RING_LEN - 1 {
            dma.bufs[0].w32(slot * DESC_LEN + 12, 1);
        }
        assert!(nic.tx_idle());
        check_mask(false);
        assert!(nic.send(&buf));
    }
}

#[test]
fn intel_nic_reset_timeout_and_dma_oom_rollback() {
    let clock = FakeClock::new();
    let igc_spec = lookup_device(VENDOR_INTEL, 0x15F3).expect("I225-V");
    let e1000_spec = lookup_device(VENDOR_INTEL, 0x10D3).expect("82574L");
    let pch_spec = lookup_device(VENDOR_INTEL, 0x15B8).expect("I219-V");

    // 1. Stuck CTRL_RST -> Err(HalError::Io) and zero DMA allocated (both igc and e1000e).
    for (spec, fam) in [(igc_spec, IntelFamily::Igc), (e1000_spec, IntelFamily::E1000eDiscrete)] {
        let mut chip = MockChip::new(fam, Some(TEST_MAC), TEST_MAC);
        chip.stuck_reset = true;
        let mut dma = MockDma::new(4);
        let res = IntelNic::start(spec, &chip, &mut dma, &clock);
        assert_eq!(res.err(), Some(HalError::Io));
        assert_eq!(dma.live.get(), 0, "no DMA leaked on reset timeout");
    }

    // 2. Mid-ring DMA allocation failure (limits 0..4) -> Err(HalError::OutOfMemory) and dma.live == 0.
    for (spec, fam) in [
        (igc_spec, IntelFamily::Igc),
        (e1000_spec, IntelFamily::E1000eDiscrete),
        (pch_spec, IntelFamily::E1000ePch),
    ] {
        for limit in 0..4 {
            let chip = MockChip::new(fam, Some(TEST_MAC), TEST_MAC);
            let mut dma = MockDma::new(limit);
            let res = IntelNic::start(spec, &chip, &mut dma, &clock);
            assert_eq!(res.err(), Some(HalError::OutOfMemory), "limit {limit} for {fam:?}");
            assert_eq!(dma.live.get(), 0, "all prior DMA buffers freed on OOM (limit {limit})");
            assert_eq!(chip.reg(RCTL), 0);
            assert_eq!(chip.reg(TCTL), 0);
        }
    }

    // 3. Post-allocation queue-enable timeout on igc also frees all 4 DMA buffers cleanly.
    for stuck_tx in [false, true] {
        let mut chip = MockChip::new(IntelFamily::Igc, Some(TEST_MAC), TEST_MAC);
        chip.stuck_rxdctl = !stuck_tx;
        chip.stuck_txdctl = stuck_tx;
        let mut dma = MockDma::new(4);
        let res = IntelNic::start(igc_spec, &chip, &mut dma, &clock);
        assert_eq!(res.err(), Some(HalError::Io));
        assert_eq!(dma.live.get(), 0, "DMA buffers must be freed on queue-enable timeout");
    }

    // 4. Stuck EXTCNF_CTRL.SWFLAG on PCH -> Err(HalError::Io) and zero DMA allocated.
    let chip = MockChip::new(IntelFamily::E1000ePch, Some(TEST_MAC), TEST_MAC);
    chip.swflag_busy_reads.set(u32::MAX);
    let mut dma = MockDma::new(4);
    let res = IntelNic::start(pch_spec, &chip, &mut dma, &clock);
    assert_eq!(res.err(), Some(HalError::Io));
    assert_eq!(dma.live.get(), 0);
}
