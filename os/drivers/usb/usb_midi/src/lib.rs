//! USB-MIDI 1.0 bulk transport. Endpoint address and cable number together identify a port.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
extern crate alloc;

pub mod desc;
pub mod packet;
use alloc::{vec, vec::Vec};
use desc::MidiStreaming;
use makepad_os_core::safe_hw::{UsbDeviceCap, UsbError};
use packet::{MidiDecoder, MidiEvent, MidiPacket};

struct InputPipe {
    address: u8,
    /// No read stays armed: each poll is a timed read of its own.
    timed: bool,
    buf: Vec<u8>,
    cables: Vec<MidiDecoder>,
}
pub struct UsbMidiDriver {
    desc: MidiStreaming,
    inputs: Vec<InputPipe>,
}

pub fn driver_probe(cap: &mut dyn UsbDeviceCap, number: u8, alt: u8) -> Result<UsbMidiDriver, UsbError> {
    let desc = desc::parse(cap.config_desc(), number, alt).ok_or(UsbError::InvalidArg)?;
    if alt == 0 {
        let eps: Vec<_> = desc.endpoints.iter().map(|e| (e.ep, e.companion)).collect();
        cap.configure_endpoints(&eps)?;
    } else {
        cap.set_interface(number, alt)?;
    }
    let inputs = desc
        .endpoints
        .iter()
        .filter(|e| e.ep.is_in())
        .map(|e| InputPipe {
            address: e.ep.address,
            timed: true,
            buf: vec![0; usize::from(e.ep.max_packet_size())],
            cables: e.jacks.iter().map(|_| MidiDecoder::default()).collect(),
        })
        .collect();
    Ok(UsbMidiDriver { desc, inputs })
}

impl UsbMidiDriver {
    pub fn descriptor(&self) -> &MidiStreaming {
        &self.desc
    }
    /// The driver needs `poll` on a timer: an input's reads are timed ones. Otherwise a read
    /// stays armed on each, and `poll` has nothing to do until one completes.
    pub fn needs_polling(&self) -> bool {
        self.inputs.iter().any(|p| p.timed)
    }
    /// The next packet's events, if one came. `timeout_ms` is for a host that cannot keep a
    /// read armed.
    pub fn poll(
        &mut self,
        cap: &mut dyn UsbDeviceCap,
        ep: u8,
        timeout_ms: u32,
        mut emit: impl FnMut(u8, MidiEvent<'_>),
    ) -> Result<(), UsbError> {
        if !cap.is_connected() {
            return Err(UsbError::Disconnected);
        }
        let pipe = self.inputs.iter_mut().find(|p| p.address == ep).ok_or(UsbError::InvalidArg)?;
        let polled = cap.poll_interrupt_in(ep, &mut pipe.buf);
        pipe.timed = matches!(polled, Err(UsbError::PermissionDenied | UsbError::InvalidArg));
        let n = if pipe.timed {
            cap.bulk_in(ep, &mut pipe.buf, timeout_ms)?
        } else {
            let Some(n) = polled? else { return Ok(()) };
            n
        };
        let data = pipe.buf.get(..n).ok_or(UsbError::Overflow)?;
        for p in data.chunks_exact(4) {
            let cable = p[0] >> 4;
            if let Some(decoder) = pipe.cables.get_mut(usize::from(cable)) {
                if let Some(packet) = MidiPacket::decode([p[0], p[1], p[2], p[3]]) {
                    decoder.receive(packet, |e| emit(cable, e));
                } else {
                    decoder.reset();
                }
            }
        }
        if n % 4 != 0 {
            return Err(UsbError::Io);
        }
        Ok(())
    }
    pub fn send(
        &self,
        cap: &mut dyn UsbDeviceCap,
        ep: u8,
        packet: MidiPacket,
        timeout_ms: u32,
    ) -> Result<(), UsbError> {
        if !cap.is_connected() {
            return Err(UsbError::Disconnected);
        }
        if !self
            .desc
            .endpoints
            .iter()
            .any(|e| e.ep.address == ep && e.ep.is_out() && usize::from(packet.cable()) < e.jacks.len())
        {
            return Err(UsbError::InvalidArg);
        }
        if cap.bulk_out(ep, &packet.wire(), timeout_ms)? != 4 {
            return Err(UsbError::Io);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packet::{MidiEncoder, MAX_SYSEX};
    use makepad_os_core::usb::{DeviceDesc, EndpointDesc, SetupPacket, SsEpCompanionDesc, UsbSpeed};

    struct Device {
        cfg: Vec<u8>,
        rx: Vec<u8>,
        tx: Vec<u8>,
    }
    impl UsbDeviceCap for Device {
        fn device_desc(&self) -> DeviceDesc {
            unreachable!()
        }
        fn speed(&self) -> UsbSpeed {
            UsbSpeed::Full
        }
        fn config_desc(&self) -> &[u8] {
            &self.cfg
        }
        fn configure_endpoints(&mut self, eps: &[(EndpointDesc, Option<SsEpCompanionDesc>)]) -> Result<(), UsbError> {
            assert_eq!(eps.iter().map(|e| e.0.address).collect::<Vec<_>>(), [2, 0x81]);
            Ok(())
        }
        fn bulk_in(&mut self, ep: u8, d: &mut [u8], _: u32) -> Result<usize, UsbError> {
            assert_eq!(ep, 0x81);
            d[..self.rx.len()].copy_from_slice(&self.rx);
            Ok(self.rx.len())
        }
        fn bulk_out(&mut self, ep: u8, d: &[u8], _: u32) -> Result<usize, UsbError> {
            assert_eq!(ep, 2);
            self.tx.extend(d);
            Ok(d.len())
        }
        fn interrupt_in(&mut self, _: u8, _: &mut [u8], _: u32) -> Result<usize, UsbError> {
            unreachable!()
        }
        fn control_transfer(&mut self, _: SetupPacket, _: &mut [u8], _: u32) -> Result<usize, UsbError> {
            unreachable!()
        }
        fn reset_endpoint(&mut self, _: u8) -> Result<(), UsbError> {
            unreachable!()
        }
    }

    #[test]
    fn midi_desc_and_all_cin_encode_decode_with_interleaved_realtime_sysex() {
        let m = makepad_os_core::driver::parse_driver_manifest(include_str!("../driver.toml"), "/drivers/usb_midi")
            .unwrap();
        assert!(m.is_usb_driver() && !m.allow_unsafe);
        #[rustfmt::skip]
        let mut cfg=vec![9,2,0,0,1,1,0,128,50, 9,4,4,0,2,1,3,0,0,
            7,0x24,1,0,1,0x71,0,
            6,0x24,2,1,1,0, 6,0x24,2,2,2,0, 9,0x24,3,1,3,1,2,1,0, 9,0x24,3,2,4,1,1,1,0,
            6,0x24,2,1,5,0, 6,0x24,2,2,6,0, 9,0x24,3,1,7,1,6,1,0, 9,0x24,3,2,8,1,5,1,0,
            9,5,2,2,64,0,0,0,0, 6,0x25,1,2,1,5, 9,5,0x81,2,64,0,0,0,0, 6,0x25,1,2,3,7];
        cfg[2] = cfg.len() as u8;
        cfg[23] = (cfg.len() - 18) as u8;
        let mut bad = cfg.clone();
        *bad.last_mut().unwrap() = 5;
        assert!(desc::parse(&bad, 4, 0).is_none(), "OUT endpoint's embedded IN jack cannot back an IN cable");
        let mut cap = Device { cfg, tx: vec![], rx: vec![] };
        let mut driver = driver_probe(&mut cap, 4, 0).unwrap();
        let d = driver.descriptor();
        assert_eq!(d.jacks.len(), 8);
        assert_eq!(d.jacks[2].sources, [(2, 1)]);
        assert_eq!(d.endpoints[0].jacks, [1, 5]);
        assert_eq!(d.endpoints[1].jacks, [3, 7]);

        let cases: &[(u8, &[u8])] = &[
            (2, &[0xf1, 1]),
            (3, &[0xf2, 1, 2]),
            (4, &[0xf0, 1, 2]),
            (5, &[0xf6]),
            (6, &[1, 0xf7]),
            (7, &[1, 2, 0xf7]),
            (8, &[0x87, 2, 3]),
            (9, &[0x97, 2, 3]),
            (10, &[0xa7, 2, 3]),
            (11, &[0xb7, 2, 3]),
            (12, &[0xc7, 2]),
            (13, &[0xd7, 2]),
            (14, &[0xe7, 2, 3]),
            (15, &[0xf8]),
        ];
        for &(cin, bytes) in cases {
            let p = MidiPacket::encode(1, cin, bytes).unwrap();
            assert_eq!(p.wire()[0], 0x10 | cin);
            assert_eq!(p.data(), bytes);
            assert_eq!(MidiPacket::decode(p.wire()), Some(p));
            if !matches!(cin, 4 | 6 | 7) {
                assert_eq!(MidiPacket::from_midi_data(1, p.midi_data()), Some(p));
            }
            driver.send(&mut cap, 2, p, 10).unwrap();
            assert!(cap.tx.ends_with(&p.wire()));
        }
        assert!(MidiPacket::decode([0, 0, 0, 0]).is_none());
        for tail in [vec![0xf7], vec![3, 0xf7], vec![3, 4, 0xf7]] {
            let mut enc = MidiEncoder::default();
            cap.rx.clear();
            let wire = [0xf0, 1, 2, 0xf8]
                .into_iter()
                .chain(tail.iter().copied())
                .filter_map(|b| enc.push(1, b))
                .flat_map(|p| p.wire())
                .collect::<Vec<_>>();
            cap.rx.extend(&wire[..4]);
            cap.rx.extend([0x04, 0xf0, 0x7d, 0]);
            cap.rx.extend(&wire[4..]);
            cap.rx.extend([0x05, 0xf7, 0, 0]);
            let mut ticks = 0;
            let mut sysex = vec![];
            driver
                .poll(&mut cap, 0x81, 50, |c, e| match e {
                    MidiEvent::Message([0xf8, 0, 0]) => {
                        assert_eq!(c, 1);
                        ticks += 1;
                    }
                    MidiEvent::SysEx(s) => sysex.push((c, s.to_vec())),
                    _ => panic!("unexpected MIDI event"),
                })
                .unwrap();
            assert_eq!(ticks, 1);
            let mut expected = vec![0xf0, 1, 2];
            expected.extend(tail);
            assert_eq!(sysex, [(1, expected), (0, vec![0xf0, 0x7d, 0, 0xf7])]);
        }
        let mut enc = MidiEncoder::default();
        let messages = [0x92, 10, 40, 11, 0xf8, 41, 0xf1, 7, 12, 42]
            .into_iter()
            .filter_map(|b| enc.push(0, b))
            .map(|p| p.midi_data())
            .collect::<Vec<_>>();
        assert_eq!(messages, [[0x92, 10, 40], [0xf8, 0, 0], [0x92, 11, 41], [0xf1, 7, 0]]);
        let mut decoder = MidiDecoder::default();
        let mut send = |cin, b: &[u8], expected: Option<&[u8]>| {
            let p = MidiPacket::encode(0, cin, b).unwrap();
            let mut emitted = false;
            decoder.receive(p, |e| {
                emitted = true;
                assert_eq!(e, MidiEvent::SysEx(expected.unwrap()));
            });
            assert_eq!(emitted, expected.is_some());
        };
        send(4, &[0xf0, 1, 2], None);
        for _ in 0..MAX_SYSEX / 3 {
            send(4, &[1, 2, 3], None);
        }
        send(5, &[0xf7], None);
        send(6, &[0xf0, 0xf7], Some(&[0xf0, 0xf7]));
    }
}
