//! Staged hardware bring-up: internal SSD, secondary CPUs, PCIe (Ethernet, USB-A xHCI),
//! and the other USB-C ports as hosts.
//! Each stage is independent and non-fatal: its outcome is a dashboard row and console lines,
//! and a stage that fails leaves no DMA running.
//!
//! Restart order ([`Bringup::park_cpus`], [`Bringup::quiesce_io`], then the USB-C console, then
//! [`Bringup::shutdown_store`]): Ethernet, the xHCI controllers, PCIe ports, (console), the store
//! and ANS2 with its SART entry.
use super::super::apple_kexec::{Prepared, SmpKexecHandoff};
use super::apple_aic::AppleAic;
use super::apple_hw::DMA_OWNER_ANS;
pub use super::apple_m0_contract::BringupPolicy;
use super::apple_net_ota::NetOtaContext;
use super::apple_nvme_hw::AnsStore;
use super::apple_pcie_hw::PcieHw;
use super::apple_smp::Smp;
use super::apple_usb_host::AppleUsbHost;
use super::super::{timer, RacyCell};
use alloc::{format, string::String, vec::Vec};
use apple_ans_nvme::WritePolicy;
use core::fmt::Write;
use core::sync::atomic::{AtomicU32, Ordering};
use makepad_os_core::abi::{UsbBlkDeviceInfo, UsbDeviceSummary, VirtioInputEvent, USB_BOUND_HID};
use makepad_os_core::dtb::{DtbMemRegion, DtbView};
use makepad_os_core::hal::HalError;
use makepad_os_core::store::BlockDevice;
use makepad_os_usb_class::{registry, Platform};

pub const fn stage2_policy(chip: u16) -> BringupPolicy {
    if chip == 0x8132 {
        // M4 (t8132): live AscV6 read-only SMC telemetry + 10-core SMP + PCIe/BCM57762/BCM4388 +
        // non-DFU USB-C xHCI host ports + ANS3 NVMe.
        BringupPolicy { smc: true, smp: true, pcie: true, usb_host: true, ans_nvme: true }
    } else {
        BringupPolicy::for_chip(chip)
    }
}

#[derive(Default)]
pub struct Bringup {
    pcie: Option<PcieHw>,
    pcie_state: String,
    hosts: Vec<AppleUsbHost>,
    host_state: String,
    ans: Option<AnsStore>,
    ans_state: String,
    pub(super) allow_store_upload: bool,
    smp: Option<Smp>,
    smp_disabled: bool,
}

// Before the scheduler starts, the caller of blk_read is also the only thread that can
// complete the registry job. Lend the controllers to its wait hook for this call only.
struct BootUsb;
static BOOT_IO: RacyCell<Option<Bringup>> = RacyCell::new(None);

impl Platform for BootUsb {
    fn now_ns() -> u64 { timer::monotonic_ns() }
    fn wake(_: &AtomicU32) {}
    fn wait(word: &AtomicU32, seen: u32, _: Option<u64>) {
        if core::ptr::eq(word, &registry::JOB_SEQ) && word.load(Ordering::Acquire) == seen {
            // SAFETY: BootUsb is private to the boot CPU. tick uses Arm64UsbPlatform,
            // never this hook, and the registry has released its locks before waiting.
            let hw = unsafe { &mut *BOOT_IO.get() };
            hw.as_mut().expect("boot USB job without controllers").tick(false, &mut super::apple_hw::LogWriter);
            // A large home image can take longer than WD1 on slow media. Only
            // completed registry jobs, never a stuck controller, renew its lease.
            if word.load(Ordering::Acquire) != seen {
                let _ = super::apple_wdt::arm_recovery(super::apple_m0_contract::WDT_RECOVERY_SECS);
            }
        }
    }
}

pub(super) struct UsbDisk(UsbBlkDeviceInfo);

impl BlockDevice for UsbDisk {
    fn block_count(&self) -> u64 { self.0.blocks }
    fn read_blocks(&mut self, start: u64, buf: &mut [u8]) -> Result<(), HalError> {
        if buf.is_empty() || registry::blk_read::<BootUsb>(self.0.dev_id, start, buf) == 0 { Ok(()) }
        else { Err(HalError::Io) }
    }
    fn write_blocks(&mut self, _: u64, _: &[u8]) -> Result<(), HalError> { Err(HalError::Unsupported) }
    fn flush(&mut self) -> Result<(), HalError> { Ok(()) }
}

impl Bringup {
    /// Only called by the picker or when resuming its explicit USB selection.
    pub(super) fn visit_boot_disks(&mut self, mut visit: impl FnMut(&mut UsbDisk) -> bool) {
        let mut devices = alloc::vec![UsbBlkDeviceInfo::default(); registry::blk_list::<BootUsb>(&mut [])];
        registry::blk_list::<BootUsb>(&mut devices);
        // SAFETY: no other boot CPU accesses BOOT_IO. No borrow of its contents crosses
        // the visitor, and all outstanding synchronous jobs finish before we take it back.
        unsafe { *BOOT_IO.get() = Some(core::mem::take(self)); }
        for dev in devices {
            if visit(&mut UsbDisk(dev)) { break; }
        }
        *self = unsafe { (*BOOT_IO.get()).take().unwrap() };
    }

    /// Only xHCI supplies events here. Bluetooth starts later, in the resident JIT.
    /// Reconnects allocate new IDs, so a held confirmation cannot survive unplug.
    pub(super) fn boot_input(&mut self, events: &mut Vec<VirtioInputEvent>, hids: &mut Vec<UsbDeviceSummary>) {
        self.tick(false, &mut super::apple_hw::LogWriter);
        events.clear();
        self.drain_input_events(events);
        let count = registry::device_list::<BootUsb>(&mut []);
        hids.resize(count, UsbDeviceSummary::default());
        registry::device_list::<BootUsb>(hids);
        hids.retain(|d| d.bound & USB_BOUND_HID != 0);
    }

    /// Probes peripheral devices after CPU bring-up.
    pub fn probe_peripherals(
        &mut self,
        dtb: &DtbView,
        chip: u16,
        policy: BringupPolicy,
        ota_ctx: NetOtaContext,
        smp: Option<Smp>,
        reserved: &[DtbMemRegion],
        log: &mut dyn Write,
    ) {
        self.smp = smp;
        self.smp_disabled = !policy.smp;
        if !policy.smc && !policy.smp && !policy.pcie && !policy.usb_host && !policy.ans_nvme {
            let _ = writeln!(log, "[bringup] t{chip:04x} M0 safe mode: skipping SMC/SMP/PCIe/USB-host/ANS2");
        }
        if policy.pcie {
            match PcieHw::probe(dtb, chip, ota_ctx, log) {
                Ok(pcie) => self.pcie = Some(pcie),
                Err(e) => {
                    let _ = writeln!(log, "[pcie] offline: {e}");
                    self.pcie_state = format!("PCIe offline: {e}");
                }
            }
        } else { self.pcie_state = String::from("PCIe disabled (M0 safe mode)"); }
        if policy.usb_host {
            self.hosts = AppleUsbHost::probe_all(dtb, chip, reserved, log);
            if self.hosts.is_empty() { self.host_state = String::from("USB-C host: no port up"); }
        } else { self.host_state = String::from("USB-C host disabled (M0 safe mode)"); }
        if !policy.ans_nvme {
            self.ans_state = String::from("ANS disabled (M0 safe mode)");
        }
    }

    /// Probe storage under the recovery watchdog before the legacy A/B handoff.
    pub fn probe_ans(
        &mut self,
        dtb: &DtbView,
        chip: u16,
        policy: BringupPolicy,
        reserved: &[DtbMemRegion],
        log: &mut dyn Write,
    ) {
        if !policy.ans_nvme {
            return;
        }
        // Hardware-command-layer confinement: read-only on APFS/foreign disks/LBAs < 34, writable
        // strictly inside verified Store and Home windows.
        match AnsStore::probe(dtb, chip, reserved, WritePolicy::StorePartitionOnly, log) {
            Ok(a) => {
                let _ = writeln!(log, "[ans] {}", a.state);
                self.ans = Some(a);
            }
            Err(e) => {
                let _ = writeln!(log, "[ans] offline: {e}");
                self.ans_state = format!("ANS offline: {e}");
            }
        }
    }

    pub fn ans_dma_released_at_kexec(&self) -> u32 {
        if self.ans.is_some() { DMA_OWNER_ANS } else { 0 }
    }

    pub fn has_net(&self) -> bool { self.pcie.as_ref().is_some_and(PcieHw::has_net) }
    pub fn has_net_control(&self) -> bool { self.pcie.as_ref().is_some_and(PcieHw::has_net_control) }
    pub fn take_net_kexec(&mut self) -> Option<Prepared> { self.pcie.as_mut().and_then(PcieHw::take_kexec) }
    pub fn take_net_reboot(&mut self) -> bool { self.pcie.as_mut().is_some_and(PcieHw::take_reboot) }
    pub fn set_net_ota_key(&mut self, key: [u8; 32]) {
        if let Some(p) = self.pcie.as_mut() {
            p.set_ota_key(key);
        }
    }
    pub fn configure_net_kexec(&mut self, safe: bool, handoff: Option<SmpKexecHandoff>) {
        if let Some(p) = self.pcie.as_mut() {
            p.configure_smp_kexec(safe, handoff);
        }
    }

    pub fn poll_net(&mut self, log: &mut dyn Write) {
        if let Some(p) = self.pcie.as_mut() {
            p.poll_net(log);
        }
    }

    pub fn drain_input_events(&mut self, out: &mut Vec<VirtioInputEvent>) {
        if let Some(p) = self.pcie.as_mut() {
            p.drain_input_events(out);
        }
        for host in &mut self.hosts {
            host.drain_input_events(out);
        }
    }

    pub fn usb_hid_ready_count(&self) -> u32 {
        self.hosts.len() as u32
    }

    pub fn mount_nvme_store(&mut self) -> Option<Result<String, HalError>> {
        self.ans.as_mut()?.mount_ready_store()
    }

    pub fn flash_verified_store_image(&mut self, image: &mut [u8]) -> Result<usize, HalError> {
        if !self.allow_store_upload { return Err(HalError::Unsupported); }
        self.ans.as_mut().ok_or(HalError::NotFound)?.flash_verified_store_image(image)
    }

    /// One tick of every polled device; `second` once a second (DART faults, link state).
    pub fn tick(&mut self, second: bool, log: &mut dyn Write) {
        if let Some(p) = self.pcie.as_mut() {
            p.poll(second, log);
        }
        let mut i = 0;
        while i < self.hosts.len() {
            match self.hosts[i].poll() {
                Ok(true) => i += 1,
                stopped => {
                    let h = self.hosts.remove(i);
                    let why = stopped.err().unwrap_or_else(|| String::from("controller stopped"));
                    let _ = writeln!(log, "[usb-host] port at {:#x}: {why}", h.base);
                    self.host_state = format!("USB-C host at {:#x}: {why}", h.base);
                    h.stop();
                }
            }
        }
        if let Some(Err(e)) = self.ans.as_mut().map(|a| a.poll()) {
            let _ = writeln!(log, "[ans] {e}");
            self.ans_state = format!("ANS2: {e}");
        }
    }

    /// Dashboard rows: PCIe and Ethernet, USB-C hosts, the store, the CPUs.
    pub fn rows(&mut self) -> [String; 4] {
        let pcie = match self.pcie.as_mut() {
            Some(p) => p.status(),
            None => self.pcie_state.clone(),
        };
        let mut hosts = String::new();
        for h in &self.hosts {
            hosts += &format!("USB-C host {:#x}: {}  ", h.base, h.status());
        }
        if hosts.is_empty() || !self.host_state.is_empty() {
            hosts += &self.host_state;
        }
        let ans = match &self.ans {
            Some(a) => format!("{} {}", a.label(), a.state),
            None => self.ans_state.clone(),
        };
        let smp = match self.smp.as_ref() {
            Some(s) => s.status(),
            None if self.smp_disabled => String::from("SMP disabled (M0 safe mode)"),
            None => String::from("SMP: heap needed"),
        };
        [pcie, hosts, ans, smp]
    }

    /// Boots any enumerated PCIe Bluetooth controller using firmware and paired keys from the
    /// now-mounted MakepadOS store (`/firmware/brcm/...`, `/etc/bt/paired.bin`).
    pub fn start_bluetooth_from_store(&mut self, reserved: &[DtbMemRegion], log: &mut dyn Write) {
        if let Some(p) = self.pcie.as_mut() {
            p.start_bluetooth_from_store(reserved, log);
        }
    }

    /// Never start device teardown without a positive acknowledgement from each CPU.
    pub fn park_cpus(&self, kexec: bool, aic: Option<&AppleAic>) {
        let Some(smp) = &self.smp else { return };
        let result = if kexec { smp.park_for_kexec(aic) } else { smp.stop_for_reboot() };
        if let Err(e) = result {
            let _ = writeln!(super::apple_hw::LogWriter, "[smp] aborting teardown: {e}");
            super::apple_wdt::reboot_now(1);
        }
    }

    /// Ethernet first, then Bluetooth, then every xHCI (PCIe and USB-C), then PCIe ports: no DMA afterwards.
    pub fn quiesce_io(&mut self) {
        if let Some(p) = self.pcie.as_mut() {
            p.quiesce_net();
            p.quiesce_bt();
            p.quiesce_usb();
            p.quiesce_ports();
        }
        for h in self.hosts.drain(..) {
            h.stop();
        }
    }

    pub fn smp_kexec_safe(&self) -> bool { self.smp.as_ref().is_none_or(Smp::kexec_safe) }
    pub fn smp_kexec_handoff(&self) -> Option<SmpKexecHandoff> { self.smp.as_ref().and_then(Smp::kexec_handoff) }


    pub fn shutdown_store(&mut self, log: &mut dyn Write) -> Result<(), &'static str> {
        if let Some(Err(e)) = self.ans.take().map(AnsStore::shutdown) {
            let _ = writeln!(log, "[ans] {e}");
            return Err("ANS shutdown failed");
        }
        Ok(())
    }
}
