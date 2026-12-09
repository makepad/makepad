//! FNV-1a for the short identifier keys in selector buckets.
use std::hash::{BuildHasherDefault, Hasher};

pub(crate) struct FnvHasher(u64);

impl Default for FnvHasher {
    fn default() -> Self {
        Self(0xcbf29ce484222325)
    }
}

impl Hasher for FnvHasher {
    fn finish(&self) -> u64 { self.0 }

    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x100000001b3);
        }
    }
}

pub(crate) type FastBuildHasher = BuildHasherDefault<FnvHasher>;
pub(crate) type FastMap<K, V> = std::collections::HashMap<K, V, FastBuildHasher>;
