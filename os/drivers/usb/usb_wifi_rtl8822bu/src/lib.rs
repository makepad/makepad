//! Capability-scoped USB Wi-Fi for RTL8822BU / RTL8812BU adapters, written from the factual
//! interface specification `usb.rtl8822bu` (os/docs/hw/usb/rtl8822bu.md).
//!
//! The MCU image and the radio profile are external files the user supplies. Without the image
//! the adapter stays off. Without a profile for its cut and front end the transmitter stays off:
//! `CR` bit 6 is set by a successful [`Rtl8822bu::tune`] alone.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
extern crate alloc;

mod arbiter;
mod desc;
mod efuse;
mod frame;
mod fw;
mod mac;
mod phy;
mod power;
mod regs;
#[cfg(test)]
mod tests;

use alloc::{vec, vec::Vec};
pub use desc::{supports, DmaClass, Function, Pages, Queue, TX_PAGES};
pub use efuse::{Efuse, PowerRecord};
pub use frame::{parse_transfer, RxCounters, RxItem, TxDescriptor, RX_DESC_LEN, TX_DESC_LEN};
pub use fw::{Firmware, FirmwareError};
pub use mac::H2cCommand;
use mac::{H2cPacket, Mailbox, CR_RECEIVER, CR_TRANSMITTER};
use makepad_os_core::{
    drv::Clock,
    safe_hw::{UsbDeviceCap, UsbError},
    usb::{SetupPacket, DESC_DEVICE},
};
pub use phy::{Channel, PhyError, PhyProfile, Width};
pub use power::ChipIdentity;
use regs::Bus;

/// The longest aggregate the surveyed receive path uses.
const RX_BYTES: usize = 32768;
/// A host may complete a long read in pieces of this size.
const RX_CHUNK: usize = 16384;

/// What identifies the hardware in a report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Revision {
    pub vendor: u16,
    pub product: u16,
    pub bcd_device: u16,
    /// All zero when the descriptors already ruled the device out.
    pub chip: ChipIdentity,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Usb(UsbError),
    /// VID:PID is not in the table.
    NotCandidate,
    /// A listed or sibling product whose interface or chip is not the documented one.
    Unsupported(Revision),
    Firmware(FirmwareError),
    /// Why the radio is off, or why it cannot use a channel.
    Phy(PhyError),
    Timeout(&'static str),
    Radio(&'static str),
    Mailbox,
    /// The radio is on no channel.
    NotTuned,
    /// No probe on this channel, and nothing before the access point was heard on it.
    PassiveChannel,
    /// Not an MPDU this driver sends.
    Frame,
}

impl From<UsbError> for Error {
    fn from(e: UsbError) -> Self {
        Self::Usb(e)
    }
}
impl From<FirmwareError> for Error {
    fn from(e: FirmwareError) -> Self {
        Self::Firmware(e)
    }
}
impl From<PhyError> for Error {
    fn from(e: PhyError) -> Self {
        Self::Phy(e)
    }
}

pub struct Rtl8822bu<D, C> {
    bus: Bus<D, C>,
    function: Function,
    revision: Revision,
    efuse: Efuse,
    mac: [u8; 6],
    profile: Result<PhyProfile, PhyError>,
    mailbox: Mailbox,
    channel: Option<Channel>,
    /// The joined access point, and the channel it was first heard on since. A neighbouring
    /// channel can carry its beacons too.
    bssid: [u8; 6],
    heard: Option<u8>,
    sent: bool,
    rx: Vec<u8>,
    /// The last transfer sent, kept for its storage.
    tx: Vec<u8>,
    counters: RxCounters,
}

/// Identifies the adapter without a power-on: descriptors first, then the chip identity word.
pub fn usb_wifi_rtl8822bu_probe<D: UsbDeviceCap, C: Clock>(mut dev: D, clock: C) -> Result<Rtl8822bu<D, C>, Error> {
    let ids = dev.device_desc();
    if !supports(ids.vendor, ids.product) {
        return Err(Error::NotCandidate);
    }
    let mut device = [0; 18];
    let read = dev.control_transfer(SetupPacket::get_descriptor(DESC_DEVICE, 0, 18), &mut device, 1000)?;
    if read != device.len() {
        return Err(UsbError::Io.into());
    }
    let mut revision = Revision {
        vendor: ids.vendor,
        product: ids.product,
        bcd_device: u16::from_le_bytes([device[12], device[13]]),
        chip: ChipIdentity { word: 0, config2: 0 },
    };
    let function = desc::find(dev.config_desc()).ok_or(Error::Unsupported(revision))?;
    let mut bus = Bus { dev, clock };
    revision.chip = bus.identity()?;
    // Only 2T2R has a documented RF type.
    if !revision.chip.plausible() || !revision.chip.two_by_two() {
        return Err(Error::Unsupported(revision));
    }
    Ok(Rtl8822bu {
        bus,
        function,
        revision,
        efuse: Efuse::erased(),
        mac: [0; 6],
        profile: Err(PhyError::Missing),
        mailbox: Mailbox::default(),
        channel: None,
        bssid: [0; 6],
        heard: None,
        sent: false,
        rx: vec![0; RX_BYTES],
        tx: Vec::new(),
        counters: RxCounters::default(),
    })
}

impl<D: UsbDeviceCap, C: Clock> Rtl8822bu<D, C> {
    pub fn revision(&self) -> Revision {
        self.revision
    }
    pub fn function(&self) -> &Function {
        &self.function
    }
    pub fn efuse(&self) -> &Efuse {
        &self.efuse
    }
    pub fn mac_address(&self) -> [u8; 6] {
        self.mac
    }
    pub fn channel(&self) -> Option<Channel> {
        self.channel
    }
    pub fn counters(&self) -> RxCounters {
        self.counters
    }
    /// Whether a valid profile matches this board, or why the radio stays off.
    pub fn radio(&self) -> Result<(), PhyError> {
        self.profile.as_ref().map(|_| ()).map_err(|&e| e)
    }
    pub fn into_inner(self) -> D {
        self.bus.dev
    }

    /// Reads which board this is, for a report on an adapter that lacks its firmware: that takes
    /// none. The adapter is off again afterwards.
    pub fn read_board(&mut self) -> Result<(), Error> {
        let read = self.bus.power_on(self.revision.chip.cut()).and_then(|()| self.bus.read_efuse());
        if let Ok(Some(efuse)) = &read { self.efuse = efuse.clone(); }
        if !matches!(read, Err(Error::Usb(UsbError::Disconnected))) { let _ = self.bus.power_off(); }
        read.map(|_| ())
    }

    /// Powers the chip on and starts everything but the transmitter. The image is checked
    /// before the first write. A missing or unfit profile is not an error: see [`Self::radio`].
    /// `fallback_mac` must be a locally administered unicast address. After an error the
    /// adapter is off.
    pub fn bring_up(&mut self, firmware: &[u8], profile: Option<&[u8]>, fallback_mac: [u8; 6]) -> Result<(), Error> {
        let image = Firmware::parse(firmware)?;
        let started = self.start(&image, profile, fallback_mac);
        if started.is_err_and(|e| e != Error::Usb(UsbError::Disconnected)) {
            let _ = self.bus.power_off();
        }
        started
    }

    fn start(&mut self, image: &Firmware<'_>, profile: Option<&[u8]>, fallback_mac: [u8; 6]) -> Result<(), Error> {
        let chip = self.revision.chip;
        self.channel = None;
        self.heard = None;
        self.mailbox = Mailbox::default();
        self.bus.power_on(chip.cut())?;
        // A map that does not decode tells nothing, like an unprogrammed one.
        self.efuse = self.bus.read_efuse()?.unwrap_or_else(Efuse::erased);
        self.mac = self.efuse.mac().unwrap_or(fallback_mac);
        self.profile = match (profile, self.efuse.rfe_type()) {
            (_, None) => Err(PhyError::UnknownFrontEnd),
            (None, _) => Err(PhyError::Missing),
            (Some(file), Some(rfe_type)) => PhyProfile::parse(file, chip.cut(), rfe_type),
        };
        self.bus.download_firmware(&self.function, image)?;
        self.bus.start_fifo(&self.function)?;
        self.bus.start_mac(self.mac)?;
        let speed = self.bus.dev.speed();
        self.bus.start_usb_dma(speed)?;
        self.bus.start_phy(self.efuse.crystal_cap(), self.profile.as_ref().ok())?;
        self.packet(H2cPacket::GeneralInfo)?;
        if let Some(rfe_type) = self.efuse.rfe_type() {
            self.packet(H2cPacket::PhyInfo { rfe_type, chip })?;
        }
        if self.profile.is_ok() {
            self.bus.grant_antenna(&self.efuse)?;
        }
        self.bus.finish_filter()?;
        self.bus.clear8(regs::CR, CR_RECEIVER)
    }

    fn packet(&mut self, packet: H2cPacket) -> Result<(), Error> {
        self.bus.packet(&mut self.mailbox, &self.function, &packet)
    }

    /// Posts a mailbox command to the running firmware.
    pub fn command(&mut self, command: H2cCommand) -> Result<(), Error> {
        self.bus.command(&mut self.mailbox, command)
    }

    /// Ordered shutdown. The adapter needs [`Self::bring_up`] afterwards.
    pub fn power_off(&mut self) -> Result<(), Error> {
        self.channel = None;
        self.bus.clear8(regs::CR, CR_TRANSMITTER | CR_RECEIVER)?;
        self.bus.power_off()
    }

    /// Moves the radio, then starts both directions. After an error neither runs.
    pub fn tune(&mut self, channel: Channel) -> Result<(), Error> {
        let profile = self.profile.as_ref().map_err(|&e| Error::Phy(e))?;
        // A paused queue does not drain.
        if core::mem::take(&mut self.sent) {
            self.bus.drain_tx(&self.function)?;
        }
        self.bus.write16(regs::TX_PAUSE, 0x00ff)?;
        self.bus.clear8(regs::CR, CR_RECEIVER | CR_TRANSMITTER)?;
        let old = self.channel.take();
        self.bus.write_channel(channel, profile, &self.efuse)?;
        if old.is_none_or(|old| old.five_ghz() != channel.five_ghz()) {
            self.bus.write_edca(channel.five_ghz())?;
        }
        self.bus.set8(regs::CR, CR_RECEIVER | CR_TRANSMITTER)?;
        self.bus.write16(regs::TX_PAUSE, 0)?;
        self.channel = Some(channel);
        Ok(())
    }

    /// The firmware's IQ calibration on the tuned channel. It can take seconds, so it belongs
    /// before a connection, not in a scan. A failure leaves the radio off.
    pub fn calibrate(&mut self) -> Result<(), Error> {
        self.channel.ok_or(Error::NotTuned)?;
        let done = self.packet(H2cPacket::IqCalibration).and_then(|()| self.bus.finish_calibration());
        if done.is_err() {
            self.channel = None;
            self.bus.clear8(regs::CR, CR_RECEIVER | CR_TRANSMITTER)?;
        }
        done
    }

    /// Beacons of every network arrive. A connection keeps its network type.
    pub fn enter_scan(&mut self) -> Result<(), Error> {
        self.bus.port_scan()
    }

    /// Names the access point to join. Called on its channel.
    pub fn enter_join(&mut self, bssid: [u8; 6]) -> Result<(), Error> {
        self.heard = None;
        self.bssid = bssid;
        self.bus.port_join(bssid)
    }

    /// The access point accepted the association; its key handshake may still follow. Until this
    /// report the firmware gives data frames hardly a retry.
    pub fn enter_connected(&mut self, aid: u16) -> Result<(), Error> {
        self.bus.port_connected(self.mac, self.bssid, aid)?;
        self.command(H2cCommand::media_status(0, true))?;
        self.command(H2cCommand::default_port(0, 0))
    }

    /// Back on the access point's channel after a scan.
    pub fn resume_connected(&mut self) -> Result<(), Error> {
        self.bus.port_resume()
    }

    pub fn enter_idle(&mut self) -> Result<(), Error> {
        // The goodbye to the access point still has to leave.
        if core::mem::take(&mut self.sent) {
            self.bus.drain_tx(&self.function)?;
        }
        self.command(H2cCommand::media_status(0, false))?;
        self.bus.port_idle()?;
        self.bssid = [0; 6];
        self.heard = None;
        self.channel = None;
        self.bus.clear8(regs::CR, CR_RECEIVER | CR_TRANSMITTER)
    }

    /// Sends one management or data MPDU without its FCS. A protected one is complete software
    /// CCMP output. Completion means the chip has it, not that it was acknowledged.
    pub fn transmit(&mut self, mpdu: &[u8]) -> Result<(), Error> {
        self.radio()?;
        let channel = self.channel.ok_or(Error::NotTuned)?;
        let header = frame::MpduHeader::parse(mpdu)?;
        if channel.passive() && (header.probe_request || self.heard != Some(channel.primary())) {
            return Err(Error::PassiveChannel);
        }
        let five = channel.five_ghz();
        let (queue, descriptor) = if header.management {
            (Queue::Management, TxDescriptor::management(mpdu.len(), five, header.multicast))
        } else {
            let queue = match header.tid {
                1 | 2 => Queue::Background,
                4 | 5 => Queue::Video,
                6 | 7 => Queue::Voice,
                _ => Queue::BestEffort,
            };
            let descriptor = if header.null {
                TxDescriptor::null(mpdu.len(), five, header.multicast, header.tid)
            } else {
                TxDescriptor::data(mpdu.len(), five, header.multicast, header.tid, header.sequence)
            };
            (queue, descriptor)
        };
        let endpoint = self.function.endpoint(queue);
        self.tx.clear();
        self.tx.extend_from_slice(&descriptor.encode());
        self.tx.extend_from_slice(mpdu);
        self.sent = true;
        self.bus.bulk_out_all(endpoint.address, &self.tx)?;
        if self.tx.len() % usize::from(endpoint.max_packet_size()) == 0 {
            self.bus.bulk_out_all(endpoint.address, &[])?;
        }
        Ok(())
    }

    /// Receives one bulk transfer. A quiet channel is `Ok` with nothing emitted.
    pub fn receive(&mut self, timeout_ms: u32, mut emit: impl FnMut(RxItem<'_>)) -> Result<(), Error> {
        let endpoint = self.function.input.address;
        let mut used = 0;
        while let Some(chunk) = self.rx.get_mut(used..used + RX_CHUNK) {
            match self.bus.dev.bulk_in(endpoint, chunk, timeout_ms) {
                Ok(n) => {
                    used += n;
                    if n < RX_CHUNK {
                        break;
                    }
                }
                // Also after a first piece: the transfer ended exactly there.
                Err(UsbError::Timeout) => break,
                Err(UsbError::Stall) => {
                    self.bus.dev.reset_endpoint(endpoint)?;
                    return Ok(());
                }
                Err(e) => return Err(e.into()),
            }
        }
        let bytes = self.rx.get(..used).ok_or(UsbError::Overflow)?;
        let (bssid, tuned, heard) = (self.bssid, self.channel.map(Channel::primary), &mut self.heard);
        frame::parse_transfer(bytes, true, &mut self.counters, |item| {
            if let RxItem::Frame { mpdu, .. } = item {
                if matches!(mpdu[0], 0x80 | 0x50) && mpdu.get(10..16) == Some(&bssid) {
                    *heard = heard.or(tuned);
                }
            }
            emit(item);
        });
        Ok(())
    }
}
