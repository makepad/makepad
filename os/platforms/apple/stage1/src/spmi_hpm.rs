//! Observe the port controller's SPMI registers without changing peripheral state.
use crate::{dart_hw::Registers, timer_freq, trace::*, usb_phy::UsbPlan};
use makepad_os_apple_core::apple_boot_args::AppleBootArgs;

const SPMI_STATUS: u32 = 0;
const SPMI_CMD: u32 = 4;
const SPMI_RSP: u32 = 8;
const SPMI_RX_FIFO_EMPTY: u32 = 1 << 24;
const SPMI_CMD_EXT_READL: u32 = 0x38;
const SPMI_CMD_FINAL: u32 = 1 << 15;

pub const fn pack_ext_readl(sid: u8, saddr: u16, len: u8) -> u32 {
    SPMI_CMD_EXT_READL | (len.saturating_sub(1) as u32 & 7) | (((sid & 15) as u32) << 8)
        | SPMI_CMD_FINAL | ((saddr as u32) << 16)
}
const _: () = {
    assert!(pack_ext_readl(12, 0, 4) == 0x0000_8c3b);
    assert!(pack_ext_readl(12, 0x20, 4) == 0x0020_8c3b);
};

fn drain(r: Registers, limit: usize) -> bool {
    for _ in 0..limit {
        match r.read(SPMI_STATUS) {
            Ok(v) if v & SPMI_RX_FIFO_EMPTY != 0 => return true,
            Ok(_) if r.read(SPMI_RSP).is_ok() => {}
            _ => return false,
        }
    }
    r.read(SPMI_STATUS).is_ok_and(|v| v & SPMI_RX_FIFO_EMPTY != 0)
}

fn response(r: Registers) -> Option<u32> {
    r.wait_ticks(SPMI_STATUS, SPMI_RX_FIFO_EMPTY, 0, timer_freq() / 50, "SPMI RX timeout").ok()?;
    r.read(SPMI_RSP).ok()
}

// The only host command issued here is a four-byte peripheral read.
fn probe(r: Registers, sid: u8, addr: u16, drain_limit: usize) -> Result<(u32, u32), (u32, u32)> {
    if !drain(r, drain_limit) { return Err((0xdead_0005, 0)); }
    r.write(SPMI_CMD, pack_ext_readl(sid, addr, 4)).map_err(|_| (0xdead_0006, 0))?;
    let rsp = response(r).ok_or_else(|| (0xdead_0007, r.read(SPMI_STATUS).unwrap_or(u32::MAX)))?;
    let data = response(r).ok_or((rsp, 0xdead_0008))?;
    Ok((rsp, data))
}

pub fn observe_spmi_ro(plan: &UsbPlan, args: Option<&AppleBootArgs>) {
    let (Some(spmi), Some(sid)) = (plan.spmi, plan.hpm_sid) else {
        trace_word(W_SPMI_STATUS, 0xdead_0001);
        return;
    };
    let Ok(r) = Registers::map(spmi, 16, args) else {
        trace_word(W_SPMI_STATUS, 0xdead_0002);
        return;
    };
    let Ok(status) = r.read(SPMI_STATUS) else {
        trace_word(W_SPMI_STATUS, 0xdead_0003);
        return;
    };
    trace_word(W_SPMI_STATUS, status);
    if status == 0 || status == u32::MAX {
        trace_word(W_SPMI_R0_RSP, 0xdead_0004);
        return;
    }
    let result = probe(r, sid, 0, 64);
    let (rsp, r0) = result.unwrap_or_else(|words| words);
    trace_word(W_SPMI_R0_RSP, rsp);
    trace_word(W_SPMI_R0_DATA, r0);
    if result.is_err() { return; }
    let mut words = [u32::MAX; 2];
    for (slot, addr) in words.iter_mut().zip([4, 8]) {
        let Ok((_, data)) = probe(r, sid, addr, 16) else { break };
        *slot = data;
    }
    note!("SPMI ro sid={sid:#x} r0=({rsp:#x},{r0:#x}) r4/r8={words:x?}");
}
