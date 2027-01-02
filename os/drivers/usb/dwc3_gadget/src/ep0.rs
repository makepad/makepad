//! The control pipe: which stage a transfer is in, and what each request answers and changes.
//! Nothing here touches the controller; `UsbGadget` carries out the replies.
use crate::cdc_acm::{ControlLines, LineCoding};
use crate::cdc_ecm::PacketFilter;
use crate::usb_desc::{Descriptors, Identity, Pipe, Speed, ACM_CONTROL, ECM_CONTROL, ECM_DATA, INTERFACES};
use makepad_os_core::usb::SetupPacket;

pub const MAX_PACKET: u16 = 64;

const GET_STATUS: u8 = 0;
const CLEAR_FEATURE: u8 = 1;
const SET_FEATURE: u8 = 3;
const SET_ADDRESS: u8 = 5;
const GET_DESCRIPTOR: u8 = 6;
const GET_CONFIGURATION: u8 = 8;
const SET_CONFIGURATION: u8 = 9;
const GET_INTERFACE: u8 = 10;
const SET_INTERFACE: u8 = 11;
const SET_LINE_CODING: u8 = 0x20;
const GET_LINE_CODING: u8 = 0x21;
const SET_CONTROL_LINE_STATE: u8 = 0x22;
const SET_ETHERNET_PACKET_FILTER: u8 = 0x43;

const ECM: u16 = ECM_CONTROL as u16;
const ACM: u16 = ACM_CONTROL as u16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Setup,
    DataIn,
    DataOut,
    StatusIn,
    StatusOut,
}

/// What the controller has to do next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply {
    /// Send this much of the reply buffer, and an empty packet after it with `zlp`.
    DataIn { len: usize, zlp: bool },
    DataOut,
    StatusIn,
    Stall,
}

/// What a request changes in the controller: which part of it has to follow [`Ep0::next`]. It does
/// so before the status stage, so a host finds it done; the state counts once that stage is over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    None,
    Address,
    Configuration,
    Interface(u8),
    Halt(Pipe),
}

/// What requests set.
#[derive(Clone, Copy)]
pub struct State {
    address: u8,
    configuration: u8,
    ecm_setting: u8,
    /// `Pipe::bit`s of the endpoints the host halted.
    halted: u8,
    filter: PacketFilter,
    coding: LineCoding,
    lines: ControlLines,
}
impl State {
    const fn new() -> Self {
        Self {
            address: 0,
            configuration: 0,
            ecm_setting: 0,
            halted: 0,
            filter: PacketFilter(0),
            coding: LineCoding::DEFAULT,
            lines: ControlLines { dtr: false, rts: false },
        }
    }
    pub fn address(&self) -> u8 {
        self.address
    }
    pub fn configured(&self) -> bool {
        self.configuration != 0
    }
    /// The Ethernet data interface runs.
    pub fn ethernet_active(&self) -> bool {
        self.configured() && self.ecm_setting == 1
    }
    pub fn halted(&self, pipe: Pipe) -> bool {
        self.halted & pipe.bit() != 0
    }
    /// The endpoint exists in the current configuration and setting.
    pub fn has(&self, pipe: Pipe) -> bool {
        self.configured() && (pipe.interface() != ECM_DATA || self.ecm_setting == 1)
    }
    pub fn filter(&self) -> PacketFilter {
        self.filter
    }
    pub fn coding(&self) -> LineCoding {
        self.coding
    }
    pub fn lines(&self) -> ControlLines {
        self.lines
    }
}

pub struct Ep0 {
    identity: Identity,
    stage: Stage,
    setup: SetupPacket,
    state: State,
    /// With the request under way: `state` outside of one.
    next: State,
}
impl Ep0 {
    pub const fn new(identity: Identity) -> Self {
        Self { identity, stage: Stage::Setup, setup: SetupPacket::from_u64(0), state: State::new(), next: State::new() }
    }
    /// The state after a bus reset.
    pub fn reset(&mut self) {
        *self = Self::new(self.identity)
    }
    pub fn stage(&self) -> Stage {
        self.stage
    }
    pub fn state(&self) -> &State {
        &self.state
    }
    /// What the state is once the request under way completes.
    pub fn next(&self) -> &State {
        &self.next
    }

    /// Answers a setup packet. A data stage to the host comes from `out`.
    pub fn setup(&mut self, setup: SetupPacket, speed: Speed, out: &mut [u8; Descriptors::MAX]) -> (Change, Reply) {
        self.setup = setup;
        if setup.device_to_host() {
            let wanted = usize::from(setup.length);
            let reply = match self.read(speed, out) {
                None => self.stall(),
                // Without a data stage the status goes to the host.
                Some(_) if wanted == 0 => self.status_in(),
                Some(len) => {
                    self.stage = Stage::DataIn;
                    // An empty packet ends an answer shorter than asked that fills its last packet.
                    let zlp = len < wanted && len % usize::from(MAX_PACKET) == 0;
                    Reply::DataIn { len: len.min(wanted), zlp }
                }
            };
            return (Change::None, reply);
        }
        if setup.length != 0 {
            let line_coding = (setup.request_type, setup.request, setup.value, setup.index, usize::from(setup.length))
                == (0x21, SET_LINE_CODING, 0, ACM, LineCoding::BYTES);
            if line_coding && self.state.configured() {
                self.stage = Stage::DataOut;
                return (Change::None, Reply::DataOut);
            }
            return (Change::None, self.stall());
        }
        match self.command() {
            Some(change) => (change, self.status_in()),
            None => (Change::None, self.stall()),
        }
    }
    /// The answer to a request that reads.
    fn read(&self, speed: Speed, out: &mut [u8; Descriptors::MAX]) -> Option<usize> {
        let s = self.setup;
        let mut put = |bytes: &[u8]| {
            out[..bytes.len()].copy_from_slice(bytes);
            Some(bytes.len())
        };
        if (s.request_type, s.request) == (0x80, GET_DESCRIPTOR) {
            return Descriptors::get(&self.identity, speed, s.value, s.index, out);
        }
        // The others have a fixed length and no value.
        let state = &self.state;
        let interface = state.configured() && s.index < INTERFACES.into();
        match (s.request_type, s.request, s.length) {
            _ if s.value != 0 => None,
            (0x80, GET_STATUS, 2) if s.index == 0 => put(&[1, 0]), // self-powered
            (0x80, GET_CONFIGURATION, 1) if s.index == 0 => put(&[state.configuration]),
            (0x81, GET_STATUS, 2) if interface => put(&[0, 0]),
            (0x81, GET_INTERFACE, 1) if interface => put(&[if s.index == ECM_DATA.into() { state.ecm_setting } else { 0 }]),
            (0x82, GET_STATUS, 2) if s.index & 0xff7f == 0 => put(&[0, 0]),
            (0x82, GET_STATUS, 2) => {
                let pipe = self.endpoint()?;
                put(&[state.halted(pipe).into(), 0])
            }
            (0xa1, GET_LINE_CODING, 7) if state.configured() && s.index == ACM => put(&state.coding.to_wire()),
            _ => None,
        }
    }
    /// The change a request without a data stage asks for.
    fn command(&mut self) -> Option<Change> {
        let (s, configured) = (self.setup, self.state.configured());
        match (s.request_type, s.request) {
            (0x00, SET_ADDRESS) if s.value < 128 && s.index == 0 && !configured => {
                self.next.address = s.value as u8;
                Some(Change::Address)
            }
            (0x00, SET_CONFIGURATION) if s.value < 2 && s.index == 0 && self.state.address != 0 => {
                (self.next.configuration, self.next.ecm_setting, self.next.halted) = (s.value as u8, 0, 0);
                Some(Change::Configuration)
            }
            (0x01, SET_INTERFACE) if configured && s.index < INTERFACES.into() => {
                let number = s.index as u8;
                if s.value > u16::from(number == ECM_DATA) {
                    return None;
                }
                if number == ECM_DATA {
                    self.next.ecm_setting = s.value as u8
                }
                for pipe in Pipe::ALL {
                    if pipe.interface() == number {
                        self.next.halted &= !pipe.bit()
                    }
                }
                Some(Change::Interface(number))
            }
            // The control pipe has no lasting halt.
            (0x02, CLEAR_FEATURE) if s.value == 0 && s.index & 0xff7f == 0 => Some(Change::None),
            (0x02, CLEAR_FEATURE | SET_FEATURE) if s.value == 0 => {
                let pipe = self.endpoint()?;
                let others = self.state.halted & !pipe.bit();
                self.next.halted = if s.request == SET_FEATURE { others | pipe.bit() } else { others };
                Some(Change::Halt(pipe))
            }
            (0x21, SET_CONTROL_LINE_STATE) if configured && s.index == ACM => {
                self.next.lines = ControlLines::from_wire(s.value);
                Some(Change::None)
            }
            (0x21, SET_ETHERNET_PACKET_FILTER) if configured && s.index == ECM => {
                self.next.filter = PacketFilter(s.value);
                Some(Change::None)
            }
            _ => None,
        }
    }
    fn endpoint(&self) -> Option<Pipe> {
        Pipe::from_address(u8::try_from(self.setup.index).ok()?).filter(|&pipe| self.state.has(pipe))
    }
    /// The data stage to the device is over.
    pub fn data_out(&mut self, data: &[u8]) -> Reply {
        match LineCoding::from_wire(data) {
            Some(coding) => {
                self.next.coding = coding;
                self.status_in()
            }
            None => self.stall(),
        }
    }
    /// The data stage to the host is over.
    pub fn data_in_sent(&mut self) {
        self.stage = Stage::StatusOut
    }
    /// The status stage is over: what the request set counts.
    pub fn commit(&mut self) {
        (self.stage, self.state) = (Stage::Setup, self.next)
    }
    /// The transfer failed, or the host gave it up: the request changed nothing.
    pub fn abandon(&mut self) {
        (self.stage, self.next) = (Stage::Setup, self.state)
    }
    /// The endpoints could not be set up: the device is not configured.
    pub fn deconfigure(&mut self) {
        (self.state.configuration, self.state.ecm_setting, self.state.halted) = (0, 0, 0);
        self.abandon()
    }
    /// The status stage of this transfer follows a data stage.
    pub fn three_stages(&self) -> bool {
        self.setup.length != 0
    }
    fn status_in(&mut self) -> Reply {
        self.stage = Stage::StatusIn;
        Reply::StatusIn
    }
    fn stall(&mut self) -> Reply {
        self.stage = Stage::Setup;
        Reply::Stall
    }
}
