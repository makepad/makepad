//! FIFO layout, USB DMA, firmware mailboxes, the receive filter and port 0 (`usb.rtl8822bu`,
//! "TX FIFO pages", "H2C and C2H mailboxes", "Receive filter, addresses and operating modes").
use crate::desc::{Queue, TX_PAGES};
use crate::frame::{TxDescriptor, TX_DESC_LEN};
use crate::power::ChipIdentity;
use crate::regs::{self as r, Bus};
use crate::{Error, Function};
use makepad_os_core::{drv::Clock, safe_hw::UsbDeviceCap, usb::UsbSpeed};

const H2C_QUEUE: (u32, u32) = (0x3_fa00, 0x3_fe00);
const FIRMWARE_TX_PAGE: u16 = 2044;
/// The RX FIFO less the C2H area.
const RX_BOUNDARY: u16 = 24576 - 256 - 1;

pub(crate) const CR_RECEIVER: u8 = 1 << 7;
pub(crate) const CR_TRANSMITTER: u8 = 1 << 6;
/// Every engine but the transmitter, which only a tuned radio with a valid profile switches on.
const CR_ENGINES: u8 = 0xbf;

const RCR_UNICAST: u32 = 1 << 1;
const RCR_MULTICAST: u32 = 1 << 2;
const RCR_BROADCAST: u32 = 1 << 3;
const RCR_BEACONS_OF_BSSID: u32 = 1 << 7;
const RCR_FCS: u32 = 1 << 31;
/// The documented values with PHY status on: while the MAC starts, and for its operation.
const RCR_START: u32 = 0xf400_220e;
const RCR_FINAL: u32 = 0xf410_400e;

/// Access categories with the default parameters of IEEE 802.11: register, AIFSN, CWmin and
/// CWmax exponents, TXOP limit in 32 µs units.
const EDCA: [(u16, u8, u32, u32, u32); 4] =
    [(0x0500, 2, 2, 3, 47), (0x0504, 2, 3, 4, 94), (0x0508, 3, 4, 10, 0), (0x050c, 7, 4, 10, 0)];
const SLOT_US: u8 = 9;

/// Mailbox and command sequence state, fresh after each firmware download.
#[derive(Default)]
pub(crate) struct Mailbox {
    next_box: u16,
    sequence: u16,
}

/// An eight-byte command as its two words. Byte 0 is the ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct H2cCommand(pub u32, pub u32);

impl H2cCommand {
    pub fn media_status(mac_id: u8, connected: bool) -> Self {
        Self(0x01 | u32::from(connected) << 8 | u32::from(mac_id) << 16, 0)
    }
    pub fn default_port(port: u8, mac_id: u8) -> Self {
        Self(0x2c | u32::from(port) << 8 | u32::from(mac_id) << 16, 0)
    }
    /// `rate_id` and `mask` choose the rates the firmware adapts between, at 20 MHz.
    pub fn rate_adaptation(mac_id: u8, rate_id: u8, mask: u32) -> Self {
        Self(0x40 | u32::from(mac_id) << 8 | u32::from(rate_id & 31) << 16 | 1 << 30, mask)
    }
    pub fn rssi(mac_id: u8, rssi: u8) -> Self {
        Self(0x42 | u32::from(mac_id) << 8 | u32::from(rssi) << 24, 0)
    }
}

/// A 32-byte command packet.
pub(crate) enum H2cPacket {
    GeneralInfo,
    PhyInfo { rfe_type: u8, chip: ChipIdentity },
    IqCalibration,
}

impl H2cPacket {
    pub fn encode(&self, sequence: u16) -> [u8; 32] {
        let (command, len, body) = match *self {
            Self::GeneralInfo => (0x0d, 12, u32::from(FIRMWARE_TX_PAGE - TX_PAGES) << 16),
            // RF type 2 is 2T2R. The antenna fields take the path mask of both paths, the
            // encoding the baseband's own path fields have.
            Self::PhyInfo { rfe_type, chip } => {
                (0x11, 16, u32::from(rfe_type) | 2 << 8 | u32::from(chip.cut()) << 16 | 3 << 24 | 3 << 28)
            }
            Self::IqCalibration => (0x0e, 9, 0),
        };
        let mut out = [0; 32];
        let words = [1 | 0xff << 8 | command << 16, len | u32::from(sequence) << 16, body];
        for (bytes, word) in out.chunks_exact_mut(4).zip(words) {
            bytes.copy_from_slice(&u32::to_le_bytes(word));
        }
        out
    }
}

impl<D: UsbDeviceCap, C: Clock> Bus<D, C> {
    /// Queue mapping, the page allocation and the empty command queue.
    pub fn start_fifo(&mut self, f: &Function) -> Result<(), Error> {
        // Bit 2 lets several received packets share a transfer.
        self.write16(r::TXDMA_PQ_MAP, f.queue_map() | 1 << 2)?;
        self.write8(r::CR, 0)?;
        self.write8(r::CR, CR_ENGINES)?;
        self.write32(r::H2CQ_CSR, 1 << 31)?;
        self.modify16(r::TXDMA_PQ_MAP, 1, 1)?;

        let pages = f.pages();
        for (reg, count) in [
            (r::PAGES_HIGH, pages.high),
            (r::PAGES_LOW, pages.low),
            (r::PAGES_NORMAL, pages.normal),
            (r::PAGES_EXTRA, pages.extra),
            (r::PAGES_PUBLIC, pages.public),
        ] {
            self.write16(reg, count)?;
        }
        self.set32(r::RQPN_CTRL_2, 1 << 31)?;
        self.write16(r::FIFOPAGE_CTRL, TX_PAGES)?;
        self.set32(r::FWHW_TXQ_CTRL, 1 << 20)?;
        for reg in [0x0424, 0x0206, 0x0456] {
            self.write16(reg, TX_PAGES)?;
        }
        self.write16(r::RXFF_BNDY, RX_BOUNDARY)?;
        self.modify8(r::AUTO_LLT, 0xf0, 3 << 4)?;
        self.write8(r::AUTO_LLT + 3, 3)?;
        self.set32(r::TXDMA_OFFSET_CHK, 1 << 9)?;
        self.set8(r::AUTO_LLT, 1)?;
        self.poll("page list", 10, 10_000, |bus| Ok(bus.read8(r::AUTO_LLT)? & 1 == 0))?;
        self.write8(0x0103, 0)?;

        for (reg, at) in [(0x0244, H2C_QUEUE.0), (0x024c, H2C_QUEUE.0), (0x0248, H2C_QUEUE.1)] {
            self.modify32(reg, 0x3_ffff, at)?;
        }
        self.modify8(0x0254, 3, 1)?;
        self.set8(0x0254, 1 << 2)?;
        self.set8(0x020d, 1 << 7)?;
        let (read, write) = (self.read32(r::H2C_READ_PTR)?, self.read32(r::H2C_WRITE_PTR)?);
        if (read ^ write) & 0x3_ffff != 0 {
            return Err(Error::Mailbox);
        }
        Ok(())
    }

    /// Protocol, timing, addresses and the receive filter, all before the radio runs. The
    /// profile's MAC table comes later, with the radio's, and replaces some of these values.
    pub fn start_mac(&mut self, mac: [u8; 6]) -> Result<(), Error> {
        self.clear8(0x04bc, 1 << 6)?;
        self.write8(0x0455, 0x70)?;
        self.set8(0x045e, 1 << 2)?;
        self.write32(0x04c8, 0x2020_08ff)?;
        self.write16(0x04ce, 0x0801)?;
        for threshold in [0x1448, 0x144a, 0x144c, 0x144e] {
            self.write8(threshold, 6)?;
        }
        self.write8(0x051b, SLOT_US)?;
        self.write8(0x0512, 0x19)?;
        self.write32(0x0514, 0x1010_0e0a)?;
        self.write_edca(false)?;
        self.clear8(0x05b4, 7 << 4)?;
        self.write16(r::TX_PAUSE, 0)?;
        self.write32(0x0544, 0x001b_0005)?;
        self.write16(0x055e, 0x3030)?;
        self.set8(r::BCN_CTRL, 1 << 3)?;
        self.write32(0x0540, 0x6404)?;
        self.write8(0x0558, 4)?;
        self.write8(0x0559, 2)?;
        self.clear8(0x0521, 1 << 4)?;
        self.write8(r::TCR + 2, 0x30)?;
        self.write8(r::TCR + 1, 0x30)?;
        self.write8(0x060c, 0x18)?;
        self.write_address(r::MACID, mac)?;
        // Every multicast hash bucket.
        self.write32(r::MAR, u32::MAX)?;
        self.write32(r::MAR + 4, u32::MAX)?;
        self.write16(r::RXFLTMAP_MGMT, 0xffff)?;
        self.write16(r::RXFLTMAP_CTRL, 0x0fff)?;
        self.write16(r::RXFLTMAP_DATA, 0xffff)?;
        self.write32(r::RCR, RCR_START)?;
        // 32 bytes of PHY status on every frame.
        self.write8(0x060f, 4)?;
        self.modify8(0x0115, 0x0f, 0x0f)?;
        self.write32(r::WMAC_OPTION + 8, 0xb081_0041)?;
        self.write8(r::WMAC_OPTION + 4, 0x98)?;
        self.clear32(r::WMAC_OPTION + 4, 3 << 8)
    }

    pub fn finish_filter(&mut self) -> Result<(), Error> {
        self.write32(r::RCR, RCR_FINAL)
    }

    /// AIFS counts from the band's SIFS.
    pub fn write_edca(&mut self, five_ghz: bool) -> Result<(), Error> {
        let sifs = if five_ghz { 16 } else { 10 };
        for (reg, aifsn, cw_min, cw_max, txop) in EDCA {
            let aifs = u32::from(aifsn * SLOT_US + sifs);
            self.write32(reg, aifs | cw_min << 8 | cw_max << 12 | txop << 16)?;
        }
        Ok(())
    }

    pub fn start_usb_dma(&mut self, speed: UsbSpeed) -> Result<(), Error> {
        let burst_size = match speed {
            UsbSpeed::Super | UsbSpeed::SuperPlus => 0,
            UsbSpeed::High => 1,
            _ => 2,
        };
        self.write8(r::RXDMA_MODE, 1 << 1 | 3 << 2 | burst_size << 4)?;
        self.modify32(r::RXDMA_AGG_PG_TH, 1 << 31 | 0xffff, 0x2005)
    }

    fn write_address(&mut self, reg: u16, address: [u8; 6]) -> Result<(), Error> {
        (reg..).zip(address).try_for_each(|(reg, byte)| self.write8(reg, byte))
    }

    /// Posts one command. Bytes 4 to 7 go first, because writing bytes 0 to 3 posts it.
    pub fn command(&mut self, mailbox: &mut Mailbox, command: H2cCommand) -> Result<(), Error> {
        let n = mailbox.next_box;
        self.poll("mailbox", 100, 3_000, |bus| Ok(bus.read8(r::HMETFR)? & 1 << n == 0))?;
        self.write32(r::HMEBOX_EXT + 4 * n, command.1)?;
        self.write32(r::HMEBOX + 4 * n, command.0)?;
        mailbox.next_box = (n + 1) % 4;
        Ok(())
    }

    pub fn packet(&mut self, mailbox: &mut Mailbox, f: &Function, packet: &H2cPacket) -> Result<(), Error> {
        let body = packet.encode(mailbox.sequence);
        let mut transfer = [0; TX_DESC_LEN + 32];
        transfer[..TX_DESC_LEN].copy_from_slice(&TxDescriptor::h2c_packet(body.len()).encode());
        transfer[TX_DESC_LEN..].copy_from_slice(&body);
        self.bulk_out_all(f.endpoint(Queue::High).address, &transfer)?;
        mailbox.sequence = mailbox.sequence.wrapping_add(1);
        Ok(())
    }

    /// Lets queued frames leave, from queues that still run. Frames that cannot are lost.
    pub fn drain_tx(&mut self, f: &Function) -> Result<(), Error> {
        let pages = f.pages();
        let idle = self.poll("TX drain", 500, 20_000, |bus| {
            for (reg, count) in [
                (r::PAGES_PUBLIC, pages.public),
                (r::PAGES_HIGH, pages.high),
                (r::PAGES_NORMAL, pages.normal),
                (r::PAGES_LOW, pages.low),
                (r::PAGES_EXTRA, pages.extra),
            ] {
                if bus.read16(reg + 2)? < count {
                    return Ok(false);
                }
            }
            Ok(true)
        });
        if matches!(idle, Err(Error::Timeout(_))) { Ok(()) } else { idle }
    }

    pub fn port_scan(&mut self) -> Result<(), Error> {
        self.clear32(r::RCR, RCR_BEACONS_OF_BSSID)
    }

    /// Without a network type the BSSID filter drops probe responses, the access point's own too:
    /// it waits for the association.
    pub fn port_join(&mut self, bssid: [u8; 6]) -> Result<(), Error> {
        self.modify8(r::CR_NETWORK_TYPE, 3, 0)?;
        self.write_address(r::BSSID, bssid)?;
        self.port_scan()
    }

    pub fn port_resume(&mut self) -> Result<(), Error> {
        self.set32(r::RCR, RCR_BEACONS_OF_BSSID)
    }

    pub fn port_connected(&mut self, mac: [u8; 6], bssid: [u8; 6], aid: u16) -> Result<(), Error> {
        self.write_address(r::MACID, mac)?;
        self.write_address(r::BSSID, bssid)?;
        self.modify8(r::CR_NETWORK_TYPE, 3, 2)?;
        self.modify16(r::BSS_AID, 0x07ff, aid)?;
        // The TSF follows the access point.
        self.modify8(r::BCN_CTRL, 3 << 3, 1 << 3)?;
        let accept = RCR_UNICAST | RCR_MULTICAST | RCR_BROADCAST | RCR_BEACONS_OF_BSSID;
        self.modify32(r::RCR, accept | 1, accept)
    }

    pub fn port_idle(&mut self) -> Result<(), Error> {
        self.modify8(r::CR_NETWORK_TYPE, 3, 0)?;
        self.modify16(r::BSS_AID, 0x07ff, 0)?;
        self.write_address(r::BSSID, [0; 6])?;
        // As at the start: the beacon function runs, and no TSF is followed.
        self.modify8(r::BCN_CTRL, 3 << 3, 3 << 3)?;
        self.modify32(r::RCR, RCR_FCS | RCR_BEACONS_OF_BSSID, RCR_FCS)
    }
}
