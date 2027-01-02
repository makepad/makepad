// SPDX-License-Identifier: MIT OR Apache-2.0
//! Bootstrap image and the opening channel exchanges (§3.2–3.5).
use alloc::vec;
use alloc::vec::Vec;
use crate::regs::{AgxMmio, UatMemory, SGX_MMIO_BASE};
use crate::ring::{main_channels, queue_header, DataMasterEntry, TxChannel};
use crate::uat::{AddressSpace, UatMapFlags as Flags, UatTableManager, UAT_PAGE_SIZE};
use crate::wire::{put16, put32, put64};
use super::{FwError, GfxRtkitTransport, InitDataHeader, BUNDLE_ADDRESS, EP_DOORBELL, FW_BASE,
    MAIN_CONFIG, MSG_DEVICE_CONTROL_KICK, ROOT_ADDRESS, STATUS_A, STATUS_B};

pub const BUNDLE_BYTES: usize = 0x24000;
pub const BOOT_QUEUE: u64 = FW_BASE + 0xc000_4980;
pub const BOOT_POINTERS: u64 = FW_BASE + 0x150c0;
pub const BOOT_RING: u64 = FW_BASE + 0xc001_50c0;
pub const BOOT_BARRIER: u64 = FW_BASE + 0xc052_0080;
pub const CONTROL_DATA: u64 = FW_BASE + 0xc052_8000;
pub const CONTROL_AUX: u64 = FW_BASE + 0x14_8000;
const OPERAND_TABLE: u64 = 0x70_0040_8000;
const NOTIFY_STATE: u64 = 0xffff_fc21_8100_0000;

#[derive(Clone, Copy, Debug, Default)]
pub struct PerfLevel {
    pub freq_a_mhz: u32,
    pub freq_b_mhz: u32,
    pub core_mv: u32,
    pub sram_mv: u32,
    pub relative_a: u32,
    pub relative_b: u32,
    pub index_a: u32,
    pub index_b: u32,
}

#[derive(Clone, Copy)]
pub struct BootConfig<'a> {
    pub revision: u8,
    pub period_ms: u32,
    pub max_power_mw: u32,
    pub base_pstate: u32,
    pub levels: &'a [PerfLevel],
    pub meta_sw_interrupt: u64,
    pub active_mcc: u32,
    pub entropy: u32,
    pub policy: ThermalPolicy,
}

#[derive(Clone, Copy)]
pub struct ThermalPolicy {
    pub avg_tc: u32,
    pub avg_ki_dt: f32,
    pub avg_kp: f32,
    pub min_duty: u32,
    pub fast_limit: u32,
    pub fast_release: u32,
    pub fast_kp: f32,
    pub fast_ki_dt: f32,
    pub turbo_target: u32,
    pub turbo_tc: u32,
    pub turbo_kp: f32,
    pub turbo_ki: f32,
    pub ppm_kp: f32,
    pub controller_kp: f32,
    pub controller_ki: f32,
}

impl ThermalPolicy {
    /// Default G16G (`t8132`) power/thermal policy for `period_ms` and optional ADT
    /// `gpu-turbo-controller-input` mode (`0`, `1`, or `None`/`2`).
    pub fn g16_default(period_ms: u32, turbo_mode: Option<u32>) -> Self {
        let dt = period_ms as f32 / 1000.0;
        let (turbo_target, turbo_kp, turbo_ki) = match turbo_mode {
            Some(0) => (9_600, 300.0, 1.3),
            Some(1) => (0, 250.0, 1.15),
            _ => (10_150, 250.0, 1.15),
        };
        Self {
            avg_tc: (248 / period_ms.max(1)).max(1),
            avg_ki_dt: 16.875 * dt,
            avg_kp: 2.42,
            min_duty: 40,
            fast_limit: 11_000,
            fast_release: 8_000,
            fast_kp: 120.0,
            fast_ki_dt: 200.0 * dt,
            turbo_target,
            turbo_tc: 200,
            turbo_kp,
            turbo_ki,
            ppm_kp: 0.25,
            controller_kp: 15.0,
            controller_ki: 5.0,
        }
    }
}

struct Iir {
    alpha: f32,
    inv: f32,
    n4: u32,
    dur_ms: u32,
    clks: u64,
}

fn iir(n: u32, period_ms: u32) -> Iir {
    let n = n.max(1);
    let nf = n as f32;
    let dur_ms = n * period_ms;
    Iir { alpha: (n - 1) as f32 / nf, inv: 1.0 / nf, n4: n * 4, dur_ms, clks: u64::from(dur_ms) * 24_000 }
}

#[derive(Clone, Debug)]
pub struct MmioMapping {
    pub slot: usize,
    pub pages: Vec<u64>,
    pub va: u64,
    pub bytes: u32,
    pub stride: u32,
    pub relative: u64,
    pub writable: bool,
}

fn mmio_regions(c: &BootConfig<'_>) -> Result<Vec<MmioMapping>, FwError> {
    if c.active_mcc == 0 { return Err(FwError::InvalidState); }
    let mut list = Vec::new();
    let mut next = 0xffff_fc21_8020_0000u64;
    let mut add = |slot, bases: &[u64], stride: u32, relative, writable| -> Result<(), FwError> {
        let start = next;
        let mut pages = Vec::new();
        for &base in bases {
            let first = base & !0x3fff;
            let end = base.checked_add(u64::from(stride)).and_then(|v| v.checked_next_multiple_of(0x4000))
                .filter(|&v| v <= 1 << 42).ok_or(FwError::InvalidState)?;
            pages.extend((first..end).step_by(0x4000));
        }
        next += (pages.len() as u64 + 1) * UAT_PAGE_SIZE;
        if next > NOTIFY_STATE { return Err(FwError::InvalidGpuVa(next)); }
        list.push(MmioMapping { slot, pages, va: start + (bases[0] & 0x3fff),
            bytes: stride * bases.len() as u32, stride, relative, writable });
        Ok(())
    };
    add(0, &[c.meta_sw_interrupt & !0x3fff], 0x4000, 0, true)?;
    let instances: Vec<_> = (0..32).filter(|i| c.active_mcc & (1 << i) != 0)
        .map(|i| 0x2_201c_4000 + (i << 25) as u64).collect();
    add(3, &instances, 0x18000, 0, true)?;
    for (slot, pa, size, relative, rw) in [
        (9,0x3_803d_0000,0x1000,0,true), (10,0x3_803c_0000,0x2000,0,false),
        (12,0x5_0165_c000,0x4000,0,true), (14,0x3_8028_0000,0x8000,0,false),
        (15,0x3_8c84_0000,0x24000,0,false), (17,SGX_MMIO_BASE,0x20000,0,true),
        (22,SGX_MMIO_BASE+0x1000000,0x8000,0,true), (26,SGX_MMIO_BASE+0xd04000,0x8000,0xd04000,true),
        (27,SGX_MMIO_BASE+0xd0d000,0x1000,0xd0d000,true), (28,SGX_MMIO_BASE+0xd58000,0x8000,0xd58000,true),
        (29,SGX_MMIO_BASE+0xd10000,0x4000,0xd10000,true), (31,SGX_MMIO_BASE+0xd40000,0x4000,0xd40000,true),
        (32,SGX_MMIO_BASE+0xd60000,0x8000,0xd60000,true), (36,SGX_MMIO_BASE+0xe00000,0x4000,0xe00000,false),
        (39,SGX_MMIO_BASE+0xe08000,0x8000,0,true), (40,SGX_MMIO_BASE+0xe1c000,0x4000,0xe1c000,true),
        (41,SGX_MMIO_BASE+0xe1f800,0x4000,0,true),
    ] { add(slot, &[pa], size, relative, rw)?; }
    Ok(list)
}

pub struct BootImage {
    pub bundle: Vec<u8>,
    pub region_c: Vec<u8>,
    pub extra_0: Vec<u8>,
    pub mmio: Vec<MmioMapping>,
}

impl BootImage {
    pub fn build(c: &BootConfig<'_>) -> Result<Self, FwError> {
        if !(2..=16).contains(&c.levels.len())
            || c.base_pstate as usize >= c.levels.len()
            || c.period_ms == 0
            || c.max_power_mw == 0
        {
            return Err(FwError::InvalidState);
        }
        let max = c.levels.len() as u32 - 1;
        let max_scaled = max * 100;
        let base_scaled = c.base_pstate * 100;
        let clocks = c.period_ms.checked_mul(24000).ok_or(FwError::InvalidState)?;
        let dt = c.period_ms as f32 / 1000.0;
        let micros = c.period_ms * 1000;
        let max_pwr = c.max_power_mw;
        let max_pwr_f = max_pwr as f32;
        let max_freq_mhz = c.levels.iter().map(|l| l.freq_a_mhz.max(l.freq_b_mhz)).max().unwrap_or(0);
        let p = &c.policy;
        let duty = p.min_duty;
        let mut b = vec![0; BUNDLE_BYTES];
        let mmio = mmio_regions(c)?;
        for region in &mmio {
            let off = 0x640 + region.slot * 0x28;
            put64(&mut b, off, region.pages[0] + (region.va & 0x3fff));
            put64(&mut b, off + 8, region.va);
            put32(&mut b, off + 16, region.bytes);
            put32(&mut b, off + 20, region.stride);
            put64(&mut b, off + 24, region.relative);
            put32(&mut b, off + 32, if region.writable { 2 } else { 0 });
        }
        put64(&mut b, 0x28, 0xffff_fc21_8140_0000);
        for (off, v) in [(0xe90, 0x8132), (0xe94, u32::from(c.revision >> 4)),
            (0xe98, u32::from(c.revision & 7)), (0xea0,1), (0xeb8,1), (0xec8,1), (0xed0,24000),
            (0xed8,c.period_ms), (0xee0,1), (0xee4,1), (0xee8,1), (0xfc4,max), (0x1cd8,max),
            (0x2604,1), (0x5384,clocks), (0x5388,clocks), (0x5390,4), (0x53e0,4),
            (0x5394,1f32.to_bits()), (0x53e4,1f32.to_bits()), (0x53ac,1), (0x53b0,1),
            (0x53ec,1), (0x53f0,1), (0x53d0,100), (0x5410,100), (0x5d38,625),
            (0xb754,c.entropy)] { put32(&mut b, off, v); }
        for base in [0x53bc, 0x53fc] {
            for (i,v) in [0, base_scaled, 1, max_scaled].into_iter().enumerate() { put32(&mut b, base+i*4, v); }
        }
        for (i, lvl) in c.levels.iter().enumerate() {
            for (off, v) in [(0xfc8,lvl.freq_a_mhz), (0x1cdc,lvl.freq_b_mhz), (0x1808,lvl.freq_b_mhz),
                (0x1848,0x3f82_8f5c), (0x18c8,lvl.relative_a), (0x1908,lvl.relative_b),
                (0x19c8,lvl.index_a), (0x1a08,lvl.index_b), (0x5440,0x3f82_8f5c)] { put32(&mut b, off+4*i, v); }
            for j in 0..16 {
                put32(&mut b, 0x1008+i*64+j*4, lvl.core_mv);
                put32(&mut b, 0x1408+i*64+j*4, lvl.sram_mv);
            }
            put32(&mut b, 0x1d1c+i*64, lvl.core_mv);
            put32(&mut b, 0x211c+i*64, lvl.sram_mv);
        }
        put16(&mut b, 0x258e, 22);
        for group in 0..2 {
            for w in 1..4 { put32(&mut b, 0x2590 + group*16 + w*4, 1); }
        }
        for w in 0..12 { put32(&mut b, 0x25b4+w*4, u32::MAX); }
        for i in 0..512 { put16(&mut b, 0x6f6f+i*2, 0x7fff); }

        // Power / perf / thermal controllers (§3.3): all 8 blocks must be populated for DVFS above P1.
        let inst = iir(313, c.period_ms);
        let f5 = iir(5, c.period_ms);
        let ppm = iir(16 / c.period_ms, c.period_ms);
        let c1 = iir(5, c.period_ms);
        let c2 = iir(200, c.period_ms);
        let turbo = iir(p.turbo_tc, c.period_ms);
        let at = iir(1, c.period_ms);
        let ai = iir(p.avg_tc, c.period_ms);
        let s1 = iir(9, c.period_ms);
        let s2 = iir(3, c.period_ms);
        let c32 = iir(32, c.period_ms);
        let (turbo_present, turbo_mode1, turbo_delta, turbo_thresh) = match p.turbo_target {
            0 => (1u8, 1u8, 0u32, 700u32),
            9_600 => (1u8, 0u8, 300u32, 0u32),
            _ => (0u8, 0u8, 0u32, 700u32),
        };
        b[0x7898] = turbo_present;
        b[0x7899] = turbo_mode1;
        for (off, v) in [
            // Instantaneous Power
            (0x5d44, inst.alpha.to_bits()), (0x5d4c, inst.inv.to_bits()),
            (0x5d54, 0.0202129f32.to_bits()), (0x5d5c, 0.0f32.to_bits()),
            (0x5d60, max_pwr_f.to_bits()), (0x5d64, 5.2831855f32.to_bits()),
            (0x5d6c, (-(max_scaled as f32) / max_pwr_f).to_bits()),
            (0x5d70, duty), (0x5d74, max_scaled), (0x5d78, max_scaled),
            (0x5d84, max_pwr), (0x5db8, max_scaled),
            (0x7570, 65536.0f32.to_bits()), (0x7574, (duty as f32).to_bits()),
            (0x7578, (max_scaled as f32).to_bits()), (0x757c, max_freq_mhz),
            (0x7590, duty), (0x7598, 100.0f32.to_bits()), (0x759c, max_scaled),
            (0x75a4, f5.alpha.to_bits()), (0x75a8, f5.inv.to_bits()),
            (0x7bf0, max_scaled), (0x7c48, max_pwr), (0x7c4c, max_pwr), (0x7c50, max_pwr),
            (0x7fb0, 65536.0f32.to_bits()), (0x7fb4, 0.0f32.to_bits()),
            (0x7fc0, duty), (0x7fc4, max_scaled),
            // PPM
            (0x5df0, ppm.n4), (0x5dfc, ppm.alpha.to_bits()), (0x5e04, ppm.inv.to_bits()),
            (0x5e0c, (150.0f32 * dt).to_bits()), (0x5e14, 0.0f32.to_bits()),
            (0x5e18, 65536.0f32.to_bits()), (0x5e1c, p.ppm_kp.to_bits()),
            (0x5e28, duty), (0x5e2c, max_scaled), (0x5e3c, max_pwr), (0x5e48, ppm.dur_ms),
            // Perf DVFS
            (0x5ea8, 85), (0x5eb0, 95), (0x5eb4, 50), (0x5eb8, 6), (0x5ec0, 6), (0x5ec4, 1), (0x5ec8, 0),
            (0x5ecc, c1.alpha.to_bits()), (0x5ed0, c2.alpha.to_bits()),
            (0x5ed4, c1.inv.to_bits()), (0x5ed8, c2.inv.to_bits()),
            (0x5edc, 0.7975f32.to_bits()), (0x5ee0, 0.7975f32.to_bits()),
            (0x5ee4, 0.0f32.to_bits()), (0x5ee8, 95.0f32.to_bits()),
            (0x5eec, 5.4f32.to_bits()), (0x5ef0, 5.4f32.to_bits()),
            (0x5ef4, (max_scaled.saturating_sub(base_scaled) as f32 / 95.0f32).to_bits()),
            (0x5ef8, base_scaled), (0x5efc, max_scaled), (0x5f00, base_scaled),
            (0x5f0c, 85), (0x5f14, 0), (0x5f40, base_scaled),
            // Fast-Die Thermal
            (0x75f0, p.fast_release), (0x75f8, 4), (0x7604, 0.0f32.to_bits()),
            (0x760c, 1.0f32.to_bits()), (0x7614, p.fast_ki_dt.to_bits()),
            (0x761c, 0.0f32.to_bits()), (0x7620, 65536.0f32.to_bits()),
            (0x7624, p.fast_kp.to_bits()), (0x762c, 0.0f32.to_bits()),
            (0x7630, duty), (0x7634, max_scaled), (0x7638, max_scaled),
            (0x763c, 0), (0x7644, p.fast_limit), (0x7678, max_scaled),
            // Turbo Thermal (2-byte aligned)
            (0x7aaa, turbo.alpha.to_bits()), (0x7ab2, turbo.inv.to_bits()),
            (0x7aba, p.turbo_ki.to_bits()), (0x7ac2, 0.0f32.to_bits()),
            (0x7ac6, 65536.0f32.to_bits()), (0x7aca, p.turbo_kp.to_bits()),
            (0x7ad2, (-100.0f32 / 65536.0f32).to_bits()),
            (0x7ad6, 900), (0x7ada, 1000), (0x7ade, 1000), (0x7ae6, 3000.0f32.to_bits()),
            (0x7aea, p.turbo_target), (0x7af2, turbo_delta), (0x7b1e, 1000),
            (0x7b3a, p.turbo_tc), (0x7b52, turbo_thresh),
            (0x7b56, 64.0f32.to_bits()), (0x7b5a, 65536.0f32.to_bits()),
            // Average Power
            (0x7c5c, at.alpha.to_bits()), (0x7c60, at.inv.to_bits()),
            (0x7c64, at.n4), (0x7c68, at.dur_ms),
            (0x7d3c, ai.n4), (0x7d48, ai.alpha.to_bits()), (0x7d50, ai.inv.to_bits()),
            (0x7d58, p.avg_ki_dt.to_bits()), (0x7d60, 0.0f32.to_bits()),
            (0x7d64, 65536.0f32.to_bits()), (0x7d68, p.avg_kp.to_bits()),
            (0x7d70, 0.0f32.to_bits()), (0x7d74, duty), (0x7d78, max_scaled), (0x7d7c, max_scaled),
            (0x7d84, max_pwr_f.to_bits()), (0x7d88, max_pwr), (0x7d94, ai.dur_ms), (0x7dbc, max_scaled),
            // SE
            (0x7ecc, 50), (0x7ed0, 1), (0x7ed8, s1.alpha.to_bits()), (0x7edc, s2.alpha.to_bits()),
            (0x7ee0, s1.inv.to_bits()), (0x7ee4, s2.inv.to_bits()),
            (0x7ee8, (-50.0f32 * dt).to_bits()), (0x7eec, (-100.0f32 * dt).to_bits()),
            (0x7ef0, 0.0f32.to_bits()), (0x7ef4, 65536.0f32.to_bits()),
            (0x7ef8, (-5.0f32).to_bits()), (0x7efc, (-5.0f32).to_bits()),
            (0x7f04, 100), (0x7f08, max_scaled), (0x7f0c, base_scaled),
            (0x7f14, (micros as f32).to_bits()), (0x7f18, 1400),
            (0x7f24, s1.dur_ms), (0x7f28, s2.dur_ms), (0x7f40, 65536.0f32.to_bits()),
            (0x7f68, micros), (0x7f6c, (33 + c.period_ms / 2) / c.period_ms),
            (0x7f70, 2500), (0x7f74, 600), (0x7f78, 2), (0x7f7c, 4), (0x7f80, 50),
            // 0x81xx
            (0x81ac, 4), (0x81b8, c32.alpha.to_bits()), (0x81c0, c32.inv.to_bits()),
            (0x81c8, p.controller_ki.to_bits()), (0x81d0, 0.0f32.to_bits()),
            (0x81d4, 65536.0f32.to_bits()), (0x81d8, p.controller_kp.to_bits()),
            (0x81e4, max_scaled.saturating_sub(100)), (0x81e8, max_scaled),
            (0x81ec, max_scaled), (0x81f8, max_scaled), (0x822c, max_scaled),
        ] { put32(&mut b, off, v); }
        for (off, v) in [
            (0x5e50, ppm.clks), (0x75e8, 0x6958), (0x7c6c, at.clks), (0x7d9c, ai.clks),
            (0x7f2c, s1.clks), (0x7f34, s2.clks), (0x8ed0, FW_BASE + 0xf34c0),
            (0x8ed8, 0x6b79), (0xb698, FW_BASE + 0xc050_0000),
        ] { put64(&mut b, off, v); }
        for (off, key) in [(0xb6a0,b"g0TR"),(0xb708,b"g0t0"),(0xb70c,b"g0t1"),(0xb710,b"g0EB"),(0xb714,b"g0EL")] {
            put32(&mut b, off, u32::from_be_bytes(*key));
        }
        let main = &mut b[0x1da40..][..0x500];
        for (off, va) in [(0,BUNDLE_ADDRESS),(8,BUNDLE_ADDRESS+0xb980),(16,BUNDLE_ADDRESS+0xb980),
            (24,FW_BASE+0x20068),(0x469,BUNDLE_ADDRESS+0x5380)] { put64(main,off,va); }
        for (i, channel) in main_channels().iter().enumerate() {
            for (j,&v) in channel.iter().enumerate() { put64(main, 0x20+i*32+j*8, v); }
        }
        for (i,off) in [0,0x2680,0x32c0,0x4540,0xb900].into_iter().enumerate() {
            put64(main, 0x24c+i*8, if i == 0 { 0 } else { BUNDLE_ADDRESS+off });
        }
        for (i,va) in [FW_BASE+0xc0518000,0x70_0027_8000,FW_BASE+0x128000,
            0x70_0028_0000,FW_BASE+0x130000,0].into_iter().enumerate() { put64(main,0x2c8+i*8,va); }
        put32(main,0x2f8,4);
        put32(main,0x3d8,255);
        put32(main,0x4c0,0x16);
        let mut region_c = vec![0; 0x4000];
        for (off, v) in [(0x24,4096),(0x30,1),(0x78,1),(0x84,max_pwr),(0x88,1000),(0x8c,1000),
            (0x98,1000),(0x7ec,1),(0x7f0,1),(0x998,32),(0x99c,8),(0x9a0,256),(0x9a4,1),
            (0x9bc,40),(0x9c8,64),(0x9cc,64),(0x9d0,2),(0xe28,3),(0xe2c,1)] { put32(&mut region_c,off,v); }
        for (off,v) in [(0x54,65535),(0x56,40),(0x58,65535)] { put16(&mut region_c,off,v); }
        let mut extra_0 = vec![0; 0x680];
        for (off, v) in [(0x10,ai.n4/4),(0x14,p.avg_ki_dt.to_bits()),(0x18,p.avg_kp.to_bits()),
            (0x1c,duty),(0x20,1),(0xc8,p.fast_limit),(0xcc,p.fast_release),(0xd8,p.fast_kp.to_bits()),
            (0xdc,p.fast_ki_dt.to_bits()),(0xf0,p.turbo_target),(0xf4,p.turbo_tc),(0x108,p.turbo_kp.to_bits()),
            (0x10c,p.turbo_ki.to_bits()),(0x110,625),(0x128,1),(0x12c,max_pwr),(0x130,p.ppm_kp.to_bits()),
            (0x134,1.2f32.to_bits()),(0x604,p.controller_kp.to_bits()),(0x608,p.controller_ki.to_bits()),
            (0x60c,32),(0x610,max_scaled),(0x620,max_scaled.saturating_sub(100))] { put32(&mut extra_0,off,v); }
        Ok(Self { bundle: b, mmio, region_c, extra_0 })
    }

    /// Install into a cold, independently borrowed firmware root (§3.4).
    pub fn install(&self, mem: &mut impl UatMemory, uat: &mut UatTableManager, mmio: &impl AgxMmio)
        -> Result<(), FwError>
    {
        for (off, size) in [(0xc0020000,0x8c000),(0xc00b0000,0xc0000),(0xc0178000,0x94000),
            (0xc0210000,0x84000),(0xc0298000,0xac000),(0xc0348000,0x4000),(0xc0350000,0x4000),
            (0xc0358000,0x8000),(0xc0368000,0x8000),(0xc0378000,0xc000),(0xc0388000,0x34000),
            (0xc03c0000,0xc4000),(0xc0488000,0x34000),(0xc04c0000,0x10000),(0xc0510000,0x4000),
            (0xc0530000,0x4000),(0xc05e8000,0x4000),(0xc05ec000,0x4000),(0xc0500000,0x4000),
            (0xc04d8000,0x24000),(0xc0000000,0x8000),(0xc0010000,0x8000),(0xc0520000,0x4000),
            (0xc0518000,0x4000)] { uat.allocate_buffer(mem,None,FW_BASE+off,size,Flags::FW_PRIV_RW)?; }
        for (off, size) in [(0x110000,0x4000),(0x118000,0x4000),(0x120000,0x4000),(0x128000,0x4000),
            (0x130000,0x4000),(0x150000,0x4000),(0x140000,0x4000),(0x1b0000,0x4000),(0x1c0000,0x4000),
            (0x1c4000,0x4000),(0x1c8000,0x4000),(0x1cc000,0x4000),(0xc0524000,0x4000),(0x30000,0xc4000),
            (0x10000,0x8000),(0xc0508000,0x4000),(0,0x4000),(0x138000,0x4000)] {
            uat.allocate_buffer(mem,None,FW_BASE+off,size,Flags::FW_SHARED_RW)?;
        }
        for off in [0x1b8000,0xf8000,0x100000,0x108000] { uat.allocate_buffer(mem,None,FW_BASE+off,0x4000,Flags::FW_SHARED_RO)?; }
        for r in &self.mmio {
            for (i,&pa) in r.pages.iter().enumerate() {
                uat.map_firmware(mem,(r.va & !0x3fff)+i as u64*0x4000,pa,0x4000,
                    if r.writable { Flags::FW_MMIO_RW } else { Flags::FW_MMIO_RO })?;
            }
        }
        for (va, off, flags) in [(0x20000,0xd60000,Flags::FW_SHARED_RO),(0x28000,0xd64000,Flags::FW_SHARED_RW)] {
            uat.map_firmware(mem,FW_BASE+va,SGX_MMIO_BASE+off,0x4000,flags)?;
        }
        let hdr = InitDataHeader::default();
        let root_pa = uat.resolve(mem,None,ROOT_ADDRESS)?;
        hdr.write_to_mem(mem,root_pa)?;
        uat.write_virtual(mem,None,BUNDLE_ADDRESS,&self.bundle)?;
        uat.write_virtual(mem,None,hdr.region_c,&self.region_c)?;
        uat.write_virtual(mem,None,hdr.extra_0,&self.extra_0)?;
        for addr in [STATUS_A+4, STATUS_B+4, FW_BASE+0x1b0000] { uat.write_virtual(mem,None,addr,&1u32.to_le_bytes())?; }
        for i in 0..96 { uat.write_virtual(mem,None,FW_BASE+0x1b8000+i*64,&0x70_0000_1822u64.to_le_bytes())?; }

        let global = uat.new_address_space(mem,0)?;
        uat.populate_detached(global, |uat| {
            for (off,size) in [(0,0x8c000),(0x90000,0xc0000),(0x158000,0x94000),(0x1f0000,0x84000)] {
                uat.allocate_buffer(mem,Some(0),0x70_0000_0000+off,size,Flags::GPU_SHARED_RO)?;
            }
            for (alias, fw) in [(0x70_0027_8000,0x128000),(0x70_0028_0000,0x130000)] {
                let pa = uat.resolve(mem,None,FW_BASE+fw)?;
                uat.map_range(mem,0,alias,pa,0x4000,Flags::GPU_SHARED_RW)?;
            }
            Ok::<_,FwError>(())
        })?;
        let jobs = FW_BASE + 0x30;
        let ctx = FW_BASE + 0xc0508080;
        let queue = queue_header(BOOT_POINTERS, BOOT_RING, jobs, BOOT_QUEUE+0xb0, ctx, 0, 0, false)?;
        uat.write_virtual(mem,None,BOOT_QUEUE,&queue)?;
        uat.write_virtual(mem,None,jobs+8,&jobs.to_le_bytes())?;
        for (off,v) in [(0,0xff),(1,0xff),(5,1),(0x26,2),(0x33,0xff)] { uat.write_virtual(mem,None,ctx+off,&[v])?; }
        let barrier = crate::ring::dependency(FW_BASE+0x138000,0,1,0,0,false);
        uat.write_virtual(mem,None,BOOT_BARRIER,&barrier)?;
        for i in 0..2 { uat.write_virtual(mem,None,BOOT_RING+i*8,&BOOT_BARRIER.to_le_bytes())?; }
        uat.write_virtual(mem,None,BOOT_POINTERS+0x40,&2u32.to_le_bytes())?;
        uat.write_virtual(mem,None,BOOT_POINTERS+0x50,&0x500u32.to_le_bytes())?;
        for i in 0..=12 {
            let channel = if i == 12 { TxChannel::DEVICE_CONTROL } else { TxChannel::work(i/3,i%3)? };
            mmio.w32(channel.read,0);
            mmio.w32(channel.done,0);
            mmio.w32(channel.tail,u32::from(i == 12));
        }
        uat.bind_space(mem,global)?;
        uat.invalidate_tlb(mem,0)?;
        Ok(())
    }
}

pub fn prepare_control(mem: &mut impl UatMemory, uat: &mut UatTableManager) -> Result<AddressSpace,FwError> {
    let opening = uat.new_address_space(mem,1)?;
    uat.populate_detached(opening, |uat| {
        uat.allocate_buffer(mem,Some(1),0x70_0000_0000,0x400000,Flags::GPU_SHARED_RW)?;
        uat.allocate_buffer(mem,Some(1),OPERAND_TABLE,0x10000,Flags::GPU_SHARED_RW)?;
        for b in 0..20 {
            let base = 0x70_0042_0000 + b*0x208000;
            uat.allocate_buffer(mem,Some(1),base,0x200000,Flags::GPU_SHARED_RW)?;
            uat.write_virtual(mem,Some(1),OPERAND_TABLE+b*0x40,&(base | (1 << 61)).to_le_bytes())?;
            let mut directory = [0; 4096];
            for p in 0..512 { put64(&mut directory, p*8, base+p as u64*0x1000); }
            uat.write_virtual(mem,Some(1),0x70_0000_0000+b*4096,&directory)?;
        }
        Ok::<_,FwError>(())
    })?;
    for (va,flags) in [(CONTROL_DATA,Flags::FW_PRIV_RW),(CONTROL_AUX,Flags::FW_SHARED_RW),
        (NOTIFY_STATE,Flags::FW_SHARED_RW),(NOTIFY_STATE+0x8000,Flags::FW_SHARED_RW)] {
        uat.allocate_buffer(mem,None,va,0x4000,flags)?;
    }
    let mut data = [0; 0x100];
    put64(&mut data,0,1);
    put64(&mut data,0x14,0x70_0000_0000);
    put32(&mut data,0x1c,0x80000);
    put32(&mut data,0x28,1);
    put64(&mut data,0x30,OPERAND_TABLE);
    put64(&mut data,0x4c,CONTROL_AUX);
    uat.write_virtual(mem,None,CONTROL_DATA,&data)?;
    uat.bind_space(mem,opening)?;
    Ok(opening)
}

pub fn open_control(mem: &mut impl UatMemory, uat: &UatTableManager, mmio: &impl AgxMmio,
    transport: &mut impl GfxRtkitTransport, polls: u32) -> Result<(),FwError>
{
    let channel = TxChannel::DEVICE_CONTROL;
    for attempt in 0..=polls {
        if channel.cursors(mmio) == [1,1,1] { break; }
        if attempt == polls { return Err(FwError::Timeout); }
        transport.poll_wait();
    }
    let mut slots = [0; 128];
    put32(&mut slots,0,0x16);
    let list = &mut slots[64..];
    for (off,v) in [(0,0x20),(4,1),(8,0x3f),(0x2c,160),(0x34,1)] { put32(list,off,v); }
    for (off,v) in [(0x14,CONTROL_DATA),(0x1c,OPERAND_TABLE),(0x24,OPERAND_TABLE)] { put64(list,off,v); }
    uat.write_virtual(mem,None,channel.ring+64,&slots)?;
    mem.dsb_sy();
    mmio.w32(channel.tail,3);
    for (off,va) in [(0x34f88,NOTIFY_STATE),(0x34f90,NOTIFY_STATE+0x8000)] {
        uat.write_virtual(mem,None,FW_BASE+off,&va.to_le_bytes())?;
    }
    uat.write_virtual(mem,None,FW_BASE+0x34fd4,&1u32.to_le_bytes())?;
    uat.invalidate_tlb(mem,1)?;
    transport.delay_ms(100);
    transport.send_ep(EP_DOORBELL,MSG_DEVICE_CONTROL_KICK)?;
    let ack = uat.resolve(mem,None,STATUS_A+0x1c)?;
    for _ in 0..=polls {
        if channel.cursors(mmio) == [3; 3] && mem.read_u32(ack)? == 1 { return Ok(()); }
        transport.poll_wait();
    }
    Err(FwError::Timeout)
}

pub fn submit_barrier(mem: &mut impl UatMemory, uat: &UatTableManager, mmio: &impl AgxMmio,
    transport: &mut impl GfxRtkitTransport, polls: u32) -> Result<(),FwError>
{
    let ch = TxChannel::work(0,1)?;
    if ch.cursors(mmio) != [0; 3] { return Err(FwError::InvalidState); }
    for va in [STATUS_A+0x10,STATUS_A+0x18] { uat.write_virtual(mem,None,va,&0u32.to_le_bytes())?; }
    uat.write_virtual(mem,None,ch.ring,&DataMasterEntry::work(1,BOOT_QUEUE,1,2,1,true).0)?;
    mem.dsb_sy();
    mmio.w32(ch.tail,1);
    mem.dsb_sy();
    let data = uat.resolve(mem,None,CONTROL_DATA+0x48)?;
    let aux = uat.resolve(mem,None,CONTROL_AUX)?;
    let read = uat.resolve(mem,None,BOOT_POINTERS+0x30)?;
    for _ in 0..=polls {
        if mem.read_u32(data)? == 160 && mem.read_u32(aux)? <= 1 {
            transport.send_ep(EP_DOORBELL,0x0083_0000_0000_0001)?;
            for _ in 0..=polls {
                if ch.cursors(mmio) == [1; 3] && mem.read_u32(read)? == 2 { return Ok(()); }
                transport.poll_wait();
            }
            break;
        }
        transport.poll_wait();
    }
    Err(FwError::Timeout)
}

/// RTKit management messages carry their type in `bits[59:52]` and a power state in
/// `bits[15:0]`; the low byte names the state (§3.1, `os/docs/hw/apple/rtkit-mailbox.md`).
const MGMT_TYPE_SHIFT: u32 = 52;
const MGMT_IOP_PWR_STATE: u64 = 6;
const MGMT_IOP_PWR_STATE_ACK: u64 = 7;
const MGMT_AP_PWR_STATE: u64 = 0xb;

/// Which side of an RTKit coprocessor a power request addresses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RtkitPower {
    /// `IOP_PWR_STATE`, acknowledged by `IOP_PWR_STATE_ACK`.
    Iop,
    /// `AP_PWR_STATE`, acknowledged by its echo.
    Ap,
}

impl RtkitPower {
    const fn request(self, state: u16) -> u64 {
        let ty = match self { Self::Iop => MGMT_IOP_PWR_STATE, Self::Ap => MGMT_AP_PWR_STATE };
        (ty << MGMT_TYPE_SHIFT) | state as u64
    }

    const fn acknowledges(self, msg: u64, state: u16) -> bool {
        let ty = match self { Self::Iop => MGMT_IOP_PWR_STATE_ACK, Self::Ap => MGMT_AP_PWR_STATE };
        (msg >> MGMT_TYPE_SHIFT) & 0xff == ty && msg & 0xff == (state & 0xff) as u64
    }
}

/// The management endpoint of a running RTKit mailbox.
pub trait RtkitMgmt {
    /// Posts `msg` on endpoint `ep`, waiting for an inbox slot.
    fn post(&mut self, ep: u8, msg: u64) -> Result<(), FwError>;
    /// The next received endpoint-`0` message. Everything else goes where it always goes.
    fn next_mgmt(&mut self) -> Option<u64>;
    /// One poll interval.
    fn pause(&mut self);
}

/// Requests power `state` from `target` on endpoint `0` and waits up to `polls` intervals
/// for the acknowledgement carrying the same state (§3.1 quiesce: `AP_PWR_STATE(QUIESCED)`,
/// then `IOP_PWR_STATE(SLEEP)`).
pub fn request_power(link: &mut impl RtkitMgmt, target: RtkitPower, state: u16, polls: u32)
    -> Result<(), FwError>
{
    link.post(0, target.request(state))?;
    for _ in 0..=polls {
        while let Some(msg) = link.next_mgmt() {
            if target.acknowledges(msg, state) { return Ok(()); }
        }
        link.pause();
    }
    Err(FwError::Timeout)
}

const _: () = assert!(MAIN_CONFIG == 0xffff_fc20_c04f_5a40);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fw::{AgxSession, AgxSessionState, QuiesceDrainTarget, IOP_PWR_QUIESCED, IOP_PWR_SLEEP, STATUS_A};
    use crate::regs::mock::{MockAgxMmio, MockUatMemory};
    use crate::regs::GPTBAT_PA;
    use crate::uat::TtbatSnapshot;
    use alloc::collections::VecDeque;

    /// Answers power requests the way §3.1 lays out the quiesce: the AP state is echoed, and
    /// the IOP sleeps only once the AP side is quiesced. Application and system traffic
    /// interleaves with every acknowledgement.
    #[derive(Default)]
    struct Firmware {
        wire: Vec<(u8, u64)>,
        rx: VecDeque<(u8, u64)>,
        app: Vec<(u8, u64)>,
        ap_quiesced: bool,
        mute: bool,
    }

    impl RtkitMgmt for Firmware {
        fn post(&mut self, ep: u8, msg: u64) -> Result<(), FwError> {
            self.wire.push((ep, msg));
            if self.mute { return Ok(()); }
            self.rx.push_back((0x20, 0x0042_0000_0000_0000));
            self.rx.push_back((0, (MGMT_IOP_PWR_STATE_ACK << MGMT_TYPE_SHIFT) | 0x20));
            match (msg >> MGMT_TYPE_SHIFT, msg as u16) {
                (MGMT_AP_PWR_STATE, state) => {
                    self.ap_quiesced = state == IOP_PWR_QUIESCED;
                    self.rx.push_back((0, msg));
                }
                (MGMT_IOP_PWR_STATE, state) if self.ap_quiesced => {
                    self.rx.push_back((0, (MGMT_IOP_PWR_STATE_ACK << MGMT_TYPE_SHIFT) | u64::from(state)));
                }
                _ => {}
            }
            Ok(())
        }
        fn next_mgmt(&mut self) -> Option<u64> {
            while let Some((ep, msg)) = self.rx.pop_front() {
                if ep == 0 { return Some(msg); }
                self.app.push((ep, msg));
            }
            None
        }
        fn pause(&mut self) {}
    }

    impl GfxRtkitTransport for Firmware {
        fn start_endpoint(&mut self, _: u8) -> Result<(), FwError> { Ok(()) }
        fn stop_endpoint(&mut self, _: u8) -> Result<(), FwError> { Ok(()) }
        fn send_ep(&mut self, ep: u8, msg: u64) -> Result<(), FwError> { self.wire.push((ep, msg)); Ok(()) }
        fn recv_ep(&mut self, _: u8) -> Result<Option<u64>, FwError> { Ok(None) }
        fn set_iop_power(&mut self, state: u16) -> Result<(), FwError> {
            request_power(self, RtkitPower::Iop, state, 4)
        }
        fn set_ap_power(&mut self, state: u16) -> Result<(), FwError> {
            request_power(self, RtkitPower::Ap, state, 4)
        }
        fn delay_ms(&mut self, _: u32) {}
    }

    fn faulted_session(firmware: &mut Firmware) -> (AgxSession, MockUatMemory, UatTableManager, TtbatSnapshot) {
        let mut mem = MockUatMemory::new(0x10_0000_0000);
        mem.reserve_fixed_region(GPTBAT_PA, UAT_PAGE_SIZE);
        let snap = TtbatSnapshot::capture(&mem, GPTBAT_PA).unwrap();
        let root = GPTBAT_PA - 0x8000;
        mem.reserve_fixed_region(root, UAT_PAGE_SIZE);
        let mut uat = UatTableManager::from_boot_regions(GPTBAT_PA, root).unwrap();
        uat.allocate_buffer(&mut mem, None, STATUS_A & !0x3fff, 0x4000, Flags::FW_SHARED_RW).unwrap();
        let mut session = AgxSession::new(1);
        let init_pa = mem.alloc_page_16k().unwrap();
        uat.map_firmware(&mut mem, ROOT_ADDRESS, init_pa, UAT_PAGE_SIZE, Flags::FW_SHARED_RW).unwrap();
        assert_eq!(session.boot(firmware, &mut mem, &uat, init_pa, ROOT_ADDRESS, &Default::default()),
            Err(FwError::Timeout));
        firmware.wire.clear();
        (session, mem, uat, snap)
    }

    #[test]
    fn quiesce_sends_exactly_ap_quiesced_then_iop_sleep_and_waits_for_each_ack() {
        let mut firmware = Firmware::default();
        let (mut session, mut mem, mut uat, snap) = faulted_session(&mut firmware);
        session.quiesce(&mut firmware, &MockAgxMmio::new(), &mut mem, &mut uat,
            &QuiesceDrainTarget::default(), Some(&snap), &[]).unwrap();
        assert_eq!(session.state(), AgxSessionState::Quiesced);
        assert_eq!(firmware.wire, [(0, 0x00b0_0000_0000_0010), (0, 0x0060_0000_0000_0001)]);
        assert_eq!(RtkitPower::Ap.request(IOP_PWR_QUIESCED), 0x00b0_0000_0000_0010);
        assert_eq!(RtkitPower::Iop.request(IOP_PWR_SLEEP), 0x0060_0000_0000_0001);
        // A stale `ON` acknowledgement never satisfies a sleep request, and the
        // interleaved notifications reach their endpoint.
        assert!(!RtkitPower::Iop.acknowledges(0x0070_0000_0000_0020, IOP_PWR_SLEEP));
        assert_eq!(firmware.app, [(0x20, 0x0042_0000_0000_0000); 2]);
    }

    #[test]
    fn unanswered_power_request_times_out_and_quiesce_stays_retryable() {
        let mut firmware = Firmware::default();
        let (mut session, mut mem, mut uat, snap) = faulted_session(&mut firmware);
        firmware.mute = true;
        assert_eq!(session.quiesce(&mut firmware, &MockAgxMmio::new(), &mut mem, &mut uat,
            &QuiesceDrainTarget::default(), Some(&snap), &[]), Err(FwError::Timeout));
        assert_ne!(session.state(), AgxSessionState::Quiesced);
        assert_eq!(firmware.wire, [(0, 0x00b0_0000_0000_0010)]);
        firmware.mute = false;
        session.quiesce(&mut firmware, &MockAgxMmio::new(), &mut mem, &mut uat,
            &QuiesceDrainTarget::default(), Some(&snap), &[]).unwrap();
        assert_eq!(session.state(), AgxSessionState::Quiesced);
        assert_eq!(&firmware.wire[1..], [(0, 0x00b0_0000_0000_0010), (0, 0x0060_0000_0000_0001)]);
    }
}
