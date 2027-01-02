use crate::{gadget::*, usb2::*};
use alloc::{collections::VecDeque, vec, vec::Vec};
use makepad_os_core::usb::{self, ConfigItem, EndpointDesc};

/// A device function a transport can run, one event at a time.
pub trait Peripheral {
    /// False when there was nothing to do.
    fn step(&mut self, t: &mut dyn GadgetTransport) -> Result<bool>;
}
/// Host transactions cross the transport boundary as SETUP and completion events. Descriptor
/// lengths, interfaces and endpoint addresses are discovered from the device's replies.
pub struct VirtualHostSim {
    pub speed: Speed,
    offered: Speed,
    pub address: u8,
    pub endpoints: Vec<EndpointDesc>,
    pub received: VecDeque<(u8, Vec<u8>)>,
    events: VecDeque<Event>,
    out_data: Vec<u8>,
    reply: Vec<u8>,
    armed: Vec<(u8, u16)>,
    configured: bool,
    online: bool,
    stalled: bool,
    halted: Vec<u8>,
    /// Isochronous packets on their way to the device, and those it sent.
    iso_out: VecDeque<(u8, Vec<u8>)>,
    pub iso_received: VecDeque<(u8, Vec<u8>)>,
}
impl Default for VirtualHostSim {
    fn default() -> Self {
        Self {
            speed: Speed::High,
            offered: Speed::High,
            address: 0,
            endpoints: vec![],
            received: VecDeque::new(),
            events: VecDeque::new(),
            out_data: vec![],
            reply: vec![],
            armed: vec![],
            configured: false,
            online: false,
            stalled: false,
            halted: vec![],
            iso_out: VecDeque::new(),
            iso_received: VecDeque::new(),
        }
    }
}
impl VirtualHostSim {
    /// Packets the device may have waiting for the host, as on the controller.
    pub const ISO_ROOM: usize = 32;
    pub fn drain(&mut self, engine: &mut impl Peripheral) -> Result {
        while engine.step(self)? {}
        Ok(())
    }
    pub fn control(&mut self, engine: &mut impl Peripheral, setup: SetupPacket, data: &[u8]) -> Result<Vec<u8>> {
        if !self.online {
            return Err(Error::Disconnected);
        }
        self.drain(engine)?;
        self.reply.clear();
        self.stalled = false;
        self.out_data = data.to_vec();
        self.events.push_back(Event::Setup(setup));
        self.drain(engine)?;
        if self.stalled {
            Err(Error::Stalled)
        } else {
            Ok(core::mem::take(&mut self.reply))
        }
    }
    /// Reset the bus and settle its speed; the device sees both at its next step.
    pub fn bus_reset(&mut self) {
        self.events.push_back(Event::Reset);
        let speed = if self.offered == Speed::Full { Speed::Full } else { self.speed };
        self.events.push_back(Event::ConnectDone(speed));
    }
    pub fn enumerate(&mut self, engine: &mut impl Peripheral) -> Result {
        if !self.online {
            return Err(Error::Disconnected);
        }
        self.bus_reset();
        self.drain(engine)?;
        let first = self.control(engine, SetupPacket::get_descriptor(1, 0, 8), &[])?;
        if first.len() != 8 || first[7] != 64 {
            return Err(Error::Invalid);
        }
        let raw = self.control(engine, SetupPacket::get_descriptor(1, 0, 18), &[])?;
        let device = usb::parse_device(&raw).ok_or(Error::Invalid)?;
        if device.configs != 1 {
            return Err(Error::Invalid);
        }
        self.control(engine, SetupPacket::new(0, SET_ADDRESS, 7, 0, 0), &[])?;
        let header = self.control(engine, SetupPacket::get_descriptor(2, 0, 9), &[])?;
        if header.len() != 9 {
            return Err(Error::Invalid);
        }
        let length = u16::from_le_bytes([header[2], header[3]]);
        let cfg = self.control(engine, SetupPacket::get_descriptor(2, 0, length), &[])?;
        if cfg.len() != length as usize {
            return Err(Error::Invalid);
        }
        let langs = self.control(engine, SetupPacket::get_string_descriptor(0, 0, 255), &[])?;
        if langs.len() < 4 {
            return Err(Error::Invalid);
        }
        let lang = u16::from_le_bytes([langs[2], langs[3]]);
        for i in raw[14..17].iter().copied().filter(|i| *i != 0) {
            let b = self.control(engine, SetupPacket::get_string_descriptor(i, lang, 255), &[])?;
            if b.len() < 2 || b[0] as usize != b.len() || b[1] != 3 {
                return Err(Error::Invalid);
            }
        }
        let mut hids = Vec::new();
        let mut boot = Vec::new();
        let mut cdc = None;
        let mut current = 0;
        let mut value = 0;
        usb::walk_config(&cfg, |d| match d {
            ConfigItem::Config { value: v, .. } => value = v,
            ConfigItem::Interface(i) => {
                current = i.number;
                if i.is_boot_hid() {
                    boot.push(i.number)
                }
                if i.class == 2 {
                    cdc = Some(i.number)
                }
            }
            ConfigItem::Other { kind: 0x21, body } if body.len() >= 9 => {
                hids.push((current, u16::from_le_bytes([body[7], body[8]])))
            }
            _ => {}
        });
        for &(i, n) in &hids {
            if self
                .control(engine, SetupPacket::hid_get_report_descriptor(i, n), &[])?
                .len()
                != n as usize
            {
                return Err(Error::Invalid);
            }
        }
        self.control(engine, SetupPacket::set_configuration(value), &[])?;
        for (i, _) in hids {
            // As a real host does, ask only boot devices for the report protocol.
            if boot.contains(&i) {
                self.control(engine, SetupPacket::hid_set_protocol(i, 1), &[])?;
            }
            self.control(engine, SetupPacket::hid_set_idle(i), &[])?;
        }
        if let Some(i) = cdc {
            self.control(
                engine,
                SetupPacket::class_interface_out(SET_LINE_CODING, 0, i as u16, 7),
                &CdcLineCoding::default().bytes(),
            )?;
            self.control(
                engine,
                SetupPacket::class_interface_out(SET_CONTROL_LINE_STATE, 3, i as u16, 0),
                &[],
            )?;
        }
        Ok(())
    }
    /// The next intervals of an isochronous OUT endpoint, one packet each. The device takes them at
    /// its next step.
    pub fn send_iso(&mut self, ep: u8, packets: &[&[u8]]) -> Result {
        let size = self.endpoints.iter().find(|e| e.address == ep && e.attributes & 3 == 1).map(iso_bytes).ok_or(Error::Invalid)?;
        for packet in packets {
            if packet.len() > size {
                return Err(Error::Invalid);
            }
            self.iso_out.push_back((ep, packet.to_vec()));
        }
        Ok(())
    }
    pub fn leds(&mut self, engine: &mut impl Peripheral, leds: u8) -> Result {
        self.control(engine, SetupPacket::hid_set_report(0, 2, 0, 1), &[leds])
            .map(|_| ())
    }
    /// Whether the device will take a packet on this OUT endpoint, or NAK it.
    pub fn can_send(&self, ep: u8) -> bool {
        self.armed.iter().any(|&(armed, _)| armed == ep)
    }
    pub fn send_out(&mut self, engine: &mut impl Peripheral, ep: u8, bytes: &[u8]) -> Result {
        let mps = self
            .endpoints
            .iter()
            .find(|e| e.address == ep && ep & 0x80 == 0)
            .ok_or(Error::Invalid)?
            .max_packet;
        if self.halted.contains(&ep) {
            return Err(Error::Stalled);
        }
        for part in bytes.chunks(usize::from(mps)) {
            let pos = self
                .armed
                .iter()
                .position(|&(a, n)| a == ep && n as usize >= part.len())
                .ok_or(Error::Busy)?;
            self.armed.remove(pos);
            self.events.push_back(Event::Out(ep, part.to_vec()));
            self.drain(engine)?;
        }
        Ok(())
    }
}
impl GadgetTransport for VirtualHostSim {
    fn soft_connect(&mut self, speed: Speed) -> Result {
        self.offered = speed;
        self.online = true;
        Ok(())
    }
    fn soft_disconnect(&mut self) -> Result {
        let speed = self.speed;
        *self = Self::default();
        self.speed = speed;
        Ok(())
    }
    fn set_address(&mut self, address: u8) -> Result {
        self.address = address;
        Ok(())
    }
    fn configure_endpoints(&mut self, b: &[u8]) -> Result {
        self.endpoints.clear();
        self.armed.clear();
        self.halted.clear();
        self.configured = !b.is_empty();
        usb::walk_config(b, |d| {
            if let ConfigItem::Endpoint(e) = d {
                self.endpoints.push(e)
            }
        });
        Ok(())
    }
    fn switch_endpoints(&mut self, old: &[u8], b: &[u8]) -> Result {
        self.endpoints.retain(|e| !old.contains(&e.address));
        self.armed.retain(|(ep, _)| !old.contains(ep));
        self.halted.retain(|ep| !old.contains(ep));
        self.iso_out.retain(|(ep, _)| !old.contains(ep));
        usb::walk_config(b, |d| {
            if let ConfigItem::Endpoint(e) = d {
                self.endpoints.push(e)
            }
        });
        Ok(())
    }
    fn queue_ep0_in(&mut self, _: ControlStage, data: &[u8], _: bool) -> Result {
        self.reply.extend_from_slice(data);
        self.events.push_back(Event::InComplete(0x80));
        Ok(())
    }
    fn queue_ep0_out(&mut self, stage: ControlStage, n: u16) -> Result {
        let b = if stage == ControlStage::Data {
            core::mem::take(&mut self.out_data)
        } else {
            vec![]
        };
        if b.len() > n as usize {
            return Err(Error::Invalid);
        }
        self.events.push_back(Event::Out(0, b));
        Ok(())
    }
    fn stall_ep0(&mut self) -> Result {
        self.stalled = true;
        Ok(())
    }
    fn halt_endpoint(&mut self, ep: u8, halt: bool) -> Result {
        self.halted.retain(|&v| v != ep);
        if halt {
            self.halted.push(ep)
        }
        Ok(())
    }
    fn queue_in(&mut self, ep: u8, b: &[u8]) -> Result {
        if !self.configured
            || !self
                .endpoints
                .iter()
                .any(|e| e.address == ep && ep & 128 != 0 && usize::from(e.max_packet) >= b.len())
        {
            return Err(Error::Invalid);
        }
        if self.halted.contains(&ep) {
            return Err(Error::Stalled);
        }
        self.received.push_back((ep, b.to_vec()));
        self.events.push_back(Event::InComplete(ep));
        Ok(())
    }
    fn arm_out(&mut self, ep: u8, n: u16) -> Result {
        self.armed.push((ep, n));
        Ok(())
    }
    fn iso_out(&mut self, ep: u8, buf: &mut [u8]) -> Result<Option<IsoPacket>> {
        let Some(at) = self.iso_out.iter().position(|(to, _)| *to == ep) else { return Ok(None) };
        let Some((_, data)) = self.iso_out.remove(at) else { return Ok(None) };
        buf.get_mut(..data.len()).ok_or(Error::Invalid)?.copy_from_slice(&data);
        let behind = self.iso_out.iter().filter(|(to, _)| *to == ep).count() as u32;
        Ok(Some(IsoPacket { len: data.len(), status: IsoStatus::Ok, behind }))
    }
    fn iso_in(&mut self, ep: u8, data: &[u8]) -> Result<bool> {
        if !self.endpoints.iter().any(|e| e.address == ep && e.attributes & 3 == 1 && iso_bytes(e) >= data.len()) {
            return Err(Error::Invalid);
        }
        let room = self.iso_received.len() < Self::ISO_ROOM;
        if room {
            self.iso_received.push_back((ep, data.to_vec()));
        }
        Ok(room)
    }
    fn poll(&mut self) -> Result<Option<Event>> {
        Ok(self.events.pop_front())
    }
}
