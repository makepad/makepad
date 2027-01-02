//! The class host over mock devices on a std thread standing in for the controller's.

use super::registry::{self as reg, f32_bits_to_s32, s32_to_f32_bits, EBUSY, ENODEV};
use super::*;
use makepad_os_core::safe_hw::IsochStatus;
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
    /// Endpoints in the host controller, and what was done to them.
    pipes: Vec<u8>,
    interfaces: Vec<(u8, u8)>,
    resets: Vec<u8>,
    /// Packets a polled OUT endpoint refused so far, and how many it is to refuse.
    busy: usize,
    controls: Vec<SetupPacket>,
    halted: bool,
    /// The HID report descriptor; empty for a device that refuses to tell.
    report_desc: Vec<u8>,
    /// Interrupt OUT packets, and the data of SET_REPORT.
    reports: Vec<Vec<u8>>,
    /// Open isochronous streams; an id is never used twice.
    iso: Vec<(u16, u8, IsochStreamConfig)>,
    iso_ids: u16,
    /// The endpoint the controller has no bandwidth for.
    iso_refused: u8,
    iso_in: VecDeque<(Vec<u8>, IsochStatus)>,
    iso_out: Vec<Vec<u8>>,
    /// Packets the controller takes before its ring is full.
    iso_room: usize,
}

/// A device whose endpoints are queues in `wire`: an input with nothing queued times out, or
/// stays armed.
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
        w.controls.push(s);
        match (s.request_type, s.request, s.value) {
            (0x80, 6, 0x0100) => {
                d.copy_from_slice(&[18, 1, 0, 2, 0xEF, 2, 1, 64, 9, 0x12, 1, 0, 0, 1, 1, 2, 0, 1]);
                return Ok(18);
            }
            (0x80, 6, 0x0301 | 0x0302) => {
                let text = if s.value & 1 != 0 { "Bench" } else { "Test rig" };
                let raw: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
                d[..2].copy_from_slice(&[raw.len() as u8 + 2, 3]);
                d[2..raw.len() + 2].copy_from_slice(&raw);
                return Ok(raw.len() + 2);
            }
            _ => {}
        }
        match (s.request_type, s.request) {
            (0x40, _) => {
                w.vendor_controls.push(s);
                Ok(0)
            }
            (0x81, 6) if w.report_desc.len() == d.len() && !d.is_empty() => {
                d.copy_from_slice(&w.report_desc);
                Ok(d.len())
            }
            (0x81, 6) => Err(UsbError::Stall), // no report descriptor: the boot protocol
            (0x21, 9) => {
                w.reports.push(d.to_vec());
                Ok(d.len())
            }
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
        let packet = if matches!(ep, 0x84 | 0x85) { self.bulk_in(ep, buf, 0) } else { self.interrupt_in(ep, buf, 0) };
        match packet {
            Err(UsbError::Timeout) => Ok(None),
            result => result.map(Some),
        }
    }
    fn poll_out(&mut self, ep: u8, data: &[u8]) -> Result<Option<usize>, UsbError> {
        {
            let mut w = self.wire.lock().unwrap();
            if w.halted {
                return Err(UsbError::Stall);
            }
            if w.busy > 0 {
                w.busy -= 1;
                return Ok(None);
            }
        }
        self.bulk_out(ep, data, 0).map(Some)
    }
    fn drop_endpoints(&mut self) -> Result<(), UsbError> {
        self.wire.lock().unwrap().pipes.clear();
        Ok(())
    }
    fn set_interface(&mut self, interface: u8, setting: u8) -> Result<(), UsbError> {
        self.wire.lock().unwrap().interfaces.push((interface, setting));
        Ok(())
    }
    fn reset_endpoint(&mut self, ep: u8) -> Result<(), UsbError> {
        let mut w = self.wire.lock().unwrap();
        w.resets.push(ep);
        w.halted = false;
        Ok(())
    }
    fn interrupt_out(&mut self, _: u8, data: &[u8], _: u32) -> Result<usize, UsbError> {
        self.wire.lock().unwrap().reports.push(data.to_vec());
        Ok(data.len())
    }
    fn open_isoch_stream(&mut self, ep: u8, cfg: IsochStreamConfig) -> Result<IsochStreamId, UsbError> {
        let mut w = self.wire.lock().unwrap();
        if w.iso_refused == ep {
            return Err(UsbError::Io);
        }
        w.iso_ids += 1;
        let id = w.iso_ids;
        w.iso.push((id, ep, cfg));
        Ok(IsochStreamId(id))
    }
    fn close_isoch_stream(&mut self, stream: IsochStreamId) -> Result<(), UsbError> {
        let mut w = self.wire.lock().unwrap();
        let at = w.iso.iter().position(|s| s.0 == stream.0).ok_or(UsbError::InvalidArg)?;
        w.iso.remove(at);
        Ok(())
    }
    fn isoch_poll_in(&mut self, stream: IsochStreamId, dst: &mut [u8]) -> Result<IsochPacketMeta, UsbError> {
        let mut w = self.wire.lock().unwrap();
        assert!(w.iso.iter().any(|s| s.0 == stream.0 && s.2.dir_in));
        // Feedback has nothing to say here.
        if w.iso.iter().any(|s| s.0 == stream.0 && s.1 != 0x82) {
            return Err(UsbError::Timeout);
        }
        let (data, status) = w.iso_in.pop_front().ok_or(UsbError::Timeout)?;
        dst[..data.len()].copy_from_slice(&data);
        Ok(IsochPacketMeta { len: data.len() as u16, mfindex: 0, status })
    }
    fn isoch_submit_out(&mut self, stream: IsochStreamId, src: &[u8], frame: Option<u16>) -> Result<(), UsbError> {
        let mut w = self.wire.lock().unwrap();
        assert!(frame.is_none() && w.iso.iter().any(|s| s.0 == stream.0 && !s.2.dir_in));
        w.iso_room = w.iso_room.checked_sub(1).ok_or(UsbError::Overflow)?;
        w.iso_out.push(src.to_vec());
        Ok(())
    }
    fn configure_endpoints(&mut self, eps: &[(EndpointDesc, Option<SsEpCompanionDesc>)]) -> Result<(), UsbError> {
        self.wire.lock().unwrap().pipes.extend(eps.iter().map(|(ep, _)| ep.address));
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
        let mut job = Some(Req::Xfer { caller: Caller::Other, req, buf: vec![0xaa; 64] });
        let status = lend(&cell, &mut dev, || exec_req::<TestPlatform>(b, &mut job));
        let Some(Req::Xfer { req, buf, .. }) = job else { unreachable!() };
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
    assert!(!ch.allows(Caller::GameHost, &UsbXferReq { kind: USB_XFER_BULK, endpoint: 2, ..Default::default() }, &[]));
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
    assert_eq!(reg::device_xfer::<TestPlatform>(Caller::Other, kbd.dev_id, &mut req, &mut [0; 18]), -EBUSY, "no raw access to a bound device");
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

/// A controller thread over `devs`, with what its input sink got.
struct Running {
    wires: [Arc<Mutex<Wire>>; 2],
    events: Arc<Mutex<Vec<VirtioInputEvent>>>,
    /// Slots to unplug.
    unplug: mpsc::Sender<u8>,
    thread: std::thread::JoinHandle<()>,
}

fn run_host(cfgs: [Vec<u8>; 2], wake: &'static AtomicU32) -> Running {
    let wires = [(); 2].map(|_| Arc::new(Mutex::new(Wire { connected: true, ..Wire::default() })));
    let events = Arc::new(Mutex::new(Vec::new()));
    let (unplug, gone) = mpsc::channel();
    let (ready, attached) = mpsc::channel();
    let (sent, devs) = (events.clone(), wires.clone());
    let thread = std::thread::spawn(move || {
        let mut wires = devs.into_iter();
        let devs = cfgs.map(|cfg| Mock { cfg, wire: wires.next().unwrap() });
        let mut slots = Slots { devs, attached: [true; 2] };
        let mut host = KernelUsbHost::<TestPlatform>::new(0, wake);
        for (i, dev) in slots.devs.iter_mut().enumerate() {
            let cfg = dev.cfg.clone();
            let route = Route { root_port: 1, string: i as u32 + 1, depth: 1 };
            let dev_desc = dev.device_desc();
            host.on_device_attached(AttachedDevice { slot: i as u8 + 1, route, speed: UsbSpeed::Full, desc: dev_desc, config_desc: &cfg }, dev);
        }
        ready.send(()).unwrap();
        while host.devices() > 0 {
            let seen = wake.load(Ordering::Acquire);
            let busy = host.service(&mut slots, &mut |e| sent.lock().unwrap().push(e), 256);
            if let Ok(slot) = gone.try_recv() {
                slots.attached[usize::from(slot) - 1] = false;
                host.on_device_detached(slot);
            }
            TestPlatform::wait(wake, seen, Some(if busy { host.poll_ns() } else { 1_000_000 }));
        }
        while host.owes_releases() {
            host.service(&mut slots, &mut |e| sent.lock().unwrap().push(e), 256);
        }
    });
    attached.recv().unwrap();
    Running { wires, events, unplug, thread }
}

#[test]
fn idle_inputs_stay_armed_and_the_controller_thread_sleeps_until_one_completes() {
    let _registry = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    static WAKE: AtomicU32 = AtomicU32::new(0);
    let wire = Arc::new(Mutex::new(Wire { connected: true, ..Wire::default() }));
    let cfg = composite();
    let mut slots = Slots {
        devs: [Mock { cfg: cfg.clone(), wire: wire.clone() }, Mock { cfg: Vec::new(), wire: Arc::default() }],
        attached: [true, false],
    };
    let mut host = KernelUsbHost::<TestPlatform>::new(0, &WAKE);
    let dev = &mut slots.devs[0];
    let desc = dev.device_desc();
    assert!(host.on_device_attached(AttachedDevice { slot: 1, route: Route { root_port: 1, string: 0, depth: 0 }, speed: UsbSpeed::Full, desc, config_desc: &cfg }, dev));
    let mut events = Vec::new();
    // A keyboard, a MIDI and a serial input, none with anything to say.
    for _ in 0..3 {
        assert!(!host.service(&mut slots, &mut |e| events.push(e), 256), "no timer");
    }
    assert!(host.service(&mut slots, &mut |e| events.push(e), HID_ROOM - 1), "a full sink delays the keyboard, no more");
    assert!(events.is_empty());

    // Input wakes the thread once; it looks once more behind it and sleeps again.
    wire.lock().unwrap().hid_in.push_back(vec![0, 0, 4, 0, 0, 0, 0, 0]);
    assert!(host.service(&mut slots, &mut |e| events.push(e), 256));
    assert_eq!(events[0], VirtioInputEvent::new(EV_KEY, 30, 1));
    assert!(!host.service(&mut slots, &mut |e| events.push(e), 256), "a held key needs no timer");
    let port = host.bound[0].as_ref().unwrap().id << 4;
    let mut got = [UsbMidiEvent::default(); 1];
    wire.lock().unwrap().midi_in.push_back(vec![0x08, 0x80, 64, 0]);
    assert!(host.service(&mut slots, &mut |_| {}, 256));
    assert_eq!(reg::midi_recv::<TestPlatform>(&mut got, 0), 1);
    assert!(!host.service(&mut slots, &mut |_| {}, 256));

    // Output goes out whole in one turn, and leaves no timer behind.
    assert_eq!(reg::serial_write::<TestPlatform>(port, &[7; 150], 0), 150);
    assert!(!host.service(&mut slots, &mut |_| {}, 256));
    assert_eq!(wire.lock().unwrap().serial_out, [7; 150]);

    // A reader that lets the ring run full stops the serial input, and its read starts it again.
    wire.lock().unwrap().serial_in.extend((0..130).map(|_| vec![1; 64]));
    while host.service(&mut slots, &mut |_| {}, 256) {}
    assert_eq!(wire.lock().unwrap().serial_in.len(), 2, "8 KiB fit");
    let woken = WAKE.load(Ordering::Acquire);
    assert_eq!(reg::serial_read::<TestPlatform>(port, &mut [0; 200], 0), 200);
    assert_eq!(WAKE.load(Ordering::Acquire), woken + 1);
    while host.service(&mut slots, &mut |_| {}, 256) {}
    assert!(wire.lock().unwrap().serial_in.is_empty());
    assert_eq!(reg::serial_read::<TestPlatform>(port, &mut [0; 200], 0), 200);
    assert_eq!(WAKE.load(Ordering::Acquire), woken + 1, "a reader of a ring with room wakes nobody");
    host.on_device_detached(1);
}

#[test]
fn the_topology_sequence_wakes_its_waiters_when_a_device_comes_and_goes() {
    let _registry = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    static WAKE: AtomicU32 = AtomicU32::new(0);
    // As the PAL entry gets it.
    fn ask(seen: u32, timeout_ms: u32) -> u32 {
        let mut setup = [0; 8];
        setup[..2].copy_from_slice(&USB_TOPOLOGY_SETUP);
        setup[2..6].copy_from_slice(&seen.to_le_bytes());
        let mut req = UsbXferReq { kind: USB_XFER_CONTROL, setup, timeout_ms, ..UsbXferReq::default() };
        assert_eq!(reg::device_xfer::<TestPlatform>(Caller::Other, USB_DEV_TOPOLOGY, &mut req, &mut []), 0);
        req.actual
    }
    let seen = ask(0, 0);
    assert_eq!(ask(seen, 5), seen, "nothing changed in 5 ms");
    let id = reg::alloc_id();
    let summary = UsbDeviceSummary { dev_id: id, ..UsbDeviceSummary::default() };
    let changed_by = |seen, change: &dyn Fn()| {
        let waiter = std::thread::spawn(move || ask(seen, u32::MAX));
        std::thread::sleep(Duration::from_millis(5));
        assert!(!waiter.is_finished(), "no limit, no change");
        change();
        waiter.join().unwrap()
    };
    let came = changed_by(seen, &|| reg::insert::<TestPlatform>(DevEntry::new(id, summary, &WAKE, Arc::new(Jobs::new()))));
    assert_ne!(came, seen);
    assert_eq!(ask(seen, u32::MAX), came, "a change before the wait ends it at once");
    let went = changed_by(came, &|| reg::remove::<TestPlatform>(id));
    assert_ne!(went, came);
    let mut other = UsbXferReq { kind: USB_XFER_CONTROL, setup: [0x40, 1, 0, 0, 0, 0, 0, 0], ..UsbXferReq::default() };
    assert_eq!(reg::device_xfer::<TestPlatform>(Caller::Other, USB_DEV_TOPOLOGY, &mut other, &mut []), -ENODEV, "no device has the id 0");
}

#[test]
fn claimed_device_leaves_its_drivers_forwards_packets_and_comes_back() {
    let _registry = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    static WAKE: AtomicU32 = AtomicU32::new(0);
    static REAR: AtomicU32 = AtomicU32::new(0);
    type Lent = passthrough::PassDevice<TestPlatform>;
    let host = run_host([composite(), config(1, &BOOT_KEYBOARD)], &WAKE);
    let wire = || host.wires[0].lock().unwrap();
    let key = |code, value| VirtioInputEvent::new(EV_KEY, code, value);
    let listed = || {
        let mut all = reg::pass_candidates::<TestPlatform>(0);
        all.sort_by_key(|c| c.summary.route);
        all
    };
    let all = listed();
    assert_eq!(all.iter().map(|c| (c.kind, c.protected, c.summary.bound)).collect::<Vec<_>>(), [
        ([3, 1, 1], 0, USB_BOUND_HID | USB_BOUND_MIDI | USB_BOUND_SERIAL),
        ([3, 1, 1], 0, USB_BOUND_HID),
    ]);
    assert!(all[0].name.starts_with(b"usb 1209:0001\0"), "its ids until it answered");
    eventually("the device's own name", || listed()[0].name.starts_with(b"Bench Test rig\0"));
    assert!(reg::pass_candidates::<TestPlatform>(1).is_empty(), "another controller's");

    // A claim: the held key goes up, the serial port hangs up, every endpoint is dropped.
    let id = all[0].summary.dev_id;
    let tty = id << 4;
    wire().hid_in.push_back(vec![0, 0, 4, 0, 0, 0, 0, 0]);
    eventually("the key press", || host.events.lock().unwrap().contains(&key(30, 1)));
    let mut front = Lent::claim(id, &REAR).unwrap();
    eventually("its release", || host.events.lock().unwrap().contains(&key(30, 0)));
    assert_eq!((listed()[0].summary.bound, listed()[0].summary.dev_id), (USB_BOUND_PASSTHROUGH, id));
    assert_eq!(reg::serial_write::<TestPlatform>(tty, b"x", 0), -i64::from(ENODEV));
    assert_eq!(reg::midi_list::<TestPlatform>(&mut []), 0);
    let mut req = UsbXferReq { kind: USB_XFER_BULK, endpoint: 4, ..UsbXferReq::default() };
    assert_eq!(reg::device_xfer::<TestPlatform>(Caller::Other, id, &mut req, &mut [0]), -EBUSY, "raw access is the claimant's");
    assert!(wire().pipes.is_empty());
    assert!(wire().controls.iter().any(|s| *s == SetupPacket::hid_set_protocol(0, 1)));
    assert_eq!(Lent::claim(id, &REAR).err(), Some(-EBUSY), "one claimant");
    assert_eq!(reg::mark_protected::<TestPlatform>(id, 1), -EBUSY, "too late to protect it");

    // Requests wait for their answer; packets never do.
    let mut desc = [0; 18];
    assert_eq!(front.control(SetupPacket::get_descriptor(DESC_DEVICE, 0, 18), &mut desc), Ok(18));
    assert_eq!(desc[..4], [18, 1, 0, 2]);
    assert_eq!(front.control(SetupPacket::new(0x81, 6, 0x2200, 0, 0), &mut []), Err(UsbError::Stall));
    front.configure(&composite()).unwrap();
    assert_eq!(wire().pipes, [0x81, 0x05, 0x85, 0x83, 0x84, 0x04]);
    let mut buf = [0; 64];
    assert_eq!(front.poll_in(0x84, &mut buf), Ok(None));
    let woken = REAR.load(Ordering::Acquire);
    wire().serial_in.push_back(b"pong".to_vec());
    eventually("the rear thread's wake-up", || REAR.load(Ordering::Acquire) != woken);
    assert_eq!(front.poll_in(0x84, &mut buf), Ok(Some(4)));
    assert_eq!(&buf[..4], b"pong");
    wire().busy = 3;
    let mut sent = Ok(None);
    eventually("the device to take the packet", || {
        sent = front.poll_out(4, b"ping");
        sent != Ok(None)
    });
    assert_eq!((sent, &wire().serial_out[..]), (Ok(Some(4)), &b"ping"[..]), "once, whatever the device refused before");
    wire().halted = true;
    eventually("the stall", || front.poll_out(4, b"more") == Err(UsbError::Stall));
    front.reset_endpoint(4).unwrap();
    front.set_interface(1, 0).unwrap();
    assert_eq!(wire().resets, [4]);
    assert_eq!(wire().interfaces, [(1, 0)]);

    // Another configuration and none; then it goes home, with the configuration it had.
    let mut other = config(1, &BOOT_KEYBOARD);
    other[5] = 2;
    front.configure(&other).unwrap();
    assert_eq!(wire().pipes, [0x81]);
    front.configure(&[]).unwrap();
    assert!(wire().pipes.is_empty());
    wire().controls.clear();
    drop(front);
    assert_eq!(wire().controls[0], SetupPacket::set_configuration(1));
    assert_eq!(listed()[0].summary.bound, USB_BOUND_HID | USB_BOUND_MIDI | USB_BOUND_SERIAL);
    assert!(listed()[0].name.starts_with(b"Bench"));
    assert_eq!(reg::serial_write::<TestPlatform>(tty, b"!", 0), 1);
    eventually("the serial port's byte", || wire().serial_out == b"ping!");

    // A lone boot keyboard is the xHCI driver's until its first claim, the HID driver's after.
    let kbd = all[1].summary.dev_id;
    drop(Lent::claim(kbd, &REAR).unwrap());
    host.wires[1].lock().unwrap().hid_in.push_back(vec![0, 0, 5, 0, 0, 0, 0, 0]);
    eventually("a key of the returned keyboard", || host.events.lock().unwrap().contains(&key(48, 1)));

    // Unplugged while claimed: the claimant hears of it at once, and nothing waits.
    let mut front = Lent::claim(id, &REAR).unwrap();
    let woken = REAR.load(Ordering::Acquire);
    host.unplug.send(1).unwrap();
    eventually("word of the unplug", || !front.is_connected());
    assert_ne!(REAR.load(Ordering::Acquire), woken);
    assert_eq!(front.poll_in(0x84, &mut buf), Err(UsbError::Disconnected));
    assert_eq!(front.control(SetupPacket::get_descriptor(DESC_DEVICE, 0, 18), &mut desc), Err(UsbError::Disconnected));
    drop(front);
    assert_eq!(listed().len(), 1);
    host.unplug.send(2).unwrap();
    host.thread.join().unwrap();
    assert!(host.wires.iter().all(|w| Arc::strong_count(w) == 1), "nothing holds the devices");
}

#[test]
fn protected_devices_are_never_claimed() {
    let _registry = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    static WAKE: AtomicU32 = AtomicU32::new(0);
    static REAR: AtomicU32 = AtomicU32::new(0);
    let insert = |bound| {
        let id = reg::alloc_id();
        let summary = UsbDeviceSummary { dev_id: id, speed: UsbSpeed::High as u8, bound, ..UsbDeviceSummary::default() };
        reg::insert::<TestPlatform>(DevEntry::new(id, summary, &WAKE, Arc::new(Jobs::new())));
        id
    };
    let claim = |id| passthrough::PassDevice::<TestPlatform>::claim(id, &REAR).err();
    let (disk, net, wifi) = (insert(USB_BOUND_MSC), insert(USB_BOUND_NET), insert(0));
    assert_eq!(reg::mark_store_device::<TestPlatform>(disk), 0);
    assert_eq!(reg::mark_protected::<TestPlatform>(wifi, 1), 0);
    let why = |id| reg::pass_candidates::<TestPlatform>(0).iter().find(|c| c.summary.dev_id == id).map(|c| c.protected);
    assert_eq!([disk, net, wifi].map(why), [Some(reg::PROTECTED_STORE), Some(reg::PROTECTED_UPLINK), Some(1)]);
    assert_eq!([disk, net, wifi].map(claim), [Some(-EBUSY); 3]);
    assert_eq!(reg::mark_protected::<TestPlatform>(disk, 0), -EBUSY, "the store's mark stays");
    assert_eq!(claim(disk), Some(-EBUSY));
    assert_eq!(reg::mark_protected::<TestPlatform>(wifi, 0), 0);
    assert_eq!(why(wifi), Some(0));
    for id in [disk, net, wifi] {
        reg::remove::<TestPlatform>(id);
    }
    assert_eq!(claim(wifi), Some(-ENODEV));
    assert_eq!(reg::mark_store_device::<TestPlatform>(wifi), -ENODEV);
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

/// The AB9's interfaces as it enumerates: a serial function on 0 and 1, the stick on 2.
fn flight_base(report_desc: u16) -> Vec<u8> {
    let [lo, hi] = report_desc.to_le_bytes();
    #[rustfmt::skip]
    let body = [8,0x0b,0,2,2,2,1,0, 9,4,0,0,1,2,2,0,0, 5,0x24,0,0x10,1, 4,0x24,2,2, 5,0x24,6,0,1, 7,5,0x81,3,8,0,16,
        9,4,1,0,2,10,0,0,0, 7,5,0x02,2,64,0,0, 7,5,0x82,2,64,0,0,
        9,4,2,0,2,3,0,0,0, 9,0x21,0x11,1,0,1,0x22,lo,hi, 7,5,0x83,3,64,0,1, 7,5,0x03,3,64,0,1];
    config(3, &body)
}

/// Its reports in short: stick 1, PID State 0x12, Device Control 0x1c, Device Gain 0x1d, PID
/// Block Load 0x22 and the vendor's 0xaf. Report 0x30 has a PID field and one of the vendor's.
#[rustfmt::skip]
const FLIGHT_REPORTS: &[u8] = &[
    0x05,1, 0x09,4, 0xa1,1, 0x15,0, 0x26,0xff,0, 0x75,8, 0x95,1,
    0x85,1, 0x09,0x30, 0x81,2,
    0x05,0x0f,
    0x09,0x92, 0xa1,2, 0x85,0x12, 0x09,0x22, 0x81,2, 0xc0,
    0x09,0x95, 0xa1,2, 0x85,0x1c, 0x09,0x97, 0x91,2, 0xc0,
    0x09,0x7d, 0xa1,2, 0x85,0x1d, 0x09,0x7e, 0x91,2, 0xc0,
    0x09,0x89, 0xa1,2, 0x85,0x22, 0x09,0x22, 0xb1,2, 0xc0,
    0x09,0x7d, 0xa1,2, 0x85,0x30, 0x09,0x7e, 0x91,2, 0xc0,
    0x06,0,0xff, 0x09,1, 0x91,2,
    0x85,0xaf, 0x09,1, 0x81,2, 0x09,1, 0x91,2, 0x09,1, 0xb1,2,
    0xc0,
];

#[test]
fn flight_base_is_the_game_hosts_alone_and_takes_only_force_feedback_reports() {
    let _registry = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    static WAKE: AtomicU32 = AtomicU32::new(0);
    static REAR: AtomicU32 = AtomicU32::new(0);
    let cfg = flight_base(FLIGHT_REPORTS.len() as u16);
    let wire = Arc::new(Mutex::new(Wire { connected: true, report_desc: FLIGHT_REPORTS.to_vec(), ..Wire::default() }));
    let mut dev = Mock { cfg: cfg.clone(), wire: wire.clone() };
    let mut host = KernelUsbHost::<TestPlatform>::new(0, &WAKE);
    let desc = DeviceDesc { vendor: 0x346e, product: 0x1000, class: 0xef, ..dev.device_desc() };
    let attached = AttachedDevice { slot: 1, route: Route { root_port: 1, string: 0, depth: 0 }, speed: UsbSpeed::Full, desc, config_desc: &cfg };
    assert!(host.on_device_attached(attached, &mut dev));
    let bound = host.bound[0].as_ref().unwrap();
    let id = bound.id;
    assert_eq!(bound.bits(), 0, "neither the serial nor the HID driver has it");
    assert_eq!(reg::serial_list::<TestPlatform>(&mut []), 0);
    // Looked up first: no thread here would answer a claim that got through.
    let mark = reg::pass_candidates::<TestPlatform>(0).iter().find(|c| c.summary.dev_id == id).map(|c| c.protected);
    assert_eq!(mark, Some(reg::PROTECTED_MOTOR), "no way round by the device port");
    assert_eq!(passthrough::PassDevice::<TestPlatform>::claim(id, &REAR).err(), Some(-EBUSY));
    assert_eq!(reg::mark_protected::<TestPlatform>(id, 0), -EBUSY);

    let mut run = |caller, req: UsbXferReq, data: &[u8]| {
        let b = host.bound[0].as_mut().unwrap();
        let cell = b.cap.cell.clone();
        let mut job = Some(Req::Xfer { caller, req, buf: data.to_vec() });
        lend(&cell, &mut dev, || exec_req::<TestPlatform>(b, &mut job))
    };
    let control = |setup: SetupPacket| UsbXferReq { kind: USB_XFER_CONTROL, setup: setup.to_u64().to_le_bytes(), ..Default::default() };
    let interrupt = |endpoint| UsbXferReq { kind: USB_XFER_INTERRUPT, endpoint, timeout_ms: 1, ..Default::default() };
    let bulk = |endpoint| UsbXferReq { kind: USB_XFER_BULK, endpoint, timeout_ms: 1, ..Default::default() };
    let get_report = |kind: u16, id: u16, interface| control(SetupPacket::class_interface_in(1, kind << 8 | id, interface, 2));
    let eperm = -i64::from(reg::EPERM);
    let nothing_new = -i64::from(reg::ETIMEDOUT);
    let good: [(UsbXferReq, &[u8], i64); 7] = [
        (control(SetupPacket::get_descriptor(DESC_DEVICE, 0, 18)), &[0; 18], 0),
        (interrupt(0x83), &[0; 64], nothing_new),
        (interrupt(3), &[0x1c, 3], 0),
        (control(SetupPacket::hid_set_report(2, 2, 0x1d, 2)), &[0x1d, 63], 0),
        (control(SetupPacket::hid_set_report(2, 3, 0x22, 2)), &[0x22, 1], 0),
        (get_report(3, 0x22, 2), &[0; 2], 0),
        (get_report(1, 0x12, 2), &[0; 2], 0),
    ];
    for (req, data, result) in good {
        assert_eq!(run(Caller::Other, req, data), eperm, "nobody else: {req:?}");
        assert_eq!(run(Caller::GameHost, req, data), result, "{req:?}");
    }
    let sent = vec![vec![0x1c, 3], vec![0x1d, 63], vec![0x22, 1]];
    assert_eq!(wire.lock().unwrap().reports, sent);
    let bad: [(UsbXferReq, &[u8]); 17] = [
        (interrupt(3), &[0xaf, 0]),
        (interrupt(3), &[1, 0]),
        (interrupt(3), &[0x30, 0]),
        (interrupt(3), &[]),
        (interrupt(3), &[0x1c; 65]),
        (control(SetupPacket::hid_set_report(2, 2, 0xaf, 2)), &[0xaf, 0]),
        (control(SetupPacket::hid_set_report(2, 3, 0xaf, 2)), &[0xaf, 0]),
        (control(SetupPacket::hid_set_report(2, 2, 0x1c, 2)), &[0xaf, 0]),
        (control(SetupPacket::hid_set_report(2, 3, 0x1c, 2)), &[0x1c, 0]),
        (control(SetupPacket::hid_set_report(0, 2, 0x1c, 2)), &[0x1c, 3]),
        (control(SetupPacket::new(0x40, 9, 0x021c, 2, 2)), &[0x1c, 3]),
        (get_report(3, 0xaf, 2), &[0; 2]),
        (get_report(3, 0x22, 1), &[0; 2]),
        (interrupt(0x81), &[0; 8]),
        (interrupt(2), &[0x1c, 3]),
        (bulk(2), &[0x1c, 3]),
        (bulk(3), &[0x1c, 3]),
    ];
    for (req, data) in bad {
        assert_eq!(run(Caller::GameHost, req, data), eperm, "{req:?} {data:?}");
    }
    assert_eq!(wire.lock().unwrap().reports, sent, "nothing else reached it");
    host.on_device_detached(1);

    // One that does not tell its reports can be read, never driven.
    wire.lock().unwrap().report_desc.clear();
    let silent = FlightBase::probe(&mut Mock { cfg, wire }, 2);
    assert!(silent.allows(&interrupt(0x83), &[]));
    assert!(!silent.allows(&interrupt(3), &[0x1c, 3]));
}

#[test]
fn the_first_thread_named_as_the_game_host_keeps_the_role() {
    assert_eq!(Caller::of(0), Caller::Other);
    reg::thread_named(40, b"usb-game2");
    reg::thread_named(0, b"usb-game");
    assert_eq!([0, 40].map(Caller::of), [Caller::Other; 2]);
    reg::thread_named(41, b"usb-game");
    reg::thread_named(42, b"usb-game");
    reg::thread_named(41, b"renamed");
    assert_eq!([0, 40, 41, 42].map(Caller::of), [Caller::Other, Caller::Other, Caller::GameHost, Caller::Other]);
}

#[test]
fn forwarded_audio_streams_follow_the_setting_and_never_wait() {
    let _registry = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    static WAKE: AtomicU32 = AtomicU32::new(0);
    static REAR: AtomicU32 = AtomicU32::new(0);
    use passthrough::{IsoPacket, IsoStatus, ISO_PACKETS};
    // Interface 0 plays, with feedback, at setting 1; interface 1 records at its setting 1.
    #[rustfmt::skip]
    let cfg = config(2, &[9,4,0,0,0,0xff,0,0,0, 9,4,0,1,2,0xff,0,0,0, 7,5,1,5,0,0x0a,1, 7,5,0x81,0x11,4,0,4,
        9,4,1,0,0,0xff,0,0,0, 9,4,1,1,1,0xff,0,0,0, 7,5,0x82,5,8,0,1]);
    let host = run_host([cfg.clone(), Vec::new()], &WAKE);
    let wire = || host.wires[0].lock().unwrap();
    let open = || wire().iso.iter().map(|s| s.1).collect::<Vec<_>>();
    let id = reg::pass_candidates::<TestPlatform>(0).iter().filter(|c| c.summary.slot == 1).map(|c| c.summary.dev_id).max().unwrap();
    let mut front = passthrough::PassDevice::<TestPlatform>::claim(id, &REAR).unwrap();
    let mut buf = [0; 8];
    front.configure(&cfg).unwrap();
    assert!(open().is_empty(), "setting 0 has none");
    assert_eq!((front.iso_in(0x82, &mut buf), front.iso_out(1, &[1])), (Ok(None), Ok(false)));
    front.set_interface(0, 1).unwrap();
    front.set_interface(1, 1).unwrap();
    assert_eq!(open(), [1, 0x81, 0x82]);
    let play = IsochStreamConfig { max_packet: 512, max_burst: 1, mult: 0, bytes_per_interval: 0, interval: 1, ring_packets: 32, dir_in: false };
    assert_eq!(wire().iso[0].2, play);
    assert_eq!(wire().iso[1].2, IsochStreamConfig { max_packet: 4, max_burst: 0, interval: 4, dir_in: true, ..play });

    // IN: every outcome of an interval, in order, more of them than a ring holds.
    assert_eq!(front.iso_in(0x82, &mut buf), Ok(None));
    let woken = REAR.load(Ordering::Acquire);
    let all = [IsochStatus::Ok, IsochStatus::ShortPacket, IsochStatus::MissedService, IsochStatus::Underrun, IsochStatus::Overrun, IsochStatus::BusError(4)];
    let seen = [IsoStatus::Ok, IsoStatus::Ok, IsoStatus::Missed, IsoStatus::Missed, IsoStatus::Missed, IsoStatus::Error];
    wire().iso_in.extend((0..40).map(|n| (vec![n; usize::from(n % 9)], all[usize::from(n) % 6])));
    eventually("a full ring", || wire().iso_in.len() == 40 - ISO_PACKETS);
    eventually("the rear thread's wake-up", || REAR.load(Ordering::Acquire) != woken);
    for n in 0..40u8 {
        let mut got = None;
        eventually("a packet", || {
            got = front.iso_in(0x82, &mut buf).unwrap();
            got.is_some()
        });
        let IsoPacket { len, status, behind } = got.unwrap();
        assert_eq!((len, status), (usize::from(n % 9), seen[usize::from(n) % 6]));
        assert_eq!(buf[..len], vec![n; len]);
        assert!(if n == 0 { behind == 31 } else { behind < 32 }, "{behind} behind packet {n}");
    }
    assert_eq!(front.iso_in(0x82, &mut buf), Ok(None));

    // OUT: a full ring says so at once, and goes on when the device takes packets again.
    let sent: Vec<Vec<u8>> = (0..ISO_PACKETS as u8).map(|n| vec![n; 5]).collect();
    assert!(sent.iter().all(|p| front.iso_out(1, p) == Ok(true)));
    assert_eq!(front.iso_out(1, &[99]), Ok(false));
    assert_eq!(front.iso_out(1, &[0; 1025]), Ok(false), "full comes first");
    wire().iso_room = 33;
    eventually("the packets on the bus", || wire().iso_out.len() == ISO_PACKETS);
    assert_eq!(wire().iso_out, sent);
    assert_eq!(front.iso_out(1, &[0; 1025]), Err(UsbError::InvalidArg));
    assert_eq!(front.iso_out(1, &[7; 1024]), Ok(true));
    eventually("the largest packet", || wire().iso_out.last().unwrap().len() == 1024);

    // Leaving a setting ends its streams, not the other interface's; what waited is gone.
    assert_eq!(front.iso_out(1, &[8]), Ok(true));
    front.set_interface(0, 0).unwrap();
    assert_eq!(open(), [0x82]);
    assert_eq!(front.iso_out(1, &[8]), Ok(false));
    front.set_interface(0, 1).unwrap();
    wire().iso_room = 1;
    std::thread::sleep(Duration::from_millis(3));
    assert_eq!(wire().iso_out.len(), 33, "a new stream starts empty");
    // A setting opens whole or not at all.
    wire().iso_refused = 0x81;
    assert_eq!(front.set_interface(0, 1), Err(UsbError::Io));
    assert_eq!(open(), [0x82]);
    assert_eq!(front.iso_out(1, &[8]), Ok(false));
    wire().iso_refused = 0;
    front.configure(&cfg).unwrap();
    assert!(open().is_empty());

    // Given back, and unplugged.
    front.set_interface(1, 1).unwrap();
    drop(front);
    assert!(open().is_empty());
    let mut front = passthrough::PassDevice::<TestPlatform>::claim(id, &REAR).unwrap();
    front.set_interface(1, 1).unwrap();
    host.unplug.send(1).unwrap();
    eventually("word of the unplug", || !front.is_connected());
    assert_eq!(front.iso_in(0x82, &mut buf), Err(UsbError::Disconnected));
    assert_eq!(front.iso_out(1, &[1]), Err(UsbError::Disconnected));
    drop(front);
    host.unplug.send(2).unwrap();
    host.thread.join().unwrap();
}
