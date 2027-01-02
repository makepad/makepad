//! Candidate identification and endpoint discovery (`usb.rtl8822bu`, "USB identification").
//! Endpoint numbers and packet sizes always come from the live configuration descriptor.
use alloc::vec::Vec;
use makepad_os_core::usb::{self, ConfigItem, EndpointDesc};

const IDS: &[(u16, &[u16])] = &[
    (0x2357, &[0x012d, 0x0138, 0x012e, 0x0115, 0x0116, 0x0117]),
    (0x0bda, &[0xb812, 0xb82c, 0xb81a, 0x2102]),
    (0x7392, &[0xb822, 0xc822, 0xd822, 0xe822, 0xf822]),
    (0x0b05, &[0x1841, 0x184c, 0x19aa, 0x1870, 0x1874]),
    (0x2001, &[0x331c, 0x331e, 0x331f, 0x3322]),
    (0x13b1, &[0x0043, 0x0045]),
    (0x0846, &[0x9055]),
    (0x20f4, &[0x808a, 0x805a]),
    (0x056e, &[0x4011]),
    (0x2c4e, &[0x0107, 0x010a]),
    (0x0411, &[0x03d0, 0x03d1]),
    (0x0e66, &[0x0025]),
    (0x04ca, &[0x8602]),
];

/// Whether VID:PID names a candidate. The interface and the chip identity decide.
pub fn supports(vendor: u16, product: u16) -> bool {
    IDS.iter().any(|&(vid, pids)| vid == vendor && pids.contains(&product))
}

/// A DMA class, valued as `TXDMA_PQ_MAP` encodes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum DmaClass {
    Extra = 0,
    Low = 1,
    Normal = 2,
    High = 3,
}

/// Transmit queues, valued as the shift of their field in `TXDMA_PQ_MAP`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum Queue {
    Voice = 4,
    Video = 6,
    BestEffort = 8,
    Background = 10,
    Management = 12,
    /// Multicast after DTIM, reserved pages and H2C packets.
    High = 14,
}

/// Bulk OUT endpoints in descriptor order: HIGH, NORMAL, LOW, EXTRA.
const CLASSES: [DmaClass; 4] = [DmaClass::High, DmaClass::Normal, DmaClass::Low, DmaClass::Extra];
const QUEUES: [Queue; 6] =
    [Queue::Voice, Queue::Video, Queue::BestEffort, Queue::Background, Queue::Management, Queue::High];

/// The TX FIFO allocation in 128-byte pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pages {
    pub high: u16,
    pub normal: u16,
    pub low: u16,
    pub extra: u16,
    pub public: u16,
}

/// Pages for the transmit queues. The reserved pages start here.
pub const TX_PAGES: u16 = 1996;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Function {
    pub interface: u8,
    pub input: EndpointDesc,
    /// Two to four, in descriptor order.
    pub outputs: Vec<EndpointDesc>,
}

impl Function {
    fn index(&self, queue: Queue) -> usize {
        match (queue, self.outputs.len()) {
            (Queue::High, _) => 0,
            (Queue::Voice | Queue::Video, _) => 1,
            (Queue::BestEffort, 2) => 1,
            (Queue::Background, 2) => 0,
            (Queue::BestEffort | Queue::Background, _) => 2,
            (Queue::Management, 4) => 3,
            (Queue::Management, _) => 0,
        }
    }

    pub fn endpoint(&self, queue: Queue) -> EndpointDesc {
        self.outputs[self.index(queue)]
    }

    pub fn queue_map(&self) -> u16 {
        QUEUES.iter().fold(0, |map, &q| map | (CLASSES[self.index(q)] as u16) << q as u16)
    }

    pub fn pages(&self) -> Pages {
        let n = self.outputs.len();
        let (low, extra) = (if n > 2 { 64 } else { 0 }, if n > 3 { 64 } else { 0 });
        // One page stays unused between the queues' own pages and the public ones.
        Pages { high: 64, normal: 64, low, extra, public: TX_PAGES - 128 - low - extra - 1 }
    }
}

fn valid(ep: EndpointDesc) -> bool {
    ep.address & 0x70 == 0 && ep.ep_num() != 0 && (1..=1024).contains(&ep.max_packet_size())
}

/// The first `ff/ff/ff` interface's alternate setting 0 with one bulk IN and two to four bulk
/// OUT endpoints. A combination part's Bluetooth interfaces do not match the triple.
pub fn find(config: &[u8]) -> Option<Function> {
    let mut found = None;
    let mut current: Option<(u8, Option<EndpointDesc>, Vec<EndpointDesc>)> = None;
    let mut finish = |current: &mut Option<(u8, Option<EndpointDesc>, Vec<EndpointDesc>)>| {
        if let Some((interface, Some(input), outputs)) = current.take() {
            if found.is_none() && (2..=4).contains(&outputs.len()) {
                found = Some(Function { interface, input, outputs });
            }
        }
    };
    usb::walk_config(config, |item| match item {
        ConfigItem::Interface(i) => {
            finish(&mut current);
            if (i.alt, i.class, i.subclass, i.protocol) == (0, 0xff, 0xff, 0xff) {
                current = Some((i.number, None, Vec::new()));
            }
        }
        ConfigItem::Other { kind: usb::DESC_INTERFACE, .. } => finish(&mut current),
        ConfigItem::Endpoint(ep) => {
            let Some((_, input, outputs)) = &mut current else { return };
            if ep.is_bulk_out() {
                outputs.push(ep);
            }
            if (ep.is_bulk_in() && input.replace(ep).is_some()) || !valid(ep) {
                current = None;
            }
        }
        _ => {}
    });
    finish(&mut current);
    found
}
