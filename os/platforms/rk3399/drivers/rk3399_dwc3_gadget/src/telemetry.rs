use crate::usb2::*;
use alloc::collections::VecDeque;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Setup,
    In,
    Out,
    Bus,
}
#[derive(Clone, Debug)]
pub struct BusEvent {
    pub seq: u64,
    pub dir: Direction,
    pub ep: u8,
    pub summary: &'static str,
    pub payload: [u8; 32],
    pub len: u8,
    pub wire_len: usize,
}
#[derive(Default, Debug, Clone, Copy)]
pub struct Counters {
    pub tx_bytes: u64,
    pub rx_bytes: u64,
    pub tx_packets: u64,
    pub rx_packets: u64,
    pub setup_count: u64,
}
pub struct BusTelemetryRing {
    events: VecDeque<BusEvent>,
    pub counters: Counters,
    seq: u64,
}
impl Default for BusTelemetryRing {
    fn default() -> Self {
        Self {
            events: VecDeque::with_capacity(Self::CAPACITY),
            counters: Counters::default(),
            seq: 0,
        }
    }
}
impl BusTelemetryRing {
    pub const CAPACITY: usize = 256;
    pub fn events(&self) -> impl DoubleEndedIterator<Item = &BusEvent> {
        self.events.iter()
    }
    pub fn sequence(&self) -> u64 {
        self.seq
    }
    pub fn clear(&mut self) {
        self.events.clear();
    }
    pub fn record(&mut self, dir: Direction, ep: u8, summary: &'static str, data: &[u8]) {
        self.seq += 1;
        match dir {
            Direction::In => {
                self.counters.tx_bytes += data.len() as u64;
                self.counters.tx_packets += 1
            }
            Direction::Out | Direction::Setup => {
                self.counters.rx_bytes += data.len() as u64;
                self.counters.rx_packets += 1;
                if dir == Direction::Setup {
                    self.counters.setup_count += 1
                }
            }
            Direction::Bus => {}
        }
        let mut payload = [0; 32];
        let n = data.len().min(payload.len());
        payload[..n].copy_from_slice(&data[..n]);
        if self.events.len() == Self::CAPACITY {
            self.events.pop_front();
        }
        self.events.push_back(BusEvent {
            seq: self.seq,
            dir,
            ep,
            summary,
            payload,
            len: n as u8,
            wire_len: data.len(),
        });
    }
}
pub fn setup_summary(s: SetupPacket) -> &'static str {
    match (s.request_type, s.request) {
        (0x80 | 0x81, GET_DESCRIPTOR) => match s.value >> 8 {
            1 => "GET_DESCRIPTOR(Device)",
            2 => "GET_DESCRIPTOR(Config)",
            3 => "GET_DESCRIPTOR(String)",
            6 => "GET_DESCRIPTOR(Qualifier)",
            7 => "GET_DESCRIPTOR(Other speed)",
            0x21 => "GET_DESCRIPTOR(HID)",
            0x22 => "GET_DESCRIPTOR(Report)",
            _ => "GET_DESCRIPTOR",
        },
        (0x80..=0x82, GET_STATUS) => "GET_STATUS",
        (0x80, GET_CONFIGURATION) => "GET_CONFIGURATION",
        (0x81, GET_INTERFACE) => "GET_INTERFACE",
        (1, SET_INTERFACE) => "SET_INTERFACE",
        (2, SET_FEATURE) => "SET_FEATURE",
        (2, CLEAR_FEATURE) => "CLEAR_FEATURE",
        (0xa1, GET_REPORT) => "GET_REPORT",
        (0xa1, GET_IDLE) => "GET_IDLE",
        (0xa1, GET_PROTOCOL) => "GET_PROTOCOL",
        (0x21, SEND_BREAK) => "SEND_BREAK",
        (0, SET_ADDRESS) => "SET_ADDRESS",
        (0, SET_CONFIGURATION) => "SET_CONFIGURATION",
        (0x21, SET_REPORT) => "SET_REPORT",
        (0x21, SET_IDLE) => "SET_IDLE",
        (0x21, SET_PROTOCOL) => "SET_PROTOCOL",
        (0x21, SET_LINE_CODING) => "SET_LINE_CODING",
        (0x21, SET_CONTROL_LINE_STATE) => "SET_CONTROL_LINE_STATE",
        (0xa1, GET_LINE_CODING) => "GET_LINE_CODING",
        (_, _) => "Control request",
    }
}
