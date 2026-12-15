//! FNV-1a 64: a small hash that is the same in every build and process, for keys that outlive
//! one (cache files, a packaged shader's name).

pub const OFFSET: u64 = 0xcbf29ce484222325;

/// FNV-1a over `bytes`, continuing from `hash` ([`OFFSET`] to start).
pub fn fnv1a(mut hash: u64, bytes: &[u8]) -> u64 {
    for byte in bytes {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}
