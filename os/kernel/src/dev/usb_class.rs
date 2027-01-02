//! USB class devices in the kernel: the seven class drivers bound to what the xHCI driver
//! brings up, and the PAL version 8 entries (slots 72..=90) that reach them. Built as the
//! kernel package's library (`makepad_os_usb_class`) so it is the same code on x86_64 and on
//! the RK3399, and so its tests run on the host.
//!
//! [`KernelUsbHost`] is a controller's [`UsbHostClient`]. When a device is configured it walks
//! the interfaces and binds every class it knows, one instance per interface (or per function
//! for the drivers that parse the whole configuration): a webcam's UVC, its UAC microphone and
//! its HID button live side by side on one slot, each with its own endpoints. A device of
//! nothing but boot-protocol keyboards and mice is left to the xHCI driver's own keyboard and
//! mouse path; a composite one gets the full HID parser. A device nothing claimed is reachable
//! raw through `usb_device_xfer`.
//!
//! Everything that touches the bus runs on the controller's thread: `Controller::pump_with`
//! with this host, then [`KernelUsbHost::service`], which takes the PAL callers' queued jobs
//! (block reads and writes, stream opens, line settings, raw transfers), pumps the audio and
//! video streams and polls the interrupt and bulk inputs. The callers' side
//! (`registry`) only touches shared state under short spin locks and waits on futex words:
//! audio samples go straight through each stream's lock-free ring, serial bytes through the
//! CDC-ACM driver's rings, MIDI packets, video frames and Ethernet frames through small queues.
//!
//! On unplug (`on_device_detached`, before the slot is disabled) every instance is torn down:
//! held keys become releases handed out on the next `service`, every waiter wakes and every
//! later call answers -ENODEV, queued jobs fail with -ENODEV, and the device leaves the lists.
//!
//! A board with a device port can lend a device to it whole ([`passthrough`]): the class
//! drivers let go of it, the slot stays, and dropping the claim binds them again. The disk the
//! system runs from, its network adapters and whatever else is marked stay out of reach.
//!
//! A force feedback flight base has motors strong enough to hurt. No class driver gets it, it is
//! never lent, and raw transfers reach it only from the resident game host (`registry::Caller`),
//! which limits the force and stops it when its commands do ([`FlightBase`]).
//!
//! Cost on the controller thread per `service`: one queue check per device; per open stream
//! one pump (at most a ring's worth of packets); per interrupt or bulk input one look at the
//! read that stays armed on it. An idle input costs nothing: its completion is the
//! controller's interrupt. The thread runs `service` on every interrupt or queued job, and
//! every `POLL_NS` only while a device needs polling: an open audio or video stream, a coasting
//! trackpad scroll, serial output that waits, input that just moved, or a host controller that
//! cannot keep a read armed. No float or SIMD: audio samples move as `f32` bit patterns
//! converted with integer arithmetic (`registry::f32_bits_to_s32`).

#[path = "usb_class/passthrough.rs"]
pub mod passthrough;
#[path = "usb_class/raw.rs"]
pub mod raw;
#[path = "usb_class/registry.rs"]
pub mod registry;
#[cfg(test)]
#[path = "usb_class/tests.rs"]
mod tests;
#[cfg(test)]
#[path = "usb_class/arm64_host.rs"]
mod arm64_host;

use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::Cell;
use core::marker::PhantomData;
use core::ptr::NonNull;
use core::sync::atomic::AtomicU32;
use makepad_os_core::abi::*;
use makepad_os_apple_core::apple_magic::is_apple_magic_usb;
use makepad_os_core::drv::{Clock, DmaAlloc, Mmio};
use makepad_os_core::safe_hw::{IsochPacketMeta, IsochStreamConfig, IsochStreamId, UsbDeviceCap, UsbError};
use makepad_os_core::store::BlockDevice;
use makepad_os_core::usb::{parse_ss_ep_companion, walk_config, ConfigItem, DeviceDesc, EndpointDesc, InterfaceDesc, SetupPacket, SsEpCompanionDesc, UsbSpeed, DESC_DEVICE, DESC_HID, DESC_HID_REPORT, DESC_SS_EP_COMPANION};
use makepad_os_core::virtio::VirtioInputEvent;
use makepad_os_core::xhci::client::{AttachedDevice, UsbHostClient};
use makepad_os_core::xhci::trb::Route;
use passthrough::{IsoStream, Link, Traffic};
use makepad_os_core::xhci::Controller;
use registry::{AudioStreams, Caller, DevEntry, Jobs, NetShared, Req, SerialShared, VideoShared};
use usb_audio::{Direction, OpenRequest, UsbAudio};
use usb_cdc_acm::{
    bridge::{self, Bridge, Ft232r},
    LineCoding, Parity, StopBits, TtyPort, UsbCdcAcmDriver,
};
use usb_cdc_net::UsbCdcNetDevice;
use usb_hid::report_desc::{parse_report_descriptor, FieldKind, MAX_DESC_BYTES};
use usb_hid::UsbHidDriver;
use usb_midi::packet::{MidiEncoder, MidiEvent, MidiPacket};
use usb_midi::UsbMidiDriver;
use usb_msc::UsbMscDevice;
use usb_video::{StreamRequest, UsbVideo};

pub use registry::{net_is_up, net_mac, net_recv, net_rx_seq, net_send, net_wait_rx, wait_topology};

/// How often the controller thread runs `service` while a device needs polling.
pub const POLL_NS: u64 = 2_000_000;
/// Limit of one interrupt or bulk input poll on a host that cannot keep a read armed.
const POLL_MS: u32 = 1;
/// Limit of a class request made for a PAL caller (line coding, stream negotiation).
const CONTROL_MS: u32 = 500;
/// Turns the devices get per `service` while their calls wait on the bus.
const PASSES: usize = 4;
/// Room a HID poll needs in the input sink: one report's events at most.
const HID_ROOM: usize = 64;

/// What the kernel gives this crate: time and futex words.
pub trait Platform: 'static {
    fn assert_lock_context() {}
    #[cfg(all(target_arch = "x86_64", feature = "loader-store"))]
    fn wheel_input(_id: u32, _ep: u8, _configured: bool, _result: Result<(usize, Option<u8>), UsbError>) {}
    fn now_ns() -> u64;
    /// Sleeps while `word` holds `seen`, at most `timeout_ns` (`None`: no limit). May return early.
    fn wait(word: &AtomicU32, seen: u32, timeout_ns: Option<u64>);
    fn wake(word: &AtomicU32);
}

/// Reaches a device's capability on the controller's thread.
pub trait CapSource {
    /// Runs `f` with `slot`'s capability; false when the slot holds no device.
    fn with_cap(&mut self, slot: u8, config: &[u8], f: &mut dyn FnMut(&mut dyn UsbDeviceCap)) -> bool;
}

/// The capabilities of a running controller's slots.
pub struct ControllerCaps<'a, M: Mmio, A: DmaAlloc, C: Clock> {
    pub ctl: &'a mut Controller<M, A>,
    pub dma: &'a mut A,
    pub clock: &'a C,
    pub input: &'a mut dyn FnMut(VirtioInputEvent),
}

impl<M: Mmio, A: DmaAlloc, C: Clock> CapSource for ControllerCaps<'_, M, A, C> {
    fn with_cap(&mut self, slot: u8, config: &[u8], f: &mut dyn FnMut(&mut dyn UsbDeviceCap)) -> bool {
        match self.ctl.slot_cap(slot, config, self.dma, self.clock, &mut *self.input) {
            Some(mut cap) => {
                f(&mut cap);
                true
            }
            None => false,
        }
    }
}

type CapPtr = NonNull<dyn UsbDeviceCap + 'static>;

/// A device's capability as the class drivers that keep one hold it: it reaches the bus only
/// while [`lend`] lends it the controller's real capability (on the controller's thread, inside
/// `on_device_attached` or `service`); otherwise every call answers `Disconnected`.
#[derive(Clone)]
pub struct LentCap {
    cell: Rc<Cell<Option<CapPtr>>>,
    desc: DeviceDesc,
    speed: UsbSpeed,
    config: Rc<[u8]>,
    /// The host's `waited`.
    waited: Rc<Cell<bool>>,
}

impl LentCap {
    /// `with` for a call that waits for its answer, and takes every event that comes meanwhile
    /// off the controller's ring.
    fn with_wait<R>(&self, f: impl FnOnce(&mut dyn UsbDeviceCap) -> R) -> Option<R> {
        self.waited.set(true);
        self.with(f)
    }
    fn with<R>(&self, f: impl FnOnce(&mut dyn UsbDeviceCap) -> R) -> Option<R> {
        let ptr = self.cell.get()?;
        // Safety: the cell holds a pointer only inside `lend`, whose exclusive borrow of the
        // capability outlives it; the owner of that borrow does not use it meanwhile, and this
        // thread makes one call at a time (no driver call re-enters another).
        Some(f(unsafe { &mut *ptr.as_ptr() }))
    }
}

/// Lends `cap` to every [`LentCap`] of `cell` while `f` runs.
fn lend<R>(cell: &Cell<Option<CapPtr>>, cap: &mut dyn UsbDeviceCap, f: impl FnOnce() -> R) -> R {
    struct Clear<'a>(&'a Cell<Option<CapPtr>>);
    impl Drop for Clear<'_> {
        fn drop(&mut self) {
            self.0.set(None);
        }
    }
    let ptr: NonNull<dyn UsbDeviceCap + '_> = NonNull::from(cap);
    // Safety: only the borrow's lifetime is erased; `Clear` takes the pointer out of the cell
    // before this function returns, unwinding included.
    let ptr: CapPtr = unsafe { core::mem::transmute::<NonNull<dyn UsbDeviceCap + '_>, CapPtr>(ptr) };
    cell.set(Some(ptr));
    let _clear = Clear(cell);
    f()
}

impl UsbDeviceCap for LentCap {
    fn device_desc(&self) -> DeviceDesc {
        self.desc
    }
    fn speed(&self) -> UsbSpeed {
        self.speed
    }
    fn config_desc(&self) -> &[u8] {
        &self.config
    }
    fn control_transfer(&mut self, setup: SetupPacket, data: &mut [u8], timeout_ms: u32) -> Result<usize, UsbError> {
        self.with_wait(|c| c.control_transfer(setup, data, timeout_ms)).unwrap_or(Err(UsbError::Disconnected))
    }
    fn bulk_in(&mut self, ep: u8, buf: &mut [u8], timeout_ms: u32) -> Result<usize, UsbError> {
        self.with_wait(|c| c.bulk_in(ep, buf, timeout_ms)).unwrap_or(Err(UsbError::Disconnected))
    }
    fn bulk_out(&mut self, ep: u8, data: &[u8], timeout_ms: u32) -> Result<usize, UsbError> {
        self.with_wait(|c| c.bulk_out(ep, data, timeout_ms)).unwrap_or(Err(UsbError::Disconnected))
    }
    fn interrupt_in(&mut self, ep: u8, buf: &mut [u8], timeout_ms: u32) -> Result<usize, UsbError> {
        self.with_wait(|c| c.interrupt_in(ep, buf, timeout_ms)).unwrap_or(Err(UsbError::Disconnected))
    }
    fn poll_interrupt_in(&mut self, ep: u8, buf: &mut [u8]) -> Result<Option<usize>, UsbError> {
        self.with(|c| c.poll_interrupt_in(ep, buf)).unwrap_or(Err(UsbError::Disconnected))
    }
    fn poll_out(&mut self, ep: u8, data: &[u8]) -> Result<Option<usize>, UsbError> {
        self.with(|c| c.poll_out(ep, data)).unwrap_or(Err(UsbError::Disconnected))
    }
    fn drop_endpoints(&mut self) -> Result<(), UsbError> {
        self.with_wait(|c| c.drop_endpoints()).unwrap_or(Err(UsbError::Disconnected))
    }
    fn reset_endpoint(&mut self, ep: u8) -> Result<(), UsbError> {
        self.with_wait(|c| c.reset_endpoint(ep)).unwrap_or(Err(UsbError::Disconnected))
    }
    fn set_interface(&mut self, interface: u8, alt: u8) -> Result<(), UsbError> {
        self.with_wait(|c| c.set_interface(interface, alt)).unwrap_or(Err(UsbError::Disconnected))
    }
    fn interrupt_out(&mut self, ep: u8, data: &[u8], timeout_ms: u32) -> Result<usize, UsbError> {
        self.with_wait(|c| c.interrupt_out(ep, data, timeout_ms)).unwrap_or(Err(UsbError::Disconnected))
    }
    fn open_isoch_stream(&mut self, ep: u8, cfg: IsochStreamConfig) -> Result<IsochStreamId, UsbError> {
        self.with_wait(|c| c.open_isoch_stream(ep, cfg)).unwrap_or(Err(UsbError::Disconnected))
    }
    fn close_isoch_stream(&mut self, stream: IsochStreamId) -> Result<(), UsbError> {
        self.with_wait(|c| c.close_isoch_stream(stream)).unwrap_or(Err(UsbError::Disconnected))
    }
    fn isoch_poll_in(&mut self, stream: IsochStreamId, dst: &mut [u8]) -> Result<IsochPacketMeta, UsbError> {
        self.with(|c| c.isoch_poll_in(stream, dst)).unwrap_or(Err(UsbError::Disconnected))
    }
    fn isoch_submit_out(&mut self, stream: IsochStreamId, src: &[u8], frame_id: Option<u16>) -> Result<(), UsbError> {
        self.with(|c| c.isoch_submit_out(stream, src, frame_id)).unwrap_or(Err(UsbError::Disconnected))
    }
    fn configure_endpoints(&mut self, eps: &[(EndpointDesc, Option<SsEpCompanionDesc>)]) -> Result<(), UsbError> {
        self.with_wait(|c| c.configure_endpoints(eps)).unwrap_or(Err(UsbError::Disconnected))
    }
    fn get_string_ascii(&mut self, index: u8, out: &mut [u8]) -> Result<usize, UsbError> {
        self.with_wait(|c| c.get_string_ascii(index, out)).unwrap_or(Err(UsbError::Disconnected))
    }
    fn mfindex(&self) -> u16 {
        self.with(|c| c.mfindex()).unwrap_or(0)
    }
    fn is_connected(&self) -> bool {
        self.with(|c| c.is_connected()).unwrap_or(false)
    }
}

/// The class instances bound to one slot.
struct Bound {
    id: u32,
    slot: u8,
    route: Route,
    cap: LentCap,
    hid: Vec<UsbHidDriver>,
    midi: Option<(UsbMidiDriver, Vec<u8>, Option<u8>, Arc<registry::MidiTx>)>,
    serial: Vec<(SerialDriver, Arc<SerialShared>)>,
    msc: Option<UsbMscDevice<LentCap>>,
    net: Option<(UsbCdcNetDevice<LentCap>, Arc<NetShared>)>,
    audio: Option<(UsbAudio<LentCap>, Arc<AudioStreams>)>,
    video: Option<(UsbVideo<LentCap>, Arc<VideoShared>)>,
    jobs: Arc<Jobs>,
    /// Nothing claimed the device: `usb_device_xfer` reaches it; its endpoints are set up on
    /// the first non-control transfer.
    raw: Option<RawDevice>,
    /// The device port has the device.
    pass: Option<Lent>,
}

struct Lent {
    link: Arc<Link>,
    /// The configuration the class drivers had, to select again afterwards.
    home: Rc<[u8]>,
    traffic: Traffic,
    iso: Vec<IsoStream>,
}

enum SerialDriver {
    Acm(UsbCdcAcmDriver),
    Ft232r(Ft232r),
}

#[derive(Default)]
enum RawAccess {
    #[default]
    Unclaimed,
    WheelInput,
    Descriptors,
    FlightBase(FlightBase),
}

/// The part of a force feedback base the game host may use: its HID interface, and of that the
/// force feedback reports (USB-IF PID 1.0) alone. Vendor reports and the base's serial function
/// stay out of reach.
struct FlightBase {
    interface: u8,
    input: Option<u8>,
    /// With its packet size.
    output: Option<(u8, usize)>,
    /// A bit per report ID, for the HID report types input, output and feature.
    reports: [[u32; 8]; 3],
}

impl FlightBase {
    /// Reads which reports are force feedback from the base itself. One that does not tell can
    /// be read, but not driven.
    fn probe(cap: &mut dyn UsbDeviceCap, interface: u8) -> Self {
        let mut base = Self { interface, input: None, output: None, reports: [[0; 8]; 3] };
        let (mut inside, mut length) = (false, 0);
        walk_config(cap.config_desc(), |item| match item {
            ConfigItem::Interface(i) => inside = i.number == interface && i.alt == 0,
            ConfigItem::Other { kind: DESC_HID, body } if inside && body.len() >= 6 => {
                let report = body[6..].chunks_exact(3).take(usize::from(body[5])).find(|e| e[0] == DESC_HID_REPORT);
                length = report.map_or(0, |e| u16::from_le_bytes([e[1], e[2]]));
            }
            ConfigItem::Endpoint(ep) if inside && ep.is_interrupt_in() => {
                base.input.get_or_insert(ep.address);
            }
            ConfigItem::Endpoint(ep) if inside && ep.is_interrupt_out() => {
                base.output.get_or_insert((ep.address, usize::from(ep.max_packet_size())));
            }
            _ => {}
        });
        if (1..=MAX_DESC_BYTES).contains(&usize::from(length)) {
            let mut desc = alloc::vec![0; usize::from(length)];
            if cap.control_transfer(SetupPacket::hid_get_report_descriptor(interface, length), &mut desc, CONTROL_MS) == Ok(desc.len()) {
                base.reports = pid_reports(&desc);
            }
        }
        base
    }

    fn has(&self, kind: u8, id: u8) -> bool {
        let of_kind = usize::from(kind).checked_sub(1).and_then(|k| self.reports.get(k));
        of_kind.is_some_and(|ids| ids[usize::from(id / 32)] & 1 << (id % 32) != 0)
    }

    /// `data` is what an OUT transfer carries. A report starts with its ID, and one packet holds
    /// one report: a second packet could pass for another.
    fn allows(&self, req: &UsbXferReq, data: &[u8]) -> bool {
        match (req.kind, req.setup) {
            (USB_XFER_CONTROL, [0x80 | 0x81, 6, ..]) => true,
            // SET_REPORT and GET_REPORT.
            (USB_XFER_CONTROL, [0x21, 9, id, kind @ 2..=3, i, 0, ..]) => i == self.interface && self.has(kind, id) && data.first() == Some(&id),
            (USB_XFER_CONTROL, [0xa1, 1, id, kind, i, 0, ..]) => i == self.interface && self.has(kind, id),
            (USB_XFER_INTERRUPT, _) if req.endpoint & 0x80 != 0 => self.input == Some(req.endpoint),
            (USB_XFER_INTERRUPT, _) => {
                self.output.is_some_and(|(ep, packet)| ep == req.endpoint && data.len() <= packet)
                    && data.first().is_some_and(|&id| self.has(2, id))
            }
            _ => false,
        }
    }
}

/// The report IDs of `desc` whose every field is inside a collection of the PID usage page, by
/// report type.
fn pid_reports(desc: &[u8]) -> [[u32; 8]; 3] {
    const PID_PAGE: u32 = 0x0F;
    let (mut pid, mut other) = ([[0u32; 8]; 3], [[0u32; 8]; 3]);
    let Ok(map) = parse_report_descriptor(desc) else { return pid };
    // Without IDs a write could not be told from any other.
    if !map.uses_report_ids {
        return pid;
    }
    for f in &map.fields {
        let kind = match f.kind {
            FieldKind::Input => 0,
            FieldKind::Output => 1,
            FieldKind::Feature => 2,
        };
        let mut around = map.collections.get(usize::from(f.collection_idx));
        while around.is_some_and(|c| c.usage >> 16 != PID_PAGE) {
            around = around.and_then(|c| c.parent).and_then(|p| map.collections.get(usize::from(p)));
        }
        let ids = if around.is_some() { &mut pid } else { &mut other };
        ids[kind][usize::from(f.report_id / 32)] |= 1 << (f.report_id % 32);
    }
    for (ids, other) in pid.iter_mut().flatten().zip(other.iter().flatten()) {
        *ids &= !other;
    }
    pid
}

#[derive(Default)]
struct RawDevice {
    configured: bool,
    access: RawAccess,
    #[cfg(all(target_arch = "x86_64", feature = "loader-store"))]
    trace: WheelTrace,
}

// A quiet wheel can alternate timeouts and several reports every millisecond.
// Only report new metadata over the lifetime of this attachment.
#[cfg(all(target_arch = "x86_64", feature = "loader-store"))]
#[derive(Default)]
struct WheelTrace {
    ids: [u64; 4],
    sizes: u64,
    errors: [u8; 2],
    empty: bool,
}

#[cfg(all(target_arch = "x86_64", feature = "loader-store"))]
impl WheelTrace {
    fn observe(&mut self, configured: bool, result: Result<usize, UsbError>, buf: &[u8]) -> Option<Result<(usize, Option<u8>), UsbError>> {
        match result {
            Err(error) => {
                let bit = 1 << error as u8;
                let errors = &mut self.errors[usize::from(configured)];
                let first = *errors & bit == 0;
                *errors |= bit;
                first.then_some(Err(error))
            }
            Ok(0) => (!core::mem::replace(&mut self.empty, true)).then_some(Ok((0, None))),
            Ok(n) => {
                // The wheel's interrupt packet is at most 64 bytes.
                let id = *buf.get(..n)?.first()?;
                let ids = &mut self.ids[usize::from(id / 64)];
                let id_bit = 1 << (id % 64);
                let size_bit = 1 << (n - 1).min(63);
                let first = *ids & id_bit == 0 || self.sizes & size_bit == 0;
                *ids |= id_bit;
                self.sizes |= size_bit;
                first.then_some(Ok((n, Some(id))))
            }
        }
    }
}

impl RawDevice {
    // Raw USB is also callable from a guest. Exempting a wheel from generic HID
    // must not open a second path to its motor through SET_REPORT or OUT.
    // A flight base's motors do run, for the one caller that keeps them safe.
    fn allows(&self, caller: Caller, req: &UsbXferReq, data: &[u8]) -> bool {
        match &self.access {
            RawAccess::Unclaimed => true,
            RawAccess::FlightBase(base) => caller == Caller::GameHost && base.allows(req, data),
            RawAccess::WheelInput | RawAccess::Descriptors => match req.kind {
                USB_XFER_CONTROL => matches!(req.setup, [0x80 | 0x81, 6, ..]),
                USB_XFER_INTERRUPT => matches!(self.access, RawAccess::WheelInput) && (0x81..=0x8f).contains(&req.endpoint),
                _ => false,
            },
        }
    }
}

impl Bound {
    fn add_serial(&mut self, dev: &AttachedDevice<'_>, entry: &mut DevEntry, driver: SerialDriver, port: TtyPort) {
        let index = self.serial.len() as u8;
        let shared = Arc::new(SerialShared::new(port, index));
        let mut info = registry::serial_info(self.id, index, dev);
        if matches!(driver, SerialDriver::Ft232r(_)) {
            info.transport = USB_SERIAL_BRIDGE;
        }
        entry.serial.push((info, shared.clone()));
        self.serial.push((driver, shared));
    }

    fn bits(&self) -> u32 {
        let mut b = 0;
        let mut set = |on: bool, bit: u32| b |= if on { bit } else { 0 };
        set(!self.hid.is_empty(), USB_BOUND_HID);
        set(self.msc.is_some(), USB_BOUND_MSC);
        set(self.audio.is_some(), USB_BOUND_AUDIO);
        set(self.midi.is_some(), USB_BOUND_MIDI);
        set(self.video.is_some(), USB_BOUND_VIDEO);
        set(!self.serial.is_empty(), USB_BOUND_SERIAL);
        set(self.net.is_some(), USB_BOUND_NET);
        b
    }

    /// The configuration `req` needs the lent capability to have, when it has another.
    fn other_config(&self, req: &Option<Req>) -> Option<Rc<[u8]>> {
        let wanted = match (req, &self.pass) {
            (Some(Req::Release), Some(lent)) => lent.home.clone(),
            (Some(Req::PassConfigure { config }), Some(_)) if !config.is_empty() => Rc::from(&config[..]),
            _ => return None,
        };
        (wanted != self.cap.config).then_some(wanted)
    }

    /// The device needs `service` to run on a timer (streams to pump, inputs without an armed read).
    fn needs_polling<P: Platform>(&self) -> bool {
        self.hid.iter().any(UsbHidDriver::needs_polling)
            || self.midi.as_ref().is_some_and(|(m, ..)| m.needs_polling())
            || self.serial.iter().any(|(drv, _)| match drv {
                SerialDriver::Acm(acm) => acm.needs_polling(),
                SerialDriver::Ft232r(ft) => ft.needs_polling(),
            })
            || self.net.as_ref().is_some_and(|(n, _)| n.needs_polling())
            || self.audio.as_ref().is_some_and(|(_, s)| s.any_open::<P>())
            || self.video.as_ref().is_some_and(|(v, _)| v.stream_info().is_some())
            || self.pass.as_ref().is_some_and(|lent| lent.traffic > Traffic::Quiet)
    }
}

/// One controller's class-driver host. Lives on the controller's thread.
pub struct KernelUsbHost<P: Platform> {
    controller: u8,
    /// The controller thread's wake word: a PAL caller that queued a job bumps it.
    wake: &'static AtomicU32,
    bound: Vec<Option<Box<Bound>>>,
    /// Releases of keys and buttons the HID instances of unplugged devices held.
    releases: Vec<VirtioInputEvent>,
    /// A call waited on the bus: the interrupt of an armed read that completed meanwhile is
    /// spent, so every device gets another look.
    waited: Rc<Cell<bool>>,
    _platform: PhantomData<fn() -> P>,
}

impl<P: Platform> KernelUsbHost<P> {
    pub fn new(controller: u8, wake: &'static AtomicU32) -> Self {
        Self { controller, wake, bound: Vec::new(), releases: Vec::new(), waited: Rc::new(Cell::new(false)), _platform: PhantomData }
    }

    /// Devices with class instances bound.
    pub fn devices(&self) -> usize {
        self.bound.iter().flatten().count()
    }

    /// Releases still to hand out.
    pub fn owes_releases(&self) -> bool {
        !self.releases.is_empty()
    }

    /// How soon `service` wants its next call when it answered true.
    pub fn poll_ns(&self) -> u64 {
        self.bound.iter().flatten().filter_map(|b| b.pass.as_ref()).map(|lent| lent.traffic.poll_ns()).min().unwrap_or(POLL_NS)
    }

    /// Tears every device down (the controller stopped without telling this host).
    pub fn detach_all(&mut self) {
        for slot in 1..=self.bound.len() {
            self.on_device_detached(slot as u8);
        }
    }

    /// Hands out releases, runs queued jobs, pumps streams and polls inputs of every device.
    /// HID events go to `input` while it has `input_room`. True when a device needs the next
    /// call within `POLL_NS`.
    pub fn service(&mut self, caps: &mut dyn CapSource, input: &mut dyn FnMut(VirtioInputEvent), input_room: usize) -> bool {
        let give = self.releases.len().min(input_room);
        for e in self.releases.drain(..give) {
            input(e);
        }
        let mut room = input_room - give;
        // A pass without a wait on the bus has seen every read that completed.
        let mut polling = false;
        for _ in 0..PASSES {
            self.waited.set(false);
            polling = self.pass(caps, input, &mut room);
            if !self.waited.get() {
                break;
            }
        }
        polling || self.waited.get() || !self.releases.is_empty()
    }

    /// One turn of every device. True when one needs polling.
    fn pass(&mut self, caps: &mut dyn CapSource, input: &mut dyn FnMut(VirtioInputEvent), room: &mut usize) -> bool {
        let mut polling = false;
        for index in 0..self.bound.len() {
            let Some(mut b) = self.bound[index].take() else { continue };
            let cell = b.cap.cell.clone();
            let mut busy = false;
            let mut again = true;
            let mut reached = true;
            while again && reached {
                let config = b.cap.config.clone();
                reached = caps.with_cap(index as u8 + 1, &config, &mut |cap| lend(&cell, cap, || {
                    again = self.run_jobs(&mut b);
                    if !again {
                        busy = serve::<P>(&mut b, input, room);
                    }
                }));
            }
            self.bound[index] = Some(b);
            if reached {
                polling |= busy;
            } else {
                // The slot went away while the controller was not pumping with this host.
                self.on_device_detached(index as u8 + 1);
            }
        }
        polling
    }

    /// Runs the queued jobs of a device whose capability is lent. True when the next one needs
    /// the capability lent again, with the configuration `b.cap` now has.
    fn run_jobs(&mut self, b: &mut Bound) -> bool {
        while let Some(job) = b.jobs.take::<P>() {
            let mut req = job.req.lock::<P>().take();
            if let Some(config) = b.other_config(&req) {
                b.cap.config = config;
                *job.req.lock::<P>() = req;
                b.jobs.put_back::<P>(job);
                return true;
            }
            let result = match &req {
                Some(Req::Claim { link }) => self.claim(b, link.clone()).map_or_else(errno, |()| 0),
                Some(Req::Release) => self.release(b).map_or_else(errno, |()| 0),
                _ => exec_req::<P>(b, &mut req),
            };
            *job.req.lock::<P>() = req;
            job.finish::<P>(result);
        }
        false
    }

    /// Takes the device from its class drivers and hands it to `link`'s thread.
    fn claim(&mut self, b: &mut Bound, link: Arc<Link>) -> Result<(), UsbError> {
        if let Some(m) = &mut b.msc {
            // What a disk without a cache answers says nothing about the claim.
            let _ = m.flush();
        }
        self.unbind(b);
        b.pass = Some(Lent { link, home: b.cap.config.clone(), traffic: Traffic::Quiet, iso: Vec::new() });
        let mut entry = DevEntry::new(b.id, registry::summary(b.id, self.controller, &attached(b, &b.cap.config)), self.wake, b.jobs.clone());
        entry.summary.bound = USB_BOUND_PASSTHROUGH;
        registry::replace::<P>(entry);
        let mut cap = b.cap.clone();
        cap.drop_endpoints()?;
        // A keyboard or mouse left in the boot protocol would puzzle a host that expects the
        // report protocol, a device's own after a reset.
        for i in boot_hid(&b.cap.config) {
            let _ = cap.control_transfer(SetupPacket::hid_set_protocol(i, 1), &mut [], CONTROL_MS);
        }
        Ok(())
    }

    /// Gives a claimed device back to the class drivers, in the configuration they had.
    fn release(&mut self, b: &mut Bound) -> Result<(), UsbError> {
        let Some(mut lent) = b.pass.take() else { return Err(UsbError::InvalidArg) };
        let config = b.cap.config.clone();
        let mut cap = b.cap.clone();
        passthrough::close_iso(&mut cap, &mut lent.iso, |_| true);
        let selected = cap.drop_endpoints().and_then(|()| cap.control_transfer(SetupPacket::set_configuration(config.get(5).copied().unwrap_or(1)), &mut [], CONTROL_MS));
        let dev = attached(b, &config);
        let mut entry = DevEntry::new(b.id, registry::summary(b.id, self.controller, &dev), self.wake, b.jobs.clone());
        if selected.is_ok() {
            // The xHCI driver's own keyboard and mouse path ended with the claim.
            self.bind(&dev, b, &mut entry, true);
        } else {
            b.raw = Some(RawDevice::default());
        }
        entry.summary.bound = b.bits();
        registry::replace::<P>(entry);
        selected.map(drop)
    }

    /// Ends every class instance of `b`, without the bus: held keys become releases, and
    /// whoever waits on one hears that it went.
    fn unbind(&mut self, b: &mut Bound) {
        for h in &mut b.hid {
            h.release_all(&mut |e| self.releases.push(e));
        }
        b.hid.clear();
        for (drv, shared) in b.serial.drain(..) {
            match drv {
                SerialDriver::Acm(acm) => acm.disconnect(),
                SerialDriver::Ft232r(ft) => ft.disconnect(),
            }
            shared.gone();
        }
        if let Some((mut a, _)) = b.audio.take() {
            a.on_disconnect();
        }
        if let Some((mut v, _)) = b.video.take() {
            v.on_disconnect();
        }
        if let Some((_, shared)) = b.net.take() {
            registry::net_detach::<P>(&shared);
        }
        (b.midi, b.msc, b.raw) = (None, None, None);
    }

    /// `takeover`: the full HID parser gets boot keyboards and mice too.
    fn bind(&mut self, dev: &AttachedDevice<'_>, b: &mut Bound, entry: &mut DevEntry, takeover: bool) {
        let mut ifs: Vec<InterfaceDesc> = Vec::new();
        walk_config(dev.config_desc, |item| {
            if let ConfigItem::Interface(i) = item {
                if i.alt == 0 && !ifs.iter().any(|o| o.number == i.number) {
                    ifs.push(i);
                }
            }
        });
        // Before every class: the base is a composite device with a serial function of its own.
        if let Some(i) = ifs.iter().find(|i| usb_hid::moza_ab9::matches_interface(dev.desc.vendor, dev.desc.product, **i)) {
            let base = FlightBase::probe(&mut b.cap.clone(), i.number);
            b.raw = Some(RawDevice { access: RawAccess::FlightBase(base), ..RawDevice::default() });
            entry.protected = registry::PROTECTED_MOTOR;
            return;
        }
        // The resident game host reads this interface through PalUsbCap.
        // Raw access covers the whole device, so keep composite devices on
        // the normal class path.
        if let [interface] = ifs.as_slice() {
            if usb_hid::fanatec::matches_interface(dev.desc.vendor, dev.desc.product, *interface) {
                b.raw = Some(RawDevice { access: RawAccess::WheelInput, ..RawDevice::default() });
                return;
            }
        }
        if let Some(bridge) = bridge::detect(&b.cap) {
            match bridge {
                Bridge::Ft232r(ft, port) => b.add_serial(dev, entry, SerialDriver::Ft232r(ft), port),
                Bridge::Ch340 => b.raw = Some(RawDevice { access: RawAccess::Descriptors, ..RawDevice::default() }),
            }
            return;
        }
        let mut cap = b.cap.clone();
        for i in &ifs {
            match (i.class, i.subclass) {
                (0x01, 0x01) if b.audio.is_none() => {
                    if let Ok(a) = UsbAudio::probe(cap.clone()) {
                        if !a.function().alts.is_empty() {
                            entry.audio = Some(registry::audio_info(b.id, dev, a.function()));
                            b.audio = Some((a, entry.audio_streams.clone()));
                        }
                    }
                }
                (0x01, 0x03) if b.midi.is_none() => {
                    if let Ok(m) = usb_midi::driver_probe(&mut cap, i.number, 0) {
                        let inputs: Vec<u8> = m.descriptor().endpoints.iter().filter(|e| e.ep.is_in()).map(|e| e.ep.address).collect();
                        let output = m.descriptor().endpoints.iter().find(|e| e.ep.is_out()).map(|e| e.ep.address);
                        entry.midi = registry::midi_ports(b.id, dev, m.descriptor());
                        b.midi = Some((m, inputs, output, entry.midi_tx.clone()));
                    }
                }
                (0x0E, 0x01) if b.video.is_none() => {
                    if let Ok(v) = UsbVideo::probe(cap.clone()) {
                        if !v.function().frames.is_empty() {
                            let shared = Arc::new(VideoShared::new());
                            entry.video = Some((registry::video_info(b.id, dev, v.function()), shared.clone()));
                            b.video = Some((v, shared));
                        }
                    }
                }
                (0x08, _) if b.msc.is_none() => {
                    if let Ok(m) = usb_msc::usb_msc_probe(cap.clone()) {
                        entry.blk = Some(registry::blk_info(b.id, dev, m.block_count(), m.hw_write_protected()));
                        b.msc = Some(m);
                    }
                }
                (0x02, 0x02) if b.serial.len() < 16 => {
                    if let Ok((drv, port)) = usb_cdc_acm::driver_probe(&mut cap, i.number) {
                        b.add_serial(dev, entry, SerialDriver::Acm(drv), port);
                    }
                }
                (0x02, 0x06 | 0x0D) if b.net.is_none() => {
                    if let Ok(n) = usb_cdc_net::usb_cdc_net_probe(cap.clone()) {
                        let shared = Arc::new(NetShared::new(n.mac_address(), self.wake));
                        if registry::net_attach::<P>(&shared) {
                            b.net = Some((n, shared));
                        }
                    }
                }
                _ => {}
            }
        }
        // HID last: a device of boot keyboards and mice only stays on the xHCI driver's own
        // path; one that has something else (or HID the boot protocol cannot carry) gets the
        // full report parser, since claiming the device ends that path for all of it. Apple's
        // Magic Trackpad and Keyboard offer a boot mouse or keyboard beside their multitouch,
        // Fn and media reports, which only the full driver reads.
        let other = b.bits() != 0;
        let apple = is_apple_magic_usb(dev.desc.vendor, dev.desc.product);
        if other || apple || takeover || !ifs.iter().any(InterfaceDesc::is_boot_hid) {
            for i in ifs.iter().filter(|i| i.class == 0x03) {
                if let Ok(h) = usb_hid::driver_probe(&mut cap, i.number, 0, CONTROL_MS) {
                    b.hid.push(h);
                }
            }
        }
        if b.bits() == 0 {
            b.raw = Some(RawDevice::default());
        }
    }
}

impl<P: Platform> UsbHostClient for KernelUsbHost<P> {
    fn on_device_attached(&mut self, dev: AttachedDevice<'_>, cap: &mut dyn UsbDeviceCap) -> bool {
        if dev.slot == 0 {
            return false;
        }
        let index = usize::from(dev.slot) - 1;
        if self.bound.get(index).is_some_and(Option::is_some) {
            self.on_device_detached(dev.slot);
        }
        let config: Rc<[u8]> = Rc::from(dev.config_desc);
        let lent = LentCap { cell: Rc::new(Cell::new(None)), desc: dev.desc, speed: dev.speed, config, waited: self.waited.clone() };
        let id = registry::alloc_id();
        let jobs = Arc::new(Jobs::new());
        let mut b = Bound { id, slot: dev.slot, route: dev.route, cap: lent, hid: Vec::new(), midi: None, serial: Vec::new(), msc: None, net: None, audio: None, video: None, jobs: jobs.clone(), raw: None, pass: None };
        let mut entry = DevEntry::new(id, registry::summary(id, self.controller, &dev), self.wake, jobs);
        entry.kind = registry::kind(&dev);
        let cell = b.cap.cell.clone();
        lend(&cell, cap, || self.bind(&dev, &mut b, &mut entry, false));
        let bits = b.bits();
        // A device of boot keyboards and mice only is the xHCI driver's to drive: no raw access.
        let builtin = bits == 0 && !boot_hid(dev.config_desc).is_empty();
        if builtin {
            b.raw = None;
        }
        entry.summary.bound = if builtin { USB_BOUND_HID } else { bits };
        registry::insert::<P>(entry);
        if self.bound.len() <= index {
            self.bound.resize_with(index + 1, || None);
        }
        self.bound[index] = Some(Box::new(b));
        !builtin
    }

    fn on_device_detached(&mut self, slot: u8) {
        let Some(mut b) = self.bound.get_mut(usize::from(slot).wrapping_sub(1)).and_then(Option::take) else { return };
        self.unbind(&mut b);
        if let Some(lent) = &b.pass {
            lent.link.unplugged::<P>();
        }
        for job in b.jobs.close::<P>() {
            job.finish::<P>(-i64::from(registry::ENODEV));
        }
        registry::remove::<P>(b.id);
    }
}

/// The interfaces of `config` with a boot protocol.
fn boot_hid(config: &[u8]) -> Vec<u8> {
    let mut boot = Vec::new();
    walk_config(config, |item| if let ConfigItem::Interface(i) = item {
        if i.is_boot_hid() {
            boot.push(i.number);
        }
    });
    boot
}

/// `b`'s device as the xHCI driver announced it.
fn attached<'a>(b: &Bound, config_desc: &'a [u8]) -> AttachedDevice<'a> {
    AttachedDevice { slot: b.slot, route: b.route, speed: b.cap.speed, desc: b.cap.desc, config_desc }
}

/// One device's turn on the controller thread, with its capability lent. True when the device
/// needs polling: also after input moved, since more is likely close behind, and while a HID
/// input waits for room in the sink.
fn serve<P: Platform>(b: &mut Bound, input: &mut dyn FnMut(VirtioInputEvent), room: &mut usize) -> bool {
    let mut again = false;
    if let Some(lent) = &mut b.pass {
        lent.traffic = lent.link.serve::<P>(&mut b.cap.clone(), &mut lent.iso);
    }
    if let Some((a, streams)) = &mut b.audio {
        if streams.any_open::<P>() {
            if let Err(usb_audio::AudioError::Disconnected) = a.pump() {
                a.on_disconnect();
            }
            registry::bump::<P>(&registry::AUDIO_SEQ);
        }
    }
    if let Some((v, shared)) = &mut b.video {
        if v.stream_info().is_some() && v.pump().is_ok_and(|n| n > 0) {
            if let Some(frame) = v.latest_frame() {
                shared.publish::<P>(frame.data, u64::from(frame.seq));
            }
        }
    }
    if let Some((m, inputs, output, tx)) = &mut b.midi {
        let mut cap = b.cap.clone();
        if let Some(ep) = *output {
            while let Some(p) = tx.pop::<P>() {
                if let Some(packet) = MidiPacket::decode(p) {
                    if m.send(&mut cap, ep, packet, CONTROL_MS) == Err(UsbError::Disconnected) {
                        break;
                    }
                }
            }
        }
        let port_base = b.id << 4;
        let mut got = false;
        for &ep in inputs.iter() {
            let _ = m.poll(&mut cap, ep, POLL_MS, |cable, event| {
                got = true;
                registry::midi_push::<P>(port_base | u32::from(cable), &event_packets(cable, event));
            });
        }
        if got {
            again = true;
            registry::bump::<P>(&registry::MIDI_SEQ);
        }
    }
    let mut serial_moved = false;
    for (driver, shared) in &mut b.serial {
        let mut cap = b.cap.clone();
        match driver {
            SerialDriver::Acm(drv) => {
                serial_moved |= drv.poll_tx(&mut cap, CONTROL_MS).is_ok_and(|n| n > 0);
                let got = drv.poll_rx(&mut cap, POLL_MS).is_ok_and(|n| n > 0);
                serial_moved |= got;
                again |= got;
                if drv.descriptor().notification.is_some() {
                    let _ = drv.poll_notifications(&mut cap, POLL_MS, |state| shared.set_state(state.0));
                }
            }
            SerialDriver::Ft232r(ft) => {
                // One service interval of 8N1 data, rounded up to whole USB packets.
                const PACKETS: usize = (Ft232r::LINE.rate as u64 * POLL_NS).div_ceil(10 * 64 * 1_000_000_000) as usize;
                match ft.poll_tx(&mut cap, &mut [0; PACKETS * 64], CONTROL_MS) {
                    Ok(n) => serial_moved |= n != 0,
                    Err(_) => {
                        shared.gone();
                        serial_moved = true;
                    }
                }
            }
        }
    }
    if serial_moved {
        registry::bump::<P>(&registry::SERIAL_SEQ);
    }
    if let Some((n, shared)) = &mut b.net {
        while let Some(frame) = shared.take_tx::<P>() {
            if n.transmit(&[&frame]) == Err(UsbError::Disconnected) {
                break;
            }
        }
        let mut got = false;
        let _ = n.receive(POLL_MS, |frame| {
            got = true;
            shared.push_rx::<P>(frame);
        });
        if got {
            again = true;
            registry::bump::<P>(&registry::NET_SEQ);
        }
    }
    if *room >= HID_ROOM {
        let mut cap = b.cap.clone();
        let now_ms = (P::now_ns() / 1_000_000) as u32;
        for h in &mut b.hid {
            let mut sent = 0usize;
            let _ = h.poll_at(&mut cap, POLL_MS, now_ms, &mut |e| {
                sent += 1;
                input(e);
            });
            again |= sent > 0;
            *room = room.saturating_sub(sent);
            if *room < HID_ROOM {
                again = true;
                break;
            }
        }
    } else {
        again |= !b.hid.is_empty();
    }
    again || b.needs_polling::<P>()
}

/// A decoded MIDI event as the USB-MIDI packets that carry it.
fn event_packets(cable: u8, event: MidiEvent<'_>) -> Vec<[u8; 4]> {
    match event {
        MidiEvent::Message(data) => MidiPacket::from_midi_data(cable, data).map(|p| alloc::vec![p.wire()]).unwrap_or_default(),
        MidiEvent::SysEx(bytes) => {
            let mut enc = MidiEncoder::default();
            bytes.iter().filter_map(|&byte| enc.push(cable, byte)).map(MidiPacket::wire).collect()
        }
    }
}

fn errno(e: UsbError) -> i64 {
    -i64::from(match e {
        UsbError::Stall => registry::EPIPE,
        UsbError::Timeout => registry::ETIMEDOUT,
        UsbError::Disconnected => registry::ENODEV,
        UsbError::InvalidArg => registry::EINVAL,
        UsbError::PermissionDenied => registry::EPERM,
        UsbError::Overflow => registry::EOVERFLOW,
        _ => registry::EIO,
    })
}

/// The error a job's negative answer stands for.
fn usb_error(e: i64) -> UsbError {
    match i32::try_from(-e).unwrap_or(0) {
        registry::EPIPE => UsbError::Stall,
        registry::ETIMEDOUT => UsbError::Timeout,
        registry::ENODEV => UsbError::Disconnected,
        registry::EINVAL => UsbError::InvalidArg,
        registry::EPERM => UsbError::PermissionDenied,
        registry::EOVERFLOW => UsbError::Overflow,
        _ => UsbError::Io,
    }
}

/// Maker and product as the device names them, in ASCII; empty when it does not.
fn read_name(cap: &mut LentCap) -> [u8; 48] {
    let (mut name, mut n) = ([0u8; 48], 0);
    let mut desc = [0; 18];
    if cap.control_transfer(SetupPacket::get_descriptor(DESC_DEVICE, 0, 18), &mut desc, CONTROL_MS) != Ok(18) {
        return name;
    }
    for index in [desc[14], desc[15]].into_iter().filter(|&index| index != 0) {
        let start = if n == 0 { 0 } else { n + 1 };
        // The last byte stays zero.
        let Some(room) = name.get_mut(start..47).filter(|room| !room.is_empty()) else { break };
        let mut text = [0; 47];
        let Ok(got) = cap.get_string_ascii(index, &mut text) else { continue };
        let got = got.min(room.len());
        if got > 0 {
            room[..got].copy_from_slice(&text[..got]);
            if start > 0 {
                name[n] = b' ';
            }
            n = start + got;
        }
    }
    name
}

/// Runs one job; its result (0, a count or a negative errno).
fn exec_req<P: Platform>(b: &mut Bound, req: &mut Option<Req>) -> i64 {
    let hal = |r: Result<(), makepad_os_core::hal::HalError>| r.map_or(-i64::from(registry::EIO), |()| 0);
    match req.as_mut() {
        Some(Req::BlkRead { block, buf }) => match &mut b.msc {
            Some(m) => hal(m.read_blocks(*block, buf)),
            None => -i64::from(registry::ENODEV),
        },
        Some(Req::BlkWrite { block, buf, flush }) => match &mut b.msc {
            Some(m) => {
                m.set_writable(true);
                let mut r = m.write_blocks(*block, buf);
                if r.is_ok() && *flush {
                    r = m.flush();
                }
                m.set_writable(false);
                hal(r)
            }
            None => -i64::from(registry::ENODEV),
        },
        Some(Req::SerialConfig { index, cfg }) => {
            let mut cap = b.cap.clone();
            let Some((drv, shared)) = b.serial.get_mut(usize::from(*index)) else { return -i64::from(registry::ENODEV) };
            let result = serial_config(drv, &mut cap, cfg).map_or_else(errno, |()| 0);
            if let SerialDriver::Ft232r(ft) = drv {
                if !ft.is_connected() {
                    shared.gone();
                }
                registry::bump::<P>(&registry::SERIAL_SEQ);
            }
            result
        }
        Some(Req::AudioOpen { cfg }) => {
            let Some((a, streams)) = &mut b.audio else { return -i64::from(registry::ENODEV) };
            let dir = if cfg.dir == USB_AUDIO_DIR_CAPTURE { Direction::Capture } else { Direction::Playback };
            let req = OpenRequest { dir, rate: cfg.sample_rate, channels: cfg.channels.min(255) as u8, bits: 0 };
            match a.open(req) {
                Ok((info, ring)) => {
                    streams.set::<P>(dir == Direction::Capture, Some((ring, info.channels)));
                    0
                }
                Err(usb_audio::AudioError::AlreadyOpen) => -i64::from(registry::EBUSY),
                Err(usb_audio::AudioError::Disconnected) => -i64::from(registry::ENODEV),
                Err(usb_audio::AudioError::Usb(e)) => errno(e),
                Err(_) => -i64::from(registry::EINVAL),
            }
        }
        Some(Req::AudioClose { capture }) => {
            let Some((a, streams)) = &mut b.audio else { return -i64::from(registry::ENODEV) };
            streams.set::<P>(*capture, None);
            match a.close(if *capture { Direction::Capture } else { Direction::Playback }) {
                Ok(()) => 0,
                Err(usb_audio::AudioError::NotOpen) => -i64::from(registry::EBADF),
                Err(_) => -i64::from(registry::EIO),
            }
        }
        Some(Req::VideoOpen { cfg }) => {
            let Some((v, shared)) = &mut b.video else { return -i64::from(registry::ENODEV) };
            let Some(frame) = registry::pick_frame(v.function(), cfg) else { return -i64::from(registry::EINVAL) };
            let interval = if cfg.fps == 0 { 0 } else { 10_000_000 / cfg.fps };
            match v.start(StreamRequest { format: frame.format, width: frame.width, height: frame.height, interval }) {
                Ok(info) => {
                    shared.start::<P>(registry::video_format(info.format), info.width, info.height);
                    0
                }
                Err(usb_video::VideoError::AlreadyStreaming) => -i64::from(registry::EBUSY),
                Err(usb_video::VideoError::Disconnected) => -i64::from(registry::ENODEV),
                Err(_) => -i64::from(registry::EIO),
            }
        }
        Some(Req::VideoClose) => {
            let Some((v, shared)) = &mut b.video else { return -i64::from(registry::ENODEV) };
            shared.stop();
            v.stop().map_or(-i64::from(registry::EIO), |()| 0)
        }
        Some(Req::Xfer { caller, req, buf }) => {
            let Some(raw) = b.raw.as_mut() else { return -i64::from(registry::EBUSY) };
            if !raw.allows(*caller, req, buf) {
                return -i64::from(registry::EPERM);
            }
            let mut cap = b.cap.clone();
            let result = raw_xfer(&mut cap, raw, req, buf);
            #[cfg(all(target_arch = "x86_64", feature = "loader-store"))]
            if matches!(raw.access, RawAccess::WheelInput) && req.kind == USB_XFER_INTERRUPT {
                if let Some(note) = raw.trace.observe(raw.configured, result, buf) {
                    P::wheel_input(b.id, req.endpoint, raw.configured, note);
                }
            }
            match result {
                Ok(n) => {
                    req.actual = n as u32;
                    0
                }
                Err(e) => errno(e),
            }
        }
        Some(Req::Name) => {
            registry::set_label::<P>(b.id, read_name(&mut b.cap.clone()));
            0
        }
        Some(Req::PassControl { .. } | Req::PassConfigure { .. } | Req::PassInterface { .. } | Req::PassReset { .. }) if b.pass.is_none() => -i64::from(registry::ENODEV),
        Some(Req::PassControl { setup, buf }) => b.cap.clone().control_transfer(*setup, buf, passthrough::REQUEST_MS).map_or_else(errno, |n| n as i64),
        Some(Req::PassConfigure { config }) => {
            let mut cap = b.cap.clone();
            let Some(lent) = &mut b.pass else { return -i64::from(registry::ENODEV) };
            lent.link.clear::<P>(|_| true);
            passthrough::close_iso(&mut cap, &mut lent.iso, |_| true);
            let result = cap.drop_endpoints()
                .and_then(|()| passthrough::data_endpoints(config).chunks(16).try_for_each(|eps| cap.configure_endpoints(eps)))
                .and_then(|()| lent.link.open_iso::<P>(&mut cap, &mut lent.iso, config, |_, setting| setting == 0));
            result.map_or_else(errno, |()| 0)
        }
        Some(Req::PassInterface { interface, setting }) => {
            let mut cap = b.cap.clone();
            let Some(lent) = &mut b.pass else { return -i64::from(registry::ENODEV) };
            lent.link.clear::<P>(|address| passthrough::is_endpoint_of(&b.cap.config, *interface, address));
            passthrough::close_iso(&mut cap, &mut lent.iso, |i| i == *interface);
            let result = cap.set_interface(*interface, *setting)
                .and_then(|()| lent.link.open_iso::<P>(&mut cap, &mut lent.iso, &b.cap.config, |i, s| (i, s) == (*interface, *setting)));
            result.map_or_else(errno, |()| 0)
        }
        Some(Req::PassReset { address }) => {
            if let Some(lent) = &b.pass {
                lent.link.clear::<P>(|a| a == *address);
            }
            b.cap.clone().reset_endpoint(*address).map_or_else(errno, |()| 0)
        }
        // `run_jobs` has these.
        Some(Req::Claim { .. } | Req::Release) | None => -i64::from(registry::EINVAL),
    }
}

#[test]
fn wheel_raw_usb_accepts_only_descriptors_and_interrupt_input() {
    let wheel = RawDevice { access: RawAccess::WheelInput, ..RawDevice::default() };
    let control = |s: SetupPacket| UsbXferReq { kind: USB_XFER_CONTROL, setup: s.to_u64().to_le_bytes(), ..Default::default() };
    assert!(wheel.allows(Caller::GameHost, &control(SetupPacket::get_descriptor(2, 0, 9)), &[]));
    assert!(wheel.allows(Caller::GameHost, &control(SetupPacket::hid_get_report_descriptor(0, 296)), &[]));
    assert!(!wheel.allows(Caller::GameHost, &control(SetupPacket::hid_set_report(0, 2, 1, 8)), &[]));
    assert!(!wheel.allows(Caller::GameHost, &control(SetupPacket::new(0xc0, 6, 0, 0, 1)), &[]));
    let mut xfer = UsbXferReq { kind: USB_XFER_INTERRUPT, endpoint: 0x81, ..Default::default() };
    assert!(wheel.allows(Caller::GameHost, &xfer, &[]));
    xfer.endpoint = 1;
    assert!(!wheel.allows(Caller::GameHost, &xfer, &[]));
    assert!(RawDevice::default().allows(Caller::Other, &xfer, &[]));
    xfer.kind = USB_XFER_BULK;
    assert!(!wheel.allows(Caller::GameHost, &xfer, &[]));
}

fn serial_config(driver: &mut SerialDriver, cap: &mut LentCap, cfg: &UsbSerialConfig) -> Result<(), UsbError> {
    let what = u32::from(cfg.what);
    let line = if what & USB_SERIAL_SET_LINE != 0 {
        let stop_bits = match cfg.stop_bits {
            0 => StopBits::One,
            1 => StopBits::OnePointFive,
            2 => StopBits::Two,
            _ => return Err(UsbError::InvalidArg),
        };
        let parity = match cfg.parity {
            0 => Parity::None,
            1 => Parity::Odd,
            2 => Parity::Even,
            3 => Parity::Mark,
            4 => Parity::Space,
            _ => return Err(UsbError::InvalidArg),
        };
        if !matches!(cfg.data_bits, 5..=8 | 16) || cfg.baud == 0 {
            return Err(UsbError::InvalidArg);
        }
        Some(LineCoding { rate: cfg.baud, stop: stop_bits, parity, bits: cfg.data_bits })
    } else {
        None
    };
    let control = (what & USB_SERIAL_SET_CONTROL != 0)
        .then_some((cfg.control & USB_SERIAL_DTR != 0, cfg.control & USB_SERIAL_RTS != 0));
    let drv = match driver {
        SerialDriver::Ft232r(ft) => {
            if what & !(USB_SERIAL_SET_LINE | USB_SERIAL_SET_CONTROL) != 0
                || (control.is_some() && cfg.control & !(USB_SERIAL_DTR | USB_SERIAL_RTS) != 0)
            {
                return Err(UsbError::InvalidArg);
            }
            return ft.configure(cap, line, control, CONTROL_MS);
        }
        SerialDriver::Acm(acm) => acm,
    };
    if let Some(line) = line {
        drv.set_line_coding(cap, line, CONTROL_MS)?;
    }
    if let Some((dtr, rts)) = control {
        drv.set_control_line_state(cap, dtr, rts, CONTROL_MS)?;
    }
    if what & USB_SERIAL_SEND_BREAK != 0 {
        drv.send_break(cap, cfg.break_ms, CONTROL_MS)?;
    }
    Ok(())
}

/// A raw transfer on an unclaimed device. Its alternate setting 0 endpoints are configured on
/// the first bulk or interrupt transfer.
fn raw_xfer(cap: &mut LentCap, raw: &mut RawDevice, req: &UsbXferReq, buf: &mut [u8]) -> Result<usize, UsbError> {
    let ms = req.timeout_ms.max(1);
    match req.kind {
        USB_XFER_CONTROL => {
            let s = req.setup;
            let setup = SetupPacket { request_type: s[0], request: s[1], value: u16::from_le_bytes([s[2], s[3]]), index: u16::from_le_bytes([s[4], s[5]]), length: u16::from_le_bytes([s[6], s[7]]) };
            let len = usize::from(setup.length).min(buf.len());
            if s[..4] == [0x02, 0x01, 0, 0] && len == 0 {
                // CLEAR_FEATURE(ENDPOINT_HALT): the host side of the pipe is reset with it.
                return cap.reset_endpoint(s[4]).map(|()| 0);
            }
            cap.control_transfer(setup, &mut buf[..len], ms)
        }
        USB_XFER_BULK | USB_XFER_INTERRUPT => {
            if !raw.configured {
                let mut eps: Vec<(EndpointDesc, Option<SsEpCompanionDesc>)> = Vec::new();
                let mut alt0 = false;
                walk_config(&cap.config, |item| match item {
                    ConfigItem::Interface(i) => alt0 = i.alt == 0,
                    ConfigItem::Endpoint(ep) if alt0 && ep.attributes & 3 >= 2 && eps.len() < 16 => eps.push((ep, None)),
                    _ => {}
                });
                cap.configure_endpoints(&eps)?;
                raw.configured = true;
            }
            let ep = req.endpoint;
            match (req.kind, ep & 0x80 != 0) {
                (USB_XFER_BULK, true) => cap.bulk_in(ep, buf, ms),
                (USB_XFER_BULK, false) => cap.bulk_out(ep, buf, ms),
                // Keep one read armed between the game host's polls. The PAL reports
                // no sample as a timeout, distinct from a zero-length packet.
                (_, true) if matches!(raw.access, RawAccess::WheelInput | RawAccess::FlightBase(_)) => cap.poll_interrupt_in(ep, buf)?.ok_or(UsbError::Timeout),
                (_, true) => cap.interrupt_in(ep, buf, ms),
                (_, false) => cap.interrupt_out(ep, buf, ms),
            }
        }
        _ => Err(UsbError::InvalidArg),
    }
}
