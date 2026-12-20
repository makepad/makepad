use crate::{descriptors::*, dwc3_dev::*, gadget::*, telemetry::*, usb2::*};
use makepad_os_core::{
    drv::{Clock, DmaAlloc, DmaMem, Mmio},
    hal::HalError,
    usb::{self, ConfigItem},
};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};

#[test]
fn descriptors_walk_to_the_end_for_every_speed_and_function() {
    for p in GadgetProfile::ALL {
        for speed in [Speed::High, Speed::Full] {
            let d = device(p, 0x1234, 0xabcd);
            let parsed = usb::parse_device(&d).unwrap();
            assert_eq!(
                (parsed.vendor, parsed.product, parsed.max_packet0),
                (0x1234, 0xabcd, 64)
            );
            let b = configuration(p, speed);
            assert_eq!(u16::from_le_bytes([b[2], b[3]]) as usize, b.len());
            let mut at = 0;
            let mut ifaces = BTreeSet::new();
            let mut eps = BTreeSet::new();
            let mut expected = 0;
            let mut jacks = BTreeSet::new();
            let mut hid_reports = 0;
            let mut ms = false;
            while at < b.len() {
                let n = b[at] as usize;
                assert!(n >= 2 && n + at <= b.len());
                match b[at + 1] {
                    4 => {
                        assert_eq!(expected, 0);
                        expected = b[at + 4];
                        ms = b[at + 5..at + 7] == [1, 3]
                    }
                    5 => {
                        assert!(expected > 0);
                        expected -= 1
                    }
                    0x24 if ms => match b[at + 2] {
                        1 => assert_eq!(b[at + 5..at + 7], [37, 0]),
                        2 | 3 => {
                            assert!(jacks.insert(b[at + 4]));
                        }
                        _ => panic!("invalid jack"),
                    },
                    0x25 => assert!(jacks.contains(&b[at + 4])),
                    0x21 => {
                        let r = report(p, hid_reports).unwrap();
                        assert_eq!(&b[at..at + n], &hid_descriptor(r));
                        hid_reports += 1
                    }
                    _ => {}
                }
                at += n;
            }
            assert_eq!(expected, 0);
            assert_eq!(jacks.len(), if p.midi() { 4 } else { 0 });
            usb::walk_config(&b, |item| match item {
                ConfigItem::Interface(i) => assert!(ifaces.insert(i.number)),
                ConfigItem::Endpoint(e) => {
                    assert!(eps.insert(e.address));
                    if e.attributes == 2 {
                        assert_eq!(e.max_packet, speed.bulk())
                    }
                }
                _ => {}
            });
            assert_eq!(ifaces.len(), p.interfaces() as usize);
            let wanted: &[u8] = match p {
                GadgetProfile::HidKeyboard => &[KEY_IN],
                GadgetProfile::HidMouse => &[MOUSE_IN],
                GadgetProfile::UsbMidi => &[MIDI_IN, MIDI_OUT],
                GadgetProfile::CdcSerial => &[NOTIFY_IN, SERIAL_IN, SERIAL_OUT],
                GadgetProfile::CompositeDebug => &[KEY_IN, MOUSE_IN, MIDI_IN, MIDI_OUT],
            };
            assert_eq!(eps, wanted.iter().copied().collect());
            for (i, s) in [(1, "Makepad"), (2, p.product()), (3, "DHO-USB-DBG")] {
                let mut out = [0; 64];
                let n = usb::decode_string_desc_ascii(&string(p, i, 0x409).unwrap(), &mut out).unwrap();
                assert_eq!(&out[..n], s.as_bytes());
            }
        }
    }
}
#[test]
fn enumerate_all_profiles_and_exchange_real_class_traffic() {
    let mut e = GadgetEngine::default();
    let mut h = VirtualHostSim::default();
    e.connect(&mut h).unwrap();
    for p in GadgetProfile::ALL {
        e.switch(&mut h, p).unwrap();
        assert_eq!(e.state, DeviceState::Attached);
        h.enumerate(&mut e).unwrap();
        assert_eq!(e.state, DeviceState::Configured(1));
        assert_eq!(h.address, 7);
        if p.keyboard() {
            let key = BootKeyboardReport {
                modifiers: 2,
                keys: [4, 0, 0, 0, 0, 0],
            };
            e.keyboard(key).unwrap();
            h.leds(&mut e, 31).unwrap();
            assert!(e.leds.caps() && e.leds.scroll() && e.leds.num() && e.leds.compose() && e.leds.kana());
            assert_eq!(h.received.pop_front(), Some((KEY_IN, key.bytes().to_vec())));
        }
        if p.mouse() {
            e.mouse(MouseReport {
                buttons: 3,
                dx: -5,
                dy: 11,
                wheel: -1,
            })
            .unwrap();
            h.drain(&mut e).unwrap();
            assert_eq!(h.received.pop_front(), Some((MOUSE_IN, vec![3, 251, 11, 255])));
            h.control(
                &mut e,
                SetupPacket::hid_set_protocol(u8::from(p.keyboard()), 0),
                &[],
            )
            .unwrap();
            e.mouse(MouseReport::default()).unwrap();
            h.drain(&mut e).unwrap();
            assert_eq!(h.received.pop_front().unwrap().1.len(), 3);
        }
        if p.midi() {
            let packets = [
                MidiEventPacket::note_on(2, 60, 101),
                MidiEventPacket::note_off(2, 60, 0),
                MidiEventPacket::control_change(2, 74, 45),
                MidiEventPacket::pitch_bend(2, 8192),
                MidiEventPacket::control_change(2, 64, 127),
                MidiEventPacket::program_change(2, 4),
            ];
            for (p, wire) in packets.into_iter().zip([
                [9, 0x92, 60, 101],
                [8, 0x82, 60, 0],
                [11, 0xb2, 74, 45],
                [14, 0xe2, 0, 64],
                [11, 0xb2, 64, 127],
                [12, 0xc2, 4, 0],
            ]) {
                e.midi(p).unwrap();
                h.drain(&mut e).unwrap();
                assert_eq!(h.received.pop_front(), Some((MIDI_IN, wire.to_vec())));
                h.send_out(&mut e, MIDI_OUT, &wire).unwrap();
                assert_eq!(e.midi_rx.pop_front(), Some(p))
            }
        }
        if p == GadgetProfile::CdcSerial {
            let line = CdcLineCoding {
                baud: 57600,
                stop_bits: 2,
                parity: 2,
                data_bits: 7,
            };
            h.control(
                &mut e,
                SetupPacket::class_interface_out(SET_LINE_CODING, 0, 0, 7),
                &line.bytes(),
            )
            .unwrap();
            assert_eq!(
                h.control(
                    &mut e,
                    SetupPacket::class_interface_in(GET_LINE_CODING, 0, 0, 7),
                    &[]
                )
                .unwrap(),
                line.bytes()
            );
            assert_eq!(e.lines, CdcControlLines { dtr: true, rts: true });
            let b = vec![42; 800];
            e.serial(&b).unwrap();
            h.drain(&mut e).unwrap();
            while let Some((ep, part)) = h.received.pop_front() {
                assert_eq!(ep, SERIAL_IN);
                h.send_out(&mut e, SERIAL_OUT, &part).unwrap()
            }
            assert_eq!(e.serial_rx.drain(..).collect::<Vec<_>>(), b);
        }
    }
    assert!(e.telemetry.counters.setup_count >= 5 * 10);
}
#[test]
fn malformed_setup_stalls_and_next_setup_recovers() {
    let mut e = GadgetEngine::default();
    let mut h = VirtualHostSim::default();
    e.connect(&mut h).unwrap();
    h.enumerate(&mut e).unwrap();
    assert_eq!(
        h.control(&mut e, SetupPacket::hid_set_report(200, 2, 0, 1), &[1]),
        Err(Error::Stalled)
    );
    assert_eq!(
        h.control(&mut e, SetupPacket::hid_set_report(0, 2, 0, 1), &[]),
        Err(Error::Stalled)
    );
    h.leds(&mut e, 2).unwrap();
    assert_eq!(e.leds.0, 2);
}
#[test]
fn telemetry_wrap_and_clear_preserve_wire_totals() {
    let mut r = BusTelemetryRing::default();
    for _ in 0..300 {
        r.record(Direction::In, 1, "bulk", &[7; 64])
    }
    assert_eq!(r.events().count(), 256);
    assert_eq!(r.events().next().unwrap().seq, 45);
    assert_eq!(r.events().last().unwrap().len, 32);
    r.clear();
    assert_eq!(r.events().count(), 0);
    assert_eq!(r.counters.tx_bytes, 19200);
}

#[derive(Default)]
struct FakeClock(Cell<u64>);
impl Clock for FakeClock {
    fn now_ns(&self) -> u64 {
        self.0.get()
    }
    fn wait(&self, n: u64) {
        self.0.set(self.0.get() + n)
    }
}
#[derive(Default)]
struct Regs {
    transfers: RefCell<BTreeMap<u32, u32>>,
    words: RefCell<BTreeMap<u32, u32>>,
    commands: RefCell<Vec<(u32, u32)>>,
}
impl Mmio for Regs {
    fn r8(&self, _: u32) -> u8 {
        panic!()
    }
    fn r16(&self, _: u32) -> u16 {
        panic!()
    }
    fn w8(&self, _: u32, _: u8) {
        panic!()
    }
    fn w16(&self, _: u32, _: u16) {
        panic!()
    }
    fn r32(&self, o: u32) -> u32 {
        *self.words.borrow().get(&o).unwrap_or(&0)
    }
    fn w32(&self, o: u32, v: u32) {
        let old = self.r32(o);
        let mut m = self.words.borrow_mut();
        let v = if o == GEVNTCOUNT {
            old.saturating_sub(v)
        } else if o == DCTL {
            m.insert(DSTS, if v & RUN_STOP == 0 { 1 << 22 } else { 0 });
            v & !CSFTRST
        } else if (0xc80c..0xca00).contains(&o) && o % 16 == 12 {
            self.commands.borrow_mut().push((o, v));
            if v & 15 == DEPSTRTXFER {
                self.transfers.borrow_mut().insert(o, m[&(o - 8)]);
            }
            1 << 16
        } else {
            v
        };
        m.insert(o, v);
    }
}
#[derive(Clone)]
struct Memory(Rc<RefCell<Vec<u8>>>);
impl DmaMem for Memory {
    fn bus(&self) -> u64 {
        0x10000
    }
    fn len(&self) -> usize {
        self.0.borrow().len()
    }
    fn read(&self, o: usize, d: &mut [u8]) {
        d.copy_from_slice(&self.0.borrow()[o..o + d.len()])
    }
    fn write(&self, o: usize, d: &[u8]) {
        self.0.borrow_mut()[o..o + d.len()].copy_from_slice(d)
    }
    fn r32(&self, o: usize) -> u32 {
        let mut b = [0; 4];
        self.read(o, &mut b);
        u32::from_le_bytes(b)
    }
    fn w32(&self, o: usize, v: u32) {
        self.write(o, &v.to_le_bytes())
    }
    fn r64(&self, o: usize) -> u64 {
        let mut b = [0; 8];
        self.read(o, &mut b);
        u64::from_le_bytes(b)
    }
    fn w64(&self, o: usize, v: u64) {
        self.write(o, &v.to_le_bytes())
    }
}
struct Alloc(Memory, Rc<Cell<usize>>);
impl Dwc3Dma for Alloc {
    fn dsb_osh(&self) { self.1.set(self.1.get() + 1); }
}
impl DmaAlloc for Alloc {
    type Buf = Memory;
    fn alloc(&mut self, n: usize, low: bool) -> std::result::Result<Memory, HalError> {
        assert!(low);
        self.0 .0.borrow_mut().resize(n, 0);
        Ok(self.0.clone())
    }
    fn free(&mut self, b: Memory) {
        b.0.borrow_mut().clear()
    }
}
#[test]
fn dwc3_registers_setup_data_status_and_reset() {
    let r = Regs::default();
    r.w32(GSNPSID, 0x5533_310a);
    let m = Memory(Rc::default());
    let barriers = Rc::new(Cell::new(0));
    let mut t = Dwc3Device::new(&r, Alloc(m.clone(), barriers.clone()), FakeClock::default()).unwrap();
    let mut e = GadgetEngine::new(GadgetProfile::CompositeDebug, 0, [1, 2, 3, 4, 5]);
    e.connect(&mut t).unwrap();
    assert_eq!(barriers.get(), 2, "setup data before HWO and HWO before the doorbell");
    assert_eq!(r.r32(GCTL) >> 12 & 3, 2);
    assert_ne!(r.r32(DCTL) & RUN_STOP, 0);
    assert_eq!(r.r32(DCFG) & 7, 0);
    assert_eq!(r.r64(GEVNTADRLO), m.bus());
    assert_eq!(r.r32(DALEPENA), 3);
    for reg in [0xc80c, 0xc81c] {
        for op in [DEPCFG, DEPXFERCFG] {
            assert!(r.commands.borrow().iter().any(|&(a, v)| a == reg && v & 15 == op))
        }
    }
    let mut offset = 0;
    let mut event = |raw: u32| {
        m.w32(offset, raw);
        offset += 4;
        r.words.borrow_mut().insert(GEVNTCOUNT, 4);
    };
    event(0x101);
    assert!(e.step(&mut t).unwrap());
    assert_eq!(barriers.get(), 4, "event load ordered between count and acknowledgement");
    assert_eq!(e.state, DeviceState::Default);
    event(0x201);
    e.step(&mut t).unwrap();
    assert_eq!(e.speed, Speed::High);
    let slot = |ep: u8| {
        let [_, _, _, cmd] = depcmd_regs(ep);
        (u64::from(r.transfers.borrow()[&cmd]) - m.bus()) as usize
    };
    let setup = slot(0);
    assert_eq!(m.r32(setup + 12) >> 4 & 63, 2);
    let data = (m.r64(setup) - m.bus()) as usize;
    m.w64(data, SetupPacket::new(0, SET_ADDRESS, 17, 0, 0).to_u64());
    m.w32(setup + 8, 0);
    m.w32(setup + 12, 0);
    event(1 << 6);
    e.step(&mut t).unwrap();
    assert_eq!(e.state, DeviceState::Default);
    event((3 << 6) | 2 | (2 << 12));
    e.step(&mut t).unwrap();
    let status = slot(1);
    assert_eq!(m.r32(status + 12) >> 4 & 63, 3);
    m.w32(status + 12, 0);
    event((1 << 6) | 2);
    e.step(&mut t).unwrap();
    assert_eq!(e.state, DeviceState::Addressed(17));
    assert_eq!(r.r32(DCFG) >> 3 & 127, 17);
    let complete = |ep: u8, received: &[u8]| {
        let trb = slot(ep);
        let capacity = m.r32(trb + 8) & 0x00ff_ffff;
        let n = if ep & 1 == 0 {
            m.write((m.r64(trb) - m.bus()) as usize, received);
            received.len() as u32
        } else {
            capacity
        };
        m.w32(trb + 8, capacity - n);
        m.w32(trb + 12, m.r32(trb + 12) & !HWO);
        (1 << 6) | (u32::from(ep) << 1)
    };
    event(complete(
        0,
        &SetupPacket::set_configuration(1).to_u64().to_le_bytes(),
    ));
    e.step(&mut t).unwrap();
    event((3 << 6) | 2 | (2 << 12));
    e.step(&mut t).unwrap();
    event(complete(1, &[]));
    e.step(&mut t).unwrap();
    assert_eq!(e.state, DeviceState::Configured(1));
    assert_eq!(r.r32(DALEPENA), 3 | (1 << 3) | (1 << 5) | (1 << 6) | (1 << 7));
    let note = MidiEventPacket::note_on(0, 60, 100);
    e.midi(note).unwrap();
    e.step(&mut t).unwrap();
    assert_eq!(t.queue_in(MIDI_IN, &[]), Err(Error::Busy));
    let mut wire = [0; 4];
    m.read((m.r64(slot(7)) - m.bus()) as usize, &mut wire);
    assert_eq!(wire, note.0);
    event(complete(7, &[]));
    e.step(&mut t).unwrap();
    event(complete(6, &wire));
    e.step(&mut t).unwrap();
    assert_eq!(e.midi_rx.pop_front(), Some(note));

    event(complete(
        0,
        &SetupPacket::hid_set_report(0, 2, 0, 1).to_u64().to_le_bytes(),
    ));
    e.step(&mut t).unwrap();
    assert_eq!(m.r32(slot(0) + 8), 64);
    event(complete(0, &[2]));
    e.step(&mut t).unwrap();
    assert!(!e.leds.caps());
    event((3 << 6) | 2 | (2 << 12));
    e.step(&mut t).unwrap();
    assert_eq!((m.r32(slot(1) + 12) >> 4) & 63, 4);
    event(complete(1, &[]));
    e.step(&mut t).unwrap();
    assert!(e.leds.caps());

    event(complete(
        0,
        &SetupPacket::get_descriptor(1, 0, 8).to_u64().to_le_bytes(),
    ));
    e.step(&mut t).unwrap();
    assert_eq!(m.r32(slot(1) + 8), 8);
    event(complete(1, &[]));
    e.step(&mut t).unwrap();
    event((3 << 6) | (2 << 12));
    e.step(&mut t).unwrap();
    event(complete(0, &[]));
    e.step(&mut t).unwrap();
    event((3 << 16) | 0x301);
    e.step(&mut t).unwrap();
    assert_eq!(e.state, DeviceState::Suspended);
    event(0x401);
    e.step(&mut t).unwrap();
    assert_eq!(e.state, DeviceState::Configured(1));
    event(1);
    e.step(&mut t).unwrap();
    assert_eq!(e.state, DeviceState::Detached);
    drop(t);
    assert_eq!(m.len(), 0);
}

#[test]
fn idle_repeats_and_endpoint_halt_recover_through_control_pipe() {
    let mut e = GadgetEngine::default();
    let mut h = VirtualHostSim::default();
    e.connect(&mut h).unwrap();
    h.enumerate(&mut e).unwrap();
    h.control(
        &mut e,
        SetupPacket::class_interface_out(SET_IDLE, 2 << 8, 0, 0),
        &[],
    )
    .unwrap();
    e.advance_ms(7);
    h.drain(&mut e).unwrap();
    assert!(h.received.is_empty());
    e.advance_ms(1);
    h.drain(&mut e).unwrap();
    assert_eq!(h.received.pop_front(), Some((KEY_IN, vec![0; 8])));
    h.control(&mut e, SetupPacket::new(2, SET_FEATURE, 0, KEY_IN.into(), 0), &[])
        .unwrap();
    assert_eq!(
        h.control(
            &mut e,
            SetupPacket::new(0x82, GET_STATUS, 0, KEY_IN.into(), 2),
            &[]
        )
        .unwrap(),
        [1, 0]
    );
    e.advance_ms(1000);
    h.drain(&mut e).unwrap();
    assert!(h.received.is_empty());
    h.control(&mut e, SetupPacket::clear_endpoint_halt(KEY_IN), &[])
        .unwrap();
    h.drain(&mut e).unwrap();
    assert_eq!(h.received.len(), 1);
    h.control(&mut e, SetupPacket::set_configuration(0), &[]).unwrap();
    assert_eq!(e.state, DeviceState::Addressed(7));
    assert!(h.endpoints.is_empty());
}
