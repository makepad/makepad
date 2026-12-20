//! Intel VT-d DMAR hardware definitions. The caller verifies the ACPI checksum.
#![forbid(unsafe_code)]

pub const GSTS: u32 = 0x1c;
const TRANSLATION_ENABLED: u32 = 1 << 31;

/// Require a readable, inactive status for every DRHD, including units with
/// device-specific scopes. A malformed tail invalidates the entire result.
pub fn identity_dma(table: &[u8], mut status: impl FnMut(u64, u32) -> Option<u32>) -> bool {
    let Some(mut records) = table.get(48..) else { return false };
    let mut found = false;
    while !records.is_empty() {
        let [lo, hi, len_lo, len_hi, ..] = *records else { return false };
        let len = usize::from(u16::from_le_bytes([len_lo, len_hi]));
        if len < 4 || len > records.len() {
            return false;
        }
        if u16::from_le_bytes([lo, hi]) == 0 {
            let Some(bytes) = records[..len].get(8..16) else { return false };
            let mut addr = [0; 8];
            addr.copy_from_slice(bytes);
            let base = u64::from_le_bytes(addr);
            if base == 0 || base & 4095 != 0 {
                return false;
            }
            if !status(base, GSTS).is_some_and(|s| s & TRANSLATION_ENABLED == 0) {
                return false;
            }
            found = true;
        }
        records = &records[len..];
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dmar_requires_all_units_off() {
        let mut table = [0; 80];
        for (off, base) in [(48, 0x1000u64), (64, 0x1_0000_2000)] {
            table[off + 2] = 16;
            table[off + 8..off + 16].copy_from_slice(&base.to_le_bytes());
        }
        assert!(identity_dma(&table, |_, reg| (reg == 0x1c).then_some(0)));
        assert!(!identity_dma(&table, |base, _| Some(if base > u32::MAX as u64 { 1 << 31 } else { 0 })));
        assert!(!identity_dma(&table, |_, _| None));
        assert!(!identity_dma(&table[..79], |_, _| Some(0)));
        table[66] = 0;
        assert!(!identity_dma(&table, |_, _| Some(0)));
    }
}
