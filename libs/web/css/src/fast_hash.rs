//! FNV-1a for short selector keys and word-at-a-time mixing for internal indices.
//! Use only for lookup tables where iteration order is immaterial.
use std::hash::{BuildHasherDefault, Hasher};

pub struct FnvHasher(u64);

impl Default for FnvHasher {
    fn default() -> Self {
        Self(0xcbf29ce484222325)
    }
}

impl Hasher for FnvHasher {
    fn finish(&self) -> u64 { self.0 }

    // Rotate between components of a tuple, then spread sequential ids across
    // both the bucket bits and the high bits used for hash table tags.
    fn write_u64(&mut self, value: u64) {
        self.0 = (self.0.rotate_left(5) ^ value).wrapping_mul(0x9e3779b97f4a7c15);
    }
    fn write_u32(&mut self, value: u32) { self.write_u64(value.into()); }
    fn write_usize(&mut self, value: usize) { self.write_u64(value as u64); }
    fn write_isize(&mut self, value: isize) { self.write_usize(value as usize); }

    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x100000001b3);
        }
    }
}

pub(crate) type FastBuildHasher = BuildHasherDefault<FnvHasher>;
pub type FastSet<K> = std::collections::HashSet<K, FastBuildHasher>;
pub type FastMap<K, V> = std::collections::HashMap<K, V, FastBuildHasher>;
