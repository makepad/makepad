//! The `ESR_EL2` syndrome of a data abort the VMM emulates as MMIO.

/// A scalar load or store from a lower EL, as its data abort syndrome describes it.
#[derive(Debug, PartialEq, Eq)]
pub struct Mmio {
    pub size: usize,
    pub rt: u32,
    pub write: bool,
    signed: bool,
    wide: bool,
}

impl Mmio {
    /// ESR_EL2, data abort from a lower EL. Table walks and cache
    /// operations have no scalar register transfer to emulate.
    pub fn decode(esr: u64) -> Option<Self> {
        let invalid = (1 << 10) | (1 << 8) | (1 << 7); // FnV, CM, S1PTW
        if esr >> 26 & 63 != 0x24 || esr & (1 << 24) == 0 || esr & invalid != 0 {
            return None;
        }
        Some(Self {
            size: 1 << (esr >> 22 & 3),
            rt: (esr >> 16 & 31) as u32,
            write: esr & (1 << 6) != 0,
            signed: esr & (1 << 21) != 0,
            wide: esr & (1 << 15) != 0,
        })
    }

    /// The register value a load writes (sign or zero extended to its width), or the bytes a
    /// store writes.
    pub fn transfer(&self, value: u64) -> u64 {
        let shift = 64 - self.size * 8;
        let bits = value << shift;
        let result = if self.signed && !self.write {
            ((bits as i64) >> shift) as u64
        } else {
            bits >> shift
        };
        if self.write || self.wide { result } else { result as u32 as u64 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn esr_data_abort_transfer_width_and_register() {
        let abort = 0x24 << 26;
        assert!(Mmio::decode(abort).is_none());
        let valid = abort | (1 << 24);
        assert!(Mmio::decode(valid | (1 << 7)).is_none());
        let store = Mmio::decode(valid | (2 << 22) | (19 << 16) | (1 << 6)).unwrap();
        assert_eq!((store.write, store.size, store.rt), (true, 4, 19));
        assert_eq!(store.transfer(0xab_cd00_1234), 0xcd00_1234);
        let signed = valid | (1 << 21);
        assert_eq!(Mmio::decode(signed).unwrap().transfer(0x80), 0xffff_ff80);
        assert_eq!(Mmio::decode(signed | (1 << 15)).unwrap().transfer(0x80), u64::MAX - 127);
        let read = Mmio::decode(valid | (3 << 22) | (31 << 16) | (1 << 15)).unwrap();
        assert_eq!((read.write, read.size, read.rt), (false, 8, 31));
        assert_eq!(read.transfer(u64::MAX), u64::MAX);
    }
}
