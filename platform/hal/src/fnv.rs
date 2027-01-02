//! FNV-1a, 64 bit: names content (a cached shader stage, a monitor's EDID, a tray glyph). Not a
//! defence: anyone can make two inputs with one hash, so it never decides what to trust.

/// The hash of no bytes, which every hash starts from.
pub const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;

/// Continues `hash` over `bytes`.
pub fn fnv1a(hash: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(hash, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_the_published_vectors_and_continues() {
        assert_eq!(fnv1a(OFFSET, b""), OFFSET);
        assert_eq!(fnv1a(OFFSET, b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a(OFFSET, b"foobar"), 0x8594_4171_f739_67e8);
        assert_eq!(fnv1a(fnv1a(OFFSET, b"foo"), b"bar"), fnv1a(OFFSET, b"foobar"), "in parts as in one");
    }
}
