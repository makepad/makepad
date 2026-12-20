//! Allocation-free kernel randomness. Only hardware entropy credited by
//! the caller can enable cryptographic draws. Timers get zero credit.
#![forbid(unsafe_code)]

use crate::{aead::{chacha20_block, wipe_bytes}, ota::Sha256};

pub struct FastKeyErasureRng {
    key: [u8; 32],
    reseed_count: u64,
    hw_entropy_bits: u32,
    bytes_since_reseed: usize,
}

impl FastKeyErasureRng {
    pub const fn new() -> Self {
        Self { key: [0; 32], reseed_count: 0, hw_entropy_bits: 0, bytes_since_reseed: 0 }
    }

    /// The caller is responsible for clearing its seed after mixing.
    pub fn mix_seed(&mut self, domain: &[u8], seed: &[u8], hw_bits: u32) {
        let mut next = Sha256::digest_secret(&[domain, &self.key, seed]);
        self.key.copy_from_slice(&next);
        wipe_bytes(&mut next);
        self.reseed_count = self.reseed_count.saturating_add(1);
        self.hw_entropy_bits = self.hw_entropy_bits.saturating_add(hw_bits);
        self.bytes_since_reseed = 0;
    }

    /// Commit only a full 256-bit sample. Each hardware reader bounds its own retries.
    pub fn mix_hardware_seed(&mut self, domain: &[u8], mut word: impl FnMut() -> Option<u64>) -> bool {
        let mut seed = [0; 32];
        for dst in seed.as_chunks_mut::<8>().0 {
            let Some(value) = word() else {
                wipe_bytes(&mut seed);
                return false;
            };
            *dst = value.to_le_bytes();
        }
        self.mix_seed(domain, &seed, 256);
        wipe_bytes(&mut seed);
        true
    }

    pub fn is_cryptographic(&self) -> bool {
        self.hw_entropy_bits >= 256
    }

    pub fn needs_reseed(&self) -> bool {
        self.bytes_since_reseed >= 1 << 20
    }

    /// Leave the destination and generator untouched until hardware-seeded.
    pub fn try_fill_crypto(&mut self, dst: &mut [u8]) -> bool {
        if !self.is_cryptographic() {
            return false;
        }
        self.fill_bytes(dst);
        true
    }

    /// Unconditionally draw bytes, even before hardware entropy is available.
    /// Each key gets a single stream with a fixed nonce. Reserve the first
    /// 32 bytes for the next key before exposing any output, even on empty draws.
    pub fn fill_bytes(&mut self, mut dst: &mut [u8]) {
        self.bytes_since_reseed = self.bytes_since_reseed.saturating_add(dst.len());
        loop {
            let mut key = self.key;
            for counter in 0..=u32::MAX {
                let mut block = chacha20_block(&key, counter, &[0; 12]);
                let output = if counter == 0 {
                    self.key.copy_from_slice(&block[..32]);
                    &block[32..]
                } else {
                    &block[..]
                };
                let n = dst.len().min(output.len());
                dst[..n].copy_from_slice(&output[..n]);
                wipe_bytes(&mut block);
                dst = &mut dst[n..];
                if dst.is_empty() {
                    break;
                }
            }
            wipe_bytes(&mut key);
            if dst.is_empty() {
                return;
            }
            // A draw exceeding the 32-bit block counter continues with a fresh key.
        }
    }
}

impl Default for FastKeyErasureRng {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for FastKeyErasureRng {
    fn drop(&mut self) {
        wipe_bytes(&mut self.key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crypto_draws_wait_for_256_hardware_bits() {
        let mut rng = FastKeyErasureRng::new();
        let mut dst = [0x5a; 64];
        for bits in [0, 127, 128] {
            let key = rng.key;
            assert!(!rng.try_fill_crypto(&mut dst));
            assert!(!rng.try_fill_crypto(&mut []));
            assert_eq!(dst, [0x5a; 64]);
            assert_eq!(rng.key, key);
            assert_eq!(rng.bytes_since_reseed, 0);
            rng.mix_seed(b"test", &[0x77; 32], bits);
        }
        assert_eq!(rng.hw_entropy_bits, 255);
        assert!(!rng.try_fill_crypto(&mut dst));
        assert_eq!(dst, [0x5a; 64]);
        rng.mix_seed(b"test", &[1], 1);
        assert!(rng.try_fill_crypto(&mut dst));
        assert_ne!(dst, [0x5a; 64]);
        rng.mix_seed(b"time", &[0; 8], 0);
        assert!(rng.try_fill_crypto(&mut dst));
        rng.mix_seed(b"test", &[0x99; 32], u32::MAX);
        assert_eq!(rng.hw_entropy_bits, u32::MAX);
        assert!(rng.is_cryptographic());
    }

    #[test]
    fn hardware_seed_is_all_or_nothing() {
        let mut rng = FastKeyErasureRng::new();
        rng.fill_bytes(&mut [0; 11]);
        let key = rng.key;
        let mut partial = 1..=3;
        assert!(!rng.mix_hardware_seed(b"hw", || partial.next()));
        assert_eq!(rng.key, key);
        assert_eq!((rng.hw_entropy_bits, rng.reseed_count, rng.bytes_since_reseed), (0, 0, 11));

        let mut words = 1..=4;
        assert!(rng.mix_hardware_seed(b"hw", || words.next()));
        assert_eq!((rng.hw_entropy_bits, rng.reseed_count, rng.bytes_since_reseed), (256, 1, 0));
        let seed = [1u64, 2, 3, 4].map(u64::to_le_bytes);
        assert_eq!(rng.key, Sha256::digest(&[b"hw".as_slice(), &key, seed.as_flattened()].concat()));
    }

    #[test]
    fn seed_and_output_match_sha256_and_chacha20_blocks() {
        let mut rng = FastKeyErasureRng::new();
        rng.mix_seed(b"domain", &[0xb5; 32], 256);
        let key = Sha256::digest(&[b"domain".as_slice(), &[0; 32], &[0xb5; 32]].concat());
        assert_eq!(rng.key, key);
        let first = chacha20_block(&key, 0, &[0; 12]);
        let second = chacha20_block(&key, 1, &[0; 12]);
        let third = chacha20_block(&key, 2, &[0; 12]);
        let mut dst = [0; 113];
        assert!(rng.try_fill_crypto(&mut dst));
        assert_eq!(rng.key, first[..32]);
        assert_eq!(dst[..32], first[32..]);
        assert_eq!(dst[32..96], second);
        assert_eq!(dst[96..], third[..17]);
    }

    #[test]
    fn every_draw_immediately_replaces_the_key() {
        for len in [0, 1, 31, 32, 33, 64, 4096] {
            let mut rng = FastKeyErasureRng::new();
            rng.mix_seed(b"test", &[0x42; 32], 256);
            let mut previous = std::vec![0; len];
            for draw in 0..2 {
                let key = rng.key;
                let first = chacha20_block(&key, 0, &[0; 12]);
                let mut dst = std::vec![0; len];
                assert!(rng.try_fill_crypto(&mut dst));
                assert_ne!(rng.key, key);
                assert_eq!(rng.key, first[..32]);
                if draw == 1 && len != 0 {
                    assert_ne!(dst, previous);
                }
                previous = dst;
            }
            assert_eq!(rng.bytes_since_reseed, 2 * len);
        }
    }

    #[test]
    fn timer_only_output_spreads_bytes_but_never_gets_credit() {
        let mut rng = FastKeyErasureRng::new();
        rng.mix_seed(b"time", &[1; 8], 0);
        let mut dst = [0; 4096];
        rng.fill_bytes(&mut dst);
        let mut seen = [false; 256];
        for b in dst {
            seen[b as usize] = true;
        }
        assert!(seen.iter().filter(|s| **s).count() > 200);
        assert!(!rng.is_cryptographic());
    }

    #[test]
    fn reseed_trigger_counts_bytes_and_resets() {
        let mut rng = FastKeyErasureRng::new();
        rng.bytes_since_reseed = (1 << 20) - 1;
        rng.fill_bytes(&mut []);
        assert!(!rng.needs_reseed());
        rng.fill_bytes(&mut [0]);
        assert!(rng.needs_reseed());
        rng.fill_bytes(&mut [0; 32]);
        assert!(rng.needs_reseed());
        rng.mix_seed(b"test", &[0; 32], 256);
        assert_eq!((rng.bytes_since_reseed, rng.reseed_count), (0, 1));
        assert!(!rng.needs_reseed());
    }
}
