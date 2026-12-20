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

#[cfg(all(target_arch = "x86_64", feature = "loader-store"))]
#[test]
fn wheel_input_notes_only_new_status_size_or_id_per_attachment() {
    let mut trace = WheelTrace::default();
    let timeout = Err(UsbError::Timeout);
    let mut packet = [1u8; 64];
    assert_eq!(trace.observe(false, timeout, &packet), Some(Err(UsbError::Timeout)));
    assert_eq!(trace.observe(true, timeout, &packet), Some(Err(UsbError::Timeout)));
    assert_eq!(trace.observe(true, Ok(0), &packet), Some(Ok((0, None))));
    assert_eq!(trace.observe(true, Ok(33), &packet), Some(Ok((33, Some(1)))));
    assert_eq!(trace.observe(true, Ok(34), &packet), Some(Ok((34, Some(1)))));
    packet[0] = 2;
    assert_eq!(trace.observe(true, Ok(34), &packet), Some(Ok((34, Some(2)))));
    packet[0] = 0xff;
    assert_eq!(trace.observe(true, Ok(64), &packet), Some(Ok((64, Some(0xff)))));
    for (id, n) in [(1, 34), (2, 34), (0xff, 64), (1, 33), (1, 0)] {
        packet[0] = id;
        packet[2] ^= 0xff;
        assert_eq!(trace.observe(true, Ok(n), &packet), None);
        assert_eq!(trace.observe(true, timeout, &packet), None);
    }
    assert_eq!(trace.observe(true, Err(UsbError::Stall), &packet), Some(Err(UsbError::Stall)));
    assert_eq!(WheelTrace::default().observe(true, Ok(34), &packet), Some(Ok((34, Some(1)))));
}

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
    interrupt_polls: usize,
    midi_in: VecDeque<Vec<u8>>,
    serial_in: VecDeque<Vec<u8>>,
    midi_out: Vec<u8>,
    serial_out: Vec<u8>,
    vendor_controls: Vec<SetupPacket>,
    fail_out: bool,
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
            (0x40, _) => {
                w.vendor_controls.push(s);
                Ok(0)
            }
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
            0x02 if w.fail_out => return Err(UsbError::Timeout),
            0x02 => w.serial_out.extend_from_slice(data),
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
    fn poll_interrupt_in(&mut self, ep: u8, buf: &mut [u8]) -> Result<Option<usize>, UsbError> {
        self.wire.lock().unwrap().interrupt_polls += 1;
        match self.interrupt_in(ep, buf, 0) {
            Err(UsbError::Timeout) => Ok(None),
            result => result.map(Some),
        }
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
fn wheel_interrupt_jobs_distinguish_pending_from_empty_and_short_packets() {
    let _registry = REGISTRY.lock().unwrap();
    static WAKE: AtomicU32 = AtomicU32::new(0);
    let cfg = config(1, &[9, 4, 0, 0, 1, 3, 0, 0, 0, 7, 5, 0x81, 3, 64, 0, 1]);
    let wire = Arc::new(Mutex::new(Wire { connected: true, ..Default::default() }));
    let mut dev = Mock { cfg: cfg.clone(), wire: wire.clone() };
    let mut host = KernelUsbHost::<TestPlatform>::new(0, &WAKE);
    let attached = AttachedDevice {
        slot: 1,
        route: Route { root_port: 1, string: 0, depth: 0 },
        speed: UsbSpeed::Full,
        desc: DeviceDesc { vendor: 0x0eb7, product: 0x0020, class: 0, ..dev.device_desc() },
        config_desc: &cfg,
    };
    assert!(host.on_device_attached(attached, &mut dev));
    let mut read = |endpoint| {
        let b = host.bound[0].as_mut().unwrap();
        let cell = b.cap.cell.clone();
        let req = UsbXferReq { kind: USB_XFER_INTERRUPT, endpoint, timeout_ms: 1, ..Default::default() };
        let mut job = Some(Req::Xfer { req, buf: vec![0xaa; 64] });
        let status = lend(&cell, &mut dev, || exec_req::<TestPlatform>(b, &mut job));
        let Some(Req::Xfer { req, buf }) = job else { unreachable!() };
        (status, req.actual, buf[0])
    };
    assert_eq!(read(1), (-i64::from(reg::EPERM), 0, 0xaa));
    assert_eq!(read(0x81), (-i64::from(reg::ETIMEDOUT), 0, 0xaa));
    wire.lock().unwrap().hid_in.extend([vec![], vec![1; 34]]);
    assert_eq!(read(0x81), (0, 0, 0xaa));
    assert_eq!(read(0x81), (0, 34, 1));
    assert_eq!(wire.lock().unwrap().interrupt_polls, 3);
    host.on_device_detached(1);
}

#[test]
fn serial_bridge_waits_for_explicit_configuration_and_retires_on_uncertain_send() {
    let _registry = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    static WAKE: AtomicU32 = AtomicU32::new(0);
    let ft = config(1, &[
        9, 4, 0, 0, 2, 0xff, 0xff, 0xff, 0, 7, 5, 0x81, 2, 64, 0, 0, 7, 5, 2, 2, 64, 0, 0,
    ]);
    let ch = config(1, &[
        9, 4, 0, 0, 3, 0xff, 1, 2, 0, 7, 5, 2, 2, 32, 0, 0, 7, 5, 0x82, 2, 32, 0, 0, 7, 5, 0x81, 3, 8, 0, 1,
    ]);
    let mut slots = Slots {
        devs: [ft, ch].map(|cfg| Mock { cfg, wire: Arc::new(Mutex::new(Wire { connected: true, ..Default::default() })) }),
        attached: [true; 2],
    };
    let mut host = KernelUsbHost::<TestPlatform>::new(0, &WAKE);
    for (i, (vendor, product)) in [(0x0403, 0x939b), (0x1a86, 0x7523)].into_iter().enumerate() {
        let dev = &mut slots.devs[i];
        let cfg = dev.cfg.clone();
        let attached = AttachedDevice {
            slot: i as u8 + 1,
            route: Route { root_port: i as u8 + 1, string: 0, depth: 0 },
            speed: UsbSpeed::Full,
            desc: DeviceDesc { vendor, product, class: 0, ..dev.device_desc() },
            config_desc: &cfg,
        };
        assert!(host.on_device_attached(attached, dev));
    }
    let mut info = [UsbSerialPortInfo::default(); 2];
    assert_eq!(reg::serial_list::<TestPlatform>(&mut info), 1);
    assert_eq!((info[0].vendor, info[0].product, info[0].transport), (0x0403, 0x939b, USB_SERIAL_BRIDGE));
    let id = info[0].port_id;
    assert_eq!(id, info[0].dev_id << 4);
    assert_eq!(reg::serial_poll::<TestPlatform>(id, 0), 0);
    assert_eq!(reg::serial_write::<TestPlatform>(id, b"test", 0), -i64::from(reg::EPERM));
    assert_eq!(reg::serial_read::<TestPlatform>(id, &mut [0], 0), -i64::from(reg::EPERM));
    assert!(!host.service(&mut slots, &mut |_| {}, 0));
    let wire = slots.devs[0].wire.clone();
    assert!(wire.lock().unwrap().vendor_controls.is_empty());
    let ch = host.bound[1].as_ref().unwrap().raw.as_ref().unwrap();
    assert!(!ch.allows(&UsbXferReq { kind: USB_XFER_BULK, endpoint: 2, ..Default::default() }));
    let mut configure = |what| {
        let bound = host.bound[0].as_mut().unwrap();
        let cell = bound.cap.cell.clone();
        let cfg = UsbSerialConfig { what, baud: 921600, data_bits: 8, ..Default::default() };
        let mut req = Some(Req::SerialConfig { index: 0, cfg });
        lend(&cell, &mut slots.devs[0], || exec_req::<TestPlatform>(bound, &mut req))
    };
    assert_eq!(configure((USB_SERIAL_SET_LINE | USB_SERIAL_SEND_BREAK) as u16), -i64::from(reg::EINVAL));
    assert!(wire.lock().unwrap().vendor_controls.is_empty());
    assert_eq!(configure(USB_SERIAL_SET_LINE as u16), 0);
    assert_eq!(wire.lock().unwrap().vendor_controls.len(), 3);
    assert_eq!(reg::serial_poll::<TestPlatform>(id, 0), USB_SERIAL_READY_WRITE);
    assert_eq!(reg::serial_write::<TestPlatform>(id, b"test", 0), 4);
    assert!(!host.service(&mut slots, &mut |_| {}, 0));
    assert_eq!(wire.lock().unwrap().serial_out, b"test");
    wire.lock().unwrap().fail_out = true;
    assert_eq!(reg::serial_write::<TestPlatform>(id, b"other", 0), 5);
    assert!(!host.service(&mut slots, &mut |_| {}, 0));
    assert_eq!(reg::serial_poll::<TestPlatform>(id, 0), USB_SERIAL_READY_HANGUP);
    assert_eq!(reg::serial_write::<TestPlatform>(id, b"test", 0), -i64::from(ENODEV));
    host.detach_all();
    assert_eq!(reg::serial_list::<TestPlatform>(&mut info), 0);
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

#[test]
fn kernel_usb_audio_playback_capture_and_unplug() {
    use makepad_os_core::safe_hw::{IsochPacketMeta, IsochStatus};

    struct AudioWire {
        connected: bool,
        next_stream: u16,
        stream_ep: BTreeMap<u16, u8>,
        isoch_in: BTreeMap<u8, VecDeque<Vec<u8>>>,
        isoch_out: Vec<Vec<u8>>,
        closed_streams: Vec<u16>,
    }

    struct AudioMock {
        cfg: Vec<u8>,
        wire: Arc<Mutex<AudioWire>>,
    }

    impl UsbDeviceCap for AudioMock {
        fn device_desc(&self) -> DeviceDesc {
            DeviceDesc { usb_bcd: 0x0200, class: 0, max_packet0: 64, vendor: 0x1209, product: 0x0042, configs: 1 }
        }
        fn speed(&self) -> UsbSpeed {
            UsbSpeed::Full
        }
        fn config_desc(&self) -> &[u8] {
            &self.cfg
        }
        fn control_transfer(&mut self, _: SetupPacket, data: &mut [u8], _: u32) -> Result<usize, UsbError> {
            if !self.wire.lock().unwrap().connected {
                return Err(UsbError::Disconnected);
            }
            Ok(data.len())
        }
        fn bulk_in(&mut self, _: u8, _: &mut [u8], _: u32) -> Result<usize, UsbError> {
            Err(UsbError::PermissionDenied)
        }
        fn bulk_out(&mut self, _: u8, _: &[u8], _: u32) -> Result<usize, UsbError> {
            Err(UsbError::PermissionDenied)
        }
        fn interrupt_in(&mut self, _: u8, _: &mut [u8], _: u32) -> Result<usize, UsbError> {
            Err(UsbError::PermissionDenied)
        }
        fn reset_endpoint(&mut self, _: u8) -> Result<(), UsbError> {
            Ok(())
        }
        fn set_interface(&mut self, _: u8, _: u8) -> Result<(), UsbError> {
            if !self.wire.lock().unwrap().connected {
                return Err(UsbError::Disconnected);
            }
            Ok(())
        }
        fn open_isoch_stream(&mut self, ep: u8, _: IsochStreamConfig) -> Result<IsochStreamId, UsbError> {
            let mut w = self.wire.lock().unwrap();
            if !w.connected {
                return Err(UsbError::Disconnected);
            }
            let id = w.next_stream;
            w.next_stream += 1;
            w.stream_ep.insert(id, ep);
            Ok(IsochStreamId(id))
        }
        fn close_isoch_stream(&mut self, stream: IsochStreamId) -> Result<(), UsbError> {
            let mut w = self.wire.lock().unwrap();
            w.stream_ep.remove(&stream.0);
            w.closed_streams.push(stream.0);
            Ok(())
        }
        fn isoch_poll_in(&mut self, stream: IsochStreamId, dst: &mut [u8]) -> Result<IsochPacketMeta, UsbError> {
            let mut w = self.wire.lock().unwrap();
            if !w.connected {
                return Err(UsbError::Disconnected);
            }
            let Some(&ep) = w.stream_ep.get(&stream.0) else { return Err(UsbError::Disconnected) };
            let Some(pkt) = w.isoch_in.get_mut(&ep).and_then(VecDeque::pop_front) else { return Err(UsbError::Timeout) };
            let n = pkt.len().min(dst.len());
            dst[..n].copy_from_slice(&pkt[..n]);
            Ok(IsochPacketMeta { len: n as u16, mfindex: 0, status: IsochStatus::Ok })
        }
        fn isoch_submit_out(&mut self, _: IsochStreamId, src: &[u8], _: Option<u16>) -> Result<(), UsbError> {
            let mut w = self.wire.lock().unwrap();
            if !w.connected {
                return Err(UsbError::Disconnected);
            }
            w.isoch_out.push(src.to_vec());
            Ok(())
        }
        fn is_connected(&self) -> bool {
            self.wire.lock().unwrap().connected
        }
    }

    struct SingleSlot(Option<AudioMock>);
    impl CapSource for SingleSlot {
        fn with_cap(&mut self, slot: u8, _: &[u8], f: &mut dyn FnMut(&mut dyn UsbDeviceCap)) -> bool {
            if slot == 1 {
                if let Some(dev) = self.0.as_mut() {
                    f(dev);
                    return true;
                }
            }
            false
        }
    }

    // UAC1 duplex device: stereo 16-bit 48 kHz playback (if 1 alt 1, ep 0x01) + mono 16-bit
    // 48 kHz capture (if 2 alt 1, ep 0x82).
    #[rustfmt::skip]
    let uac1_body: Vec<u8> = [
        &[9u8, 4, 0, 0, 0, 0x01, 1, 0, 0][..],
        &[10, 0x24, 1, 0x00, 0x01, 64, 0, 2, 1, 2],
        &[12, 0x24, 2, 1, 0x01, 0x01, 0, 2, 0x03, 0, 0, 0],
        &[10, 0x24, 6, 2, 1, 1, 0x03, 0x00, 0x00, 0],
        &[9, 0x24, 3, 3, 0x01, 0x03, 0, 2, 0],
        &[12, 0x24, 2, 4, 0x01, 0x02, 0, 1, 0, 0, 0, 0],
        &[9, 0x24, 6, 5, 4, 1, 0x00, 0x01, 0],
        &[9, 0x24, 3, 6, 0x01, 0x01, 0, 5, 0],
        &[9, 4, 1, 0, 0, 0x01, 2, 0, 0],
        &[9, 4, 1, 1, 1, 0x01, 2, 0, 0],
        &[7, 0x24, 1, 1, 1, 0x01, 0x00],
        &[11, 0x24, 2, 1, 2, 2, 16, 1, 0x80, 0xBB, 0x00],
        &[9, 5, 0x01, 0x05, 192, 0, 1, 0, 0],
        &[7, 0x25, 1, 0x01, 0, 0, 0],
        &[9, 4, 2, 0, 0, 0x01, 2, 0, 0],
        &[9, 4, 2, 1, 1, 0x01, 2, 0, 0],
        &[7, 0x24, 1, 6, 1, 0x01, 0x00],
        &[11, 0x24, 2, 1, 1, 2, 16, 1, 0x80, 0xBB, 0x00],
        &[9, 5, 0x82, 0x05, 96, 0, 1, 0, 0],
        &[7, 0x25, 1, 0x00, 0, 0, 0],
    ].concat();
    let cfg = config(3, &uac1_body);

    let _registry = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    static WAKE: AtomicU32 = AtomicU32::new(0);
    let wire = Arc::new(Mutex::new(AudioWire {
        connected: true,
        next_stream: 0,
        stream_ep: BTreeMap::new(),
        isoch_in: BTreeMap::new(),
        isoch_out: Vec::new(),
        closed_streams: Vec::new(),
    }));
    let unplug = Arc::new(AtomicBool::new(false));
    let (ready_tx, ready_rx) = mpsc::channel();
    let controller = {
        let (wire, unplug) = (wire.clone(), unplug.clone());
        std::thread::spawn(move || {
            let mut slot = SingleSlot(Some(AudioMock { cfg: cfg.clone(), wire }));
            let mut host = KernelUsbHost::<TestPlatform>::new(0, &WAKE);
            let attached = AttachedDevice {
                slot: 1,
                route: Route { root_port: 1, string: 0, depth: 0 },
                speed: UsbSpeed::Full,
                desc: slot.0.as_ref().unwrap().device_desc(),
                config_desc: &cfg,
            };
            assert!(host.on_device_attached(attached, slot.0.as_mut().unwrap()));
            ready_tx.send(()).unwrap();
            let mut sink = |_| {};
            while !unplug.load(Ordering::Acquire) {
                let seq = WAKE.load(Ordering::Acquire);
                host.service(&mut slot, &mut sink, 256);
                TestPlatform::wait(&WAKE, seq, Some(1_000_000));
            }
            if let Some(dev) = slot.0.as_ref() {
                dev.wire.lock().unwrap().connected = false;
            }
            host.on_device_detached(1);
            slot.0 = None;
            assert_eq!(host.devices(), 0);
        })
    };
    ready_rx.recv().unwrap();

    let mut list = [UsbAudioDeviceInfo::default(); 4];
    assert_eq!(reg::audio_list::<TestPlatform>(&mut list), 1);
    let info = list[0];
    assert_eq!(info.dirs, USB_AUDIO_DIR_PLAYBACK | USB_AUDIO_DIR_CAPTURE);
    assert_eq!((info.playback_channels, info.capture_channels), (2, 1));
    let rate_48k = USB_AUDIO_RATES.iter().position(|&r| r == 48_000).unwrap();
    assert_ne!(info.rates & (1 << rate_48k), 0);

    // Playback open + stream.
    let out_cfg = UsbAudioStreamCfg { dir: USB_AUDIO_DIR_PLAYBACK, sample_rate: 48_000, channels: 2, ..Default::default() };
    let out_h = reg::audio_open::<TestPlatform>(info.dev_id, &out_cfg);
    assert!(out_h > 0, "playback open returned {out_h}");
    let mut tx_bits = vec![0u32; 48 * 2];
    for frame in 0..48 {
        tx_bits[frame * 2] = 0.5f32.to_bits();
        tx_bits[frame * 2 + 1] = (-0.25f32).to_bits();
    }
    assert_eq!(reg::audio_io::<TestPlatform>(out_h as u32, &mut tx_bits, 2_000_000_000), 48);
    eventually("playback isoch packet with expected PCM", || {
        let w = wire.lock().unwrap();
        w.isoch_out.iter().any(|pkt| {
            pkt.len() >= 4
                && i16::from_le_bytes([pkt[0], pkt[1]]) == 0x4000
                && i16::from_le_bytes([pkt[2], pkt[3]]) == -0x2000
        })
    });
    assert_eq!(reg::audio_close::<TestPlatform>(out_h as u32), 0);

    // Capture open + stream + unplug wake with -ENODEV.
    let in_cfg = UsbAudioStreamCfg { dir: USB_AUDIO_DIR_CAPTURE, sample_rate: 48_000, channels: 1, ..Default::default() };
    let in_h = reg::audio_open::<TestPlatform>(info.dev_id, &in_cfg);
    assert!(in_h > 0, "capture open returned {in_h}");
    wire.lock().unwrap().isoch_in.entry(0x82).or_default().push_back(vec![0x00, 0x40, 0x00, 0xC0]);
    let mut rx_bits = [0u32; 4];
    let got = reg::audio_io::<TestPlatform>(in_h as u32, &mut rx_bits, 2_000_000_000);
    assert_eq!(got, 2);
    assert_eq!((f32::from_bits(rx_bits[0]), f32::from_bits(rx_bits[1])), (0.5, -0.5));

    unplug.store(true, Ordering::Release);
    reg::bump::<TestPlatform>(&WAKE);
    controller.join().unwrap();
    assert_eq!(reg::audio_io::<TestPlatform>(in_h as u32, &mut rx_bits, 0), -i64::from(ENODEV));
    assert_eq!(reg::audio_list::<TestPlatform>(&mut list), 0);
    assert_eq!(Arc::strong_count(&wire), 1, "audio device dropped without leak");
}
