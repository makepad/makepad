//! The staged hardware bring-up after the console, SMC and USB-C console: secondary CPUs,
//! PCIe (Ethernet, USB-A xHCI), the other USB-C ports as hosts, and the internal SSD's store.
//! Each stage is independent and non-fatal: its outcome is a dashboard row and console lines,
//! and a stage that fails leaves no DMA running.
//!
//! Restart order ([`Bringup::quiesce_io`], then the USB-C console, then
//! [`Bringup::quiesce_store`]): Ethernet, the xHCI controllers, (console), the store and ANS2
//! with its SART entry, then the secondaries parked.
use super::apple_aic::AppleAic;
use super::apple_nvme_hw::AnsStore;
use super::apple_pcie_hw::PcieHw;
use super::apple_smp::Smp;
use super::apple_usb_host::AppleUsbHost;
use alloc::{format, string::String, vec::Vec};
use core::fmt::Write;
use makepad_os_core::dtb::DtbView;

#[derive(Default)]
pub struct Bringup {
    pcie: Option<PcieHw>,
    pcie_state: String,
    hosts: Vec<AppleUsbHost>,
    host_state: String,
    ans: Option<AnsStore>,
    ans_state: String,
    smp: Option<Smp>,
}

impl Bringup {
    /// Runs every stage. `smp` was prepared before the AIC (its IPI targets); `aic` pings the
    /// secondaries once they are up.
    pub fn probe(dtb: &DtbView, chip: u16, aic: Option<&AppleAic>, mut smp: Option<Smp>, log: &mut dyn Write) -> Self {
        if let Some(s) = smp.as_mut() {
            s.start(aic, log);
        }
        let (pcie, pcie_state) = match PcieHw::probe(dtb, chip, log) {
            Ok(hw) => (Some(hw), String::new()),
            Err(e) => {
                let _ = writeln!(log, "[pcie] offline: {e}");
                (None, format!("PCIe offline: {e}"))
            }
        };
        let hosts = AppleUsbHost::probe_all(dtb, chip, log);
        let host_state = if hosts.is_empty() { String::from("USB-C host: no port up") } else { String::new() };
        let (ans, ans_state) = match AnsStore::probe(dtb) {
            Ok(a) => {
                let _ = writeln!(log, "[ans] {}", a.state);
                (Some(a), String::new())
            }
            Err(e) => {
                let _ = writeln!(log, "[ans] offline: {e}");
                (None, format!("ANS2 offline: {e}"))
            }
        };
        Self { pcie, pcie_state, hosts, host_state, ans, ans_state, smp }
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
        let smp = self.smp.as_ref().map_or(String::from("SMP: heap needed"), |s| s.status());
        [pcie, hosts, ans, smp]
    }

    /// Ethernet first, then every xHCI (PCIe and USB-C): no DMA from them afterwards.
    pub fn quiesce_io(&mut self) {
        if let Some(p) = self.pcie.as_mut() {
            p.quiesce_net();
            p.quiesce_usb();
        }
        for h in self.hosts.drain(..) {
            h.stop();
        }
    }

    /// The store flushed and ANS2 shut down (its SART entry removed), then the secondaries
    /// parked.
    pub fn quiesce_store(&mut self, aic: Option<&AppleAic>, log: &mut dyn Write) {
        if let Some(Err(e)) = self.ans.take().map(AnsStore::shutdown) {
            let _ = writeln!(log, "[ans] {e}");
        }
        if let Some(s) = &self.smp {
            s.park(aic);
        }
    }
}
