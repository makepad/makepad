//! RK3399 Crypto v1 hardware entropy, from `dho900.rk3399-soc-io-map`.
#![forbid(unsafe_code)]

use crate::cru_grf::{hiword, Cru, CruUnit, GateBit, ResetBit};
use crate::mmio::{poll_until, MmioSpace};
use crate::SocResult;
use core::sync::atomic::{compiler_fence, AtomicU32, AtomicU64, Ordering};
use makepad_os_core::csprng::FastKeyErasureRng;

const CRYPTO_CTRL: u64 = 0x0008;
const TRNG_START: u16 = 1 << 8;
const TRNG_FLUSH: u16 = 1 << 9;
const CRYPTO_TRNG_CTRL: u64 = 0x0200;
const TRNG_OSC_ENABLE: u32 = 1 << 16;
const CRYPTO_TRNG_DOUT_0: u64 = 0x0204;
const SAMPLE_PERIOD: u16 = 200;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum CryptoInstance {
    Crypto0 = 1,
    Crypto1 = 2,
}

impl CryptoInstance {
    pub const fn base(self) -> u64 {
        match self {
            Self::Crypto0 => 0xFF8B_0000,
            Self::Crypto1 => 0xFF8B_8000,
        }
    }

    fn gates(self) -> [GateBit; 3] {
        match self {
            Self::Crypto0 => [(7, 7), (24, 5), (24, 6)],
            Self::Crypto1 => [(7, 8), (24, 14), (24, 15)],
        }.map(|(con, bit)| GateBit { unit: CruUnit::Cru, con, bit })
    }

    fn resets(self) -> [ResetBit; 3] {
        match self {
            Self::Crypto0 => [(10, 14), (10, 15), (11, 5)],
            Self::Crypto1 => [(11, 8), (11, 9), (11, 10)],
        }.map(|(con, bit)| ResetBit { unit: CruUnit::Cru, con, bit })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrngError {
    InvalidPeriod,
    Unavailable,
    Timeout,
    Unhealthy,
}

pub fn init_clocks_and_reset<M: MmioSpace>(cru: &Cru<M>, inst: CryptoInstance) -> SocResult<()> {
    for gate in inst.gates() { cru.clk_enable(gate)?; }
    let resets = inst.resets();
    for rst in resets { cru.reset_assert(rst)?; }
    cru.mmio().delay_us(2);
    for rst in resets { cru.reset_deassert(rst)?; }
    Ok(())
}

fn check_health(first: &[u32; 8], second: &[u32; 8]) -> Result<(), TrngError> {
    // A constant block includes the all-zero and all-one bus fault patterns.
    let constant = |block: &[u32; 8]| block.iter().all(|&word| word == block[0]);
    if constant(first) || constant(second) || first == second {
        return Err(TrngError::Unhealthy);
    }
    Ok(())
}

fn wipe_seed(words: &mut [u64; 4]) {
    for word in words { AtomicU64::from_mut(word).store(0, Ordering::Release); }
    compiler_fence(Ordering::SeqCst);
}

/// Exclusive access to one Crypto v1 TRNG. The caller serializes draws.
pub struct Rk3399Trng<M> {
    io: M,
    inst: CryptoInstance,
}

impl<M: MmioSpace> Rk3399Trng<M> {
    pub fn new(io: M, inst: CryptoInstance) -> Self {
        Self { io, inst }
    }

    fn sample_block(&self, block: &mut [u32; 8], timeout_us: u64) -> Result<(), TrngError> {
        let base = self.inst.base();
        let ctrl = base + CRYPTO_CTRL;
        self.io.write32(ctrl, hiword(TRNG_START, TRNG_START));
        poll_until(&self.io, timeout_us, || self.io.read32(ctrl) & u32::from(TRNG_START) == 0)
            .map_err(|_| TrngError::Timeout)?;
        for (i, word) in block.iter_mut().enumerate() {
            *word = self.io.read32(base + CRYPTO_TRNG_DOUT_0 + 4 * i as u64);
        }
        self.io.write32(ctrl, hiword(TRNG_FLUSH, TRNG_FLUSH));
        Ok(())
    }

    fn draw(&self, sample_period: u16, timeout_us: u64) -> Result<[u64; 4], TrngError> {
        if sample_period == 0 { return Err(TrngError::InvalidPeriod); }
        let ctrl = self.inst.base() + CRYPTO_TRNG_CTRL;
        let mut blocks = [[0u32; 8]; 2];
        self.io.write32(ctrl, TRNG_OSC_ENABLE | u32::from(sample_period));
        let result = (|| {
            if matches!(self.io.read32(ctrl), 0 | u32::MAX) {
                return Err(TrngError::Unavailable);
            }
            for block in &mut blocks { self.sample_block(block, timeout_us)?; }
            let [first, second] = &blocks;
            check_health(first, second)?;
            Ok(core::array::from_fn(|i| {
                u64::from(second[2 * i]) | (u64::from(second[2 * i + 1]) << 32)
            }))
        })();
        self.io.write32(ctrl, 0);
        for word in blocks.as_flattened_mut() {
            AtomicU32::from_mut(word).store(0, Ordering::Release);
        }
        compiler_fence(Ordering::SeqCst);
        result
    }

    /// Two 2 ms polls leave room for register access within the 5 ms IRQ budget.
    /// The caller must wipe the returned words after use.
    pub fn read_seed_words(&self) -> Result<[u64; 4], TrngError> {
        self.draw(SAMPLE_PERIOD, 2_000)
    }

    pub fn mix_hardware_seed(&self, rng: &mut FastKeyErasureRng) -> Result<(), TrngError> {
        let mut seed = self.read_seed_words()?;
        let mut words = seed.iter().copied();
        let mixed = rng.mix_hardware_seed(b"rk3399:trng", || words.next());
        wipe_seed(&mut seed);
        if mixed { Ok(()) } else { Err(TrngError::Unavailable) }
    }
}

/// Boot-time draw with the clocks already enabled. Wipe the returned words after use.
pub fn probe_and_sample<M: MmioSpace>(io: &M, inst: CryptoInstance, sample_period: u16) -> Result<[u64; 4], TrngError> {
    Rk3399Trng::new(io, inst).draw(sample_period, 10_000)
}

pub fn probe_instance<M: MmioSpace>(io: &M, inst: CryptoInstance) -> Result<(), TrngError> {
    init_clocks_and_reset(&Cru::new(io), inst).map_err(|_| TrngError::Unavailable)?;
    let mut sample = probe_and_sample(io, inst, SAMPLE_PERIOD)?;
    wipe_seed(&mut sample);
    Ok(())
}

/// Crypto0 may be reserved to secure firmware. Stop at the first healthy instance.
pub fn probe<M: MmioSpace>(io: &M) -> Option<CryptoInstance> {
    [CryptoInstance::Crypto1, CryptoInstance::Crypto0].into_iter().find(|&inst| probe_instance(io, inst).is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cru_grf::CRU_BASE;
    use crate::mmio::{MockDevice, MockMmio, MockRegs};
    use CryptoInstance::{Crypto0, Crypto1};

    const FIRST: [u32; 8] = [8, 7, 6, 5, 4, 3, 2, 1];
    const SECOND: [u32; 8] = [1, 2, 3, 4, 5, 6, 7, 0x8000_0008];

    struct Generator {
        blocks: [[u32; 8]; 2],
        busy_reads: [u32; 2],
        starts: usize,
        blocked: Option<(u64, u32)>,
    }

    impl MockDevice for Generator {
        fn write(&mut self, regs: &mut MockRegs, addr: u64, value: u32) -> bool {
            if matches!(addr, 0xFF8B_0008 | 0xFF8B_8008) && value == 0x0100_0100 {
                self.starts += 1;
                regs.set(addr, 0x100);
                return true;
            }
            false
        }

        fn read(&mut self, regs: &mut MockRegs, addr: u64) -> Option<u32> {
            if let Some((blocked, value)) = self.blocked {
                if addr == blocked { return Some(value); }
            }
            if matches!(addr, 0xFF8B_0008 | 0xFF8B_8008) && regs.get(addr) == 0x100 {
                let i = self.starts - 1;
                if self.busy_reads[i] != 0 {
                    self.busy_reads[i] -= 1;
                } else {
                    regs.set(addr, 0);
                    for (n, &word) in self.blocks[i].iter().enumerate() {
                        regs.set(addr - 8 + 0x204 + 4 * n as u64, word);
                    }
                }
            }
            None
        }
    }

    fn generator() -> MockMmio<Generator> {
        MockMmio::with_device(Generator {
            blocks: [FIRST, SECOND], busy_reads: [1, 1], starts: 0, blocked: None,
        })
    }

    #[test]
    fn gates_and_reset_pulses_target_only_the_selected_instance() {
        let io = MockMmio::new();
        let cru = Cru::new(&io);
        init_clocks_and_reset(&cru, Crypto0).unwrap();
        assert_eq!(io.writes(), [
            (CRU_BASE + 0x31C, 0x0080_0000),
            (CRU_BASE + 0x360, 0x0020_0000),
            (CRU_BASE + 0x360, 0x0040_0000),
            (CRU_BASE + 0x428, 0x4000_4000),
            (CRU_BASE + 0x428, 0x8000_8000),
            (CRU_BASE + 0x42C, 0x0020_0020),
            (CRU_BASE + 0x428, 0x4000_0000),
            (CRU_BASE + 0x428, 0x8000_0000),
            (CRU_BASE + 0x42C, 0x0020_0000),
        ]);
        let elapsed = io.now_us();
        assert!(elapsed > 0);
        io.clear_writes();
        init_clocks_and_reset(&cru, Crypto1).unwrap();
        assert_eq!(io.writes(), [
            (CRU_BASE + 0x31C, 0x0100_0000),
            (CRU_BASE + 0x360, 0x4000_0000),
            (CRU_BASE + 0x360, 0x8000_0000),
            (CRU_BASE + 0x42C, 0x0100_0100),
            (CRU_BASE + 0x42C, 0x0200_0200),
            (CRU_BASE + 0x42C, 0x0400_0400),
            (CRU_BASE + 0x42C, 0x0100_0000),
            (CRU_BASE + 0x42C, 0x0200_0000),
            (CRU_BASE + 0x42C, 0x0400_0000),
        ]);
        assert!(io.now_us() > elapsed);
    }

    #[test]
    fn reseed_starts_and_flushes_twice_without_cru_and_packs_the_second_block() {
        let io = generator();
        let words = Rk3399Trng::new(&io, Crypto1).read_seed_words().unwrap();
        assert_eq!(words, [0x2_0000_0001, 0x4_0000_0003, 0x6_0000_0005, 0x8000_0008_0000_0007]);
        assert_eq!(io.writes(), [
            (0xFF8B_8200, 0x0001_00C8),
            (0xFF8B_8008, 0x0100_0100),
            (0xFF8B_8008, 0x0200_0200),
            (0xFF8B_8008, 0x0100_0100),
            (0xFF8B_8008, 0x0200_0200),
            (0xFF8B_8200, 0),
        ]);
    }

    #[test]
    fn rejects_zero_period_and_unavailable_readback_before_start() {
        let io = generator();
        assert_eq!(probe_and_sample(&io, Crypto0, 0), Err(TrngError::InvalidPeriod));
        assert!(io.writes().is_empty());
        for value in [0, u32::MAX] {
            io.dev.borrow_mut().blocked = Some((0xFF8B_0200, value));
            assert_eq!(probe_and_sample(&io, Crypto0, 500), Err(TrngError::Unavailable));
            assert_eq!(io.writes(), [(0xFF8B_0200, 0x0001_01F4), (0xFF8B_0200, 0)]);
            io.clear_writes();
        }
    }

    #[test]
    fn timeout_in_either_cycle_stops_oscillator_within_irq_budget() {
        for waits in [[u32::MAX, 0], [900, u32::MAX]] {
            let io = generator();
            io.dev.borrow_mut().busy_reads = waits;
            let mut rng = FastKeyErasureRng::new();
            assert_eq!(Rk3399Trng::new(&io, Crypto0).mix_hardware_seed(&mut rng), Err(TrngError::Timeout));
            assert!(!rng.is_cryptographic());
            assert!(io.now_us() <= 5_000);
            assert_eq!(io.get(0xFF8B_0200), 0);
        }
        let io = generator();
        io.dev.borrow_mut().busy_reads[0] = u32::MAX;
        assert_eq!(probe_instance(&io, Crypto1), Err(TrngError::Timeout));
        assert_eq!(io.get(0xFF8B_8200), 0);
    }

    #[test]
    fn constant_or_repeated_blocks_never_credit_entropy() {
        for bad in [[0; 8], [u32::MAX; 8], [0xABCD_1234; 8], FIRST] {
            for blocks in [[FIRST, bad], [bad, FIRST]] {
                let io = generator();
                io.dev.borrow_mut().blocks = blocks;
                let mut rng = FastKeyErasureRng::new();
                let trng = Rk3399Trng::new(&io, Crypto1);
                assert_eq!(trng.mix_hardware_seed(&mut rng), Err(TrngError::Unhealthy));
                assert!(!rng.is_cryptographic());
                assert_eq!(io.dev.borrow().starts, 2);
                assert_eq!(io.get(0xFF8B_8200), 0);
            }
        }
    }

    #[test]
    fn probe_prefers_crypto1_and_falls_back_to_crypto0() {
        let io = generator();
        assert_eq!(probe(&io), Some(Crypto1));
        assert_eq!(io.writes_to(CRU_BASE + 0x31C), [0x0100_0000]);
        assert_eq!(io.dev.borrow().starts, 2);
        let io = generator();
        io.dev.borrow_mut().blocked = Some((0xFF8B_8200, 0));
        assert_eq!(probe(&io), Some(Crypto0));
        assert_eq!(io.writes_to(CRU_BASE + 0x31C), [0x0100_0000, 0x0080_0000]);
        assert!(io.writes_to(0xFF8B_8008).is_empty());
        assert_eq!(io.writes_to(0xFF8B_0200), [0x0001_00C8, 0]);
        assert_eq!(io.dev.borrow().starts, 2);
    }

    #[test]
    fn only_a_fresh_healthy_draw_enables_crypto() {
        let io = generator();
        let inst = probe(&io).unwrap();
        let trng = Rk3399Trng::new(&io, inst);
        let mut rng = FastKeyErasureRng::new();
        io.dev.borrow_mut().blocked = Some((0xFF8B_8200, u32::MAX));
        assert_eq!(trng.mix_hardware_seed(&mut rng), Err(TrngError::Unavailable));
        assert!(!rng.is_cryptographic());
        io.dev.borrow_mut().blocked = None;
        io.dev.borrow_mut().starts = 0;
        io.clear_writes();
        trng.mix_hardware_seed(&mut rng).unwrap();
        assert!(rng.is_cryptographic());
        assert_eq!(io.dev.borrow().starts, 2);
        assert!(io.writes_to(CRU_BASE + 0x31C).is_empty());
    }
}
