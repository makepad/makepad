//! USB host controllers for the Apple bring-up: xHCI behind a DART, pumped from the boot loop.
//!
//! * [`XhciHost`] drives one `makepad_os_core::xhci` controller with the USB class drivers
//!   (`makepad_os_usb_class`) on top, polled: no interrupt is routed, the boot loop calls
//!   [`XhciHost::poll`] every tick. Input events (keyboards, mice) are counted; no consumer
//!   reads them yet.
//! * [`AppleUsbHost`] is a USB-C port other than the DFU console's (`makepad,apple-usb-host`
//!   in the FDT): its DWC3 is switched to host mode and its xHCI is started through its own
//!   DART stream. The DFU port (`makepad,apple-usb-drd`, `MAKEPAD1`) is never touched here.
//!   The Type-C PHY and the port controller are left as firmware set them up: a port whose
//!   PHY is down reports itself offline.
//!
//! Cost per tick per controller: one drain of the event ring plus the class drivers' polled
//! endpoints (a few register reads when idle).
use super::apple_dma::AppleDma;
use super::apple_hw::{pmgr_power_on, Regs, TimerClock};
use super::apple_pcie_hw::dart_gen;
use super::super::timer;
use alloc::{boxed::Box, format, string::String, vec::Vec};
use apple_dart::Dart;
use apple_pcie::{ApplePciDmaAlloc, DartDomain, IovaPool};
use core::sync::atomic::AtomicU32;
use makepad_os_core::abi::VirtioInputEvent;
use makepad_os_core::apple_dwc3 as dwc3;
use makepad_os_core::drv::{DmaAlloc, Mmio};
use makepad_os_core::dtb::DtbView;
use makepad_os_core::hal::HalError;
use makepad_os_core::xhci::{Controller, Summary};
use makepad_os_usb_class::{ControllerCaps, KernelUsbHost, Platform};

/// What one pump may hand on as input at once.
const INPUT_ROOM: usize = 256;
/// The class drivers' wake word. Nothing sleeps on it: the boot loop polls every tick.
static WAKE: AtomicU32 = AtomicU32::new(0);

/// The class drivers' platform: the clock, and a wait that returns at once (one polled loop, no
/// threads to sleep).
pub struct ApplePollPlatform;
impl Platform for ApplePollPlatform {
    fn now_ns() -> u64 {
        timer::monotonic_ns()
    }
    fn wait(_word: &AtomicU32, _seen: u32, _timeout_ns: Option<u64>) {}
    fn wake(_word: &AtomicU32) {}
}

pub struct XhciHost<M: Mmio, A: DmaAlloc> {
    ctl: Box<Controller<M, A>>,
    pub dma: A,
    host: KernelUsbHost<ApplePollPlatform>,
    pub input_events: u64,
}

impl<M: Mmio, A: DmaAlloc> XhciHost<M, A> {
    pub fn start(mmio: M, mut dma: A, id: u8) -> Result<Self, HalError> {
        let ctl = Box::new(Controller::start(mmio, &mut dma, &TimerClock)?);
        Ok(Self { ctl, dma, host: KernelUsbHost::new(id, &WAKE), input_events: 0 })
    }

    /// Drains the event ring and services the class devices. False once the controller
    /// stopped by itself; the caller then calls [`XhciHost::stop`].
    pub fn poll(&mut self) -> bool {
        if !self.ctl.is_running() {
            return false;
        }
        let mut events = 0u64;
        let push = &mut |_: VirtioInputEvent| events += 1;
        for _ in 0..16 {
            self.ctl.set_input_room(INPUT_ROOM);
            if !self.ctl.pump_with(&mut self.dma, &TimerClock, &mut *push, &mut self.host) {
                break;
            }
        }
        let mut caps = ControllerCaps { ctl: &mut self.ctl, dma: &mut self.dma, clock: &TimerClock, input: &mut *push };
        let mut more = 0u64;
        self.host.service(&mut caps, &mut |_| more += 1, INPUT_ROOM);
        self.input_events += events + more;
        self.ctl.is_running()
    }

    pub fn summary(&self) -> Summary {
        self.ctl.summary()
    }

    /// Halts the controller (its DMA stops) and frees its buffers when the halt is confirmed.
    /// Returns the DMA allocator and whether the halt was confirmed.
    pub fn stop(mut self) -> (A, bool) {
        let quiet = self.ctl.is_quiet() || self.ctl.halt_with(&TimerClock, &mut self.host);
        self.host.detach_all();
        let Self { ctl, mut dma, .. } = self;
        (*ctl).free(&mut dma, quiet);
        (dma, quiet)
    }
}

/// `n devices (k hubs), m inputs` for the dashboard.
pub fn describe(s: &Summary, inputs: u64) -> String {
    format!("{} dev ({} hub, {} kbd, {} mouse) {} input ev", s.devices, s.hubs, s.keyboards, s.mice, inputs)
}

type HostDart = Dart<Regs, AppleDma, TimerClock>;
type HostDma = ApplePciDmaAlloc<HostDart, AppleDma>;

/// A non-DFU USB-C port in host mode.
pub struct AppleUsbHost {
    pub base: u64,
    xhci: XhciHost<Regs, HostDma>,
}

impl AppleUsbHost {
    /// Every `makepad,apple-usb-host` port that comes up; the others are reported in `log`.
    pub fn probe_all(dtb: &DtbView, chip: u16, log: &mut dyn core::fmt::Write) -> Vec<Self> {
        let mut nodes = Vec::new();
        dtb.find_node(|n| {
            if n.is_compatible("makepad,apple-usb-host") && n.is_enabled() {
                let ps = n.prop("apple,pmgr-ps-reg").and_then(|p| p.as_u64());
                let sid = n.prop("apple,dart-sid").and_then(|p| p.as_u32());
                if let (Some(dwc), Some(dart), Some(sid)) = (n.reg_by_name("dwc3"), n.reg_by_name("dart"), sid) {
                    nodes.push((dwc, dart, sid, ps));
                }
            }
            false
        });
        let mut up = Vec::new();
        for (i, (dwc, dart, sid, ps)) in nodes.into_iter().enumerate() {
            match Self::probe(i as u8 + 2, dwc, dart, sid, ps, chip) {
                Ok(h) => {
                    let _ = writeln!(log, "[usb-host] USB-C xHCI at {:#x} up (DART stream {sid})", dwc.0);
                    up.push(h);
                }
                Err(e) => {
                    let _ = writeln!(log, "[usb-host] USB-C port at {:#x} offline: {e}", dwc.0);
                }
            }
        }
        up
    }

    fn probe(id: u8, (dwc_base, dwc_len): (u64, u64), (dart_base, dart_len): (u64, u64), sid: u32, ps: Option<u64>, chip: u16) -> Result<Self, String> {
        if let Some(ps) = ps {
            pmgr_power_on(ps)?;
        }
        let len = u32::try_from(dwc_len).map_err(|_| "DWC3 window too large")?;
        if len < dwc3::GSNPSID + 4 {
            return Err("DWC3 window too short".into());
        }
        let regs = Regs::map(dwc_base, len)?;
        if !dwc3::known_core(regs.read(dwc3::GSNPSID)?) {
            return Err("DWC3 unpowered or unknown".into());
        }
        // Host mode (port capability direction 1), the core out of soft reset.
        let gctl = regs.read(dwc3::GCTL)?;
        regs.write(dwc3::GCTL, (gctl & !(dwc3::GCTL_PRTCAPDIR | 1 << 11)) | 1 << 12)?;
        timer::delay_us(1000);
        let sid = u16::try_from(sid).map_err(|_| "invalid DART stream")?;
        let dart_regs = Regs::map(dart_base, u32::try_from(dart_len.min(0x10000)).unwrap_or(0x10000))?;
        let mut dart = Dart::new(dart_regs, AppleDma, TimerClock, dart_gen(chip)).map_err(|e| format!("DART: {e:?}"))?;
        if sid == 0 || sid >= dart.num_sids() {
            return Err("DART stream out of range".into());
        }
        DartDomain::enable_stream(&mut dart, sid).map_err(|e| format!("DART stream {sid}: {e:?}"))?;
        let pool = IovaPool::new(DartDomain::va_bits(&dart));
        let dma = ApplePciDmaAlloc::new(dart, AppleDma, sid, pool);
        // xHCI's capability registers start at the DWC3 window's base.
        let xhci = XhciHost::start(regs, dma, id).map_err(|e| {
            let _ = regs.write(dwc3::GCTL, gctl);
            format!("xHCI: {e:?}")
        })?;
        Ok(Self { base: dwc_base, xhci })
    }

    /// False once the controller stopped (or its DART faulted): the caller drops it.
    pub fn poll(&mut self) -> Result<bool, String> {
        if let Some(f) = self.xhci.dma.take_fault() {
            return Err(format!("DART fault {f:?}"));
        }
        Ok(self.xhci.poll())
    }

    pub fn status(&self) -> String {
        describe(&self.xhci.summary(), self.xhci.input_events)
    }

    /// Halts the controller, then turns its DART stream off when the halt was confirmed.
    pub fn stop(self) -> bool {
        let (mut dma, quiet) = self.xhci.stop();
        let sid = dma.sid();
        if quiet {
            let _ = DartDomain::disable_stream(dma.dart_mut(), sid);
        }
        quiet
    }
}
