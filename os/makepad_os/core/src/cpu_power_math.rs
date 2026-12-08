//! CPUID and register encodings for x86 CPU power control. All temperatures are millidegrees.
#![forbid(unsafe_code)]

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CpuVendor {
    Amd,
    Intel,
    Other,
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerProfile {
    Balanced = 0,
    Performance = 1,
    PowerSaver = 2,
    HardRtLock = 3,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AmdCppcCaps {
    pub highest: u8,
    pub nominal: u8,
    pub lowest_nonlinear: u8,
    pub lowest: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IntelHwpCaps {
    pub highest: u8,
    pub guaranteed: u8,
    pub most_efficient: u8,
    pub lowest: u8,
    pub has_epp: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MwaitCaps {
    pub supported: bool,
    pub break_on_irq_masked: bool,
    pub c1_substates: u8,
    pub arat: bool,
    pub line_size_min: u16,
    pub line_size_max: u16,
}

pub const MSR_AMD_CPPC_CAP1: u32 = 0xC001_02B0;
pub const MSR_AMD_CPPC_ENABLE: u32 = 0xC001_02B1;
pub const MSR_AMD_CPPC_REQ: u32 = 0xC001_02B3;
/// SMN address accessed through the host bridge's index/data registers.
pub const MSR_AMD_SMN_THM_CUR_TMP: u32 = 0x0005_9800;
pub const MSR_IA32_THERM_STATUS: u32 = 0x19C;
pub const MSR_TEMPERATURE_TARGET: u32 = 0x1A2;
pub const MSR_IA32_PACKAGE_THERM_STATUS: u32 = 0x1B1;
pub const MSR_IA32_PM_ENABLE: u32 = 0x770;
pub const MSR_IA32_HWP_CAPABILITIES: u32 = 0x771;
pub const MSR_IA32_HWP_REQUEST: u32 = 0x774;

pub const fn detect_vendor(ebx: u32, ecx: u32, edx: u32) -> CpuVendor {
    const AMD: (u32, u32, u32) =
        (u32::from_le_bytes(*b"Auth"), u32::from_le_bytes(*b"enti"), u32::from_le_bytes(*b"cAMD"));
    const INTEL: (u32, u32, u32) =
        (u32::from_le_bytes(*b"Genu"), u32::from_le_bytes(*b"ineI"), u32::from_le_bytes(*b"ntel"));
    match (ebx, edx, ecx) {
        AMD => CpuVendor::Amd,
        INTEL => CpuVendor::Intel,
        _ => CpuVendor::Other,
    }
}

pub const fn decode_amd_cppc_caps(cap1: u64) -> Option<AmdCppcCaps> {
    let c = AmdCppcCaps {
        highest: (cap1 >> 24) as u8,
        nominal: (cap1 >> 16) as u8,
        lowest_nonlinear: (cap1 >> 8) as u8,
        lowest: cap1 as u8,
    };
    if cap1 as u32 != u32::MAX
        && c.highest >= c.nominal
        && c.nominal >= c.lowest_nonlinear
        && c.lowest_nonlinear >= c.lowest
        && c.lowest > 0
    {
        Some(c)
    } else {
        None
    }
}

pub const fn decode_intel_hwp_caps(cap: u64, has_epp: bool) -> Option<IntelHwpCaps> {
    let c = IntelHwpCaps {
        highest: cap as u8,
        guaranteed: (cap >> 8) as u8,
        most_efficient: (cap >> 16) as u8,
        lowest: (cap >> 24) as u8,
        has_epp,
    };
    if cap as u32 != u32::MAX
        && c.highest >= c.guaranteed
        && c.guaranteed >= c.lowest
        && c.lowest > 0
        && c.highest >= c.most_efficient
        && c.most_efficient >= c.lowest
    {
        Some(c)
    } else {
        None
    }
}

/// (Minimum, maximum, energy preference). Desired performance stays zero for autonomous control.
/// Hard-RT asks for a fixed nominal level, subject to hardware thermal and power limits.
const fn limits(profile: PowerProfile, low: u8, efficient: u8, nominal: u8, high: u8) -> (u8, u8, u8) {
    match profile {
        PowerProfile::Balanced => (efficient, high, 0x80),
        PowerProfile::Performance => (nominal, high, 0),
        PowerProfile::PowerSaver => (low, nominal, 0xFF),
        PowerProfile::HardRtLock => (nominal, nominal, 0),
    }
}

pub const fn encode_amd_cppc_req(caps: AmdCppcCaps, profile: PowerProfile) -> u64 {
    let (min, max, epp) = limits(profile, caps.lowest, caps.lowest_nonlinear, caps.nominal, caps.highest);
    (max as u64) | ((min as u64) << 8) | ((epp as u64) << 24)
}

pub const fn encode_intel_hwp_req(caps: IntelHwpCaps, profile: PowerProfile) -> u64 {
    let (min, max, epp) = limits(profile, caps.lowest, caps.most_efficient, caps.guaranteed, caps.highest);
    let epp = if caps.has_epp { epp } else { 0 };
    (min as u64) | ((max as u64) << 8) | ((epp as u64) << 24)
}

pub const fn decode_mwait_caps(leaf1_ecx: u32, leaf5: (u32, u32, u32, u32), leaf6_eax: u32) -> MwaitCaps {
    MwaitCaps {
        supported: leaf1_ecx & (1 << 3) != 0,
        break_on_irq_masked: leaf5.2 & 3 == 3,
        c1_substates: ((leaf5.3 >> 4) & 15) as u8,
        arat: leaf6_eax & (1 << 2) != 0,
        line_size_min: leaf5.0 as u16,
        line_size_max: leaf5.1 as u16,
    }
}

pub const fn mwait_c1e_safe(caps: MwaitCaps, is_hypervisor: bool, tsc_invariant: bool) -> bool {
    !is_hypervisor
        && tsc_invariant
        && caps.supported
        && caps.break_on_irq_masked
        && caps.c1_substates != 0
        && caps.line_size_min != 0
        && caps.line_size_max >= caps.line_size_min
}

pub const fn decode_amd_smn_temp_mc(raw_tcon_cur_tmp: u32) -> Option<i32> {
    if raw_tcon_cur_tmp == u32::MAX {
        return None;
    }
    let offset = if raw_tcon_cur_tmp & (1 << 19) != 0 { 49_000 } else { 0 };
    Some(((raw_tcon_cur_tmp >> 21) as i32) * 125 - offset)
}

pub const fn decode_intel_dts_temp_mc(therm_status: u64, tj_max_c: u8) -> Option<i32> {
    if therm_status & (1 << 31) == 0 || tj_max_c == 0 || therm_status == u64::MAX {
        return None;
    }
    Some((tj_max_c as i32 - ((therm_status >> 16) & 0x7F) as i32) * 1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_power_amd_zen5_cppc_and_intel_hwp_encoding() {
        let v = |b, d, c| detect_vendor(u32::from_le_bytes(b), u32::from_le_bytes(c), u32::from_le_bytes(d));
        assert_eq!(v(*b"Auth", *b"enti", *b"cAMD"), CpuVendor::Amd);
        assert_eq!(v(*b"Genu", *b"ineI", *b"ntel"), CpuVendor::Intel);
        assert_eq!(v(*b"Genu", *b"ntel", *b"ineI"), CpuVendor::Other);
        let a = decode_amd_cppc_caps(0xC498_4810).unwrap();
        assert_eq!(a, AmdCppcCaps { highest: 196, nominal: 152, lowest_nonlinear: 72, lowest: 16 });
        let i = decode_intel_hwp_caps(0x1048_98C4, true).unwrap();
        for (profile, amd, intel) in [
            (PowerProfile::Balanced, 0x8000_48C4, 0x8000_C448),
            (PowerProfile::Performance, 0x0000_98C4, 0x0000_C498),
            (PowerProfile::PowerSaver, 0xFF00_1098, 0xFF00_9810),
            (PowerProfile::HardRtLock, 0x0000_9898, 0x0000_9898),
        ] {
            assert_eq!(encode_amd_cppc_req(a, profile), amd);
            assert_eq!(encode_intel_hwp_req(i, profile), intel);
            assert_eq!(encode_intel_hwp_req(IntelHwpCaps { has_epp: false, ..i }, profile), intel & 0xFFFF);
        }
        assert_eq!(decode_amd_cppc_caps(0x98C4_4810), None);
        assert_eq!(decode_amd_cppc_caps(0xC498_4800), None);
        assert_eq!(decode_intel_hwp_caps(0xFF48_98C4, false), None);
        assert_eq!(decode_intel_hwp_caps(0, true), None);
    }

    #[test]
    fn cpu_power_amd_smn_zen5_and_intel_dts_temp_millideg() {
        assert_eq!(decode_amd_smn_temp_mc((712 << 21) | (1 << 19)), Some(40_000));
        assert_eq!(decode_amd_smn_temp_mc((1112 << 21) | (1 << 19)), Some(90_000));
        assert_eq!(decode_amd_smn_temp_mc(321 << 21), Some(40_125));
        assert_eq!(decode_amd_smn_temp_mc(u32::MAX), None);
        assert_eq!(decode_intel_dts_temp_mc((1 << 31) | (35 << 16), 100), Some(65_000));
        assert_eq!(decode_intel_dts_temp_mc(35 << 16, 100), None);
        assert_eq!(decode_intel_dts_temp_mc(1 << 31, 0), None);
    }

    #[test]
    fn cpu_power_mwait_safety_gate_hypervisor_and_tsc() {
        let caps = decode_mwait_caps(8, (64, 64, 3, 0x20), 4);
        assert_eq!((caps.c1_substates, caps.arat), (2, true));
        assert!(mwait_c1e_safe(caps, false, true));
        assert!(!mwait_c1e_safe(caps, true, true));
        assert!(!mwait_c1e_safe(caps, false, false));
        for ecx in [0, 1, 2] {
            assert!(!mwait_c1e_safe(decode_mwait_caps(8, (64, 64, ecx, 0x20), 4), false, true));
        }
        assert!(!mwait_c1e_safe(MwaitCaps { supported: false, ..caps }, false, true));
        assert!(!mwait_c1e_safe(MwaitCaps { c1_substates: 0, ..caps }, false, true));
    }
}
