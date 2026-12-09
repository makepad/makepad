//! The staged hardware bring-up after the console, SMC and USB-C console: secondary CPUs,
//! PCIe (Ethernet, USB-A xHCI), the other USB-C ports as hosts, and the internal SSD's store.
//! Each stage is independent and non-fatal: its outcome is a dashboard row and console lines,
//! and a stage that fails leaves no DMA running.
//!
//! Restart order ([`Bringup::quiesce_io`], then the USB-C console, then
//! [`Bringup::quiesce_store`]): Ethernet, the xHCI controllers, PCIe ports, (console), the store
//! and ANS2 with its SART entry, then the secondaries parked.
use super::super::apple_kexec::{Prepared, SmpKexecHandoff};
use super::apple_aic::AppleAic;
pub use super::apple_m0_contract::BringupPolicy;
use super::apple_net_ota::NetOtaContext;
use super::apple_nvme_hw::AnsStore;
use super::apple_pcie_hw::PcieHw;
use super::apple_smp::Smp;
use super::apple_usb_host::AppleUsbHost;
use alloc::{format, string::String, vec::Vec};
use core::fmt::Write;
use makepad_os_core::dtb::DtbView;

pub const fn stage2_policy(chip: u16) -> BringupPolicy {
    if chip == 0x8132 {
        // M4 (t8132): live AscV6 read-only SMC telemetry (M2.2) + PCIe/BCM57762 (M3.1).
        // Secondary CPU release stays gated off until AppleT8132PMGR reset-release is confirmed.
        BringupPolicy { smc: true, smp: false, pcie: true, usb_host: false, ans_nvme: false }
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
    smp: Option<Smp>,
    smp_disabled: bool,
}

impl Bringup {
    /// Runs every stage. `smp` was prepared before the AIC (its IPI targets); `aic` pings the
    /// secondaries once they are up.
    pub fn probe(
        dtb: &DtbView,
        chip: u16,
        policy: BringupPolicy,
        ota_ctx: NetOtaContext,
        aic: Option<&AppleAic>,
        smp: Option<Smp>,
        log: &mut dyn Write,
    ) -> Self {
        let mut hw = Self { smp_disabled: !policy.smp, ..Default::default() };
        if !policy.smc && !policy.smp && !policy.pcie && !policy.usb_host && !policy.ans_nvme {
            let _ = writeln!(log, "[bringup] t{chip:04x} M0 safe mode: skipping SMC/SMP/PCIe/USB-host/ANS2");
        }
        if policy.smp {
            hw.smp = smp;
            if let Some(s) = &mut hw.smp { s.start(aic, log); }
        }
        if policy.pcie {
            match PcieHw::probe(dtb, chip, ota_ctx, log) {
                Ok(pcie) => hw.pcie = Some(pcie),
                Err(e) => {
                    let _ = writeln!(log, "[pcie] offline: {e}");
                    hw.pcie_state = format!("PCIe offline: {e}");
                }
            }
        } else { hw.pcie_state = String::from("PCIe disabled (M0 safe mode)"); }
        if policy.usb_host {
            hw.hosts = AppleUsbHost::probe_all(dtb, chip, log);
            if hw.hosts.is_empty() { hw.host_state = String::from("USB-C host: no port up"); }
        } else { hw.host_state = String::from("USB-C host disabled (M0 safe mode)"); }
        if policy.ans_nvme {
            match AnsStore::probe(dtb) {
                Ok(a) => {
                    let _ = writeln!(log, "[ans] {}", a.state);
                    hw.ans = Some(a);
                }
                Err(e) => {
                    let _ = writeln!(log, "[ans] offline: {e}");
                    hw.ans_state = format!("ANS2 offline: {e}");
                }
            }
        } else { hw.ans_state = String::from("ANS2 disabled (M0 safe mode)"); }
        hw
    }

    pub fn has_net(&self) -> bool { self.pcie.as_ref().is_some_and(PcieHw::has_net) }
    pub fn has_net_control(&self) -> bool { self.pcie.as_ref().is_some_and(PcieHw::has_net_control) }
    pub fn take_net_kexec(&mut self) -> Option<Prepared> { self.pcie.as_mut().and_then(PcieHw::take_kexec) }
    pub fn take_net_reboot(&mut self) -> bool { self.pcie.as_mut().is_some_and(PcieHw::take_reboot) }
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
            Some(a) => format!("ANS2 {}", a.state),
            None => self.ans_state.clone(),
        };
        let smp = match self.smp.as_ref() {
            Some(s) => s.status(),
            None if self.smp_disabled => String::from("SMP disabled (M0 safe mode)"),
            None => String::from("SMP: heap needed"),
        };
        [pcie, hosts, ans, smp]
    }

    /// Ethernet first, then every xHCI (PCIe and USB-C), then PCIe ports: no DMA afterwards.
    pub fn quiesce_io(&mut self) {
        if let Some(p) = self.pcie.as_mut() {
            p.quiesce_net();
            p.quiesce_usb();
            p.quiesce_ports();
        }
        for h in self.hosts.drain(..) {
            h.stop();
        }
    }

    pub fn smp_kexec_safe(&self) -> bool { self.smp.as_ref().is_none_or(Smp::kexec_safe) }
    pub fn smp_kexec_handoff(&self) -> Option<SmpKexecHandoff> { self.smp.as_ref().and_then(Smp::kexec_handoff) }

    fn shutdown_store(&mut self, log: &mut dyn Write) -> Result<(), &'static str> {
        if let Some(Err(e)) = self.ans.take().map(AnsStore::shutdown) {
            let _ = writeln!(log, "[ans] {e}");
            return Err("ANS shutdown failed");
        }
        Ok(())
    }

    pub fn quiesce_store_for_kexec(&mut self, aic: Option<&AppleAic>, log: &mut dyn Write) -> Result<(), &'static str> {
        self.shutdown_store(log)?;
        if let Some(s) = &self.smp { s.park_for_kexec(aic)?; }
        Ok(())
    }

    /// The store flushed and ANS2 shut down (its SART entry removed), then the secondaries
    /// parked.
    pub fn quiesce_store(&mut self, aic: Option<&AppleAic>, log: &mut dyn Write) {
        let _ = self.shutdown_store(log);
        if let Some(s) = &self.smp {
            s.park(aic);
        }
    }
}
