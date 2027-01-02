//! Capability-scoped CDC-ECM and CDC-NCM Ethernet.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
extern crate alloc;

mod desc;
mod ecm;
mod ncm;

use alloc::{vec, vec::Vec};
pub use ecm::Notification;
use makepad_os_core::safe_hw::{UsbDeviceCap, UsbError};

const TIMEOUT_MS: u32 = 1000;

pub struct UsbCdcNetDevice<D: UsbDeviceCap> {
    dev: D,
    function: desc::Function,
    mac: [u8; 6],
    rx: Vec<u8>,
    /// No read stays armed: each `receive` is a timed read of its own.
    timed: bool,
    discarding: bool,
    ncm: Option<ncm::Ncm>,
}

pub fn usb_cdc_net_probe<D: UsbDeviceCap>(mut dev: D) -> Result<UsbCdcNetDevice<D>, UsbError> {
    let f = desc::find(dev.config_desc()).ok_or(UsbError::InvalidArg)?;
    let mac = ecm::mac_address(&mut dev, &f)?;
    // Class negotiations take place on the idle data interface (alternate 0).
    let ncm = if f.ncm.is_some() { Some(ncm::Ncm::negotiate(&mut dev, f.comm)?) } else { None };
    if let Some(pipe) = f.notify {
        dev.configure_endpoints(&[pipe])?;
    }
    dev.set_interface(f.data, f.alt)?;
    if f.ncm.is_none_or(|(_, caps)| caps & 1 != 0) {
        if let Err(e) = ecm::set_filter(&mut dev, f.comm) {
            let _ = dev.set_interface(f.data, 0);
            return Err(e);
        }
    }
    // Whole packets, so that an armed read holds the longest transfer.
    let size = ncm.as_ref().map_or(f.max_frame + 1, ncm::Ncm::input_size).next_multiple_of(usize::from(f.input.max_packet_size()));
    Ok(UsbCdcNetDevice { dev, function: f, mac, rx: vec![0; size], timed: true, discarding: false, ncm })
}

impl<D: UsbDeviceCap> UsbCdcNetDevice<D> {
    pub fn mac_address(&self) -> [u8; 6] {
        self.mac
    }
    pub fn max_frame_size(&self) -> usize {
        self.function.max_frame
    }
    pub fn is_ncm(&self) -> bool {
        self.ncm.is_some()
    }
    pub fn into_inner(self) -> D {
        self.dev
    }

    /// Send one USB transfer, returning the number of frames consumed. Retry
    /// the remaining slice for batches larger than an NTB or in ECM mode.
    pub fn transmit(&mut self, frames: &[&[u8]]) -> Result<usize, UsbError> {
        let Some(first) = frames.first() else {
            return Ok(0);
        };
        if let Some(ncm) = &mut self.ncm {
            return ncm.transmit(&mut self.dev, &self.function, frames);
        }
        if !(14..=self.function.max_frame).contains(&first.len()) {
            return Err(UsbError::InvalidArg);
        }
        ecm::write_transfer(&mut self.dev, &self.function, first, true)?;
        Ok(1)
    }

    /// The driver needs `receive` on a timer: its reads are timed ones. Otherwise a read stays
    /// armed, and `receive` has nothing to do until it completes.
    pub fn needs_polling(&self) -> bool {
        self.timed
    }

    /// Receive one bulk transfer, if one came. Frame slices borrow the reusable RX buffer
    /// only for the callback. A discarded ECM transfer delivers zero frames. `timeout_ms` is
    /// for a host that cannot keep a read armed.
    pub fn receive(&mut self, timeout_ms: u32, emit: impl FnMut(&[u8])) -> Result<usize, UsbError> {
        let polled = self.dev.poll_interrupt_in(self.function.input.address, &mut self.rx);
        self.timed = matches!(polled, Err(UsbError::PermissionDenied | UsbError::InvalidArg));
        let n = if self.timed {
            self.dev.bulk_in(self.function.input.address, &mut self.rx, timeout_ms)?
        } else {
            let Some(n) = polled? else { return Ok(0) };
            n
        };
        if let Some(ncm) = &mut self.ncm {
            let bytes = self.rx.get(..n).ok_or(UsbError::Overflow)?;
            ncm.receive(bytes, self.function.max_frame, emit)
        } else {
            ecm::receive(&self.rx, n, self.function.max_frame, &mut self.discarding, emit)
        }
    }

    pub fn notification(&mut self, timeout_ms: u32) -> Result<Notification, UsbError> {
        let (ep, _) = self.function.notify.ok_or(UsbError::InvalidArg)?;
        ecm::notification(&mut self.dev, self.function.comm, ep.address, timeout_ms)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::VecDeque;
    use makepad_os_core::{
        abi::crc32_ieee,
        usb::{DeviceDesc, EndpointDesc, SetupPacket, SsEpCompanionDesc, UsbSpeed},
    };

    #[derive(Debug, PartialEq, Eq)]
    enum Event {
        String,
        Parameters,
        Format16,
        InputSize(u32),
        Notify,
        Alt(u8),
        Filter,
    }
    struct Dongle {
        config: Vec<u8>,
        mac_string: Vec<u8>,
        parameters: [u8; 28],
        alt: u8,
        events: Vec<Event>,
        sent: Vec<Vec<u8>>,
        packets: VecDeque<Vec<u8>>,
        interrupts: VecDeque<Vec<u8>>,
        packets_read: Vec<usize>,
    }

    fn set16(buf: &mut [u8], at: usize, n: u16) {
        buf[at..at + 2].copy_from_slice(&n.to_le_bytes());
    }
    fn get16(buf: &[u8], at: usize) -> usize {
        usize::from(u16::from_le_bytes([buf[at], buf[at + 1]]))
    }

    impl Dongle {
        fn new(ncm: bool) -> Self {
            let sub = if ncm { 0x0d } else { 6 };
            let mut config = vec![
                9, 2, 0, 0, 3, 1, 0, 0x80, 50,
                // Unrelated data interface with attractive endpoints, before the Union.
                9, 4, 0, 1, 2, 0x0a, 0, 0, 0, 7, 5, 0x81, 2, 0, 2, 0, 7, 5, 1, 2, 0, 2, 0, 8, 0x0b, 3, 2, 2, sub, 0, 0,
                9, 4, 3, 0, 1, 2, sub, 0, 0, 5, 0x24, 0, 0x20, 1, 5, 0x24, 6, 3, 4, 13, 0x24, 0x0f, 7, 0, 0, 0, 0,
                0xea, 5, 0, 0, 0,
            ];
            if ncm {
                config.extend_from_slice(&[6, 0x24, 0x1a, 0, 1, 1]);
            }
            config.extend_from_slice(&[
                7,
                5,
                0x85,
                3,
                16,
                0,
                8,
                9,
                4,
                4,
                0,
                0,
                0x0a,
                0,
                0,
                0,
                9,
                4,
                4,
                1,
                2,
                0x0a,
                0,
                u8::from(ncm),
                0,
                7,
                5,
                2,
                2,
                0,
                2,
                0,
                7,
                5,
                0x83,
                2,
                0,
                2,
                0,
            ]);
            let total = config.len() as u16;
            set16(&mut config, 2, total);
            let mut parameters = [0; 28];
            set16(&mut parameters, 0, 28);
            set16(&mut parameters, 2, 3); // supports NTB16 and NTB32
            for base in [4, 16] {
                parameters[base..base + 4].copy_from_slice(&32768u32.to_le_bytes());
                set16(&mut parameters, base + 4, 8);
                set16(&mut parameters, base + 6, 4);
                set16(&mut parameters, base + 8, 16);
            }
            set16(&mut parameters, 26, 4);
            let mut mac_string = vec![26, 3];
            for digit in b"021122334455" {
                mac_string.extend_from_slice(&[*digit, 0]);
            }
            Self {
                config,
                parameters,
                mac_string,
                alt: 0,
                events: vec![],
                sent: vec![],
                packets: VecDeque::new(),
                interrupts: VecDeque::new(),
                packets_read: vec![],
            }
        }

        fn queue_frame(&mut self, data: &[u8]) {
            self.packets.extend(data.chunks(512).map(<[u8]>::to_vec));
            if data.len() % 512 == 0 {
                self.packets.push_back(vec![]);
            }
        }
    }

    impl UsbDeviceCap for Dongle {
        fn device_desc(&self) -> DeviceDesc {
            DeviceDesc { usb_bcd: 0x200, class: 0, max_packet0: 64, vendor: 0x1234, product: 0x5678, configs: 1 }
        }
        fn speed(&self) -> UsbSpeed {
            UsbSpeed::High
        }
        fn config_desc(&self) -> &[u8] {
            &self.config
        }
        fn control_transfer(&mut self, p: SetupPacket, b: &mut [u8], _: u32) -> Result<usize, UsbError> {
            assert_eq!(usize::from(p.length), b.len());
            match (p.request_type, p.request, p.value, p.index) {
                (0x80, 6, 0x0307, 0x0409) => {
                    self.events.push(Event::String);
                    b[..self.mac_string.len()].copy_from_slice(&self.mac_string);
                    return Ok(self.mac_string.len());
                }
                (0xa1, 0x80, 0, 3) => {
                    assert_eq!(self.alt, 0);
                    self.events.push(Event::Parameters);
                    b.copy_from_slice(&self.parameters);
                }
                (0x21, 0x84, 0, 3) => {
                    assert_eq!(self.alt, 0);
                    assert!(b.is_empty());
                    self.events.push(Event::Format16);
                }
                (0x21, 0x86, 0, 3) => {
                    assert_eq!(self.alt, 0);
                    self.events.push(Event::InputSize(u32::from_le_bytes(b.try_into().unwrap())));
                }
                (0x21, 0x43, 14, 3) => {
                    assert_eq!(self.alt, 1);
                    assert!(b.is_empty());
                    self.events.push(Event::Filter);
                }
                _ => panic!("unexpected CDC request {p:?}"),
            }
            Ok(b.len())
        }
        fn configure_endpoints(&mut self, eps: &[(EndpointDesc, Option<SsEpCompanionDesc>)]) -> Result<(), UsbError> {
            assert_eq!(eps.len(), 1);
            assert_eq!(eps[0].0.address, 0x85);
            self.events.push(Event::Notify);
            Ok(())
        }
        fn set_interface(&mut self, i: u8, alt: u8) -> Result<(), UsbError> {
            assert_eq!(i, 4);
            self.alt = alt;
            self.events.push(Event::Alt(alt));
            Ok(())
        }
        fn bulk_in(&mut self, ep: u8, b: &mut [u8], _: u32) -> Result<usize, UsbError> {
            assert_eq!((ep, self.alt), (0x83, 1));
            let mut used = 0;
            while used < b.len() {
                let packet = self.packets.pop_front().expect("missing terminating short packet or ZLP");
                b[used..used + packet.len()].copy_from_slice(&packet);
                self.packets_read.push(packet.len());
                used += packet.len();
                if packet.len() < 512 {
                    break;
                }
            }
            Ok(used)
        }
        fn bulk_out(&mut self, ep: u8, b: &[u8], _: u32) -> Result<usize, UsbError> {
            assert_eq!((ep, self.alt), (2, 1));
            self.sent.push(b.to_vec());
            Ok(b.len())
        }
        fn interrupt_in(&mut self, ep: u8, b: &mut [u8], _: u32) -> Result<usize, UsbError> {
            assert_eq!(ep, 0x85);
            let packet = self.interrupts.pop_front().unwrap();
            b[..packet.len()].copy_from_slice(&packet);
            Ok(packet.len())
        }
        fn reset_endpoint(&mut self, _: u8) -> Result<(), UsbError> {
            panic!("unexpected endpoint reset")
        }
    }

    #[test]
    fn cdc_ecm_mac_string_alt_setting_filter_and_frame_zlp_roundtrip() {
        let mut net = usb_cdc_net_probe(Dongle::new(false)).unwrap();
        assert_eq!(net.mac_address(), [2, 0x11, 0x22, 0x33, 0x44, 0x55]);
        assert!(!net.is_ncm());
        assert_eq!(net.dev.events, [Event::String, Event::Notify, Event::Alt(1), Event::Filter]);
        assert_eq!(net.max_frame_size(), 1514);
        for size in [14, 512, 1300, 1514] {
            let frame: Vec<u8> = (0..size).map(|i| (i >> 4) as u8).collect();
            assert_eq!(net.transmit(&[&frame]).unwrap(), 1);
            let sent = core::mem::take(&mut net.dev.sent);
            assert_eq!(sent[0], frame);
            if size == 512 {
                assert_eq!(sent[1..], [vec![]]);
            } else {
                assert_eq!(sent.len(), 1);
            }
            net.dev.queue_frame(&sent[0]);
            net.dev.packets_read.clear();
            assert_eq!(net.receive(10, |rx| assert_eq!(rx, frame)).unwrap(), 1);
            if size == 512 {
                assert_eq!(net.dev.packets_read, [512, 0]);
            }
        }
        assert_eq!(net.transmit(&[&[0; 1515]]), Err(UsbError::InvalidArg));
        // Oversized frame fills an entire transfer; its short tail would form
        // a valid-looking 64-byte frame on its own. Only the next frame survives.
        net.dev.queue_frame(&[1; 1600]);
        net.dev.queue_frame(&[2; 60]);
        for _ in 0..2 {
            assert_eq!(net.receive(10, |_| panic!("oversized frame leaked")).unwrap(), 0);
        }
        assert_eq!(net.receive(10, |f| assert_eq!(f, [2; 60])).unwrap(), 1);
        net.dev.interrupts.push_back(vec![0xa1, 0, 1, 0, 3, 0, 0, 0]);
        net.dev.interrupts.push_back(vec![0xa1, 0x2a, 0, 0, 3, 0, 8, 0]);
        net.dev.interrupts.push_back(vec![1, 0, 0, 0, 2, 0, 0, 0]);
        assert_eq!(net.notification(10), Ok(Notification::Connection(true)));
        assert_eq!(net.notification(10), Ok(Notification::Speed { downstream_bps: 1, upstream_bps: 2 }));
        let mut d = net.into_inner();
        for mac in [b"031122334455".as_slice(), b"000000000000", b"xx1122334455", b"0211223344556"] {
            d.mac_string = vec![(2 + mac.len() * 2) as u8, 3];
            for &digit in mac {
                d.mac_string.extend_from_slice(&[digit, 0]);
            }
            let net = usb_cdc_net_probe(d).unwrap();
            assert_eq!(net.mac_address(), [2, 0x12, 0x34, 0x56, 0x78, 3]);
            d = net.into_inner();
        }
        let iad = d.config.windows(2).position(|w| w == [8, 0x0b]).unwrap();
        d.config[iad + 3] = 1; // Union's slave falls outside the declared function.
        assert!(usb_cdc_net_probe(d).is_err());
    }

    #[test]
    fn cdc_ncm_ntb16_ndp16_aggregation_chained_ndp_and_hostile_offsets() {
        let mut net = usb_cdc_net_probe(Dongle::new(true)).unwrap();
        assert!(net.is_ncm());
        assert_eq!(
            net.dev.events,
            [
                Event::String,
                Event::Parameters,
                Event::Format16,
                Event::InputSize(16384),
                Event::Notify,
                Event::Alt(1),
                Event::Filter
            ]
        );
        let frames: [&[u8]; 5] = [&[1; 60], &[2; 512], &[3; 63], &[4; 80], &[5; 64]];
        assert_eq!(net.transmit(&frames).unwrap(), 4, "negotiated datagram count limits the batch");
        let wire = net.dev.sent[0].clone();
        assert_eq!(&wire[..4], b"NCMH");
        assert_eq!(get16(&wire, 4), 12);
        assert_eq!(get16(&wire, 6), 0);
        assert_eq!(get16(&wire, 8), wire.len());
        let table = get16(&wire, 10);
        assert_eq!(table % 16, 0);
        assert_eq!(&wire[table..table + 4], b"NCM0");
        for (i, frame) in frames[..4].iter().enumerate() {
            let at = get16(&wire, table + 8 + 4 * i);
            let len = get16(&wire, table + 10 + 4 * i);
            assert_eq!((at + 14) % 8, 4);
            assert_eq!(&wire[at..at + len], *frame);
        }
        net.dev.queue_frame(&wire);
        let mut received = Vec::new();
        assert_eq!(net.receive(10, |f| received.push(f.to_vec())).unwrap(), 4);
        assert_eq!(received, frames[..4]);
        assert_eq!(net.transmit(&frames[4..]).unwrap(), 1);
        assert_eq!(get16(net.dev.sent.last().unwrap(), 6), 1);

        // Independent wire image with non-contiguous tables, a mixed CRC mode,
        // and datagrams stored later than both tables.
        let mut chain = vec![0; 202];
        chain[..12].copy_from_slice(&[78, 67, 77, 72, 12, 0, 9, 0, 202, 0, 16, 0]);
        chain[16..32].copy_from_slice(&[78, 67, 77, 48, 16, 0, 48, 0, 70, 0, 60, 0, 0, 0, 0, 0]);
        chain[48..64].copy_from_slice(&[78, 67, 77, 49, 16, 0, 0, 0, 134, 0, 68, 0, 0, 0, 0, 0]);
        chain[70..130].fill(7);
        chain[134..198].fill(8);
        chain[198..].copy_from_slice(&crc32_ieee(&[8; 64]).to_le_bytes());
        net.dev.queue_frame(&chain);
        received.clear();
        assert_eq!(net.receive(10, |f| received.push(f.to_vec())).unwrap(), 2);
        assert_eq!(received, [vec![7; 60], vec![8; 64]]);

        let mut malformed = vec![chain[..10].to_vec()];
        for (at, val) in [
            (0, 0),
            (8, 203),
            (10, 201),
            (22, 16),
            (54, 16),
            (56, 250),
            (58, 200),
            (56, 70),
            (52, 200),
            (48, 0),
            (200, 0xffff),
        ] {
            let mut broken = chain.clone();
            set16(&mut broken, at, val);
            malformed.push(broken);
        }
        for bad in malformed {
            net.dev.queue_frame(&bad);
            assert!(net.receive(10, |_| panic!("partial delivery from invalid NTB")).is_err());
        }
        let mut d = Dongle::new(true);
        set16(&mut d.parameters, 20, 0);
        assert!(matches!(usb_cdc_net_probe(d), Err(UsbError::InvalidArg)));
    }
}
