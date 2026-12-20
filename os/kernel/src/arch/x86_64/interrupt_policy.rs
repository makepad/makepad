//! TSS slots are one-based in an interrupt gate. Zero would push onto the interrupted stack.
#![forbid(unsafe_code)]

pub const DF: u8 = 1;
pub const NMI: u8 = 2;
pub const MC: u8 = 3;
pub const FAULT: u8 = 4;
pub const IRQ: u8 = 5;

pub const fn ist(vector: u8) -> u8 {
    match vector {
        8 => DF,
        2 => NMI,
        18 => MC,
        0..=31 => FAULT,
        _ => IRQ,
    }
}

/// MADT polarity and trigger are two-bit fields. Reserved encodings stay masked.
pub fn redirection(flags: u16, sci: bool) -> Option<u32> {
    let flag = |bits| match bits {
        0 => Some(sci),
        1 => Some(false),
        3 => Some(true),
        _ => None,
    };
    let low = flag(flags & 3)?;
    let level = flag((flags >> 2) & 3)?;
    Some((u32::from(low) << 13) | (u32::from(level) << 15))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idt_ist_disjoint_nmi_df_pf_test() {
        assert_eq!([ist(8), ist(2), ist(18), ist(14), ist(13)], [1, 2, 3, 4, 4]);
        for v in 0..=255 {
            if !matches!(v, 2 | 8 | 18) {
                assert_eq!(ist(v), if v < 32 { 4 } else { 5 });
            }
        }
    }

    #[test]
    fn madt_override_and_sci_defaults() {
        assert_eq!(redirection(0, false), Some(0));
        assert_eq!(redirection(0, true), Some(0xa000));
        assert_eq!(redirection(0xd, true), Some(0x8000));
        assert_eq!(redirection(7, false), Some(0x2000));
        assert_eq!(redirection(2, false), None);
        assert_eq!(redirection(8, true), None);
    }
}
