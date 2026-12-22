// SPDX-License-Identifier: MIT OR Apache-2.0
//! A physical MSI-X route lives as long as its private PCI root.
#![forbid(unsafe_code)]

use super::*;
use makepad_os_vmm::vsock_bridge::Notify;
use std::sync::atomic::AtomicBool;

struct Forwarder {
    stopping: Arc<AtomicBool>,
    pending: Arc<AtomicU32>,
    worker: std::thread::JoinHandle<()>,
}

impl Forwarder {
    fn start(notify: Arc<Notify>, mut wait: impl FnMut() -> Result<u32, i32> + Send + 'static,
        fault: impl Fn(i32) + Send + 'static) -> std::io::Result<Self> {
        let stopping = Arc::new(AtomicBool::new(false));
        let pending = Arc::new(AtomicU32::new(0));
        let (stop, bits) = (stopping.clone(), pending.clone());
        let worker = std::thread::Builder::new().name("vm-msix".into()).spawn(move || {
            while !stop.load(Ordering::Acquire) {
                let event = wait();
                if stop.load(Ordering::Acquire) { break; }
                match event {
                    Ok(mask) if mask != 0 => {
                        if bits.fetch_or(mask, Ordering::Release) == 0 { notify.notify(); }
                    }
                    _ => {
                        fault(event.err().unwrap_or(-5));
                        notify.notify();
                        break;
                    }
                }
            }
        })?;
        Ok(Self { stopping, pending, worker })
    }

    fn take(&self) -> u32 { self.pending.swap(0, Ordering::AcqRel) }

    /// RELEASE wakes WAIT before revoking the last CPU mapping. A failed
    /// syscall cannot be assumed to have reached the kernel at all.
    fn finish(self, release: impl FnOnce() -> bool) -> bool {
        self.stopping.store(true, Ordering::Release);
        let clean = release();
        if clean || self.worker.is_finished() {
            return self.worker.join().is_ok() && clean;
        }
        false
    }
}

#[cfg(not(test))]
pub(super) mod hardware {
    use super::*;
    use crate::gpu_registry::{ExclusiveVm, GpuRegistry, VmGpuReservation};
    use makepad_os_core::hv::{HvPciCtl, HvPciInfo, HV_PCI_UNTOUCHED, HV_FEAT_PCI_ASSIGN, VCPU_CTL_PCI_QUERY, VCPU_CTL_PCI_CLAIM,
        VCPU_CTL_PCI_COMMAND, VCPU_CTL_PCI_WAIT, VCPU_CTL_PCI_RELEASE};
    use makepad_os_vmm::pci::AssignedDevice;

    pub(in super::super) enum Mode {
        Ordinary,
        Reserved(VmGpuReservation, Arc<AtomicBool>),
        Assigned,
    }

    impl PalHypervisor {
        /// Check immutable PCI routing on the provisioning worker. The
        /// registry rechecks live display and host ownership at each grant.
        pub fn pci_candidates(pal: &'static KernelPalTable, registry: &GpuRegistry) -> Vec<u32> {
            if pal.version < 15 || !Self::query_caps(pal).is_ok_and(|c| c.features & HV_FEAT_PCI_ASSIGN != 0) {
                return Vec::new();
            }
            registry.adapters.iter().filter_map(|adapter| {
                let index = adapter.identity.pci_index?;
                let mut info = HvPciInfo { index, ..Default::default() };
                let rc = (pal.vm_vcpu_ctl)(0, 0, VCPU_CTL_PCI_QUERY, (&raw mut info).cast(), size_of::<HvPciInfo>());
                (rc == 0 && info.index == index && info.device.vendor_id == adapter.desc.vendor_id
                    && info.device.device_id == adapter.desc.device_id).then_some(index)
            }).collect()
        }

        /// Create a private, non-snapshot VM for a reserved GPU. The caller
        /// may cancel until the machine claims its endpoint after RAM setup.
        /// Device and VM ownership then last through hardware handback.
        pub fn create_exclusive(pal: &'static KernelPalTable, reserved: VmGpuReservation, stop: Arc<AtomicBool>) -> Result<Self, VmmError> {
            let mut hv = Self::create(pal)?;
            hv.mode = Mode::Reserved(reserved, stop);
            Ok(hv)
        }

        pub(in super::super) fn take_reserved(&mut self, notify: Arc<Notify>)
            -> Result<Option<Box<dyn AssignedDevice>>, VmmError> {
            if matches!(self.mode, Mode::Ordinary) { return Ok(None); }
            let Mode::Reserved(reserved, stop) = std::mem::replace(&mut self.mode, Mode::Assigned) else {
                return Err(VmmError::Hv(-16));
            };
            // RAM allocation may have outlived the grant. Keep cancellation
            // a pure reservation drop until the first mutating PAL operation.
            if stop.load(Ordering::Acquire) { return Err(VmmError::Hv(-4)); }
            let owner = reserved.begin();
            let vm = self.vm.clone();
            let mut info = HvPciInfo { index: owner.index(), ..Default::default() };
            if let Err(e) = vm.ctl(0, VCPU_CTL_PCI_CLAIM, Some(&mut info)) {
                if info == (HvPciInfo { index: owner.index(), disposition: HV_PCI_UNTOUCHED, ..Default::default() }) {
                    owner.finish(true, true);
                }
                return Err(e);
            }
            let mut device = Card { vm: vm.clone(), info, owner: Some(owner), events: None };
            let token = info.token;
            let source = vm.clone();
            device.events = Some(Forwarder::start(notify, move || {
                let mut ctl = HvPciCtl { token, ..Default::default() };
                match source.ctl(0, VCPU_CTL_PCI_WAIT, Some(&mut ctl)) {
                    Ok(()) => Ok(ctl.value),
                    Err(VmmError::Hv(rc)) => Err(rc),
                    Err(_) => Err(-5),
                }
            }, move |rc| vm.record_fault(rc)).map_err(|_| VmmError::Hv(-12))?);
            Ok(Some(Box::new(device)))
        }
    }

    struct Card {
        vm: Arc<VmHandle>,
        info: HvPciInfo,
        owner: Option<ExclusiveVm>,
        events: Option<Forwarder>,
    }

    impl AssignedDevice for Card {
        fn info(&self) -> HvPciInfo { self.info }
        fn faulted(&self) -> bool { self.vm.faulted() }
        fn command(&mut self, command: u16) -> Result<(), VmmError> {
            let mut ctl = HvPciCtl { token: self.info.token, value: u32::from(command), _pad: 0 };
            let result = self.vm.ctl(0, VCPU_CTL_PCI_COMMAND, Some(&mut ctl));
            if let Err(VmmError::Hv(rc)) = result { self.vm.record_fault(rc); }
            result
        }
        fn interrupts(&self) -> u32 { self.events.as_ref().map_or(0, Forwarder::take) }
    }

    impl Drop for Card {
        fn drop(&mut self) {
            let release = || {
                let mut ctl = HvPciCtl { token: self.info.token, ..Default::default() };
                self.vm.ctl(0, VCPU_CTL_PCI_RELEASE, Some(&mut ctl)).is_ok()
            };
            let clean = match self.events.take() {
                Some(events) => events.finish(release),
                None => release(),
            };
            if !clean {
                self.vm.record_fault(-5);
                eprintln!("[devhub] PCI GPU handback failed, adapter quarantined");
            }
            if let Some(owner) = self.owner.take() { owner.finish(clean, clean); }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc::channel, time::Duration};

    #[test]
    fn pci_forwarder_coalesces_slots_and_wakes_an_idle_waiter_at_release() {
        let notify = Arc::new(Notify::default());
        let (tx, rx) = channel();
        let (ready, waiting) = channel();
        let worker = Forwarder::start(notify.clone(), move || {
            ready.send(()).unwrap();
            rx.recv().unwrap()
        }, |_| panic!("release was reported as an IRQ fault")).unwrap();
        for entry in [1, 1, 8] {
            waiting.recv_timeout(Duration::from_secs(1)).unwrap();
            tx.send(Ok(entry)).unwrap();
        }
        waiting.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(notify.wait(Duration::ZERO));
        assert_eq!(worker.take(), 9);
        assert_eq!(worker.take(), 0);
        assert!(worker.finish(|| { tx.send(Err(-2)).unwrap(); true }));
    }

    #[test]
    fn pci_forwarder_propagates_wait_and_release_failure() {
        let notify = Arc::new(Notify::default());
        let (tx, rx) = channel();
        let worker = Forwarder::start(notify.clone(), || Err(-5), move |rc| { tx.send(rc).unwrap(); }).unwrap();
        assert!(notify.wait(Duration::from_secs(1)));
        assert_eq!(rx.recv_timeout(Duration::from_secs(1)).unwrap(), -5);
        assert!(!worker.finish(|| false));
    }
}
