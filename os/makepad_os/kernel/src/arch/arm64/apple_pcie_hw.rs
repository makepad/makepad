//! The internal PCIe of the Apple bring-up (`apple,pcie` in the FDT): the root complex and its
//! ports through `apple_pcie` (Gen3 on M1/M2/M3 and Gen4 `apcie,t8132` on M4), each port's DART
//! (created lazily after port enable so gated M4 DARTs never abort), then the endpoints behind them:
//!
//! * Broadcom BCM57762 (1 GbE) and Realtek RTL8127 / RTL8126 (10 / 5 GbE): polled from the boot
//!   loop, answering ARP, ICMP echo, and UDP OTA (`NET_SAFE_UDP_PORT = 9000`: Ping, Reboot,
//!   chunked `KernelKexec`) on a link-local address `169.254.x.y` derived from the MAC;
//! * xHCI controllers (ASMedia ASM3142 USB-A ports).
use super::super::{apple_kexec::{Prepared, SmpKexecHandoff}, timer};
use super::apple_dma::{AppleDma, AppleDmaBuf};
use super::apple_hw::{self, pmgr_power_on, Regs, TimerClock, DMA_OWNER_PCIE, DMA_OWNER_SERROR};
use super::apple_net_ota::{NetOta, NetOtaContext};
use super::apple_usb_host::{describe, XhciHost};
use alloc::{format, string::String, vec::Vec};
use apple_bcm57762::{Bcm57762, PCI_DEV_BCM57762, PCI_VENDOR_BROADCOM};
use apple_dart::{Dart, DartGen};
use apple_pcie::{
    gen4, ApplePciDmaAlloc, ApplePciDmaBuf, ApplePcie, DartDomain, PcieConfig, PciePlatform,
    PcieRange, PortState, RcGen, SharedDart, T8101Gpio, Tunable32,
};
use apple_pcie::regs::{core_rc, intr2axi, phy_common::*, phy_glue, phy_ip};
use core::{cell::Cell, fmt::Write};
use makepad_os_core::abi::NET_SAFE_UDP_PORT;
use makepad_os_core::drv::Mmio;
use makepad_os_core::dtb::{DtbNode, DtbView};
use makepad_os_core::hal::HalError;
use makepad_os_core::net_proto::{auto_reply, parse_frame, Endpoint, NetDevice, Packet};
use makepad_os_core::pci::{
    find_cap, ConfigAccess, PCI_BAR_UNASSIGNED, PCI_CAP_ID_EXP, PCI_CMD_BUS_MASTER,
    PCI_CMD_INTX_DISABLE, PCI_CMD_MEM_SPACE, PCI_COMMAND,
};
use makepad_os_core::r8125::{self, PCI_DEV_RTL8126, PCI_DEV_RTL8127};

const PCI_VENDOR_REALTEK: u16 = 0x10ec;
const FRAMES_PER_TICK: usize = 64;
const MAX_PORTS: u8 = 8;
const MAX_RANGES: usize = 8;

pub fn dart_gen(chip: u16) -> DartGen {
    match chip {
        0x8103 => DartGen::T8020,
        0x6000..=0x6002 => DartGen::T6000,
        _ => DartGen::T8110,
    }
}

type PDart = SharedDart<Dart<Regs, AppleDma, TimerClock>>;
type PDma = ApplePciDmaAlloc<PDart, AppleDma>;
type PBuf = ApplePciDmaBuf<AppleDmaBuf>;

enum Chip {
    Bcm(Bcm57762<Regs, PBuf>),
    Rtl(r8125::Nic<Regs, PBuf>),
}

struct Nic {
    ep: usize,
    chip: Chip,
    dma: PDma,
    local: Endpoint,
    ident: u16,
    rx: u64,
    replies: u64,
}

impl Nic {
    fn dev(&mut self) -> &mut dyn NetDevice {
        match &mut self.chip {
            Chip::Bcm(n) => n,
            Chip::Rtl(n) => n,
        }
    }
    fn name(&self) -> &'static str {
        match self.chip {
            Chip::Bcm(_) => "BCM57762",
            Chip::Rtl(_) => "RTL8127",
        }
    }
    fn poll(&mut self, ota: &mut NetOta, log: &mut dyn Write) {
        let (mut frame, mut out) = ([0u8; 1536], [0u8; 1536]);
        for _ in 0..FRAMES_PER_TICK {
            if ota.kexec.is_some() || ota.reboot {
                break;
            }
            let Some(n) = self.dev().recv(&mut frame) else { break };
            self.rx += 1;
            let Ok(packet) = parse_frame(&frame[..n.min(frame.len())]) else { continue };
            if let Some(m) = auto_reply(&self.local, &packet, self.ident, &mut out) {
                self.ident = self.ident.wrapping_add(1);
                if self.dev().send(&out[..m]) {
                    self.replies += 1;
                }
                continue;
            }
            if let Packet::Udp { src, dst, payload } = packet {
                if dst.ip == self.local.ip {
                    let mut ident = self.ident;
                    let local = self.local;
                    let sent = ota.on_udp(self.dev(), &local, src, dst.port, payload, &mut ident, log);
                    self.ident = ident;
                    if sent {
                        self.replies += 1;
                    }
                }
            }
        }
    }
    fn stop(&mut self) -> Result<(), HalError> {
        let start = timer::monotonic_ns();
        while !self.dev().tx_idle() && timer::monotonic_ns().saturating_sub(start) < 10_000_000 {
            core::hint::spin_loop();
        }
        match &mut self.chip {
            Chip::Bcm(n) => n.stop(&TimerClock),
            Chip::Rtl(n) => {
                n.stop(&TimerClock);
                Ok(())
            }
        }
    }
}

fn be_cell(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes[..4].try_into().unwrap())
}

/// Synthesized properties contain either controller triples or port-prefixed triples.
fn tunables(n: &DtbNode, key: &str, port: Option<u8>) -> Vec<Tunable32> {
    let bytes = n.prop(key).map_or(&[][..], |p| p.value);
    let prefix = if port.is_some() { 4 } else { 0 };
    bytes.chunks_exact(prefix + 12).filter_map(|r| {
        if port.is_some_and(|i| u32::from(i) != be_cell(r)) { return None; }
        let r = &r[prefix..];
        Some(Tunable32 { offset: be_cell(r), mask: be_cell(&r[4..]), value: be_cell(&r[8..]) })
    }).collect()
}

struct PortMeta {
    index: u8,
    phy_glue: Option<Regs>,
    intr2axi: Option<Regs>,
    config_tunables: Vec<Tunable32>,
    rc_tunables: Vec<Tunable32>,
    gen3_shadow: Vec<Tunable32>,
    gen4_shadow: Vec<Tunable32>,
    appclk_auto_dis: bool,
    perst_active_high: bool,
    t_refclk_to_perst_us: u32,
    perst_to_config_ms: u32,
    clkreq_wait_ms: u32,
    perst_pin: Option<u32>,
    clkreq_pin: Option<u32>,
    max_link_speed: u8,
    manual_enable: bool,
    has_bridge: bool,
    dart_reg: Option<(u64, u64)>,
    dart_vm_base: u64,
    dart_vm_size: u64,
    dart_tunables: Vec<Tunable32>,
    mac: Option<[u8; 6]>,
}

struct Platform {
    is_gen4: bool,
    rc: Regs,
    phy: Option<Regs>,
    phy_ip: Option<Regs>,
    cio3pll: Option<Regs>,
    clkgen: Option<Regs>,
    lane_cfg: u32,
    common_tunables: Vec<Tunable32>,
    phy_tunables: Vec<Tunable32>,
    phy_ip_pll_tunables: Vec<Tunable32>,
    phy_ip_auspma_tunables: Vec<Tunable32>,
    gpio: Option<T8101Gpio<Regs>>,
    ports: Vec<PortMeta>,
    handoff_failed: Cell<bool>,
}

impl Platform {
    fn port(&self, port: u8) -> Option<&PortMeta> {
        self.ports.iter().find(|p| p.index == port)
    }
    fn check_serror(&self, tag: &'static str) -> Result<(), &'static str> {
        if apple_hw::serror_pending() {
            apple_hw::mark_dma_owner(DMA_OWNER_SERROR);
            self.handoff_failed.set(true);
            let _ = writeln!(apple_hw::LogWriter, "[pcie] SError pending after {tag}");
            return Err("pending SError");
        }
        Ok(())
    }

    fn apply_tunables(&self, regs: Regs, table: &[Tunable32], tag: &'static str) -> Result<(), &'static str> {
        gen4::try_apply_tunables_rw(table, |off| {
            let word = regs.read(off);
            self.check_serror(tag)?;
            word
        }, |off, value| {
            let written = regs.write(off, value);
            self.check_serror(tag)?;
            written
        })
    }

    fn probe_phy_ip(&self) -> Result<Regs, &'static str> {
        let ip = self.phy_ip.ok_or("no PHY-IP window")?;
        let probe = ip.read(phy_ip::FIRST_PROBE_OFF);
        let checked = self.check_serror("PHY-IP probe");
        let serr = checked.is_err();
        let ip38 = probe?;
        let _ = writeln!(apple_hw::LogWriter, "[pcie] Gen4 PHY-IP probe IP+0x38={ip38:#x} serr={serr}");
        checked?;
        Ok(ip)
    }

    fn wake_phy(&self) -> Result<(), &'static str> {
        let phy = self.phy.ok_or("no PHY window")?;
        self.apply_tunables(self.rc, &self.common_tunables, "RC tunables")?;
        self.rc.write(0x04, self.lane_cfg)?;
        self.check_serror("RC lane-cfg")?;
        self.apply_tunables(phy, &self.phy_tunables, "PHY tunables")?;
        phy.wait(REFPLL_CTL, REFPLL_CLK_GOOD, REFPLL_CLK_GOOD, "refpll_clk_good timeout")?;

        let clocks = PHY_PCLK_EN | PHY_PCLK_RUN;
        let r4000 = phy.read(REFPLL_CTL)?;
        let r8000 = phy.read(PHY_CTL)?;
        let r8004 = phy.read(PHY_PCLK_CTL)?;
        let r8008 = phy.read(PHY_PCLK_STS)?;
        let rc50 = self.rc.read(core_rc::CTL)?;
        let rc58 = self.rc.read(core_rc::STAT)?;
        self.check_serror("PHY state")?;
        if r8000 & PHY_POST_INIT != 0 || r4000 & REFPLL_EN != 0 || r8004 & clocks != 0 || rc50 & core_rc::CTL_RUN != 0 {
            let _ = writeln!(
                apple_hw::LogWriter,
                "[pcie] Gen4 PHY still awake (r4000={r4000:#x} r8000={r8000:#x} r8004={r8004:#x} r8008={r8008:#x} rc50={rc50:#x} rc58={rc58:#x}); resetting"
            );
            self.shutdown_gen4_phy()?;
        } else {
            self.reset_gen4_lane_refclks()?;
        }
        phy.update(PHY_CTL, 0, PHY_SLEEP_SML_REQ)?;
        let sml = phy.wait(PHY_CTL, PHY_SLEEP_SML_OUT, PHY_SLEEP_SML_OUT, "sleep_b_sml_out timeout")?;
        timer::delay_us(1);
        phy.write(PHY_CTL, sml | PHY_SLEEP_BIG_REQ)?;
        let big = phy.wait(PHY_CTL, PHY_SLEEP_BIG_OUT, PHY_SLEEP_BIG_OUT, "sleep_b_big_out timeout")?;
        phy.write(PHY_CTL, big & !PHY_CLKGATE)?;
        timer::delay_us(1);
        phy.update(PHY_PCLK_CTL, 0, PHY_PCLK_EN)?;
        self.check_serror("PHY+0x8004 |= 1")?;

        let ip = self.probe_phy_ip()?;
        self.apply_tunables(ip, &self.phy_ip_pll_tunables, "PHY-IP PLL tunables")?;
        self.apply_tunables(ip, &self.phy_ip_auspma_tunables, "PHY-IP AUSPMA tunables")?;
        self.check_serror("PHY-IP tunables")?;
        ip.update(phy_ip::CLK_CTL, phy_ip::CLK_GATE_BIT16, 0)?;
        phy.update(PHY_PCLK_CTL, 0, PHY_PCLK_RUN)?;
        let pclk_sts = phy.wait(PHY_PCLK_STS, MAX_PCLK_GOOD, MAX_PCLK_GOOD, "max_pclk_good timeout")?;
        phy.update(REFPLL_CTL, 0, REFPLL_EN)?;
        phy.update(PHY_CTL, 0, PHY_POST_INIT)?;
        self.check_serror("PHY post-init")?;
        let _ = writeln!(apple_hw::LogWriter, "[pcie] Gen4 PHY awake (sml={sml:#x} big={big:#x} max_pclk_good={pclk_sts:#x})");
        Ok(())
    }

    fn reset_gen4_lane_refclks(&self) -> Result<(), &'static str> {
        use phy_glue::*;
        let mask = REFCLK_CLKGATE | REFCLK_BIT31 | REFCLK_REQ_RUN | REFCLK_REQ_EN | REFCLK_EN_A | REFCLK_EN_B;
        for port in &self.ports {
            let Some(glue) = port.phy_glue else { continue };
            let before = glue.read(REFCLK_CTL)?;
            if before & mask == REFCLK_CLKGATE { continue; }
            let faults = apple_hw::seam_faults();
            gen4::disable_gen4_refclk(&glue);
            let after = glue.read(REFCLK_CTL)?;
            let _ = writeln!(apple_hw::LogWriter, "[pcie] Gen4 port {} lane refclk reset ({before:#x}->{after:#x})", port.index);
            if after & mask != REFCLK_CLKGATE || apple_hw::seam_faults() != faults {
                return Err("lane refclk reset failed");
            }
        }
        self.check_serror("lane refclk")
    }

    /// Mirrors `AppleT8132PCIe::_disableRootComplex` so warm kexec re-enters a clean cold PHY.
    fn shutdown_gen4_phy(&self) -> Result<(), &'static str> {
        let phy = self.phy.ok_or("no PHY window")?;
        let r8000 = phy.read(PHY_CTL)?;
        let r8004 = phy.read(PHY_PCLK_CTL)?;
        let r4000 = phy.read(REFPLL_CTL)?;
        let rc50 = self.rc.read(core_rc::CTL)?;
        let phy_active = r8000 & (PHY_POST_INIT | PHY_SLEEP_SML_OUT | PHY_SLEEP_BIG_OUT) != 0
            || r8004 & (PHY_PCLK_EN | PHY_PCLK_RUN) != 0;
        let gtb_active = rc50 & core_rc::CTL_RUN != 0;
        if !phy_active && !gtb_active && r4000 & REFPLL_EN == 0 {
            return self.reset_gen4_lane_refclks();
        }
        if gtb_active {
            self.rc.update(core_rc::CTL, core_rc::CTL_RUN, 0)?;
        }
        if phy_active {
            let ip = self.phy_ip.ok_or("no PHY-IP window")?;
            timer::delay_us(10);
            phy.update(PHY_CTL, 0, PHY_POST_INIT)?;
            timer::delay_us(10);
            ip.update(phy_ip::FIRST_PROBE_OFF, 0x0c00_0000, 0)?;
            ip.update(0x8c, 0, 0x0f00_0000)?;
            timer::delay_us(5);
            phy.update(PHY_CTL, 0, PHY_CLKGATE)?;
            timer::delay_us(1);
            phy.update(PHY_CTL, PHY_SLEEP_BIG_REQ, 0)?;
            phy.wait(PHY_CTL, PHY_SLEEP_BIG_OUT, 0, "sleep_b_big_out clear timeout")?;
            timer::delay_us(1);
            phy.update(PHY_CTL, PHY_SLEEP_SML_REQ, 0)?;
            phy.wait(PHY_CTL, PHY_SLEEP_SML_OUT, 0, "sleep_b_sml_out clear timeout")?;
            timer::delay_us(1);
            phy.update(PHY_CTL, PHY_POST_INIT, 0)?;
            timer::delay_us(10);
            phy.update(PHY_PCLK_CTL, PHY_PCLK_RUN, 0)?;
            phy.update(PHY_PCLK_CTL, PHY_PCLK_EN, 0)?;
        }
        if phy.read(REFPLL_CTL)? & REFPLL_EN != 0 {
            phy.update(REFPLL_CTL, REFPLL_EN, 0)?;
        }
        self.reset_gen4_lane_refclks()?;
        self.check_serror("PHY shutdown")
    }
}

impl PciePlatform for Platform {
    fn init_gen4_phy(&mut self) -> Result<(), HalError> {
        self.wake_phy().map_err(|why| {
            let _ = self.check_serror("PHY init");
            let _ = writeln!(apple_hw::LogWriter, "[pcie] Gen4 PHY init failed: {why}");
            HalError::Io
        })
    }

    fn port_config_tunables(&self, port: u8) -> &[Tunable32] { self.port(port).map_or(&[], |p| &p.config_tunables) }
    fn rc_tunables(&self, port: u8) -> &[Tunable32] { self.port(port).map_or(&[], |p| &p.rc_tunables) }
    fn rc_gen3_shadow_tunables(&self, port: u8) -> &[Tunable32] { self.port(port).map_or(&[], |p| &p.gen3_shadow) }
    fn rc_gen4_shadow_tunables(&self, port: u8) -> &[Tunable32] { self.port(port).map_or(&[], |p| &p.gen4_shadow) }
    fn expected_link_width(&self, port: u8) -> u8 {
        if port == 1 && self.lane_cfg & (1 << 2) != 0 { 2 } else { 1 }
    }
    fn appclk_auto_dis(&self, port: u8) -> bool { self.port(port).is_some_and(|p| p.appclk_auto_dis) }
    fn discard_lane_read(&self, port: u8) {
        if let Some(glue) = self.port(port).and_then(|p| p.phy_glue) { let _ = glue.r32(phy_glue::REFCLK_CTL); }
    }
    fn enable_intr2axi(&mut self, port: u8) {
        if let Some(regs) = self.port(port).and_then(|p| p.intr2axi) { regs.w32(intr2axi::ENABLE, 1); }
    }
    fn clkreq_wait_ns(&self, port: u8) -> u64 { self.port(port).map_or(0, |p| u64::from(p.clkreq_wait_ms) * 1_000_000) }
    fn t_refclk_to_perst_ns(&self, port: u8) -> u64 { self.port(port).map_or(100_000, |p| u64::from(p.t_refclk_to_perst_us) * 1_000) }
    fn perst_to_config_ns(&self, port: u8) -> u64 { self.port(port).map_or(100_000_000, |p| u64::from(p.perst_to_config_ms) * 1_000_000) }

    fn on_linksts_busy_cleared(&mut self, port: u8, polls: u32, linksts: u32, root_id: u32, exp_cap: u8) {
        let _ = writeln!(apple_hw::LogWriter, "[pcie] port {port} LINKSTS_BUSY cleared (polls={polls} LINKSTS={linksts:#x} root={root_id:#x} exp={exp_cap:#x})");
    }

    fn on_link_timeout(&mut self, port: u8, linksts: u32, ltssmctl: u32, intstat: u32, appclk: u32, status: u32, perst_reg: u32, rp_lnksts: u16, rp_lnkctl2: u16) {
        let lane0 = self.port(port).and_then(|p| p.phy_glue).map(|g| g.r32(0));
        let perst = self.port(port).and_then(|p| p.perst_pin.and_then(|pin| self.gpio.as_ref()?.read_raw(pin).ok()));
        let clkreq = self.port(port).and_then(|p| p.clkreq_pin.and_then(|pin| self.gpio.as_ref()?.read_raw(pin).ok()));
        let cio0 = self.cio3pll.and_then(|r| r.read(0).ok());
        let clk0 = self.clkgen.and_then(|r| r.read(0).ok());
        let _ = writeln!(
            apple_hw::LogWriter,
            "[pcie] port {port} link_timeout linksts={linksts:#x} ltssm={ltssmctl:#x} int={intstat:#x} appclk={appclk:#x} sts={status:#x} rperst={perst_reg:#x} lnksts={rp_lnksts:#x} lnkctl2={rp_lnkctl2:#x} lane0={lane0:x?} perst={perst:x?} clkreq={clkreq:x?} cio0={cio0:x?} clk0={clk0:x?}"
        );
    }

    fn on_port_ready(&mut self, port: u8) {
        let Some(meta) = self.port(port) else { return };
        let perst = self.gpio.as_ref().and_then(|g| meta.perst_pin.and_then(|p| g.read_raw(p).ok()));
        let clkreq = self.gpio.as_ref().and_then(|g| meta.clkreq_pin.and_then(|p| g.read_raw(p).ok()));
        let _ = writeln!(
            apple_hw::LogWriter,
            "[pcie] port {port} READY (perst={perst:x?} clkreq={clkreq:x?} serr={})",
            apple_hw::serror_pending()
        );
    }

    fn enable_port_refclk(&mut self, port: u8) -> Result<(), HalError> {
        let glue = self.port(port).and_then(|p| p.phy_glue).ok_or(HalError::NotFound)?;
        gen4::init_gen4_refclk(&glue, &TimerClock)?;
        let _ = writeln!(apple_hw::LogWriter, "[pcie] port {port} refclk up ({:#010x})", glue.r32(0));
        self.check_serror("port refclk").map_err(|_| HalError::Io)
    }

    fn disable_port_refclk(&mut self, port: u8) {
        if let Some(glue) = self.port(port).and_then(|p| p.phy_glue) {
            gen4::disable_gen4_refclk(&glue);
        }
    }

    fn on_quiesce_failed(&mut self, port: u8) {
        self.handoff_failed.set(true);
        apple_hw::mark_dma_owner(DMA_OWNER_PCIE);
        let _ = writeln!(apple_hw::LogWriter, "[pcie] port {port} quiesce failed");
    }

    fn wait_clkreq(&mut self, port: u8) -> Result<(), HalError> {
        if !self.is_gen4 {
            return Ok(());
        }
        let (Some(gpio), Some(pin)) = (&self.gpio, self.port(port).and_then(|p| p.clkreq_pin)) else { return Err(HalError::NotFound) };
        let start = timer::monotonic_ns();
        let timeout = self.clkreq_wait_ns(port);
        while timer::monotonic_ns().wrapping_sub(start) < timeout {
            if !gpio.read_level(pin)? {
                return Ok(());
            }
            timer::delay_us(100);
        }
        let _ = writeln!(apple_hw::LogWriter, "[pcie] port {port} CLKREQ# pin {pin:#x} timeout (raw={:x?})", gpio.read_raw(pin));
        Err(HalError::Io)
    }

    fn set_perst_gpio(&mut self, port: u8, asserted: bool) -> Result<(), HalError> {
        if !self.is_gen4 {
            return Ok(());
        }
        let meta = self.port(port).ok_or(HalError::InvalidArg)?;
        let Some(pin) = meta.perst_pin else { return Ok(()) };
        self.gpio.as_ref().ok_or(HalError::InvalidArg)?.set_output(pin, asserted == meta.perst_active_high)
    }

    fn max_link_speed(&self, port: u8) -> u8 {
        self.port(port).map_or(0, |p| p.max_link_speed)
    }

    fn adt_mac_for_port(&self, port: u8) -> Option<[u8; 6]> {
        self.port(port).and_then(|p| p.mac)
    }
}

pub struct PcieHw {
    is_gen4: bool,
    pcie: ApplePcie<Regs, TimerClock>,
    platform: Platform,
    nics: Vec<Nic>,
    xhcis: Vec<(usize, XhciHost<Regs, PDma>)>,
    ota: NetOta,
    links: usize,
    ports: usize,
    probed_ports: Vec<u8>,
    errors: Vec<String>,
    quiesce_ok: bool,
    dma_active: bool,
}

fn map_bar(pcie: &ApplePcie<Regs, TimerClock>, ep: usize, bar: usize) -> Result<Regs, &'static str> {
    let b = pcie.endpoints()[ep].bars[bar];
    if b.size == 0 || b.flags & PCI_BAR_UNASSIGNED != 0 {
        return Err("BAR not assigned");
    }
    Regs::map(b.cpu_phys, u32::try_from(b.size).map_err(|_| "BAR larger than 4 GiB")?)
}

fn configure_bcm_pci(pcie: &ApplePcie<Regs, TimerClock>, ep: usize) {
    let addr = pcie.endpoints()[ep].desc.addr;
    let cfg = pcie.config(addr);
    cfg.write16(PCI_COMMAND, cfg.read16(PCI_COMMAND) | PCI_CMD_MEM_SPACE | PCI_CMD_BUS_MASTER | PCI_CMD_INTX_DISABLE);
    let exp = find_cap(&cfg, PCI_CAP_ID_EXP);
    if exp != 0 {
        let devctl = u16::from(exp) + 0x08;
        // Clear Relaxed Ordering (bit 4) and No Snoop (bit 11) per BCM57762 errata.
        cfg.write16(devctl, cfg.read16(devctl) & !((1 << 4) | (1 << 11)));
    }
}

fn init_port_dart(meta: &PortMeta, chip: u16, apply_tunables: bool, log: &mut dyn Write) -> Result<PDart, String> {
    let (base, len) = meta.dart_reg.ok_or("no DART window")?;
    let regs = Regs::map(base, len.min(0x10000) as u32)?;
    let p1 = regs.read(0).map_err(|e| format!("DART read: {e}"))?;
    if apple_hw::serror_pending() {
        apple_hw::mark_dma_owner(DMA_OWNER_SERROR);
        return Err(String::from("SError reading DART"));
    }
    if apply_tunables {
        gen4::try_apply_tunables_rw(&meta.dart_tunables, |off| regs.read(off), |off, v| regs.write(off, v))?;
        if apple_hw::serror_pending() {
            apple_hw::mark_dma_owner(DMA_OWNER_SERROR);
            return Err(String::from("SError applying DART tunables"));
        }
    }
    let dart = Dart::new(regs, AppleDma, TimerClock, dart_gen(chip)).map_err(|e| format!("DART init: {e:?}"))?;
    let _ = writeln!(log, "[pcie] port {} DART up (PARAMS1={p1:#x} sids={} va={}b tunables={})",
        meta.index, dart.num_sids(), dart.ias_bits(), if apply_tunables { meta.dart_tunables.len() } else { 0 });
    Ok(SharedDart::new(dart))
}

impl PcieHw {
    pub fn probe(dtb: &DtbView, chip: u16, ota_ctx: NetOtaContext, log: &mut dyn Write) -> Result<Self, String> {
        let n = dtb.find_by_compatible("apple,pcie").filter(|n| n.is_enabled()).ok_or("no PCIe node")?;
        let is_gen4 = n.is_compatible("apple,pcie-gen4");
        if chip == 0x8132 && !is_gen4 {
            return Err(String::from("t8132 PCIe requires Gen4 apcie FDT layout (pass override DTB)"));
        }
        if is_gen4 {
            if let Some(chain) = n.prop("apple,pmgr-ps-chain").filter(|p| !p.value.is_empty()) {
                for chunk in chain.value.chunks_exact(8) {
                    let pa = u64::from_be_bytes(chunk.try_into().unwrap());
                    pmgr_power_on(pa).map_err(|e| format!("power {pa:#x}: {e}"))?;
                }
            }
        } else if let Some(ps) = n.prop("apple,pmgr-ps-reg").and_then(|p| p.as_u64()) {
            pmgr_power_on(ps).map_err(|e| format!("power: {e}"))?;
        }
        let (ecam_base, ecam_len) = n.reg_by_name("ecam").ok_or("no ECAM")?;
        let (rc_base, rc_len) = n.reg_by_name("rc").ok_or("no root-complex registers")?;
        let window = |len: u64| u32::try_from(len).map_err(|_| String::from("register window too large"));
        let ecam = Regs::map(ecam_base, window(ecam_len)?)?;
        let rc = Regs::map(rc_base, window(rc_len)?)?;
        let map_named = |name: &str, max_len: u64| {
            n.reg_by_name(name).map(|(b, l)| Regs::map(b, l.min(max_len) as u32)).transpose()
        };
        let phy = map_named("phy", 0x40000)?;
        let phy_ip = map_named("phy-ip", 0x20000)?;
        let cio3pll = map_named("cio3pll", 0x4000)?;
        let clkgen = map_named("clkgen", 0x4000)?;
        let gpio = n.reg_by_name("gpio0").map(|(b, l)| {
            let len = l.min(0x10000) as u32;
            Regs::map(b, len).map(|r| T8101Gpio::new(r, len / 4))
        }).transpose()?;

        let mut metas = Vec::new();
        for i in 0..MAX_PORTS {
            if n.reg_by_name(&format!("port{i}")).is_none() { continue; }

            metas.push(PortMeta {
                index: i, phy_glue: None, intr2axi: None, perst_pin: None, clkreq_pin: None, max_link_speed: 0,
                manual_enable: false, has_bridge: false, dart_reg: n.reg_by_name(&format!("dart{i}")),
                dart_vm_base: 0, dart_vm_size: 0, mac: None,
                appclk_auto_dis: false, perst_active_high: false, clkreq_wait_ms: 0,
                t_refclk_to_perst_us: 100, perst_to_config_ms: 100,
                dart_tunables: tunables(&n, "apple,dart-tunables", Some(i)),
                config_tunables: tunables(&n, "apple,apcie-config-tunables", Some(i)),
                rc_tunables: tunables(&n, "apple,pcie-rc-tunables", Some(i)),
                gen3_shadow: tunables(&n, "apple,pcie-rc-gen3-shadow-tunables", Some(i)),
                gen4_shadow: tunables(&n, "apple,pcie-rc-gen4-shadow-tunables", Some(i)),
            });
        }
        if let Some(p) = n.prop("apple,port-macs") {
            for r in p.value.chunks_exact(8) {
                if let Some(m) = metas.iter_mut().find(|m| m.index == r[0]) {
                    m.mac = Some([r[2], r[3], r[4], r[5], r[6], r[7]]);
                }
            }
        }
        if let Some(p) = n.prop("apple,dart-vm-base") {
            for r in p.value.chunks_exact(16) {
                let port = u32::from_be_bytes(r[0..4].try_into().unwrap()) as u8;
                if let Some(m) = metas.iter_mut().find(|m| m.index == port) {
                    m.dart_vm_base = u64::from_be_bytes(r[8..16].try_into().unwrap());
                }
            }
        }
        if let Some(p) = n.prop("apple,dart-vm-size") {
            for r in p.value.chunks_exact(16) {
                let port = u32::from_be_bytes(r[0..4].try_into().unwrap()) as u8;
                if let Some(m) = metas.iter_mut().find(|m| m.index == port) {
                    m.dart_vm_size = u64::from_be_bytes(r[8..16].try_into().unwrap());
                }
            }
        }
        if let Some(p) = n.prop("apple,port-perst-gpio") {
            for r in p.value.chunks_exact(16) {
                let port = u32::from_be_bytes(r[0..4].try_into().unwrap()) as u8;
                let perst = u32::from_be_bytes(r[4..8].try_into().unwrap());
                let clkreq = u32::from_be_bytes(r[8..12].try_into().unwrap());
                let flags = u32::from_be_bytes(r[12..16].try_into().unwrap());
                if let Some(m) = metas.iter_mut().find(|m| m.index == port) {
                    m.perst_pin = (perst != u32::MAX).then_some(perst);
                    m.clkreq_pin = (clkreq != u32::MAX).then_some(clkreq);
                    m.manual_enable = flags & 1 != 0;
                    m.max_link_speed = ((flags >> 4) & 0xff) as u8;
                    m.has_bridge = flags & (1 << 12) != 0;
                    m.appclk_auto_dis = flags & (1 << 16) != 0;
                    m.perst_active_high = flags & (1 << 17) != 0;
                }
            }
        }
        if let Some(p) = n.prop("apple,port-timing") {
            for r in p.value.chunks_exact(12) {
                if let Some(m) = metas.iter_mut().find(|m| u32::from(m.index) == be_cell(r)) {
                    m.t_refclk_to_perst_us = be_cell(&r[4..]);
                    m.perst_to_config_ms = be_cell(&r[8..]);
                }
            }
        }
        if let Some(p) = n.prop("apple,clkreq-wait-time") {
            for r in p.value.chunks_exact(8) {
                if let Some(m) = metas.iter_mut().find(|m| u32::from(m.index) == be_cell(r)) {
                    m.clkreq_wait_ms = be_cell(&r[4..]);
                }
            }
        }
        if is_gen4 {
            metas.retain(|m| m.has_bridge && !m.manual_enable);
        }
        let mut ports = Vec::new();
        let mut probed_ports = Vec::new();
        for m in &mut metas {
            m.phy_glue = map_named(&format!("port{}-phy", m.index), 0x4000)?;
            m.intr2axi = map_named(&format!("port{}-intr2axi", m.index), 0x4000)?;
            let Some((base, len)) = n.reg_by_name(&format!("port{}", m.index)) else { continue };
            ports.push((m.index, Regs::map(base, window(len)?)?));
            probed_ports.push(m.index);
        }
        let mut ranges = [None; MAX_RANGES];
        let count = n.prop("ranges").map_or(0, |p| PcieRange::parse_fdt_ranges(p.value, &mut ranges));
        let ranges: Vec<PcieRange> = ranges[..count.min(MAX_RANGES)].iter().flatten().copied().collect();
        let cfg = PcieConfig {
            bus_end: ((ecam_len >> 20).clamp(1, 256) - 1) as u8,
            ecam_len,
            msi_count: 0,
            gen: if is_gen4 { RcGen::Gen4 } else { RcGen::Gen3 },
            ..PcieConfig::default()
        };
        let mut platform = Platform {
            is_gen4, rc, phy, phy_ip, cio3pll, clkgen, gpio, ports: metas, handoff_failed: Cell::new(false),
            lane_cfg: n.prop("apple,lane-cfg").and_then(|p| p.as_u32()).unwrap_or(0),
            common_tunables: tunables(&n, "apple,apcie-common-tunables", None),
            phy_tunables: tunables(&n, "apple,apcie-phy-tunables", None),
            phy_ip_pll_tunables: tunables(&n, "apple,apcie-phy-ip-pll-tunables", None),
            phy_ip_auspma_tunables: tunables(&n, "apple,apcie-phy-ip-auspma-tunables", None),
        };
        let port_count = ports.len();
        let pcie = ApplePcie::probe(cfg, ecam, rc, ports, &ranges, &mut platform, TimerClock)
            .map_err(|e| format!("root complex: {e:?}"))?;
        let mut hw = Self {
            is_gen4, pcie, platform, nics: Vec::new(), xhcis: Vec::new(), ota: NetOta::new(ota_ctx),
            links: 0, ports: port_count, probed_ports, errors: Vec::new(), quiesce_ok: true, dma_active: false,
        };
        for &i in &hw.probed_ports {
            if let PortState::LinkUp { secondary_bus, pre_trained, .. } = hw.pcie.port_state(i) {
                hw.links += 1;
                let rp = makepad_os_core::pci::PciAddr::new(0, 0, i, 0);
                let rp_cfg = hw.pcie.config(rp);
                let exp = find_cap(&rp_cfg, PCI_CAP_ID_EXP);
                let lnksta = if exp != 0 { rp_cfg.read16(u16::from(exp) + 0x12) } else { 0 };
                let _ = writeln!(log, "[pcie] port {i} link up (Gen{} x{}), bus {secondary_bus}{}",
                    lnksta & 0xf, (lnksta >> 4) & 0x3f, if pre_trained { " (firmware trained)" } else { "" });
            } else {
                let _ = writeln!(log, "[pcie] port {i} state {:?}", hw.pcie.port_state(i));
            }
        }
        if apple_hw::serror_pending() {
            apple_hw::mark_dma_owner(DMA_OWNER_SERROR);
            hw.quiesce_ports();
            return Err(String::from("SError during PCIe link training"));
        }
        let mut darts: Vec<(u8, PDart, u16)> = Vec::new();
        for ep in 0..hw.pcie.endpoints().len() {
            let e = hw.pcie.endpoints()[ep];
            let (vendor, device) = (e.desc.vendor_id, e.desc.device_id);
            let _ = writeln!(log, "[pcie] {:?} {vendor:04x}:{device:04x} class {:02x}{:02x}{:02x} bar0={:#x}+{:#x}",
                e.desc.addr, e.desc.class, e.desc.subclass, e.desc.prog_if, e.bars[0].cpu_phys, e.bars[0].size);
            let kind = match (vendor, device, e.desc.class, e.desc.subclass, e.desc.prog_if) {
                (PCI_VENDOR_BROADCOM, PCI_DEV_BCM57762, ..) => 0,
                (PCI_VENDOR_REALTEK, PCI_DEV_RTL8127 | PCI_DEV_RTL8126, ..) => 1,
                (_, _, 0x0c, 0x03, 0x30) => 2,
                _ => continue,
            };
            if !darts.iter().any(|d| d.0 == e.port_index) {
                let Some(meta) = hw.platform.port(e.port_index) else {
                    hw.errors.push(format!("{vendor:04x}:{device:04x} has no port meta"));
                    continue;
                };
                match init_port_dart(meta, chip, is_gen4, log) {
                    Ok(d) => darts.push((e.port_index, d, 1)),
                    Err(err) => {
                        let _ = writeln!(log, "[pcie] port {} DART: {err}", e.port_index);
                        hw.errors.push(err);
                        continue;
                    }
                }
            }
            let vm_window = is_gen4.then(|| {
                hw.platform.port(e.port_index)
                    .filter(|m| m.dart_vm_base != 0 && m.dart_vm_size != 0)
                    .map(|m| (m.dart_vm_base, m.dart_vm_size))
            }).flatten();
            let slot = darts.iter_mut().find(|d| d.0 == e.port_index).unwrap();
            let sid = slot.2;
            slot.2 += 1;
            let dma = match hw.pcie.attach_dma_with_window(ep, slot.1.clone(), AppleDma, sid, vm_window) {
                Ok(d) => d,
                Err(err) => {
                    hw.errors.push(format!("{vendor:04x}:{device:04x} DMA: {err:?}"));
                    continue;
                }
            };
            apple_hw::mark_dma_owner(DMA_OWNER_PCIE);
            hw.dma_active = true;
            if let Err(err) = hw.start(ep, kind, dma, log) {
                let _ = writeln!(log, "[pcie] {vendor:04x}:{device:04x}: {err}");
                hw.errors.push(err);
                hw.pcie.detach_endpoint(ep);
                let _ = slot.1.disable_stream(sid);
            }
        }
        if hw.dma_active && hw.nics.is_empty() && hw.xhcis.is_empty() {
            hw.quiesce_ports();
        }
        Ok(hw)
    }

    fn start(&mut self, ep: usize, kind: u8, mut dma: PDma, log: &mut dyn Write) -> Result<(), String> {
        let adt_mac = self.pcie.endpoints()[ep].adt_mac;
        let chip = match kind {
            0 => {
                configure_bcm_pci(&self.pcie, ep);
                let bar0 = map_bar(&self.pcie, ep, 0)?;
                let vid = bar0.read(0).unwrap_or(u32::MAX);
                let rev1 = bar0.read(0x68).map(|v| v >> 16).unwrap_or(u32::MAX);
                let rev2 = bar0.read(0xfc).unwrap_or(u32::MAX);
                let _ = writeln!(log, "[eth] BCM57762 BAR0 id={vid:#010x} rev68={rev1:#06x} revfc={rev2:#010x}");
                let mut bcm = Bcm57762::start(bar0, &mut dma, &TimerClock, adt_mac).map_err(|e| format!("BCM57762: {e:?}"))?;
                configure_bcm_pci(&self.pcie, ep);
                let link = bcm.poll_link(&TimerClock);
                let _ = writeln!(log, "[eth] BCM57762 started (link up={} {} Mb/s fd={})", link.up, link.speed_mbps, link.full_duplex);
                Chip::Bcm(bcm)
            }
            1 => Chip::Rtl(r8125::Nic::start_with_mac(map_bar(&self.pcie, ep, 2)?, &mut dma, &TimerClock, adt_mac).map_err(|e| format!("RTL8127: {e:?}"))?),
            _ => {
                let host = XhciHost::start(map_bar(&self.pcie, ep, 0)?, dma, 16 + ep as u8).map_err(|e| format!("xHCI: {e:?}"))?;
                let _ = writeln!(log, "[pcie] xHCI up");
                self.xhcis.push((ep, host));
                return Ok(());
            }
        };
        let mut nic = Nic { ep, chip, dma, local: Endpoint::new([0; 6], [0; 4], NET_SAFE_UDP_PORT), ident: 1, rx: 0, replies: 0 };
        let mac = nic.dev().mac();
        nic.local = Endpoint::new(mac, [169, 254, 1 + mac[4] % 254, mac[5]], NET_SAFE_UDP_PORT);
        let ip = nic.local.ip;
        let _ = writeln!(
            log,
            "[eth] {} {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} ip {}.{}.{}.{} udp/{NET_SAFE_UDP_PORT}",
            nic.name(), mac[0], mac[1], mac[2], mac[3], mac[4], mac[5], ip[0], ip[1], ip[2], ip[3]
        );
        self.nics.push(nic);
        Ok(())
    }

    pub fn has_net(&self) -> bool { !self.nics.is_empty() }
    pub fn has_net_control(&self) -> bool { !self.nics.is_empty() && self.ota.has_key() }
    pub fn take_kexec(&mut self) -> Option<Prepared> { self.ota.kexec.take() }
    pub fn take_reboot(&mut self) -> bool { core::mem::replace(&mut self.ota.reboot, false) }
    pub fn configure_smp_kexec(&mut self, safe: bool, handoff: Option<SmpKexecHandoff>) {
        self.ota.configure_smp_kexec(safe, handoff);
    }

    pub fn poll_net(&mut self, log: &mut dyn Write) {
        for nic in &mut self.nics {
            nic.poll(&mut self.ota, log);
        }
    }

    pub fn poll(&mut self, check_faults: bool, log: &mut dyn Write) {
        let mut i = 0;
        while i < self.nics.len() {
            let nic = &mut self.nics[i];
            if check_faults {
                if let Chip::Bcm(n) = &mut nic.chip {
                    let prev = n.link();
                    let cur = n.poll_link(&TimerClock);
                    if prev != cur {
                        let _ = writeln!(log, "[eth] BCM57762 link up={} {} Mb/s fd={}", cur.up, cur.speed_mbps, cur.full_duplex);
                    }
                }
                if let Some(f) = nic.dma.take_fault() {
                    let _ = writeln!(log, "[eth] {} stopped: DART fault {f:?}", nic.name());
                    let mut nic = self.nics.remove(i);
                    let sid = nic.dma.sid();
                    let stop_ok = nic.stop().is_ok();
                    self.pcie.detach_endpoint(nic.ep);
                    let dart_ok = nic.dma.dart_mut().disable_stream(sid).is_ok();
                    self.quiesce_ok &= stop_ok && dart_ok;
                    self.errors.push(format!("{} DART fault", nic.name()));
                    continue;
                }
            }
            nic.poll(&mut self.ota, log);
            i += 1;
        }
        let mut i = 0;
        while i < self.xhcis.len() {
            let fault = if check_faults { self.xhcis[i].1.dma.take_fault() } else { None };
            if self.xhcis[i].1.poll() && fault.is_none() {
                i += 1;
                continue;
            }
            let (ep, host) = self.xhcis.remove(i);
            let _ = writeln!(log, "[pcie] xHCI stopped{}", fault.map(|f| format!(": DART fault {f:?}")).unwrap_or_default());
            let sid = host.dma.sid();
            let (mut dma, quiet) = host.stop();
            if quiet {
                self.pcie.detach_endpoint(ep);
                let _ = dma.dart_mut().disable_stream(sid);
            } else {
                self.quiesce_ok = false;
            }
        }
    }

    pub fn status(&mut self) -> String {
        let mut text = format!("PCIe {}/{} links", self.links, self.ports);
        for nic in &mut self.nics {
            let link = nic.dev().link();
            let ip = nic.local.ip;
            let state = if link.up { format!("{} Mb/s", link.speed_mbps) } else { String::from("no link") };
            text += &format!("  {} {state} {}.{}.{}.{} rx {} re {}", nic.name(), ip[0], ip[1], ip[2], ip[3], nic.rx, nic.replies);
        }
        for (_, x) in &self.xhcis {
            text += &format!("  xHCI {}", describe(&x.summary(), x.input_events));
        }
        if let Some(e) = self.errors.last() {
            text += &format!("  ({} failed: {e})", self.errors.len());
        }
        text
    }

    pub fn quiesce_net(&mut self) {
        let faults_before = apple_hw::seam_faults();
        for mut nic in self.nics.drain(..) {
            let sid = nic.dma.sid();
            let stop_ok = nic.stop().is_ok();
            self.pcie.detach_endpoint(nic.ep);
            let dart_ok = nic.dma.dart_mut().disable_stream(sid).is_ok();
            self.quiesce_ok &= stop_ok && dart_ok;
        }
        if apple_hw::seam_faults() != faults_before {
            self.quiesce_ok = false;
        }
    }

    pub fn quiesce_usb(&mut self) {
        let faults_before = apple_hw::seam_faults();
        for (ep, host) in self.xhcis.drain(..) {
            let sid = host.dma.sid();
            let (mut dma, quiet) = host.stop();
            self.pcie.detach_endpoint(ep);
            let dart_ok = dma.dart_mut().disable_stream(sid).is_ok();
            self.quiesce_ok &= quiet && dart_ok;
        }
        if apple_hw::seam_faults() != faults_before {
            self.quiesce_ok = false;
        }
    }

    pub fn quiesce_ports(&mut self) {
        let faults_before = apple_hw::seam_faults();
        if self.is_gen4 {
            for &port in &self.probed_ports {
                self.pcie.quiesce_port(port, &mut self.platform);
            }
            if let Err(why) = self.platform.shutdown_gen4_phy() {
                let _ = writeln!(apple_hw::LogWriter, "[pcie] Gen4 PHY shutdown failed: {why}");
                self.quiesce_ok = false;
            }
        }
        if apple_hw::serror_pending() {
            apple_hw::mark_dma_owner(DMA_OWNER_SERROR);
            self.quiesce_ok = false;
        }
        self.quiesce_ok &= apple_hw::seam_faults() == faults_before && !self.platform.handoff_failed.get();
        if self.quiesce_ok {
            apple_hw::clear_dma_owner(DMA_OWNER_PCIE);
            self.dma_active = false;
        } else {
            apple_hw::mark_dma_owner(DMA_OWNER_PCIE);
        }
    }
}
