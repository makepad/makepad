use crate::{
    descriptors::*, dwc3_dev::*, front_sim::*, gadget::*, passthrough::*, port::*, simulator::Simulator, telemetry::*, usb2::*,
};
use makepad_os_core::{
    safe_hw::UsbError,
    drv::{Clock, DmaAlloc, DmaMem, Mmio},
    hal::HalError,
    usb::{self, ConfigItem},
};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};

mod audio;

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
                    0x25 if ms => assert!(jacks.contains(&b[at + 4])),
                    0x21 => {
                        let r = p.hid(hid_reports).unwrap().report();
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
                ConfigItem::Interface(i) => assert!(ifaces.insert(i.number) || i.alt != 0),
                ConfigItem::Endpoint(e) => {
                    assert!(eps.insert(e.address) || e.address == AUDIO_OUT);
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
                GadgetProfile::HidGamepad => &[GAMEPAD_IN],
                GadgetProfile::HidMedia => &[MEDIA_IN],
                GadgetProfile::UsbMidi => &[MIDI_IN, MIDI_OUT],
                GadgetProfile::CdcSerial => &[NOTIFY_IN, SERIAL_IN, SERIAL_OUT],
                GadgetProfile::CompositeDebug => &[KEY_IN, MOUSE_IN, MIDI_IN, MIDI_OUT],
                GadgetProfile::UsbAudio => &[AUDIO_OUT],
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
                pan: 2,
            })
            .unwrap();
            h.drain(&mut e).unwrap();
            assert_eq!(h.received.pop_front(), Some((MOUSE_IN, vec![3, 251, 11, 255, 2])));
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
        if p == GadgetProfile::HidGamepad {
            let pad = GamepadReport { buttons: 0x8001, hat: 3, left: [-128, 127], right: [5, -5] };
            e.gamepad(pad).unwrap();
            h.drain(&mut e).unwrap();
            assert_eq!(h.received.pop_front(), Some((GAMEPAD_IN, vec![1, 0x80, 3, 129, 127, 5, 251])));
            let get = SetupPacket::class_interface_in(GET_REPORT, 0x0100, 0, 7);
            assert_eq!(h.control(&mut e, get, &[]).unwrap(), pad.bytes());
            assert_eq!(h.control(&mut e, SetupPacket::hid_set_protocol(0, 0), &[]), Err(Error::Stalled));
        }
        if p == GadgetProfile::HidMedia {
            e.media(MediaReport::Consumer(consumer::PLAY_PAUSE)).unwrap();
            let chord = BootKeyboardReport { modifiers: 1, keys: [6, 0, 0, 0, 0, 0] };
            e.media(MediaReport::Macro(chord)).unwrap();
            h.drain(&mut e).unwrap();
            assert_eq!(h.received.pop_front(), Some((MEDIA_IN, vec![1, 0xcd, 0])));
            assert_eq!(h.received.pop_front(), Some((MEDIA_IN, vec![2, 1, 6, 0, 0, 0, 0, 0])));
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
    assert!(e.telemetry.counters.setup_count >= 7 * 10);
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
    for _ in 0..BusTelemetryRing::CAPACITY + 44 {
        r.record(Direction::In, 1, Note::Data, &[7; 64])
    }
    assert_eq!(r.events().count(), BusTelemetryRing::CAPACITY);
    assert_eq!(r.events().next().unwrap().seq, 45);
    assert_eq!(r.events().last().unwrap().len, 32);
    r.clear();
    assert_eq!(r.events().count(), 0);
    assert_eq!(r.counters.tx_bytes, (BusTelemetryRing::CAPACITY as u64 + 44) * 64);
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
    /// The two parameters of each endpoint's last DEPCFG, by command register.
    configs: RefCell<BTreeMap<u32, [u32; 2]>>,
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
            let left = old.saturating_sub(v);
            // The controller halts once software has taken its last events.
            if left == 0 && m.get(&DCTL).is_some_and(|dctl| dctl & RUN_STOP == 0) {
                m.insert(DSTS, 1 << 22);
            }
            left
        } else if o == DCTL {
            let pending = *m.get(&GEVNTCOUNT).unwrap_or(&0) != 0;
            m.insert(DSTS, if v & RUN_STOP == 0 && !pending { 1 << 22 } else { 0 });
            v & !CSFTRST
        } else if (0xc80c..0xca00).contains(&o) && o % 16 == 12 {
            self.commands.borrow_mut().push((o, v));
            if v & 15 == DEPCFG {
                self.configs.borrow_mut().insert(o, [m[&(o - 4)], m[&(o - 8)]]);
            }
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
    let mut e = GadgetEngine::new(GadgetProfile::CompositeDebug);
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
    assert_eq!(e.state, DeviceState::Attached, "the pull-up stays on for the next host");
    assert_ne!(r.r32(DCTL) & RUN_STOP, 0);
    r.words.borrow_mut().insert(GEVNTCOUNT, 12);
    halt(&&r, &FakeClock::default(), 1_000_000).unwrap();
    assert_eq!(r.r32(DCTL) & RUN_STOP, 0);
    assert_eq!((r.r32(GEVNTCOUNT), r.r32(DEVTEN), r.r32(DALEPENA)), (0, 0, 0));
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

/// Walk a HID report descriptor and total its input bits per report ID.
fn input_bits(d: &[u8]) -> BTreeMap<u8, u32> {
    let (mut at, mut size, mut count, mut id, mut depth) = (0, 0, 0, 0, 0);
    let mut bits = BTreeMap::new();
    while at < d.len() {
        let n = [0, 1, 2, 4][usize::from(d[at] & 3)];
        let value = d[at + 1..at + 1 + n].iter().rev().fold(0, |v, &b| v << 8 | u32::from(b));
        match d[at] & 0xfc {
            0x74 => size = value,
            0x94 => count = value,
            0x84 => id = value as u8,
            0x80 => *bits.entry(id).or_insert(0) += size * count,
            0xa0 => depth += 1,
            0xc0 => depth -= 1,
            _ => {}
        }
        at += 1 + n;
    }
    assert_eq!((at, depth), (d.len(), 0));
    bits
}
#[test]
fn report_descriptors_match_the_reports_sent() {
    let bits = |r: &[u8]| r.len() as u32 * 8;
    let one = |hid: Hid, n| assert_eq!(input_bits(hid.report()), [(0, n)].into(), "{hid:?}");
    one(Hid::Keyboard, bits(&BootKeyboardReport::default().bytes()));
    one(Hid::Mouse, bits(&MouseReport::default().bytes()));
    one(Hid::Gamepad, bits(&GamepadReport::default().bytes()));
    // The report ID byte is not part of the descriptor's count.
    let media = |r: MediaReport| r.bytes().1 as u32 * 8 - 8;
    assert_eq!(
        input_bits(Hid::Media.report()),
        [(1, media(MediaReport::Consumer(0))), (2, media(MediaReport::Macro(Default::default())))].into()
    );
    for hid in [Hid::Keyboard, Hid::Mouse, Hid::Gamepad, Hid::Media] {
        assert!(hid.packet() >= input_bits(hid.report()).into_values().max().unwrap() as u16 / 8);
    }
    let hats = [(1, 0), (3, 1), (2, 2), (6, 3), (4, 4), (12, 5), (8, 6), (9, 7), (0, 8), (5, 8), (15, 8)];
    for (arms, hat) in hats {
        let on = |bit: u8| arms & bit != 0;
        assert_eq!(GamepadReport::hat(on(1), on(2), on(4), on(8)), hat, "{arms:04b}");
    }
}
#[test]
fn serial_ends_full_packets_and_holds_the_host_while_unread() {
    let mut e = GadgetEngine::new(GadgetProfile::CdcSerial);
    let mut h = VirtualHostSim::default();
    e.connect(&mut h).unwrap();
    h.enumerate(&mut e).unwrap();
    for (n, packets) in [(1024, vec![512, 512, 0]), (513, vec![512, 1]), (3, vec![3])] {
        e.serial(&vec![7; n]).unwrap();
        h.drain(&mut e).unwrap();
        assert_eq!(h.received.drain(..).map(|(_, b)| b.len()).collect::<Vec<_>>(), packets);
    }
    let mut sent = 0;
    while h.can_send(SERIAL_OUT) {
        h.send_out(&mut e, SERIAL_OUT, &[1; 512]).unwrap();
        sent += 512;
    }
    assert!((GadgetEngine::RX_HOLD..GadgetEngine::RX_HOLD + 512).contains(&sent));
    assert_eq!(e.serial_rx.drain(..).count(), sent);
    h.drain(&mut e).unwrap();
    assert!(h.can_send(SERIAL_OUT), "reading makes room again");
}
#[test]
fn telemetry_names_what_the_host_asked() {
    let name = |s: SetupPacket| {
        let mut ring = BusTelemetryRing::default();
        ring.record(Direction::Setup, 0, Note::Setup, &s.to_u64().to_le_bytes());
        let event = ring.events().next().unwrap();
        assert_eq!(BusEvent::parse(&event.bytes()), Some(event));
        event.describe()
    };
    assert_eq!(name(SetupPacket::get_descriptor(1, 0, 18)), "GET_DESCRIPTOR(Device)");
    assert_eq!(name(SetupPacket::new(0, SET_ADDRESS, 5, 0, 0)), "SET_ADDRESS(5)");
    assert_eq!(name(SetupPacket::set_configuration(1)), "SET_CONFIGURATION(1)");
    assert_eq!(name(SetupPacket::class_interface_out(SET_CONTROL_LINE_STATE, 1, 0, 0)), "SET_CONTROL_LINE_STATE(DTR 1 RTS 0)");
    let mut ring = BusTelemetryRing::default();
    ring.record(Direction::In, MIDI_IN, Note::Midi, &MidiEventPacket::note_on(0, 60, 100).0);
    ring.record(Direction::Out, MIDI_OUT, Note::Midi, &MidiEventPacket::pitch_bend(1, 0).0);
    ring.record(Direction::Bus, 0, Note::Stall, &[]);
    let text: Vec<_> = ring.events().map(|e| format!("{}: {}", e.title(), e.describe())).collect();
    assert_eq!(text, ["EP83 IN 4B: Note on C4 v100 ch1", "EP03 OUT 4B: Pitch bend -8192 ch2", "BUS: STALL"]);
    assert_eq!(ring.since(1).count(), 2);
    for n in 0..=255 {
        let mut raw = ring.events().next().unwrap().bytes();
        raw[14] = n;
        assert_eq!(BusEvent::parse(&raw).map(|e| e.note as u8), (n < 26).then_some(n));
    }
}
#[test]
fn every_profile_runs_through_the_port_against_the_simulated_host() {
    let mut sim = Simulator::default();
    assert_eq!(sim.call(OP_VERSION, 0, &mut []), PORT_VERSION);
    assert_eq!(sim.send(Input::Keyboard, &[0; 8]), ENOTCONN);
    let mut seen = 0;
    for profile in GadgetProfile::ALL {
        assert_eq!(sim.connect(profile), 0);
        assert!(!sim.status().unwrap().configured(), "the old function is gone at once");
        sim.tick(1).unwrap();
        let status = sim.status().unwrap();
        assert!(status.configured() && status.profile == profile && status.address == 7);
        assert_eq!((status.vendor, status.product), (VENDOR, product_id(profile)));
        let ok = |n: i64, len: usize| assert_eq!(n, len as i64, "{profile:?}");
        if profile.keyboard() {
            ok(sim.send(Input::Keyboard, &BootKeyboardReport { modifiers: 0, keys: [0x39, 0, 0, 0, 0, 0] }.bytes()), 8);
        }
        if profile.mouse() {
            ok(sim.send(Input::Mouse, &MouseReport { dx: 4, ..Default::default() }.bytes()), 5);
        }
        if profile.midi() {
            ok(sim.send(Input::Midi, &MidiEventPacket::note_on(0, 64, 90).0), 4);
        }
        match profile {
            GadgetProfile::HidGamepad => ok(sim.send(Input::Gamepad, &GamepadReport::default().bytes()), 7),
            GadgetProfile::HidMedia => ok(sim.send(Input::Media, &[1, 0xe9, 0]), 3),
            GadgetProfile::CdcSerial => assert_eq!(sim.write_serial(&mut b"hi".to_vec()), 2),
            _ => assert_eq!(sim.send(Input::Gamepad, &GamepadReport::default().bytes()), EINVAL),
        }
        for _ in 0..4 {
            sim.tick(1).unwrap()
        }
        assert_eq!(sim.status().unwrap().leds.caps(), profile.keyboard());
        let mut midi = Vec::new();
        sim.receive_midi(&mut midi);
        assert_eq!(midi.len(), usize::from(profile.midi()));
        let mut serial = [0; 512];
        let n = sim.receive_serial(&mut serial);
        assert_eq!(serial[..n].ends_with(b"hi"), profile == GadgetProfile::CdcSerial);
        let mut events = Vec::new();
        sim.events(seen, &mut events);
        assert!(events.windows(2).all(|w| w[1].seq == w[0].seq + 1));
        // Audio packets are too many for the log.
        let sends = profile != GadgetProfile::UsbAudio;
        assert_eq!(events.iter().any(|e| e.dir == Direction::In && e.ep != 0), sends, "{profile:?}");
        assert!(!events.iter().any(|e| e.note.error()));
        seen = events.last().unwrap().seq;
        assert!(!outline(profile, Speed::High).is_empty());
    }
    assert_eq!(sim.disconnect(), 0);
    sim.tick(1).unwrap();
    assert_eq!(sim.status().unwrap().state, LinkState::Detached);
    assert_eq!(sim.call(OP_CONNECT, 8, &mut []), EINVAL);
    assert_eq!(sim.call(99, 0, &mut []), EINVAL);
    assert_eq!(sim.call(OP_STATUS, 0, &mut [0; 63]), EINVAL);
}
/// A host that reads nothing after it configured the device.
fn stuck(profile: GadgetProfile) -> (RefCell<GadgetPort>, GadgetWorker, VirtualHostSim) {
    let (port, mut worker, mut host) = (RefCell::new(GadgetPort::default()), GadgetWorker::default(), VirtualHostSim::default());
    port.borrow_mut().call(OP_CONNECT, profile as u32, &mut []);
    assert_eq!(worker.turn(&port, &mut host, 0), Some(1));
    host.enumerate(&mut worker.engine).unwrap();
    worker.publish(&port);
    (port, worker, host)
}
#[test]
fn full_queues_keep_releases_silence_midi_and_push_back_on_serial() {
    let (port, mut worker, mut host) = stuck(GadgetProfile::CompositeDebug);
    let press = |key| BootKeyboardReport { modifiers: 0, keys: [key, 0, 0, 0, 0, 0] }.bytes();
    for i in 0..200 {
        assert_eq!(port.borrow_mut().call(OP_INPUT, Input::Keyboard as u32, &mut press(4 + i % 20)), 8);
        let mut note = MidiEventPacket::note_on(0, 60, 100).0;
        assert_eq!(port.borrow_mut().call(OP_INPUT, Input::Midi as u32, &mut note), 4);
        assert_eq!(port.borrow_mut().call(OP_INPUT, Input::Midi as u32, &mut note), 4);
        let mut step = MouseReport { dx: 1, dy: -1, ..Default::default() }.bytes();
        assert_eq!(port.borrow_mut().call(OP_INPUT, Input::Mouse as u32, &mut step), 5);
    }
    port.borrow_mut().call(OP_INPUT, Input::Keyboard as u32, &mut press(0));
    assert!(port.borrow().status.overflows > 0);
    for _ in 0..20 {
        worker.turn(&port, &mut host, 1);
    }
    let sent = |ep| host.received.iter().filter(move |(e, _)| *e == ep).map(|(_, b)| b.clone());
    assert_eq!(sent(KEY_IN).last().unwrap(), press(0), "the release is never lost");
    assert_eq!(sent(MOUSE_IN).map(|b| i32::from(b[1] as i8)).sum::<i32>(), 200, "motion adds up");
    assert_eq!(sent(MIDI_IN).next().unwrap(), MidiEventPacket::control_change(0, 123, 0).0);
    assert!(worker.engine.telemetry.events().any(|e| e.note == Note::Overflow));

    let (port, mut worker, mut host) = stuck(GadgetProfile::CdcSerial);
    let mut taken = 0;
    let refused = loop {
        let n = port.borrow_mut().call(OP_INPUT, Input::Serial as u32, &mut [b'x'; 3000]);
        if n < 0 {
            break n;
        }
        taken += n as usize;
    };
    assert_eq!(refused, EAGAIN);
    for _ in 0..20 {
        worker.turn(&port, &mut host, 1);
    }
    assert_eq!(host.received.iter().map(|(_, b)| b.len()).sum::<usize>(), taken, "nothing accepted is lost");
}
#[test]
fn an_event_driven_port_is_due_only_for_what_raises_no_event() {
    let (port, mut worker, mut host) = stuck(GadgetProfile::CompositeDebug);
    worker.event_driven = true;
    assert_eq!(worker.turn(&port, &mut host, 1), Some(1000), "nothing to do");
    // The host asks for the keyboard's report every 40 ms while nothing changes.
    host.control(&mut worker.engine, SetupPacket::class_interface_out(SET_IDLE, 10 << 8, 0, 0), &[]).unwrap();
    assert_eq!(worker.turn(&port, &mut host, 0), Some(40));
    assert_eq!(worker.turn(&port, &mut host, 30), Some(10));
    port.borrow_mut().call(OP_DISCONNECT, 0, &mut []);
    assert_eq!(worker.turn(&port, &mut host, 0), None);

    // A host that sends faster than the app reads is held, and let go once the app has read.
    let (port, mut worker, mut host) = stuck(GadgetProfile::CdcSerial);
    worker.event_driven = true;
    let mut sent = 0;
    while host.can_send(SERIAL_OUT) {
        host.send_out(&mut worker.engine, SERIAL_OUT, &[b'x'; 512]).unwrap();
        worker.turn(&port, &mut host, 0);
        sent += 512;
    }
    assert_eq!(worker.turn(&port, &mut host, 0), Some(1000), "held until the app reads");
    let mut taken = 0;
    while port.borrow_mut().call(OP_RECEIVE, Input::Serial as u32, &mut [0; 512]) > 0 {
        taken += 512;
    }
    assert_eq!(worker.turn(&port, &mut host, 0), Some(0), "room again: the endpoint is armed next");
    worker.turn(&port, &mut host, 0);
    assert!(host.can_send(SERIAL_OUT));
    while port.borrow_mut().call(OP_RECEIVE, Input::Serial as u32, &mut [0; 512]) > 0 {
        taken += 512;
    }
    assert_eq!(taken, sent);
}
#[test]
fn a_controller_failure_turns_the_port_off_and_the_next_connect_starts_again() {
    let port = RefCell::new(GadgetPort::default());
    let mut worker = GadgetWorker::default();
    let opened = Cell::new(0);
    let mut transport = OnDemand::new(|| {
        opened.set(opened.get() + 1);
        if opened.get() == 1 { Err(Error::Hardware) } else { Ok(VirtualHostSim::default()) }
    });
    assert_eq!(worker.turn(&port, &mut transport, 1), None, "nothing is touched before a connect");
    assert_eq!(opened.get(), 0);
    port.borrow_mut().call(OP_CONNECT, 0, &mut []);
    assert_eq!(worker.turn(&port, &mut transport, 1), None);
    assert_eq!(port.borrow().status.error, Some(Error::Hardware));
    assert!(worker.engine.telemetry.events().any(|e| e.note == Note::HardwareError));
    port.borrow_mut().call(OP_CONNECT, 0, &mut []);
    assert_eq!(worker.turn(&port, &mut transport, 1), Some(1));
    let status = port.borrow().status;
    assert_eq!((status.state, status.error), (LinkState::Attached, None));
    assert_eq!(PortStatus::parse(&status.bytes()), Some(status));
}
#[test]
fn otg0_wiring_touches_only_its_own_fields() {
    use crate::otg0::*;
    /// Hiword-masked registers: the high half selects the bits a write changes.
    #[derive(Default)]
    struct Masked(RefCell<BTreeMap<u32, u32>>, RefCell<Vec<(u32, u32)>>);
    impl Mmio for Masked {
        fn r8(&self, _: u32) -> u8 { panic!() }
        fn r16(&self, _: u32) -> u16 { panic!() }
        fn w8(&self, _: u32, _: u8) { panic!() }
        fn w16(&self, _: u32, _: u16) { panic!() }
        fn r32(&self, o: u32) -> u32 { self.0.borrow().get(&o).copied().unwrap_or(0) }
        fn w32(&self, o: u32, v: u32) {
            let mask = v >> 16;
            let new = self.r32(o) & !mask | v & mask;
            self.0.borrow_mut().insert(o, new);
            self.1.borrow_mut().push((o, mask));
        }
    }
    let (grf, cru) = (Masked::default(), Masked::default());
    // Reset values, and everything the boot loader could have left on.
    for (reg, value) in [(USB3OTG0_CON1, 0x1100), (USB20_PHY0_CON0, 0xffff), (USB20_PHY0_CON1, 0x1452), (USB3PHY0_CON0, 0x99c8)] {
        grf.0.borrow_mut().insert(reg, value);
    }
    for reg in [CLKGATE_CON6, SOFTRST_CON18] {
        cru.0.borrow_mut().insert(reg, 0xffff);
    }
    assert!(prepare(&grf, &cru, &FakeClock::default()));
    assert_eq!(grf.r32(USB3OTG0_CON1), 0x0101);
    assert_eq!(grf.r32(USB20_PHY0_CON0), 0xffff & !0x1f8d, "host0's bits stay");
    assert_eq!(grf.r32(USB20_PHY0_CON1), 0x1652);
    assert_eq!(cru.r32(CLKGATE_CON6), 0xffdf);
    assert_eq!(cru.r32(SOFTRST_CON18), 0xffdf, "the other controller's reset stays as it was");
    assert!(cru.1.borrow().iter().all(|&(_, mask)| mask == 1 << 5));
    assert!(grf.1.borrow().iter().all(|(reg, _)| [USB3OTG0_CON1, USB20_PHY0_CON0, USB20_PHY0_CON1, USB3PHY0_CON0].contains(reg)));
    assert!(!cable(&grf));
    grf.0.borrow_mut().insert(SOC_STATUS3, 1 << 12);
    assert!(cable(&grf));
}

#[test]
fn dynamic_endpoints_take_free_physical_ones_and_keep_the_others_when_one_interface_switches() {
    let config = |eps: &[(u8, u8, u16)]| {
        let mut b = vec![9, 2, 0, 0, 1, 1, 0, 0x80, 50];
        for &(address, kind, size) in eps {
            let [lo, hi] = size.to_le_bytes();
            b.extend([7, 5, address, kind, lo, hi, 4]);
        }
        b[2] = b.len() as u8;
        b
    };
    let bring_up = |params| {
        let r = Box::leak(Box::new(Regs::default()));
        r.w32(GSNPSID, 0x5533_310a);
        r.w32(GHWPARAMS3, params);
        let t = Dwc3Device::new(&*r, Alloc(Memory(Rc::default()), Rc::default()), FakeClock::default()).unwrap();
        (&*r, t)
    };
    // The last DEPCFG of a physical endpoint: its USB number with direction, and its FIFO.
    let assigned = |r: &Regs, ep: u8| {
        let [_, _, _, cmd] = depcmd_regs(ep);
        let [p0, p1] = r.configs.borrow()[&cmd];
        (p1 >> 25, p0 >> 17 & 31)
    };
    let (r, mut t) = bring_up(0);
    t.soft_connect(Speed::High).unwrap();
    t.configure_endpoints(&config(&[(0x81, 3, 8), (0x05, 2, 512), (0x88, 2, 512), (0x8f, 3, 1024)])).unwrap();
    // EP1 IN keeps its own index; EP5 OUT too (10); EP8 and EP15 IN lie beyond and take free ones.
    assert_eq!(r.r32(DALEPENA), 3 | 1 << 3 | 1 << 10 | 1 << 5 | 1 << 7);
    assert_eq!([assigned(r, 3), assigned(r, 5), assigned(r, 7)], [(3, 1), (17, 2), (31, 3)]);
    assert_eq!(assigned(r, 10), (10, 0));
    t.arm_out(5, 512).unwrap();
    t.queue_in(0x88, &[7; 512]).unwrap();
    assert_eq!(t.queue_in(0x82, &[]), Err(Error::Invalid), "not configured");
    let before = r.commands.borrow().len();
    t.switch_endpoints(&[0x88], &config(&[(0x89, 2, 512)])).unwrap();
    let commands: Vec<_> = r.commands.borrow()[before..].iter().map(|&(_, v)| v & 15).collect();
    assert_eq!(commands, [DEPENDXFER, DEPCFG], "the freed endpoint keeps its transfer resource");
    assert_eq!(assigned(r, 5), (19, 2));
    assert_eq!(t.arm_out(5, 512), Err(Error::Busy), "the other endpoint's transfer runs on");
    // A small core: 6 endpoints, 3 of them IN.
    let (_, mut t) = bring_up(6 << 12 | 3 << 18);
    t.soft_connect(Speed::Full).unwrap();
    t.configure_endpoints(&config(&[(0x88, 2, 64), (0x89, 2, 64), (0x0a, 2, 64)])).unwrap();
    assert_eq!(t.switch_endpoints(&[], &config(&[(0x8a, 2, 64)])), Err(Error::Invalid));
}
#[test]
fn full_speed_devices_limit_the_controller() {
    let r = Regs::default();
    r.w32(GSNPSID, 0x5533_310a);
    let mut t = Dwc3Device::new(&r, Alloc(Memory(Rc::default()), Rc::default()), FakeClock::default()).unwrap();
    t.soft_connect(Speed::Full).unwrap();
    assert_eq!(r.r32(DCFG) & 7, 1);
    t.soft_connect(Speed::High).unwrap();
    assert_eq!(r.r32(DCFG) & 7, 0);
}
#[test]
fn descriptors_are_made_fit_for_usb_2() {
    let mut d = [18, 1, 0x20, 3, 0, 0, 0, 9, 1, 2, 3, 4, 0, 1, 1, 2, 3, 1];
    sanitize_device_desc(&mut d);
    assert_eq!((&d[2..4], d[7]), (&[0x10, 2][..], 64));
    let mut d = [18, 1, 0, 2, 0, 0, 0, 8, 1, 2, 3, 4, 0, 1, 1, 2, 3, 1];
    sanitize_device_desc(&mut d);
    assert_eq!((&d[2..4], d[7]), (&[0, 2][..], 64), "USB 2 versions stay");
    sanitize_device_desc(&mut []);
    #[rustfmt::skip]
    let raw = [
        9, 2, 58, 0, 1, 1, 0, 0x80, 50,
        9, 4, 0, 0, 3, 0xff, 0, 0, 0,
        7, 5, 0x81, 2, 0, 4, 0, 6, 0x30, 15, 0, 0, 0,
        7, 5, 0x82, 3, 0, 0x14, 4, 6, 0x30, 0, 0, 0, 4,
        7, 5, 0x83, 1, 0, 0x14, 1, 0, 9,
    ];
    for (speed, bulk, interrupt) in [(Speed::High, 512u16, 1024u16), (Speed::Full, 64, 64)] {
        let out = sanitize_config_desc(&raw, speed);
        assert_eq!(usize::from(u16::from_le_bytes([out[2], out[3]])), out.len());
        assert_eq!(out.len(), 39, "companions and the malformed tail are gone");
        let mut sizes = Vec::new();
        usb::walk_config(&out, |item| match item {
            ConfigItem::Endpoint(e) => sizes.push(e.max_packet),
            ConfigItem::Other { kind, .. } => panic!("{kind:#x}"),
            _ => {}
        });
        assert_eq!(sizes, [bulk, interrupt, 0x1400]);
    }
}

/// What the scripted front device was asked, and what it does next.
#[derive(Default)]
struct Script {
    requests: Vec<SetupPacket>,
    configured: Vec<usize>,
    out: Vec<(u8, Vec<u8>)>,
    input: BTreeMap<u8, Vec<std::result::Result<Vec<u8>, UsbError>>>,
    /// Times an OUT packet is refused with a NAK first.
    naks: usize,
    gone: bool,
}
struct Scripted {
    script: Rc<RefCell<Script>>,
    speed: Speed,
}
#[rustfmt::skip]
const SCRIPTED: [u8; 64] = [
    9, 2, 64, 0, 2, 1, 0, 0x80, 50,
    9, 4, 0, 0, 2, 0xff, 0, 0, 0,
    7, 5, 0x81, 3, 8, 0, 1,
    7, 5, 0x02, 3, 16, 0, 1,
    9, 4, 1, 0, 0, 0xff, 0, 0, 0,
    9, 4, 1, 1, 2, 0xff, 0, 0, 0,
    7, 5, 0x88, 2, 0, 2, 0,
    7, 5, 0x05, 2, 0, 2, 0,
];
impl FrontUsbHost for Scripted {
    fn speed(&self) -> Speed {
        self.speed
    }
    fn is_connected(&self) -> bool {
        !self.script.borrow().gone
    }
    fn control_transfer(&mut self, s: SetupPacket, data: &mut [u8]) -> std::result::Result<usize, UsbError> {
        self.script.borrow_mut().requests.push(s);
        assert_eq!(data.len(), usize::from(s.length));
        let answer = match (s.request_type, s.request, s.value) {
            (0x80, GET_DESCRIPTOR, 0x100) => vec![18, 1, 0x10, 3, 0, 0, 0, 8, 0x34, 0x12, 0x78, 0x56, 0, 1, 0, 0, 0, 1],
            (0x80, GET_DESCRIPTOR, 0x200) => SCRIPTED.to_vec(),
            (0xc0, 7, _) => vec![0xab; 128],
            (0x80, ..) => return Err(UsbError::Stall),
            _ => return if s.request == 99 { Err(UsbError::Stall) } else { Ok(data.len()) },
        };
        let n = answer.len().min(data.len());
        data[..n].copy_from_slice(&answer[..n]);
        Ok(n)
    }
    fn configure_endpoints(&mut self, config: &[u8]) -> std::result::Result<(), UsbError> {
        self.script.borrow_mut().configured.push(config.len());
        Ok(())
    }
    fn set_interface(&mut self, interface: u8, setting: u8) -> std::result::Result<(), UsbError> {
        self.control_transfer(SetupPacket::set_interface(interface, setting), &mut []).map(|_| ())
    }
    fn reset_endpoint(&mut self, address: u8) -> std::result::Result<(), UsbError> {
        self.control_transfer(SetupPacket::clear_endpoint_halt(address), &mut []).map(|_| ())
    }
    fn poll_in(&mut self, address: u8, buf: &mut [u8]) -> std::result::Result<Option<usize>, UsbError> {
        let mut script = self.script.borrow_mut();
        let Some(queue) = script.input.get_mut(&address).filter(|q| !q.is_empty()) else { return Ok(None) };
        let packet = queue.remove(0)?;
        buf[..packet.len()].copy_from_slice(&packet);
        Ok(Some(packet.len()))
    }
    fn poll_out(&mut self, address: u8, data: &[u8]) -> std::result::Result<Option<usize>, UsbError> {
        let mut script = self.script.borrow_mut();
        if script.naks > 0 {
            script.naks -= 1;
            return Ok(None);
        }
        script.out.push((address, data.to_vec()));
        Ok(Some(data.len()))
    }
}
struct Rig {
    script: Rc<RefCell<Script>>,
    engine: PassthroughEngine,
    ring: BusTelemetryRing,
    host: VirtualHostSim,
}
impl Rig {
    /// Connected, reset and addressed, as a host leaves it before it picks a configuration.
    fn new(speed: Speed) -> Self {
        let script = Rc::new(RefCell::new(Script::default()));
        let engine = PassthroughEngine::new(Box::new(Scripted { script: script.clone(), speed })).unwrap();
        let mut rig = Self { script, engine, ring: Default::default(), host: Default::default() };
        rig.engine.connect(&mut rig.host, &mut rig.ring).unwrap();
        rig.host.bus_reset();
        rig.control(SetupPacket::new(0, SET_ADDRESS, 7, 0, 0), &[]).unwrap();
        rig
    }
    fn configured(speed: Speed) -> Self {
        let mut rig = Self::new(speed);
        rig.control(SetupPacket::set_configuration(1), &[]).unwrap();
        rig.drain();
        rig
    }
    fn control(&mut self, s: SetupPacket, data: &[u8]) -> Result<Vec<u8>> {
        self.host.control(&mut Forwarded { engine: &mut self.engine, ring: &mut self.ring }, s, data)
    }
    fn send(&mut self, ep: u8, data: &[u8]) -> Result {
        self.host.send_out(&mut Forwarded { engine: &mut self.engine, ring: &mut self.ring }, ep, data)
    }
    fn drain(&mut self) {
        self.host.drain(&mut Forwarded { engine: &mut self.engine, ring: &mut self.ring }).unwrap()
    }
    fn asked(&self, request: u8) -> usize {
        self.script.borrow().requests.iter().filter(|s| s.request == request).count()
    }
}
#[test]
fn passthrough_keeps_the_address_here_and_forwards_every_other_request() {
    let mut rig = Rig::new(Speed::High);
    assert_eq!((rig.host.address, rig.engine.state), (7, DeviceState::Addressed(7)));
    assert_eq!(rig.asked(SET_ADDRESS), 0, "the front controller owns the device's address");
    let d = rig.control(SetupPacket::get_descriptor(1, 0, 64), &[]).unwrap();
    assert_eq!((d.len(), &d[2..4], d[7]), (18, &[0x10, 2][..], 64));
    assert_eq!(rig.control(SetupPacket::get_descriptor(2, 0, 9), &[]).unwrap(), SCRIPTED[..9]);
    assert_eq!(rig.control(SetupPacket::get_descriptor(2, 1, 9), &[]), Err(Error::Stalled));
    assert_eq!(rig.control(SetupPacket::get_descriptor(6, 0, 10), &[]), Err(Error::Stalled), "the device's refusal");
    assert_eq!(rig.control(SetupPacket::new(0xc0, 7, 0, 0, 200), &[]).unwrap(), [0xab; 128]);
    assert_eq!(rig.control(SetupPacket::new(0x40, 5, 1, 2, 3), &[1, 2, 3]).unwrap(), []);
    assert_eq!(rig.control(SetupPacket::new(0x40, 99, 0, 0, 3), &[1, 2, 3]), Err(Error::Stalled));
    assert_eq!(rig.control(SetupPacket::new(0x40, 99, 0, 0, 0), &[]), Err(Error::Stalled));
    assert_eq!(rig.control(SetupPacket::new(0x40, 5, 1, 2, 0), &[]).unwrap(), [], "a refusal does not stick");
    let last = *rig.script.borrow().requests.last().unwrap();
    assert_eq!(last, SetupPacket::new(0x40, 5, 1, 2, 0));
}
#[test]
fn passthrough_configures_both_sides_and_moves_interrupt_and_bulk_packets() {
    let mut rig = Rig::configured(Speed::High);
    assert_eq!(rig.engine.state, DeviceState::Configured(1));
    assert_eq!((rig.asked(SET_CONFIGURATION), &rig.script.borrow().configured[..]), (1, &[SCRIPTED.len()][..]));
    assert_eq!(rig.host.endpoints.iter().map(|e| e.address).collect::<Vec<_>>(), [0x81, 2], "setting 0 only");
    rig.send(2, &[1; 16]).unwrap();
    rig.script.borrow_mut().input.insert(0x81, vec![Ok(vec![9; 8]), Ok(vec![]), Ok(vec![8; 3])]);
    rig.drain();
    assert_eq!(rig.script.borrow().out, [(2, vec![1; 16])]);
    assert_eq!(rig.host.received.drain(..).collect::<Vec<_>>(), [(0x81, vec![9; 8]), (0x81, vec![]), (0x81, vec![8; 3])]);

    rig.control(SetupPacket::set_interface(1, 1), &[]).unwrap();
    rig.drain();
    assert_eq!(rig.asked(SET_INTERFACE), 1);
    assert_eq!(rig.host.endpoints.len(), 4);
    assert!(rig.host.can_send(2) && rig.host.can_send(5));
    // The device is busy: the host is held off, and the packet arrives once.
    rig.script.borrow_mut().naks = 3;
    rig.send(5, &[3; 512]).unwrap();
    assert!(!rig.host.can_send(5));
    assert_eq!(rig.control(SetupPacket::new(0xc0, 7, 0, 0, 8), &[]).unwrap().len(), 8, "the control pipe goes on");
    for _ in 0..4 {
        rig.drain()
    }
    assert!(rig.host.can_send(5));
    assert_eq!(rig.script.borrow().out[1..], [(5, vec![3; 512])]);
    rig.control(SetupPacket::set_interface(1, 0), &[]).unwrap();
    assert_eq!(rig.host.endpoints.len(), 2);
    rig.control(SetupPacket::set_configuration(0), &[]).unwrap();
    assert_eq!((rig.engine.state, rig.host.endpoints.len()), (DeviceState::Addressed(7), 0));
}
#[test]
fn passthrough_carries_endpoint_halts_both_ways() {
    let mut rig = Rig::configured(Speed::High);
    rig.script.borrow_mut().input.insert(0x81, vec![Err(UsbError::Stall), Ok(vec![1])]);
    rig.drain();
    assert!(rig.host.received.is_empty(), "halted until the host clears it");
    let stall = *rig.ring.since(0).last().unwrap();
    assert_eq!((stall.note, stall.ep, stall.flags), (Note::Stall, 0x81, FLAG_STALLED));
    rig.control(SetupPacket::clear_endpoint_halt(0x81), &[]).unwrap();
    rig.drain();
    assert_eq!(rig.asked(CLEAR_FEATURE), 1);
    assert_eq!(rig.host.received.pop_front(), Some((0x81, vec![1])));
    rig.control(SetupPacket::new(2, SET_FEATURE, 0, 2, 0), &[]).unwrap();
    assert_eq!(rig.asked(SET_FEATURE), 1);
    assert_eq!(rig.send(2, &[1]), Err(Error::Stalled));
    rig.control(SetupPacket::clear_endpoint_halt(2), &[]).unwrap();
    rig.send(2, &[1]).unwrap();
}
#[test]
fn a_full_speed_host_gets_a_high_speed_packet_in_pieces() {
    let mut rig = Rig::new(Speed::High);
    rig.host.speed = Speed::Full;
    rig.host.bus_reset();
    for s in [SetupPacket::new(0, SET_ADDRESS, 7, 0, 0), SetupPacket::set_configuration(1), SetupPacket::set_interface(1, 1)] {
        rig.control(s, &[]).unwrap();
    }
    rig.script.borrow_mut().input.insert(0x88, vec![Ok(vec![5; 150])]);
    rig.drain();
    assert_eq!(rig.host.received.iter().map(|(_, b)| b.len()).collect::<Vec<_>>(), [64, 64, 22]);
}
thread_local!(static NOW: Cell<u64> = const { Cell::new(0) });
thread_local!(static MATCHES: Cell<u32> = const { Cell::new(0) });
#[test]
fn a_match_calls_whoever_waits_and_ends_the_wait() {
    let mut ring = BusTelemetryRing::default();
    ring.on_match = Some(|| MATCHES.set(MATCHES.get() + 1));
    let mut port = GadgetPort::default();
    let mut look = |cell: &TriggerStatus| port.call(OP_TRIGGER_WAIT, 0, &mut TriggerWait { seen: cell.seq, timeout_ns: 1 }.bytes());
    assert_eq!(look(&ring.trigger.status()), 0, "nothing matched yet");
    ring.record(Direction::Out, 1, Note::Data, &[1]);
    assert_eq!(MATCHES.get(), 0, "no rule, no match");
    ring.rule = TriggerRule { enabled: true, dir_mask: 0xf, ep_filter: TriggerRule::ANY_EP, ..Default::default() };
    ring.record(Direction::Out, 1, Note::Data, &[1]);
    assert_eq!((MATCHES.get(), ring.trigger.status().seq), (1, 1));
    assert_eq!(look(&ring.trigger.status()), 1, "the port's count is not the one the caller knows");
    assert_eq!(port.call(OP_TRIGGER_WAIT, 0, &mut [0; 15]), EINVAL);
    let wait = TriggerWait { seen: u64::MAX - 1, timeout_ns: 1_000_000 };
    assert_eq!(TriggerWait::parse(&wait.bytes()), Some(wait));
}
fn tick() -> u64 {
    NOW.replace(NOW.get() + 1000)
}
#[test]
fn timed_events_and_trigger_rules_reach_the_reader() {
    let mut sim = Simulator::default();
    sim.set_clock(tick);
    let rule = TriggerRule {
        enabled: true,
        dir_mask: 1 << Direction::Out as u8,
        ep_filter: DUT_LOOP_OUT,
        match_len: 2,
        match_offset: 1,
        match_bytes: [0xaa, 0xf1, 0, 0, 0, 0, 0, 0],
        match_mask: [0xff, 0x0f, 0, 0, 0, 0, 0, 0],
        ..Default::default()
    };
    assert_eq!(TriggerRule::parse(&rule.bytes()), Some(rule));
    assert_eq!(sim.call(OP_TRIGGER_RULE, 0, &mut [0; 23]), EINVAL);
    let mut long = rule.bytes();
    long[4] = 9;
    assert_eq!(sim.call(OP_TRIGGER_RULE, 0, &mut long), EINVAL);
    assert_eq!(sim.trigger(), Some(TriggerStatus::default()));
    assert_eq!(sim.set_trigger(rule), 0);
    assert!(sim.trigger().unwrap().armed);
    assert_eq!(sim.forward(SIM_DUT), 0);
    for _ in 0..100 {
        sim.tick(1).unwrap()
    }
    let mut events = Vec::new();
    sim.timed_events(0, &mut events);
    assert!(events.windows(2).all(|w| w[1].t_ns > w[0].t_ns && w[1].seq == w[0].seq + 1));
    assert!(events.iter().all(|e| BusEventV2::parse(&e.bytes()) == Some(*e) && e.flags & FLAG_PASSTHROUGH != 0));
    let hits: Vec<_> = events.iter().filter(|e| e.flags & FLAG_TRIGGER_MATCH != 0).collect();
    assert!(hits.len() == 2 && hits.iter().all(|e| e.ep == DUT_LOOP_OUT && e.payload[..2] == [0x55, 0xaa]));
    assert_eq!(sim.trigger(), Some(TriggerStatus { seq: 2, ns: hits[1].t_ns, armed: true, ep: DUT_LOOP_OUT }));
    let mut old = Vec::new();
    sim.events(0, &mut old);
    assert_eq!(old, events.iter().map(BusEventV2::v1).collect::<Vec<_>>());

    let any = TriggerRule { ep_filter: TriggerRule::ANY_EP, match_len: 0, dir_mask: 0xf, ..rule };
    assert!(any.matches(Direction::Setup, 0, false, &[]));
    assert!(!TriggerRule { only_stall: true, ..any }.matches(Direction::In, 0x81, false, &[]));
    assert!(TriggerRule { only_stall: true, dir_mask: 0, ..any }.matches(Direction::Bus, 0x81, true, &[]));
    assert!(!rule.matches(Direction::Out, DUT_LOOP_OUT, false, &[0x55, 0xaa]), "too short to compare");
}
#[test]
fn the_front_hub_is_listed_protected_forwarded_and_unplugged() {
    let mut sim = Simulator::default();
    let list = sim.front_devices();
    assert_eq!(list.iter().map(|d| d.protected).collect::<Vec<_>>(), [Protection::Wifi, Protection::None, Protection::OsStore]);
    assert_eq!((list[0].vendor, list[0].product, list[0].name()), (0x2357, 0x012d, "Archer T3U Wi-Fi"));
    assert_eq!([SIM_WIFI, SIM_STORE, 77].map(|id| sim.forward(id)), [EBUSY, EBUSY, ENODEV]);
    assert_eq!(sim.call(OP_PROTECT_DEV, SIM_DUT, &mut [Protection::UplinkNet as u8]), 0);
    assert_eq!(sim.forward(SIM_DUT), EBUSY);
    assert_eq!(sim.call(OP_PROTECT_DEV, SIM_DUT, &mut [0]), 0);
    assert_eq!(sim.forward(SIM_DUT), 0);
    sim.tick(1).unwrap();
    let status = sim.status().unwrap();
    assert!(status.configured() && status.passthrough == SIM_DUT && status.address == 7);
    assert_eq!((status.vendor, status.product), (0x1209, 1));
    assert_eq!(PortStatus::parse(&status.bytes()), Some(status));
    assert_eq!(sim.send(Input::Keyboard, &[0; 8]), ENOTCONN, "the app's own functions are off");
    assert_eq!(sim.front_devices()[1].bound, makepad_os_core::abi::USB_BOUND_PASSTHROUGH);
    for _ in 0..300 {
        sim.tick(1).unwrap()
    }
    let mut events = Vec::new();
    sim.timed_events(0, &mut events);
    for (dir, ep) in [(Direction::In, DUT_KEY_IN), (Direction::Out, DUT_SERIAL_OUT), (Direction::In, DUT_SERIAL_IN), (Direction::In, DUT_LOOP_IN)] {
        assert!(events.iter().any(|e| (e.dir, e.ep) == (dir, ep)), "{ep:#x}");
    }
    sim.front.plug(SIM_DUT, false);
    sim.tick(1).unwrap();
    let status = sim.status().unwrap();
    assert_eq!((status.state, status.passthrough, status.error), (LinkState::Detached, 0, None));
    sim.timed_events(events.last().unwrap().seq, &mut events);
    assert_eq!(events.last().unwrap().note, Note::FrontUnplugged);
    assert_eq!(sim.forward(SIM_DUT), ENODEV);
    // Back in the hub it can go again, and a profile takes the port over from it.
    sim.front.plug(SIM_DUT, true);
    assert_eq!(sim.forward(SIM_DUT), 0);
    sim.tick(1).unwrap();
    assert!(sim.status().unwrap().configured());
    assert_eq!(sim.connect(GadgetProfile::HidKeyboard), 0);
    sim.tick(1).unwrap();
    assert_eq!((sim.status().unwrap().passthrough, sim.front_devices()[1].bound & 128), (0, 0));
    assert_eq!(sim.stop_forwarding(), 0);
    sim.tick(1).unwrap();
    assert!(sim.status().unwrap().configured(), "nothing was forwarded, so the profile stays");
}
