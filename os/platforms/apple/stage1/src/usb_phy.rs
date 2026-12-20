//! USB power domains, USB2 PHY and PIPE mux bring-up before DWC3 starts.
use crate::{arch, dart_hw::Registers, trace::*};
use makepad_os_core::dtb::DtbMemRegion;
use makepad_os_apple_core::{
    apple_adt::{hw::PMGR_CHAIN_DEPTH, tunable32_entries, AdtUsbPort, AdtView},
    apple_boot_args::AppleBootArgs,
};

/// Stage codes are also the watchdog deadlines in seconds from entry.
#[repr(u32)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum StartStage {
    MmuUnmapped = 15,
    PmgrAbort = 20,
    PmgrTimeoutCommon = 25,
    PmgrTimeoutUsb = 30,
    Usb2PhyAbort = 44,
    PipeHandlerAbort = 50,
    Dwc3Abort = 56,
    Dwc3IdZero = 62,
    Dwc3Reset = 68,
    Dart = 74,
    EventsOrRun = 80,
}

#[derive(Clone, Copy)]
pub struct StartError {
    pub stage: StartStage,
    pub msg: &'static str,
}

impl StartStage {
    pub fn name(self) -> &'static str {
        match self {
            Self::MmuUnmapped => "MmuUnmapped",
            Self::PmgrAbort => "PmgrAbort",
            Self::PmgrTimeoutCommon => "PmgrTimeoutCommon",
            Self::PmgrTimeoutUsb => "PmgrTimeoutUsb",
            Self::Usb2PhyAbort => "Usb2PhyAbort",
            Self::PipeHandlerAbort => "PipeHandlerAbort",
            Self::Dwc3Abort => "Dwc3Abort",
            Self::Dwc3IdZero => "Dwc3IdZero",
            Self::Dwc3Reset => "Dwc3Reset",
            Self::Dart => "Dart",
            Self::EventsOrRun => "EventsOrRun",
        }
    }

    pub fn code(self) -> u32 { self as u32 }

    pub fn banner_rgb(self) -> (u8, u8, u8) {
        match self {
            Self::MmuUnmapped => (180, 0, 80),
            Self::PmgrAbort => (255, 80, 0),
            Self::PmgrTimeoutCommon => (255, 160, 0),
            Self::PmgrTimeoutUsb => (255, 220, 0),
            Self::Usb2PhyAbort => (255, 0, 255),
            Self::PipeHandlerAbort => (255, 80, 180),
            Self::Dwc3Abort => (160, 0, 255),
            Self::Dwc3IdZero => (0, 100, 255),
            Self::Dwc3Reset => (0, 220, 255),
            Self::Dart => (0, 255, 160),
            Self::EventsOrRun => (180, 255, 0),
        }
    }

    pub fn error(self, msg: &'static str) -> StartError {
        StartError { stage: self, msg }
    }
}

const USB2PHY_USBCTL: u32 = 0x00;
const USB2PHY_USBCTL_RUN: u32 = 2;
const USB2PHY_CTL: u32 = 0x04;
const USB2PHY_CTL_RESET: u32 = 1 << 0;
const USB2PHY_CTL_PORT_RESET: u32 = 1 << 1;
/// Active low: the PHY's APB interface stays in reset until this is 1.
const USB2PHY_CTL_APB_RESET_N: u32 = 1 << 2;
const USB2PHY_CTL_SIDDQ: u32 = 1 << 3;
const USB2PHY_SIG: u32 = 0x08;
const USB2PHY_SIG_ROLE_MASK: u32 = 0x700f;
const USB2PHY_SIG_FORCE_VBUS: u32 = 0x000f;
const USB2PHY_MISCTUNE: u32 = 0x1c;
const USB2PHY_MISCTUNE_CLOCK_GATES: u32 = (1 << 29) | (1 << 30);
const PIPEHANDLER_OVERRIDE: u32 = 0x00;
const PIPEHANDLER_OVERRIDE_VALUES: u32 = 0x04;
const PIPEHANDLER_MUX_CTRL: u32 = 0x0c;
const MUX_CTRL_DATA_MASK: u32 = 0x07;
const MUX_CTRL_DATA_DUMMY: u32 = 2;
const MUX_CTRL_CLK_MASK: u32 = 0x38;
const MUX_CTRL_CLK_DUMMY: u32 = 4 << 3;
const PIPEHANDLER_LOCK_REQ: u32 = 0x10;
const PIPEHANDLER_LOCK_ACK: u32 = 0x14;
const PIPEHANDLER_AON_GEN: u32 = 0x1c;
const AON_GEN_DWC3_RESET_N: u32 = 1 << 0;
const AON_GEN_DWC3_FORCE_CLAMP_EN: u32 = 1 << 4;
const PIPEHANDLER_NONSELECTED_OVERRIDE: u32 = 0x20;
const NONSELECTED_NATIVE_PD_MASK: u32 = 0xf;
const NONSELECTED_NATIVE_PD_P2: u32 = 2;
const NONSELECTED_NATIVE_RESET: u32 = 1 << 12;
const NONSELECTED_DUMMY_PHY_EN: u32 = 1 << 15;
const MAX_POWER: usize = 3 * PMGR_CHAIN_DEPTH;

/// Where USB-DRD's device port lives and what it needs on, from the ADT or a known chip.
#[derive(Clone, Copy)]
pub struct UsbPlan {
    pub label: &'static str,
    pub dwc3: DtbMemRegion,
    pub drd_cfg: Option<DtbMemRegion>,
    pub dart: DtbMemRegion,
    pub dart_blk: Option<DtbMemRegion>,
    pub dart_vm_base: u64,
    /// Every hardware SID DWC3's DMA arrives on: its DART SID plus the ADT `remap` sources.
    pub sid_mask: u32,
    pub spmi: Option<DtbMemRegion>,
    pub hpm_sid: Option<u8>,
    pub usb2_phy: Option<DtbMemRegion>,
    pub atc_common: Option<DtbMemRegion>,
    pub axi2af: Option<DtbMemRegion>,
    pub atc_common_tunable: Option<(u32, u32, u32)>,
    pub pipehandler: Option<DtbMemRegion>,
    pub pipehandler_tunable: Option<(u32, u32, u32)>,
    /// (offset, mask, value) applied to the USB2 PHY for device role.
    pub tunable: Option<(u32, u32, u32)>,
    /// PMGR power-state registers in the order they are turned on.
    pub power: [u64; MAX_POWER],
    pub power_len: usize,
}
const fn region(base: u64, size: u64) -> DtbMemRegion {
    DtbMemRegion { base, size }
}
impl UsbPlan {
    pub const T8132_DRD0: Self = Self::t8132("usb-drd0", 0x4_0200_0000, 0xc, [0x3_8070_0378, 0x3_8828_00b0, 0x3_8828_00c0]);
    pub const T8132_DRD1: Self = Self::t8132("usb-drd1", 0x4_0a00_0000, 0xa, [0x3_8070_0428, 0x3_8828_00b8, 0x3_8828_00c8]);
    pub const T8132_DRD3: Self = Self::t8132("usb-drd3", 0x4_1a00_0000, 0x8, [0x3_8070_0480, 0x3_8828_00d8, 0x3_8828_00e8]);

    const fn t8132(label: &'static str, base: u64, hpm_sid: u8, domains: [u64; 3]) -> Self {
        let mut power = [0; MAX_POWER];
        power[0] = domains[0]; // ATC_COMMON
        power[1] = domains[1]; // ATC_USB_AON
        power[2] = domains[2]; // ATC_USB
        Self {
            label,
            dwc3: region(base + 0x28_0000, 0x1_1800),
            drd_cfg: Some(region(base + 0x20_0000, 0x4000)),
            dart: region(base + 0xf0_0000, 0xc000),
            dart_blk: Some(region(base + 0xf8_0000, 0xc000)),
            dart_vm_base: makepad_os_apple_core::apple_dart::T8132_USB_VM_BASE,
            sid_mask: 0b11,
            spmi: Some(region(0x3_8890_8000, 0x4000)),
            hpm_sid: Some(hpm_sid),
            usb2_phy: Some(region(base + 0xa9_0000, 0x4000)),
            atc_common: Some(region(base + 0x80_0000, 0x4000)),
            axi2af: Some(region(base - 0x200_0000, 0x100_0000)),
            atc_common_tunable: Some((0x08, 1, 1)),
            pipehandler: Some(region(base + 0xa8_4000, 0x4000)),
            pipehandler_tunable: Some((0x44, 4, 4)),
            tunable: Some((0x08, 0x7003, 0x0003)),
            power,
            power_len: domains.len(),
        }
    }

    pub fn from_adt(adt: &AdtView, port: &AdtUsbPort) -> Option<Self> {
        if port.device_disabled {
            return None;
        }
        let label = [Self::T8132_DRD0, Self::T8132_DRD1, Self::T8132_DRD3].iter()
            .find(|p| p.dwc3.base == port.dwc3.base).map_or("adt-drd", |p| p.label);
        let mut plan = Self {
            label,
            dwc3: port.dwc3,
            drd_cfg: port.drd_cfg,
            dart: port.dart?,
            dart_blk: port.dart_blk,
            dart_vm_base: port.dart_vm_base,
            sid_mask: if port.dart_sid_mask != 0 { port.dart_sid_mask } else { 1u32.checked_shl(port.dart_sid)? },
            spmi: port.spmi,
            hpm_sid: port.hpm_sid,
            usb2_phy: port.usb2_phy,
            atc_common: port.atc_common,
            axi2af: port.axi2af,
            atc_common_tunable: port.atc_common_tunable,
            pipehandler: port.pipehandler,
            pipehandler_tunable: port.pipehandler_tunable,
            tunable: port.usb2_dev_tunable,
            power: [0; MAX_POWER],
            power_len: 0,
        };
        for id in [port.pmgr_dev_id, port.dart_pmgr_id, port.phy_pmgr_id].into_iter().flatten() {
            let mut chain = [0; PMGR_CHAIN_DEPTH];
            let n = adt.resolve_pmgr_chain(id, &mut chain);
            for &pa in &chain[..n] {
                if !plan.power[..plan.power_len].contains(&pa) && plan.power_len < MAX_POWER {
                    plan.power[plan.power_len] = pa;
                    plan.power_len += 1;
                }
            }
        }
        Some(plan)
    }
}

type StartResult = core::result::Result<(), StartError>;

/// Power the domain before releasing reset. Write zero to the history bits [9:8].
pub fn power_on(pa: u64, index: usize, args: Option<&AppleBootArgs>) -> StartResult {
    const RESET: u32 = 1 << 31;
    const AUTO_ENABLE: u32 = 1 << 28;
    let stage = if index == 0 { StartStage::PmgrTimeoutCommon } else { StartStage::PmgrTimeoutUsb };
    trace_milestone(stage);
    let r = Registers::map(region(pa, 4), 4, args).map_err(|e| StartStage::MmuUnmapped.error(e))?;
    let abort = |e| StartStage::PmgrAbort.error(e);
    let record = |v| {
        if index < 3 {
            trace_word(W_PMGR_FINAL + index, v);
        }
    };
    let request = |v| (v & !(AUTO_ENABLE | 0x30f)) | 0xf;
    let v = r.read(0).map_err(abort)?;
    record(v);
    if v & (1 << 10) != 0 {
        note!("PMGR {pa:#x} = {v:#x} device disable set");
    }
    if v & 0xff == 0xff && v & (RESET | AUTO_ENABLE) == 0 {
        note!("PMGR {pa:#x} = {v:#x} (on)");
        return Ok(());
    }

    note!("PMGR {pa:#x} = {v:#x} requesting power");
    r.write(0, request(v)).map_err(abort)?;
    let mut after = r.poll_ticks(0, 0xf0, 0xf0, crate::timer_freq() / 5).map_err(abort)?;
    record(after);
    if after & 0xf0 != 0xf0 && v & RESET != 0 {
        r.write(0, request(after) & !RESET).map_err(abort)?;
        after = r.poll_ticks(0, 0xf0, 0xf0, crate::timer_freq() / 10).map_err(abort)?;
        record(after);
    }
    if after & 0xf0 != 0xf0 {
        note!("PMGR {pa:#x} timeout: {after:#x}");
        return Err(stage.error("USB PMGR power timeout"));
    }
    if after & RESET != 0 {
        r.write(0, request(after) & !RESET).map_err(abort)?;
        delay_us(20);
        after = r.read(0).map_err(abort)?;
        record(after);
    }
    note!("PMGR {pa:#x} {v:#x} -> {after:#x}");
    Ok(())
}

pub fn delay_us(us: u64) {
    let start = arch::cntpct();
    let ticks = crate::timer_freq() * us / 1_000_000;
    while arch::cntpct().wrapping_sub(start) < ticks {}
}

pub fn apply_atc_tunables(plan: &UsbPlan, adt: Option<&AdtView>, args: Option<&AppleBootArgs>) -> u8 {
    let (mut pre_cmn, mut post_cmn) = (u32::MAX, u32::MAX);
    let common_tunable = plan.atc_common_tunable.filter(|&(off, _, _)| off <= 0xfc);
    if let (Some(cmn), Some((off, mask, val))) = (plan.atc_common, common_tunable) {
        if let Ok(r) = Registers::map(cmn, 0x100, args) {
            if let Ok(pre) = r.read(off) {
                pre_cmn = pre;
                let _ = r.update(off, mask, val & mask);
                post_cmn = r.read(off).unwrap_or(u32::MAX);
            }
        }
    }
    let af = plan.axi2af.and_then(|af| Registers::map(af, 0x4100, args).ok());
    let before = af.and_then(|r| Some((r, r.read(0).ok()?)));
    let pre_af = before.map_or(u32::MAX, |(_, word)| word);
    trace_word(W_AXI2AF_PRE, pre_af);
    let mut applied = 0u16;
    let post_af = if let Some((r, _)) = before {
        if let Some(bytes) = adt.zip(plan.usb2_phy).and_then(|(a, p)| a.atc_axi2af_tunable(p.base)) {
            for (off, mask, val) in tunable32_entries(bytes) {
                if off > 0x40fc || (0x11f8..=0x15fc).contains(&off) { continue; }
                if r.update(off, mask, val & mask).is_err() { break; }
                applied = applied.saturating_add(1);
            }
        }
        r.read(0).unwrap_or(u32::MAX)
    } else {
        u32::MAX
    };
    trace_word(W_AXI2AF_POST, post_af);
    trace_word(W_ATCCMN, (pre_cmn & 0xff) | ((post_cmn & 0xff) << 8) | (u32::from(applied) << 16));
    let mut lioa = 0u8;
    if let (Some(af), Some(adt), Some(phy)) = (plan.axi2af.filter(|r| r.size >= 0x2_0100), adt, plan.usb2_phy) {
        let regs = af.base.checked_add(0x2_0000).and_then(|base| Registers::map(region(base, 0x100), 0x100, args).ok());
        if let (Some(r), Some(bytes)) = (regs, adt.atc_axi2af_lioa_tunable(phy.base)) {
            for (off, mask, val) in tunable32_entries(bytes) {
                if off > 0xfc { continue; }
                if r.update(off, mask, val & mask).is_err() { break; }
                lioa = lioa.saturating_add(1);
            }
        }
    }
    let cfg = plan.drd_cfg.and_then(|cfg| Registers::map(cfg, 0x40, args).ok()?.read(0x20).ok());
    trace_word(W_DRDCFG_20, cfg.unwrap_or(u32::MAX));
    note!("ATC tunables: CMN {pre_cmn:#x}->{post_cmn:#x} AXI2AF[0] {pre_af:#x}->{post_af:#x} ({applied}) LIOA={lioa}");
    lioa
}

pub fn wake_usb2_phy(plan: &UsbPlan, args: Option<&AppleBootArgs>) -> Result<Option<Registers>, StartError> {
    let Some(region) = plan.usb2_phy else {
        note!("USB2PHY: none");
        return Ok(None);
    };
    trace_milestone(StartStage::Usb2PhyAbort);
    let len = plan.tunable.map_or(0, |(off, _, _)| off.saturating_add(4)).max(0x24);
    let phy = Registers::map(region, len, args).map_err(|e| StartStage::MmuUnmapped.error(e))?;
    let sample = |off| phy.read(off).unwrap_or(u32::MAX);
    let usbctl = sample(USB2PHY_USBCTL);
    let ctl = sample(USB2PHY_CTL);
    note!("USB2PHY {:#x} USBCTL={usbctl:#x} CTL={ctl:#x}", region.base);
    pulse_usb2_phy(phy, plan.tunable).map_err(|e| StartStage::Usb2PhyAbort.error(e))?;
    Ok(Some(phy))
}

pub fn pulse_usb2_phy(phy: Registers, tunable: Option<(u32, u32, u32)>) -> Result<(), &'static str> {
    let update = |off, mask, val| phy.update(off, mask, val);
    let (mut role_mask, mut role_val) = (USB2PHY_SIG_ROLE_MASK, USB2PHY_SIG_FORCE_VBUS);
    if let Some((off, mask, val)) = tunable {
        if off == USB2PHY_SIG {
            role_mask |= mask;
            role_val |= val & mask;
        } else if off != USB2PHY_MISCTUNE {
            update(off, mask, val & mask)?;
        }
    }
    update(USB2PHY_SIG, role_mask, role_val)?;
    delay_us(10);

    let resets = USB2PHY_CTL_RESET | USB2PHY_CTL_PORT_RESET;
    for (mask, val) in [
        (USB2PHY_CTL_SIDDQ, 0),
        (USB2PHY_CTL_APB_RESET_N | resets, resets),
        (USB2PHY_CTL_RESET, 0),
        (USB2PHY_CTL_PORT_RESET, 0),
        (USB2PHY_CTL_APB_RESET_N, USB2PHY_CTL_APB_RESET_N),
    ] {
        update(USB2PHY_CTL, mask, val)?;
        delay_us(10);
    }

    // MISCTUNE is accessible only after APB reset is released, even for an ADT tunable.
    if let Some((USB2PHY_MISCTUNE, mask, val)) = tunable {
        update(USB2PHY_MISCTUNE, mask, val & mask)?;
    }
    update(USB2PHY_MISCTUNE, USB2PHY_MISCTUNE_CLOCK_GATES, 0)?;
    delay_us(10);
    phy.write(USB2PHY_USBCTL, USB2PHY_USBCTL_RUN)?;
    delay_us(20);
    update(USB2PHY_SIG, USB2PHY_SIG_ROLE_MASK, USB2PHY_SIG_FORCE_VBUS)?;
    delay_us(10);

    let post = [USB2PHY_USBCTL, USB2PHY_CTL, USB2PHY_SIG, USB2PHY_MISCTUNE]
        .map(|off| phy.read(off).unwrap_or(u32::MAX));
    let [usbctl, ctl, sig, misc] = post;
    for (i, v) in post.into_iter().enumerate() { trace_word(W_PHY_POST + i, v); }
    let isr = arch::isr_el1();
    trace_word(W_ISR, isr as u32);
    note!("USB2PHY -> USBCTL={usbctl:#x} CTL={ctl:#x} SIG={sig:#x} MISCTUNE={misc:#x} ISR_EL1.A={}", (isr >> 8) & 1);
    if usbctl & 0x7 != USB2PHY_USBCTL_RUN {
        note!("USB2PHY RUN readback mismatch");
    }
    Ok(())
}

pub fn prepare_pipehandler(plan: &UsbPlan, args: Option<&AppleBootArgs>) -> Result<Option<Registers>, StartError> {
    let Some(region) = plan.pipehandler else {
        note!("PIPEHANDLER: none");
        return Ok(None);
    };
    trace_milestone(StartStage::PipeHandlerAbort);
    let map_len = if region.size >= 0x48 { 0x48 } else { 0x24 };
    let ph = Registers::map(region, map_len, args).map_err(|e| StartStage::MmuUnmapped.error(e))?;
    let abort = |e| StartStage::PipeHandlerAbort.error(e);
    let update = |off, mask, val| ph.update(off, mask, val).map_err(abort);
    let sample = |off| ph.read(off).unwrap_or(u32::MAX);
    let record = |slot, mux, aon, nso| trace_word(slot, (mux & 0xff) | ((aon & 0xff) << 8) | ((nso & 0xffff) << 16));
    let offsets = [
        PIPEHANDLER_OVERRIDE, PIPEHANDLER_OVERRIDE_VALUES, PIPEHANDLER_MUX_CTRL, PIPEHANDLER_LOCK_REQ,
        PIPEHANDLER_LOCK_ACK, PIPEHANDLER_AON_GEN, PIPEHANDLER_NONSELECTED_OVERRIDE,
    ];
    let [ovr, ovrv, mux, req, ack, aon, nso] = offsets.map(sample);
    record(W_PIPE_PRE, mux, aon, nso);
    note!("PIPEHANDLER {:#x} OVR={ovr:#x} OVRV={ovrv:#x} MUX={mux:#x} LREQ={req:#x} LACK={ack:#x} AON={aon:#x} NSO={nso:#x}", region.base);

    update(PIPEHANDLER_AON_GEN, AON_GEN_DWC3_RESET_N | AON_GEN_DWC3_FORCE_CLAMP_EN, AON_GEN_DWC3_FORCE_CLAMP_EN)?;
    delay_us(10);
    update(PIPEHANDLER_NONSELECTED_OVERRIDE, NONSELECTED_DUMMY_PHY_EN, NONSELECTED_DUMMY_PHY_EN)?;
    delay_us(10);
    let lock = |request| -> StartResult {
        update(PIPEHANDLER_LOCK_REQ, 1, request)?;
        let ack = ph.poll_ticks(PIPEHANDLER_LOCK_ACK, 1, request, crate::timer_freq() / 1000).map_err(abort)?;
        if ack & 1 != request {
            note!("PIPEHANDLER lock request={request} ACK={ack:#x} timed out");
        }
        Ok(())
    };
    lock(1)?;
    for (mask, val) in [
        (MUX_CTRL_CLK_MASK, 0),
        (MUX_CTRL_DATA_MASK, MUX_CTRL_DATA_DUMMY),
        (MUX_CTRL_CLK_MASK, MUX_CTRL_CLK_DUMMY),
    ] {
        update(PIPEHANDLER_MUX_CTRL, mask, val)?;
        delay_us(10);
    }
    lock(0)?;

    let dummy = NONSELECTED_DUMMY_PHY_EN | NONSELECTED_NATIVE_RESET;
    update(PIPEHANDLER_NONSELECTED_OVERRIDE, dummy | NONSELECTED_NATIVE_PD_MASK, dummy | NONSELECTED_NATIVE_PD_P2)?;
    delay_us(10);
    if map_len >= 0x48 {
        if let Some((off @ 0x44, mask, val)) = plan.pipehandler_tunable {
            let _ = ph.update(off, mask, val & mask);
        }
    }
    trace_word(W_PIPE_44, ph.read(0x44).unwrap_or(0xdead_0044));
    update(PIPEHANDLER_AON_GEN, AON_GEN_DWC3_FORCE_CLAMP_EN, 0)?;
    delay_us(10);
    update(PIPEHANDLER_AON_GEN, AON_GEN_DWC3_RESET_N, AON_GEN_DWC3_RESET_N)?;
    delay_us(1000);

    let [mux, aon, nso] = [PIPEHANDLER_MUX_CTRL, PIPEHANDLER_AON_GEN, PIPEHANDLER_NONSELECTED_OVERRIDE].map(sample);
    let isr = arch::isr_el1();
    record(W_PIPE_POST, mux, aon, nso);
    trace_word(W_ISR, isr as u32);
    note!("PIPEHANDLER -> MUX={mux:#x} AON={aon:#x} NSO={nso:#x} ISR_EL1.A={}", (isr >> 8) & 1);
    Ok(Some(ph))
}

/// Hold DWC3 in reset and verify the clamp before its DMA slab can change owners.
pub fn clamp_dwc3(ph: Registers) -> Result<(), &'static str> {
    let mask = AON_GEN_DWC3_RESET_N | AON_GEN_DWC3_FORCE_CLAMP_EN;
    ph.update(PIPEHANDLER_AON_GEN, mask, AON_GEN_DWC3_FORCE_CLAMP_EN)?;
    delay_us(100);
    if ph.read(PIPEHANDLER_AON_GEN)? & mask != AON_GEN_DWC3_FORCE_CLAMP_EN {
        return Err("DWC3 clamp readback mismatch");
    }
    Ok(())
}
