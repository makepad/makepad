//! PSCI 1.0 for the guest's CPUs and the machine: the calls Linux and MakepadOS make
//! (`VERSION`, `FEATURES`, `CPU_ON`, `CPU_OFF`, `AFFINITY_INFO`, `SYSTEM_OFF`, `SYSTEM_RESET`)
//! over SMCCC with immediate 0. Everything else returns `NOT_SUPPORTED`.

use makepad_os_core::arm64::{
    PSCI_AFFINITY_INFO_64, PSCI_CPU_OFF, PSCI_CPU_ON_64, PSCI_FEATURES, PSCI_SYSTEM_OFF,
    PSCI_SYSTEM_RESET, PSCI_VERSION,
};

const CPU_ON_32: u32 = PSCI_CPU_ON_64 & !(1 << 30);
const AFFINITY_INFO_32: u32 = PSCI_AFFINITY_INFO_64 & !(1 << 30);

pub const NOT_SUPPORTED: i64 = -1;
pub const INVALID_PARAMETERS: i64 = -2;
pub const ALREADY_ON: i64 = -4;
pub const ON_PENDING: i64 = -5;
pub const INVALID_ADDRESS: i64 = -9;

#[derive(Debug, PartialEq, Eq)]
pub enum Psci {
    Return(u64),
    CpuOn { target: u64, pc: u64, context: u64 },
    Affinity(u64),
    CpuOff,
    Off,
    Reset,
}

/// Decodes one call from its `ESR_EL2` and `X0..X3`. The second value is whether the PC still
/// has to step past the call: `ELR_EL2` already follows an `HVC`, but points at a trapped `SMC`.
pub fn psci(esr: u64, [function, a, b, c]: [u64; 4]) -> Option<(Psci, bool)> {
    if esr & 0xffff != 0 { return None; } // SMCCC uses immediate zero.
    let advance = match esr >> 26 & 63 {
        0x16 => false,
        0x17 => true,
        _ => return None,
    };
    let call = match function as u32 {
        PSCI_VERSION => Psci::Return(0x1_0000),
        PSCI_FEATURES if matches!(a as u32, PSCI_VERSION | PSCI_CPU_ON_64 | CPU_ON_32 | PSCI_CPU_OFF |
            PSCI_AFFINITY_INFO_64 | AFFINITY_INFO_32 | PSCI_SYSTEM_OFF | PSCI_SYSTEM_RESET | PSCI_FEATURES) => Psci::Return(0),
        PSCI_CPU_ON_64 => Psci::CpuOn { target: a, pc: b, context: c },
        CPU_ON_32 => Psci::CpuOn { target: a & 0xff_ffff, pc: b as u32 as u64, context: c as u32 as u64 },
        PSCI_AFFINITY_INFO_64 if b == 0 => Psci::Affinity(a),
        AFFINITY_INFO_32 if b as u32 == 0 => Psci::Affinity(a & 0xff_ffff),
        PSCI_AFFINITY_INFO_64 | AFFINITY_INFO_32 => Psci::Return(INVALID_PARAMETERS as u64),
        PSCI_CPU_OFF => Psci::CpuOff,
        PSCI_SYSTEM_OFF => Psci::Off,
        PSCI_SYSTEM_RESET => Psci::Reset,
        _ => Psci::Return(NOT_SUPPORTED as u64),
    };
    Some((call, advance))
}

/// A vCPU as PSCI sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Power {
    On,
    Off,
    /// `CPU_ON` succeeded and the vCPU has not started yet.
    OnPending,
}

impl Power {
    /// `CPU_ON`'s result for this vCPU and an entry point that `entry_ok` (aligned, in RAM):
    /// 0 when the caller should start it.
    pub fn cpu_on(self, entry_ok: bool) -> i64 {
        match self {
            _ if !entry_ok => INVALID_ADDRESS,
            Self::On => ALREADY_ON,
            Self::OnPending => ON_PENDING,
            Self::Off => 0,
        }
    }

    /// `AFFINITY_INFO`'s result at level 0.
    pub fn affinity_info(self) -> i64 {
        match self {
            Self::On => 0,
            Self::Off => 1,
            Self::OnPending => 2,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn psci_hvc_and_smc_resume_at_different_pcs() {
        let hvc = 0x16 << 26;
        let smc = 0x17 << 26;
        let args = |fid: u32| [u64::from(fid), 2, 0x4008_0000, 7];
        assert_eq!(psci(hvc, args(PSCI_VERSION)), Some((Psci::Return(0x1_0000), false)));
        assert_eq!(psci(hvc, args(PSCI_CPU_ON_64)), Some((Psci::CpuOn { target: 2, pc: 0x4008_0000, context: 7 }, false)));
        assert_eq!(psci(hvc, args(PSCI_SYSTEM_OFF)), Some((Psci::Off, false)));
        assert_eq!(psci(smc, args(PSCI_SYSTEM_RESET)), Some((Psci::Reset, true)));
        assert_eq!(psci(smc, args(0)), Some((Psci::Return(u64::MAX), true)));
        assert!(psci(hvc | 1, args(PSCI_SYSTEM_OFF)).is_none());
        assert!(psci(0, args(PSCI_VERSION)).is_none());
    }

    #[test]
    fn psci_features_32_bit_calls_and_power_states() {
        let hvc = 0x16 << 26;
        let features = |fid: u32| psci(hvc, [u64::from(PSCI_FEATURES), u64::from(fid), 0, 0]).unwrap().0;
        assert_eq!(features(PSCI_CPU_ON_64), Psci::Return(0));
        assert_eq!(features(CPU_ON_32), Psci::Return(0));
        // SMCCC_VERSION and CPU_SUSPEND are not implemented.
        assert_eq!(features(0x8000_0000), Psci::Return(NOT_SUPPORTED as u64));
        assert_eq!(features(0xc400_0001), Psci::Return(NOT_SUPPORTED as u64));
        let call = |fid: u32, a: u64, b: u64, c: u64| psci(hvc, [u64::from(fid), a, b, c]).unwrap().0;
        assert_eq!(call(CPU_ON_32, 0xff00_0101, 0x1_4000_0000, 0x1_0000_0007),
            Psci::CpuOn { target: 0x101, pc: 0x4000_0000, context: 7 });
        assert_eq!(call(AFFINITY_INFO_32, 0xff00_0001, 0, 0), Psci::Affinity(1));
        assert_eq!(call(PSCI_AFFINITY_INFO_64, 1, 1, 0), Psci::Return(INVALID_PARAMETERS as u64));
        assert_eq!(call(PSCI_CPU_OFF, 0, 0, 0), Psci::CpuOff);

        assert_eq!([Power::Off, Power::OnPending, Power::On].map(|p| p.cpu_on(true)), [0, ON_PENDING, ALREADY_ON]);
        assert_eq!(Power::Off.cpu_on(false), INVALID_ADDRESS);
        assert_eq!([Power::On, Power::Off, Power::OnPending].map(Power::affinity_info), [0, 1, 2]);
    }
}
