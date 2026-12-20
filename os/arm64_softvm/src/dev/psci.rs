//! PSCI v1.0 and SMCCC v1.1 behind EL1 `HVC #0` for the single CPU.
//! Unknown function IDs return `NOT_SUPPORTED` (-1) in X0.
use crate::{cpu::Cpu, StepOutcome};

pub const SMCCC_VERSION: u32 = 0x8000_0000;
pub const SMCCC_ARCH_FEATURES: u32 = 0x8000_0001;
pub const PSCI_VERSION: u32 = 0x8400_0000;
pub const PSCI_CPU_OFF: u32 = 0x8400_0002;
pub const PSCI_MIGRATE_INFO_TYPE: u32 = 0x8400_0006;
pub const PSCI_SYSTEM_OFF: u32 = 0x8400_0008;
pub const PSCI_SYSTEM_RESET: u32 = 0x8400_0009;
pub const PSCI_FEATURES: u32 = 0x8400_000a;
pub const PSCI_CPU_ON_64: u32 = 0xc400_0003;
pub const PSCI_AFFINITY_INFO_64: u32 = 0xc400_0004;

pub const NOT_SUPPORTED: u64 = -1i64 as u64;
pub const INVALID_PARAMETERS: u64 = -2i64 as u64;
pub const DENIED: u64 = -3i64 as u64;
pub const ALREADY_ON: u64 = -4i64 as u64;

/// What `PSCI_FEATURES` reports. `SMCCC_VERSION` is listed so Linux's
/// discovery (`PSCI_FEATURES(SMCCC_VERSION)`, then `SMCCC_VERSION`) finds 1.1.
const IMPLEMENTED: [u32; 9] = [
    SMCCC_VERSION,
    PSCI_VERSION,
    PSCI_FEATURES,
    PSCI_MIGRATE_INFO_TYPE,
    PSCI_AFFINITY_INFO_64,
    PSCI_CPU_ON_64,
    PSCI_CPU_OFF,
    PSCI_SYSTEM_OFF,
    PSCI_SYSTEM_RESET,
];

/// Executes the call in W0 for the `HVC #0` at `pc`. `Some` ends the run
/// (the HVC has retired); `None` continues with the next instruction.
pub fn dispatch(cpu: &mut Cpu, pc: u64) -> Option<StepOutcome> {
    cpu.exclusive.active = false;
    cpu.pc = pc.wrapping_add(4);
    let arg = cpu.x(1);
    let result = match cpu.w(0) {
        SMCCC_VERSION => 0x0001_0001,
        SMCCC_ARCH_FEATURES if matches!(arg as u32, SMCCC_VERSION | SMCCC_ARCH_FEATURES) => 0,
        PSCI_VERSION => 0x0001_0000,
        PSCI_FEATURES if IMPLEMENTED.contains(&(arg as u32)) => 0,
        PSCI_MIGRATE_INFO_TYPE => 2,
        PSCI_AFFINITY_INFO_64 if arg == 0 => 0,
        PSCI_CPU_ON_64 if arg == 0 => ALREADY_ON,
        PSCI_AFFINITY_INFO_64 | PSCI_CPU_ON_64 => INVALID_PARAMETERS,
        PSCI_CPU_OFF => DENIED,
        id @ (PSCI_SYSTEM_OFF | PSCI_SYSTEM_RESET) => {
            cpu.set_x(0, 0);
            return Some(if id == PSCI_SYSTEM_OFF { StepOutcome::Shutdown } else { StepOutcome::Reset });
        }
        _ => NOT_SUPPORTED,
    };
    cpu.set_x(0, result);
    None
}
