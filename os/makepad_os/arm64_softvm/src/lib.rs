#![no_std]
#![forbid(unsafe_code)]
extern crate alloc;

pub mod audit;
pub mod bus;
pub mod cpu;
pub mod entropy;
pub mod ram;
#[cfg(test)]
mod s0_tests;
#[cfg(test)]
mod s1_tests;
#[cfg(any(test, feature = "test-asm"))]
pub mod test_asm;

use alloc::{boxed::Box, string::String};
pub use audit::VmAuditRing;
pub use bus::MmioBus;
pub use cpu::{insn::CodeCache, Cpu, ExclusiveMonitor};
pub use entropy::{EntropySource, SeededEntropy};
pub use ram::GuestRam;

pub const PAGE_SIZE: u64 = 4096;
pub const RAM_BASE: u64 = 0x4000_0000;
pub const RAM_MIN: u64 = 64 << 20;
pub const RAM_MAX: u64 = 4 << 30;
pub const SLICE_QUANTUM: u64 = 65_536;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SoftVmConfig {
    pub ram_bytes: u64,
    pub code_cache_pages: usize,
    pub cmdline: String,
    pub rng_seed: [u8; 32],
}

impl Default for SoftVmConfig {
    fn default() -> Self {
        Self { ram_bytes: 2 << 30, code_cache_pages: 2048, cmdline: String::new(), rng_seed: [0; 32] }
    }
}

impl SoftVmConfig {
    pub fn for_tests(ram_bytes: u64) -> Self {
        Self { ram_bytes, code_cache_pages: 64, ..Self::default() }
    }

    pub fn validate(&self) -> Result<(), SoftVmError> {
        if !(RAM_MIN..=RAM_MAX).contains(&self.ram_bytes) || self.ram_bytes & (PAGE_SIZE - 1) != 0 {
            return Err(SoftVmError::InvalidConfig("RAM size"));
        }
        if !(64..=4096).contains(&self.code_cache_pages) {
            return Err(SoftVmError::InvalidConfig("code cache size"));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepOutcome {
    BudgetExhausted { retired: u64 },
    WaitingForInterrupt { wake_in_ns: Option<u64> },
    Stopped,
    Shutdown,
    Reset,
    Halted,
    Trapped { ec: u8, iss: u32, pc: u64 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SoftVmError {
    InvalidConfig(&'static str),
    InvalidImage(&'static str),
    InvalidSnapshot(&'static str),
    NotQuiescent(&'static str),
    OutOfMemory,
    BusFault { pa: u64, len: usize, write: bool },
}

pub struct SoftVm {
    pub config: SoftVmConfig,
    pub cpu: Cpu,
    pub ram: GuestRam,
    pub cache: CodeCache,
    pub bus: MmioBus,
    pub audit: VmAuditRing,
    pub entropy: Box<dyn EntropySource>,
}

impl SoftVm {
    pub fn new(config: SoftVmConfig) -> Result<Self, SoftVmError> {
        let entropy = SeededEntropy::new(config.rng_seed);
        Self::new_with_entropy(config, Box::new(entropy))
    }

    pub fn new_with_entropy(config: SoftVmConfig, entropy: Box<dyn EntropySource>) -> Result<Self, SoftVmError> {
        config.validate()?;
        let ram = GuestRam::new(RAM_BASE, config.ram_bytes)?;
        let cache = CodeCache::new(ram.valid_pages(), config.code_cache_pages)?;
        Ok(Self { config, cpu: Cpu::new(), ram, cache, bus: MmioBus, audit: VmAuditRing::default(), entropy })
    }
}
