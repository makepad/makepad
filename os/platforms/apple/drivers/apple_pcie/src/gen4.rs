//! Gen4 root complex, PHY reference clock and per-port reset/training sequences.
#![forbid(unsafe_code)]

use apple_dart::mmio::poll;
use makepad_os_core::drv::{Clock, Mmio};
use makepad_os_core::hal::HalError;
use makepad_os_core::pci::{find_cap, ConfigAccess, PciAddr, PCI_CAP_ID_EXP};

use crate::ecam::AppleEcam;
use crate::rc::{
    finish_link_up, PcieConfig, PciePlatform, PortState, APPCLK_READY_TIMEOUT_NS, LINK_UP_TIMEOUT_NS,
    POLL_STEP_NS, RC_READY_TIMEOUT_NS,
};
use crate::regs::{core_rc, pcie_cap, phy_glue::*, port, rc_cfg};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tunable32 {
    pub offset: u32,
    pub mask: u32,
    pub value: u32,
}

/// Apply firmware records in order, stopping immediately on a failed register access.
pub fn try_apply_tunables_rw<E>(
    tunables: &[Tunable32], mut read: impl FnMut(u32) -> Result<u32, E>,
    mut write: impl FnMut(u32, u32) -> Result<(), E>,
) -> Result<(), E> {
    for t in tunables {
        let old = read(t.offset)?;
        if (old & t.mask) != (t.value & t.mask) {
            write(t.offset, (old & !t.mask) | (t.value & t.mask))?;
        }
    }
    Ok(())
}

pub fn apply_tunables_rw(tunables: &[Tunable32], mut read: impl FnMut(u32) -> u32, mut write: impl FnMut(u32, u32)) {
    let Ok(()) = try_apply_tunables_rw::<core::convert::Infallible>(tunables, |o| Ok(read(o)), |o, v| Ok(write(o, v)));
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RcGen {
    #[default]
    Gen3,
    Gen4,
}

impl RcGen {
    pub(crate) fn rid2sid_slots(self) -> usize {
        match self {
            Self::Gen3 => port::RID2SID_MAX_ENTRIES,
            Self::Gen4 => port::GEN4_RID2SID_ENTRIES,
        }
    }
    pub(crate) fn rid2sid_reg(self, slot: usize) -> u32 {
        match self {
            Self::Gen3 => port::rid2sid_reg(slot),
            Self::Gen4 => port::gen4_rid2sid_reg(slot),
        }
    }
}

pub fn init_gen4_refclk(phy_glue: &impl Mmio, clock: &impl Clock) -> Result<(), HalError> {
    let set = |bits| phy_glue.w32(REFCLK_CTL, phy_glue.r32(REFCLK_CTL) | bits);
    for (enable, ready) in [(REFCLK_EN_A, REFCLK_RDY_A), (REFCLK_EN_B, REFCLK_RDY_B)] {
        set(enable);
        poll(clock, 10_000_000, 1_000, || phy_glue.r32(REFCLK_CTL) & ready != 0)?;
    }
    phy_glue.w32(REFCLK_CTL, phy_glue.r32(REFCLK_CTL) & !REFCLK_CLKGATE);
    clock.wait(1_000);
    set(REFCLK_REQ_EN);
    set(REFCLK_REQ_RUN);
    Ok(())
}

pub fn disable_gen4_refclk(phy_glue: &impl Mmio) {
    let clear = |bit: u32| phy_glue.w32(REFCLK_CTL, phy_glue.r32(REFCLK_CTL) & !bit);
    clear(REFCLK_BIT31);
    clear(REFCLK_REQ_RUN);
    clear(REFCLK_REQ_EN);
    phy_glue.w32(REFCLK_CTL, phy_glue.r32(REFCLK_CTL) | REFCLK_CLKGATE);
    clear(REFCLK_EN_A);
    clear(REFCLK_EN_B);
}

pub(crate) fn init_gen4_rc(rc: &impl Mmio, platform: &mut impl PciePlatform, clock: &impl Clock) -> Result<(), HalError> {
    platform.init_gen4_phy()?;
    // STAT_READY can stay set after shutdown clears CTL_RUN.
    if rc.r32(core_rc::CTL) & core_rc::CTL_RUN == 0 || rc.r32(core_rc::STAT) & core_rc::STAT_READY == 0 {
        rc.w32(core_rc::GEN4_GTB_CFG, core_rc::GEN4_GTB_CFG_DEFAULT);
        rc.w32(core_rc::CTL, rc.r32(core_rc::CTL) | core_rc::CTL_RUN);
        poll(clock, RC_READY_TIMEOUT_NS, POLL_STEP_NS, || rc.r32(core_rc::STAT) & core_rc::STAT_READY != 0)?;
    }
    Ok(())
}

fn reset_port_hardware(r: &impl Mmio) {
    r.w32(port::GEN4_RESET_088, 0x110);
    r.w32(port::INTSTAT, u32::MAX);
    r.w32(port::GEN4_INT_148, u32::MAX);
    r.w32(port::GEN4_INT_210, u32::MAX);
    r.w32(port::LTSSMCTL, 0);
    r.w32(port::GEN4_LINKCTL_084, 0);
    r.w32(port::INTMSK, 0xffff_fff0);
    r.w32(port::MSICFG, 0x100);
    r.w32(port::GEN4_CFG_16C, 0);
    r.w32(port::GEN4_CFG_13C, 0);
    r.w32(port::APPCLK, 0x0010_0100);
    r.w32(port::GEN4_APPCLK_DIS, 0x0010_00ff);
    r.w32(port::GEN4_PERST, 0);
    for slot in 0..port::GEN4_RID2SID_ENTRIES {
        r.w32(port::gen4_rid2sid_reg(slot), 0);
    }
    for slot in 0..port::GEN4_CLEAR_COUNT {
        r.w32(port::GEN4_CLEAR_BASE + 4 * slot as u32, 0);
    }
    r.w32(port::GEN4_CFG_130, 0x0302_0000);
    r.w32(port::GEN4_CFG_140, 0x10);
    r.w32(port::GEN4_CFG_144, 0x0025_3770);
    r.w32(port::GEN4_CFG_21C, 0);
    r.w32(port::GEN4_CFG_834, 0);
    r.w32(port::GEN4_CFG_83C, 0);
}

fn apply_cfg_tunables(cfg: &impl ConfigAccess, table: &[Tunable32]) {
    for t in table {
        let Ok(off) = u16::try_from(t.offset) else { continue };
        if off < 0x1000 && off % 4 == 0 {
            apply_tunables_rw(core::slice::from_ref(t), |_| cfg.read32(off), |_, v| cfg.write32(off, v));
        }
    }
}

fn configure_root_port(cfg: &impl ConfigAccess, idx: u8, cap: u8, platform: &mut impl PciePlatform) {
    use rc_cfg::*;
    cfg.write32(DBI_RO_WR_EN, cfg.read32(DBI_RO_WR_EN) | 1);
    apply_cfg_tunables(cfg, platform.rc_tunables(idx));
    for (selector, table) in [(0, platform.rc_gen3_shadow_tunables(idx)), (SHADOW_SEL_GEN4, platform.rc_gen4_shadow_tunables(idx))] {
        cfg.write32(SHADOW_SEL, (cfg.read32(SHADOW_SEL) & !SHADOW_SEL_MASK) | selector);
        apply_cfg_tunables(cfg, table);
    }
    platform.apply_rp_tunables(idx, cfg);
    let speed = platform.max_link_speed(idx);
    if speed != 0 {
        let _ = cfg.read32(u16::from(cap) + pcie_cap::LNKCAP2);
        let ctl = u16::from(cap) + pcie_cap::LNKCTL2;
        cfg.write16(ctl, (cfg.read16(ctl) & !pcie_cap::LNKCTL2_TLS_MASK) | u16::from(speed & 0xf));
    }
    let width = u32::from(platform.expected_link_width(idx).max(1));
    let mode = (2 * width - 1).min(0x3f);
    apply_cfg_tunables(cfg, &[
        Tunable32 { offset: LINK_MODE_CTL.into(), mask: 0x003f_0000, value: mode << 16 },
        Tunable32 { offset: GEN2_CTRL.into(), mask: 0x1f00, value: width << 8 },
        Tunable32 { offset: LNKCAP.into(), mask: 0x03f0, value: width << 4 },
    ]);
    if speed > 1 { cfg.write32(GEN2_CTRL, cfg.read32(GEN2_CTRL) | GEN2_CTRL_BIT17); }
    cfg.write32(DBI_RO_WR_EN, cfg.read32(DBI_RO_WR_EN) ^ 1);
    cfg.write16(LNKCTL, cfg.read16(LNKCTL) | LNKCTL_BIT10);
}

fn train_port<M: Mmio, C: Clock>(cfg: &PcieConfig, ecam: &M, r: &M, idx: u8, platform: &mut impl PciePlatform, clock: &C) -> Result<(), PortState> {
    reset_port_hardware(r);
    apply_tunables_rw(platform.port_config_tunables(idx), |o| r.r32(o), |o, v| r.w32(o, v));
    r.w32(port::APPCLK, r.r32(port::APPCLK) | port::APPCLK_EN);
    r.w32(port::GEN4_PERST, r.r32(port::GEN4_PERST) | port::GEN4_PERST_OFF);
    poll(clock, APPCLK_READY_TIMEOUT_NS, 1_000, || r.r32(port::STATUS) & port::STATUS_READY != 0).map_err(|_| PortState::Disabled)?;
    let appclk = r.r32(port::APPCLK) & !port::GEN4_APPCLK_AUTO_DIS;
    r.w32(port::APPCLK, appclk | if platform.appclk_auto_dis(idx) { port::GEN4_APPCLK_AUTO_DIS } else { 0 });
    platform.on_port_ready(idx);

    let start = clock.now_ns();
    let mut polls = 0;
    while r.r32(port::LINKSTS) & port::LINKSTS_BUSY != 0 {
        if clock.now_ns().wrapping_sub(start) >= 50_000_000 { return Err(PortState::NoLink); }
        clock.wait(10_000);
        platform.discard_lane_read(idx);
        polls += 1;
    }
    let rp = PciAddr::new(cfg.segment, cfg.bus_start, idx, 0);
    let rp_cfg = AppleEcam::new(ecam, cfg.ecam_len, cfg.bus_start, cfg.bus_end, rp, true);
    let root_id = rp_cfg.read32(0);
    if root_id as u16 == u16::MAX { return Err(PortState::NoLink); }
    let cap = find_cap(&rp_cfg, PCI_CAP_ID_EXP);
    if cap == 0 { return Err(PortState::NoLink); }
    platform.on_linksts_busy_cleared(idx, polls, r.r32(port::LINKSTS), root_id, cap);
    configure_root_port(&rp_cfg, idx, cap, platform);
    r.w32(port::GEN4_COUNTERS, 3);
    platform.enable_intr2axi(idx);

    if platform.clkreq_wait_ns(idx) != 0 { platform.wait_clkreq(idx).map_err(|_| PortState::NoLink)?; }
    platform.set_perst_gpio(idx, true).map_err(|_| PortState::Disabled)?;
    clock.wait(1_000_000);
    platform.enable_port_refclk(idx).map_err(|_| PortState::Disabled)?;
    clock.wait(platform.t_refclk_to_perst_ns(idx));
    let t_deassert = clock.now_ns();
    platform.set_perst_gpio(idx, false).map_err(|_| PortState::Disabled)?;
    r.w32(port::LTSSMCTL, r.r32(port::LTSSMCTL) | port::LTSSMCTL_START);
    if poll(clock, LINK_UP_TIMEOUT_NS, POLL_STEP_NS, || r.r32(port::LINKSTS) & port::LINKSTS_UP != 0).is_err() {
        let lnksts = rp_cfg.read16(u16::from(cap) + 0x12);
        let lnkctl2 = rp_cfg.read16(u16::from(cap) + pcie_cap::LNKCTL2);
        platform.on_link_timeout(
            idx, r.r32(port::LINKSTS), r.r32(port::LTSSMCTL), r.r32(port::INTSTAT),
            r.r32(port::APPCLK), r.r32(port::STATUS), r.r32(port::GEN4_PERST), lnksts, lnkctl2,
        );
        return Err(PortState::NoLink);
    }
    r.w32(port::INTSTAT, port::INT_LINK_UP);
    let target = platform.perst_to_config_ns(idx);
    let elapsed = clock.now_ns().wrapping_sub(t_deassert);
    if elapsed < target { clock.wait(target - elapsed); }
    Ok(())
}

pub(crate) fn bring_up_gen4_port<M: Mmio, C: Clock>(cfg: &PcieConfig, ecam: &M, r: &M, idx: u8, platform: &mut impl PciePlatform, clock: &C) -> PortState {
    if platform.power_on_port(idx).is_err() {
        return PortState::Disabled;
    }
    let pre_trained = r.r32(port::LINKSTS) & port::LINKSTS_UP != 0 && r.r32(port::STATUS) & port::STATUS_READY != 0;
    if !pre_trained {
        if let Err(state) = train_port(cfg, ecam, r, idx, platform, clock) {
            quiesce_gen4_port(r, idx, platform, clock);
            return state;
        }
    }
    finish_link_up(cfg, r, pre_trained)
}

pub(crate) fn quiesce_gen4_port(r: &impl Mmio, idx: u8, platform: &mut impl PciePlatform, clock: &impl Clock) {
    r.w32(port::LTSSMCTL, 0);
    for slot in 0..port::GEN4_RID2SID_ENTRIES {
        r.w32(port::gen4_rid2sid_reg(slot), 0);
    }
    let reset = platform.set_perst_gpio(idx, true);
    r.w32(port::GEN4_CFG_13C, r.r32(port::GEN4_CFG_13C) | 0x100);
    r.w32(port::GEN4_PERST, r.r32(port::GEN4_PERST) & !port::GEN4_PERST_OFF);
    r.w32(port::GEN4_CFG_13C, r.r32(port::GEN4_CFG_13C) & !0x100);
    platform.disable_port_refclk(idx);
    r.w32(port::APPCLK, r.r32(port::APPCLK) & !port::APPCLK_EN);
    let stopped = poll(clock, 20_000_000, POLL_STEP_NS, || r.r32(port::STATUS) & port::STATUS_READY == 0);
    if reset.is_err() || stopped.is_err() {
        platform.on_quiesce_failed(idx);
    }
}
