//! The class host over mock devices on a std thread standing in for the controller's.

use super::registry::{self as reg, f32_bits_to_s32, s32_to_f32_bits, EBUSY, ENODEV};
use super::*;
use makepad_os_core::virtio::{EV_KEY, EV_REL};
use makepad_os_core::xhci::trb::Route;
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

struct TestPlatform;

/// The registry is global: tests that attach devices take turns.
static REGISTRY: Mutex<()> = Mutex::new(());

static FUTEXES: Mutex<BTreeMap<usize, Arc<Condvar>>> = Mutex::new(BTreeMap::new());

impl Platform for TestPlatform {
    fn now_ns() -> u64 {
        static START: OnceLock<Instant> = OnceLock::new();
        START.get_or_init(Instant::now).elapsed().as_nanos() as u64
    }
    fn wait(word: &AtomicU32, seen: u32, timeout_ns: Option<u64>) {
        let key = word.as_ptr() as usize;
        let mut table = FUTEXES.lock().unwrap();
        let cond = table.entry(key).or_default().clone();
        let waiting = |_: &mut BTreeMap<usize, Arc<Condvar>>| word.load(Ordering::Acquire) == seen;
        let mut table = match timeout_ns {
            Some(ns) => cond.wait_timeout_while(table, Duration::from_nanos(ns), waiting).unwrap().0,
            None => cond.wait_while(table, waiting).unwrap(),
        };
        if Arc::strong_count(&cond) == 2 { table.remove(&key); }
    }
    fn wake(word: &AtomicU32) {
        if let Some(cond) = FUTEXES.lock().unwrap().get(&(word.as_ptr() as usize)) { cond.notify_all(); }
    }
}

#[derive(Default)]
struct Wire {
    connected: bool,
    hid_in: VecDeque<Vec<u8>>,
    midi_in: VecDeque<Vec<u8>>,
    serial_in: VecDeque<Vec<u8>>,
    midi_out: Vec<u8>,
    serial_out: Vec<u8>,
    line: [u8; 7],
}

/// A device whose endpoints are queues in `wire`: an input with nothing queued times out.
struct Mock {
    cfg: Vec<u8>,
    wire: Arc<Mutex<Wire>>,
}

impl UsbDeviceCap for Mock {
    fn device_desc(&self) -> DeviceDesc {
        DeviceDesc { usb_bcd: 0x200, class: 0xEF, max_packet0: 64, vendor: 0x1209, product: 0x0001, configs: 1 }
    }
    fn speed(&self) -> UsbSpeed {
        UsbSpeed::Full
    }
    fn config_desc(&self) -> &[u8] {
        &self.cfg
    }
    fn control_transfer(&mut self, s: SetupPacket, d: &mut [u8], _: u32) -> Result<usize, UsbError> {
        let mut w = self.wire.lock().unwrap();
        match (s.request_type, s.request) {
            (0x81, 6) => Err(UsbError::Stall), // no report descriptor: the boot protocol
            (0x21, 0x20) => {
                w.line.copy_from_slice(d);
                Ok(7)
            }
            (0xa1, 0x21) => {
                d.copy_from_slice(&w.line);
                Ok(7)
            }
            _ => Ok(d.len()),
        }
    }
    fn bulk_in(&mut self, ep: u8, buf: &mut [u8], _: u32) -> Result<usize, UsbError> {
        let mut w = self.wire.lock().unwrap();
        let q = match ep {
            0x85 => &mut w.midi_in,
            0x84 => &mut w.serial_in,
            _ => return Err(UsbError::Timeout),
        };
        let data = q.pop_front().ok_or(UsbError::Timeout)?;
        buf[..data.len()].copy_from_slice(&data);
        Ok(data.len())
    }
    fn bulk_out(&mut self, ep: u8, data: &[u8], _: u32) -> Result<usize, UsbError> {
        let mut w = self.wire.lock().unwrap();
        match ep {
            0x05 => w.midi_out.extend_from_slice(data),
            0x04 => w.serial_out.extend_from_slice(data),
            _ => return Err(UsbError::Stall),
        }
        Ok(data.len())
    }
    fn interrupt_in(&mut self, ep: u8, buf: &mut [u8], _: u32) -> Result<usize, UsbError> {
        let mut w = self.wire.lock().unwrap();
        let data = if ep == 0x81 { w.hid_in.pop_front() } else { None }.ok_or(UsbError::Timeout)?;
        buf[..data.len()].copy_from_slice(&data);
        Ok(data.len())
    }
    fn reset_endpoint(&mut self, _: u8) -> Result<(), UsbError> {
        Ok(())
    }
    fn configure_endpoints(&mut self, _: &[(EndpointDesc, Option<SsEpCompanionDesc>)]) -> Result<(), UsbError> {
        Ok(())
    }
    fn is_connected(&self) -> bool {
        self.wire.lock().unwrap().connected
    }
}

const BOOT_KEYBOARD: [u8; 25] = [9, 4, 0, 0, 1, 3, 1, 1, 0, 9, 0x21, 0x11, 1, 0, 1, 0x22, 63, 0, 7, 5, 0x81, 3, 8, 0, 10];

fn config(interfaces: u8, body: &[u8]) -> Vec<u8> {
    let total = (9 + body.len()) as u16;
    let mut cfg = vec![9, 2, total as u8, (total >> 8) as u8, interfaces, 1, 0, 0x80, 50];
    cfg.extend_from_slice(body);
    cfg
}

/// A boot keyboard (interface 0), USB-MIDI with two cables each way (1) and a CDC-ACM port
/// (2 and 3, behind an association).
fn composite() -> Vec<u8> {
    #[rustfmt::skip]
    let mut midi = vec![9,4,1,0,2,1,3,0,0, 7,0x24,1,0,1,0,0,
        6,0x24,2,1,1,0, 6,0x24,2,2,2,0, 9,0x24,3,1,3,1,2,1,0, 9,0x24,3,2,4,1,1,1,0,
        6,0x24,2,1,5,0, 6,0x24,2,2,6,0, 9,0x24,3,1,7,1,6,1,0, 9,0x24,3,2,8,1,5,1,0,
        9,5,0x05,2,64,0,0,0,0, 6,0x25,1,2,1,5, 9,5,0x85,2,64,0,0,0,0, 6,0x25,1,2,3,7];
    let ms_total = (midi.len() - 9) as u16;
    midi[14..16].copy_from_slice(&ms_total.to_le_bytes());
    #[rustfmt::skip]
    let acm = [8,0x0b,2,2,2,2,1,0, 9,4,2,0,1,2,2,1,0, 5,0x24,0,0x10,1, 4,0x24,2,6, 5,0x24,6,2,3,
        7,5,0x83,3,8,0,8, 9,4,3,0,2,10,0,0,0, 7,5,0x84,2,64,0,0, 7,5,0x04,2,64,0,0];
    config(4, &[&BOOT_KEYBOARD[..], &midi, &acm].concat())
}

/// Polls `f` for up to two seconds.
fn eventually(what: &str, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(2);
    while !f() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

struct Slots {
    devs: [Mock; 2],
    attached: [bool; 2],
}

impl CapSource for Slots {
    fn with_cap(&mut self, slot: u8, _: &[u8], f: &mut dyn FnMut(&mut dyn UsbDeviceCap)) -> bool {
        let i = usize::from(slot).wrapping_sub(1);
        match self.attached.get(i) {
            Some(true) => {
                f(&mut self.devs[i]);
                true
            }
            _ => false,
        }
    }
}

#[test]
fn kernel_usb_composite_hotplug_and_unplug_zero_leak() {
    let _registry = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    static WAKE: AtomicU32 = AtomicU32::new(0);
    let composite_wire = Arc::new(Mutex::new(Wire { connected: true, ..Wire::default() }));
    let keyboard_wire = Arc::new(Mutex::new(Wire { connected: true, ..Wire::default() }));
    let events = Arc::new(Mutex::new(Vec::<VirtioInputEvent>::new()));
    let unplug = Arc::new(AtomicBool::new(false));
    let (attached_tx, attached_rx) = mpsc::channel();
    let controller = {
        let (cw, kw, events, unplug) = (composite_wire.clone(), keyboard_wire.clone(), events.clone(), unplug.clone());
        std::thread::spawn(move || {
            let mut slots = Slots {
                devs: [Mock { cfg: composite(), wire: cw }, Mock { cfg: config(1, &BOOT_KEYBOARD), wire: kw }],
                attached: [true, true],
            };
            let mut host = KernelUsbHost::<TestPlatform>::new(0, &WAKE);
            let mut claimed = [false; 2];
            for (i, dev) in slots.devs.iter_mut().enumerate() {
                let cfg = dev.cfg.clone();
                let attached = AttachedDevice {
                    slot: i as u8 + 1,
                    route: Route { root_port: i as u8 + 1, string: 0, depth: 0 },
                    speed: UsbSpeed::Full,
                    desc: dev.device_desc(),
                    config_desc: &cfg,
                };
                claimed[i] = host.on_device_attached(attached, dev);
            }
            attached_tx.send(claimed).unwrap();
            let mut sink = |e| events.lock().unwrap().push(e);
            while !unplug.load(Ordering::Acquire) {
                host.service(&mut slots, &mut sink, 256);
                std::thread::sleep(Duration::from_micros(200));
            }
            // The composite device goes; its slot is then empty.
            slots.devs[0].wire.lock().unwrap().connected = false;
            host.on_device_detached(1);
            slots.attached[0] = false;
            while host.service(&mut slots, &mut sink, 256) && host.owes_releases() {}
            host.on_device_detached(2);
            assert_eq!(host.devices(), 0, "every binding is gone");
            assert!(!host.owes_releases(), "every release was handed out");
        })
    };
    let claimed = attached_rx.recv().unwrap();
    assert_eq!(claimed, [true, false], "the composite device is the class host's; the boot keyboard stays the xHCI driver's");

    let mut devs = [UsbDeviceSummary::default(); 4];
    assert_eq!(reg::device_list::<TestPlatform>(&mut devs), 2);
    let (comp, kbd) = if devs[0].slot == 1 { (devs[0], devs[1]) } else { (devs[1], devs[0]) };
    assert_eq!(comp.bound, USB_BOUND_HID | USB_BOUND_MIDI | USB_BOUND_SERIAL, "every class on the composite device bound");
    assert_eq!((comp.vendor, comp.product, comp.interfaces), (0x1209, 0x0001, 4));
    assert_eq!(kbd.bound, USB_BOUND_HID, "the boot keyboard shows as the built-in driver's");
    let mut req = UsbXferReq { kind: USB_XFER_CONTROL, setup: [0x80, 6, 0, 1, 0, 0, 18, 0], len: 18, ..UsbXferReq::default() };
    assert_eq!(reg::device_xfer::<TestPlatform>(kbd.dev_id, &mut req, &mut [0; 18]), -EBUSY, "no raw access to a bound device");
    assert_eq!(req.status, -EBUSY);

    // MIDI: one port per cable, out through the bulk OUT endpoint, in through the IN one.
    let mut ports = [UsbMidiPortInfo::default(); 4];
    assert_eq!(reg::midi_list::<TestPlatform>(&mut ports), 2);
    assert_eq!(ports[0].dirs, USB_MIDI_DIR_IN | USB_MIDI_DIR_OUT);
    let port = ports[1].port_id;
    assert_eq!(reg::midi_send::<TestPlatform>(port, &[[0x09, 0x90, 60, 100]]), 1);
    eventually("the MIDI packet on the wire", || composite_wire.lock().unwrap().midi_out == [0x19, 0x90, 60, 100]);
    composite_wire.lock().unwrap().midi_in.push_back(vec![0x18, 0x80, 64, 0]);
    let mut got = [UsbMidiEvent::default(); 4];
    assert_eq!(reg::midi_recv::<TestPlatform>(&mut got, 2_000_000_000), 1);
    assert_eq!((got[0].port_id, got[0].packet), (port, [0x18, 0x80, 64, 0]), "note off on cable 1");

    // Serial: bytes both ways, then a line setting run as a job on the controller thread.
    let mut serial = [UsbSerialPortInfo::default(); 2];
    assert_eq!(reg::serial_list::<TestPlatform>(&mut serial), 1);
    let tty = serial[0].port_id;
    assert_eq!(reg::serial_write::<TestPlatform>(tty, b"hi", 2_000_000_000), 2);
    eventually("the serial bytes on the wire", || composite_wire.lock().unwrap().serial_out == b"hi");
    composite_wire.lock().unwrap().serial_in.push_back(b"ok".to_vec());
    let mut buf = [0u8; 8];
    assert_eq!(reg::serial_read::<TestPlatform>(tty, &mut buf, 2_000_000_000), 2);
    assert_eq!(&buf[..2], b"ok");
    let cfg = UsbSerialConfig { baud: 115_200, data_bits: 8, what: USB_SERIAL_SET_LINE as u16, ..UsbSerialConfig::default() };
    assert_eq!(reg::serial_config::<TestPlatform>(tty, &cfg), 0);
    assert_eq!(composite_wire.lock().unwrap().line, [0x00, 0xc2, 0x01, 0x00, 0, 0, 8], "115200 8N1 on the wire");

    // The composite's keyboard goes through the full HID driver: `A` pressed and held.
    composite_wire.lock().unwrap().hid_in.push_back(vec![0, 0, 4, 0, 0, 0, 0, 0]);
    eventually("the key press", || events.lock().unwrap().contains(&VirtioInputEvent::new(EV_KEY, 30, 1)));

    // Unplug: the held key is released, waiters and later calls get ENODEV, the lists empty.
    unplug.store(true, Ordering::Release);
    controller.join().unwrap();
    assert_eq!(events.lock().unwrap().iter().filter(|e| **e == VirtioInputEvent::new(EV_KEY, 30, 0)).count(), 1, "one release for the held key");
    assert_eq!(reg::device_list::<TestPlatform>(&mut devs), 0);
    assert_eq!(reg::midi_list::<TestPlatform>(&mut ports), 0);
    assert_eq!(reg::serial_list::<TestPlatform>(&mut serial), 0);
    assert_eq!(reg::serial_read::<TestPlatform>(tty, &mut buf, 0), -i64::from(ENODEV));
    assert_eq!(reg::serial_poll::<TestPlatform>(tty, 0), USB_SERIAL_READY_HANGUP);
    assert_eq!(reg::serial_config::<TestPlatform>(tty, &cfg), -ENODEV);
    assert_eq!(reg::midi_send::<TestPlatform>(port, &[[0x09, 0x90, 60, 100]]), -i64::from(ENODEV));
    assert_eq!(reg::midi_recv::<TestPlatform>(&mut got, 0), -i64::from(reg::EAGAIN), "no packet left behind");
    // Zero leak: the host, its lent capabilities and the registry let go of both devices.
    assert_eq!(Arc::strong_count(&composite_wire), 1, "the composite device is dropped");
    assert_eq!(Arc::strong_count(&keyboard_wire), 1, "the keyboard is dropped");
}

#[test]
fn usb_class_claims_apple_magic_trackpad_despite_boot_mouse_interface() {
    let _registry = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    static WAKE: AtomicU32 = AtomicU32::new(0);
    // Interface 1: boot mouse (03:01:02) on IN 0x83; interface 2: multitouch (03:00:00) on IN 0x81.
    #[rustfmt::skip]
    let body = [9,4,1,0,1,3,1,2,0, 9,0x21,0x11,1,0,1,0x22,50,0, 7,5,0x83,3,8,0,1,
        9,4,2,0,1,3,0,0,0, 9,0x21,0x11,1,0,1,0x22,50,0, 7,5,0x81,3,64,0,1];
    let wires = [(); 2].map(|_| Arc::new(Mutex::new(Wire { connected: true, ..Wire::default() })));
    let mut slots = Slots { devs: wires.clone().map(|wire| Mock { cfg: config(2, &body), wire }), attached: [true, true] };
    let mut host = KernelUsbHost::<TestPlatform>::new(0, &WAKE);
    let mut claimed = [false; 2];
    // The same interfaces from Apple (Magic Trackpad 2) and from anyone else.
    for (i, (dev, vendor)) in slots.devs.iter_mut().zip([0x05ac, 0x1209]).enumerate() {
        let cfg = dev.cfg.clone();
        let attached = AttachedDevice {
            slot: i as u8 + 1,
            route: Route { root_port: i as u8 + 1, string: 0, depth: 0 },
            speed: UsbSpeed::Full,
            desc: DeviceDesc { vendor, product: 0x0265, ..dev.device_desc() },
            config_desc: &cfg,
        };
        claimed[i] = host.on_device_attached(attached, dev);
    }
    assert_eq!(claimed, [true, false], "the Magic Trackpad is the full HID driver's; a plain boot mouse stays on xHCI");
    // Its multitouch reports (one finger landing, then 150 counts right) move the pointer.
    let contact = |x: i16| [x as u8, (x >> 8) as u8 & 0x1f, 0, 0x80, 30, 15, 20, 60, 1];
    for x in [0, 150] {
        let report = [&[0x44u8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0][..], &contact(x)].concat();
        wires[0].lock().unwrap().hid_in.push_back(report);
    }
    let mut events = Vec::new();
    for _ in 0..4 {
        host.service(&mut slots, &mut |e| events.push(e), 256);
    }
    assert!(events.contains(&VirtioInputEvent::new(EV_REL, 0, 29)), "pointer motion: {events:?}");
    host.on_device_detached(1);
    host.on_device_detached(2);
    assert_eq!(host.devices(), 0);
}

#[test]
fn test_usb_class_preemption_no_livelock() {
    let _registry = REGISTRY.lock().unwrap();
    static WAKE: AtomicU32 = AtomicU32::new(0);
    let id = reg::alloc_id();
    let mut entry = DevEntry::new(id, UsbDeviceSummary::default(), &WAKE, Arc::new(Jobs::new()));
    let mut dev = Mock { cfg: composite(), wire: Arc::new(Mutex::new(Wire::default())) };
    let (_driver, port) = usb_cdc_acm::driver_probe(&mut dev, 2).unwrap();
    let tty = id << 4;
    let playback = id << 1;
    entry.serial.push((UsbSerialPortInfo { port_id: tty, ..Default::default() }, Arc::new(SerialShared::new(port, 0))));
    entry.audio_streams.set::<TestPlatform>(false, Some((Arc::new(usb_audio::pcm::AudioRing::new(2)), 2)));
    reg::insert::<TestPlatform>(entry);
    let net = Arc::new(NetShared::new([1; 6], &WAKE));
    assert!(reg::net_attach::<TestPlatform>(&net));
    std::thread::scope(|scope| {
        let start = Arc::new(std::sync::Barrier::new(8));
        for worker in 0..8 {
            let start = start.clone();
            let net = net.clone();
            scope.spawn(move || {
                start.wait();
                for turn in 0..128 {
                    assert_eq!(reg::device_list::<TestPlatform>(&mut []), 1);
                    assert_eq!(reg::audio_channels::<TestPlatform>(playback), Ok(2));
                    assert_eq!(reg::serial_poll::<TestPlatform>(tty, 0), USB_SERIAL_READY_WRITE);
                    net.push_rx::<TestPlatform>(&[worker, turn]);
                    std::thread::yield_now();
                    assert_eq!(reg::net_recv::<TestPlatform>(&mut [0; 2]), Some(2));
                }
            });
        }
    });
    reg::net_detach::<TestPlatform>(&net);
    reg::remove::<TestPlatform>(id);
}

#[test]
fn pcm_float_bits_and_s32_convert_with_integers_only() {
    let s = |x: f32| f32_bits_to_s32(x.to_bits());
    assert_eq!(s(1.0), i32::MAX, "full scale saturates to the largest S32");
    assert_eq!(s(-1.0), -i32::MAX);
    assert_eq!(s(0.5), 1 << 30);
    assert_eq!(s(-0.25), -(1 << 29));
    assert_eq!((s(4.0), s(f32::INFINITY), s(f32::NEG_INFINITY)), (i32::MAX, i32::MAX, -i32::MAX), "out of range clips");
    assert_eq!((s(0.0), s(-0.0), s(f32::NAN), s(f32::MIN_POSITIVE / 2.0)), (0, 0, 0, 0), "zero, NaN and subnormals are silence");
    for v in [1 << 30, -(1 << 29), 3 << 20, -12_345 << 8, 1] {
        assert_eq!(f32_bits_to_s32(s32_to_f32_bits(v)), v, "{v} survives the round trip");
    }
    assert_eq!(f32::from_bits(s32_to_f32_bits(i32::MIN)), -1.0);
    assert_eq!(f32::from_bits(s32_to_f32_bits(1 << 30)), 0.5);
    assert_eq!(s32_to_f32_bits(0), 0);
}
