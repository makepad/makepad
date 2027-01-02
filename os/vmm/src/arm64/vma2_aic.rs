//! Single-die AIC v1 MMIO model. See `os/docs/hw/apple/aic-and-timers.md`
//! (apple.aic-and-timers). This models the legacy IRQ and IPI interface.
//! Architectural timer and fast-IPI FIQs do not pass through EVENT.
#![forbid(unsafe_code)]

use crate::snapshot::{save_count, SaveState, SnapError, StateReader};
use makepad_os_core::hv::HV_MAX_VCPUS_PER_VM;

const INFO: u64 = 0x0004;
const CONFIG: u64 = 0x0010;
const WHOAMI: u64 = 0x2000;
const EVENT: u64 = 0x2004;
const IPI_SEND: u64 = 0x2008;
const IPI_ACK: u64 = 0x200c;
const IPI_MASK_SET: u64 = 0x2024;
const IPI_MASK_CLR: u64 = 0x2028;
const TARGET: u64 = 0x3000;
const SW_SET: u64 = 0x4000;
const SW_CLR: u64 = 0x4080;
const MASK_SET: u64 = 0x4100;
const MASK_CLR: u64 = 0x4180;
const HW_STATE: u64 = 0x4200;
const LINES: usize = 1024;
const WORDS: usize = LINES / 32;
const IPI_SELF: u32 = 1 << 31;
const IPI_OTHER: u32 = 1;
const IPI_BITS: u32 = IPI_SELF | IPI_OTHER;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Ipi {
    pending: u32,
    masked: u32,
}

crate::snapshot::state_fields!(Ipi { pending, masked });

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Aic {
    enabled: bool,
    target: [u32; LINES],
    hardware: [u32; WORDS],
    software: [u32; WORDS],
    masked: [u32; WORDS],
    ipi: Vec<Ipi>,
}

enum Event {
    Irq(usize),
    Ipi(u32),
}

impl Aic {
    /// IPI_SEND bit 31 is the local doorbell, leaving 31 addressable targets.
    pub fn new(cpus: usize) -> Option<Self> {
        if cpus == 0 || cpus > 31 || cpus > HV_MAX_VCPUS_PER_VM { return None; }
        Some(Self {
            enabled: false,
            target: [0; LINES],
            hardware: [0; WORDS],
            software: [0; WORDS],
            masked: [u32::MAX; WORDS],
            ipi: vec![Ipi { pending: 0, masked: IPI_BITS }; cpus],
        })
    }

    fn cpu_mask(&self) -> u32 {
        (1 << self.ipi.len()) - 1
    }

    /// Drive a physical input independently of the software force bit.
    pub fn set_level(&mut self, line: usize, high: bool) -> bool {
        let Some(word) = self.hardware.get_mut(line / 32) else { return false };
        let bit = 1 << (line % 32);
        if high { *word |= bit; } else { *word &= !bit; }
        true
    }

    /// Stable arbitration for the model. IPIs first, then lowest routed line.
    fn next(&self, cpu: usize) -> Option<Event> {
        if !self.enabled { return None; }
        let ipi = self.ipi.get(cpu)?;
        let ready = ipi.pending & !ipi.masked;
        if ready != 0 { return Some(Event::Ipi(1 << ready.trailing_zeros())); }
        for word in 0..WORDS {
            let mut active = (self.hardware[word] | self.software[word]) & !self.masked[word];
            while active != 0 {
                let line = word * 32 + active.trailing_zeros() as usize;
                if self.target[line] & (1 << cpu) != 0 { return Some(Event::Irq(line)); }
                active &= active - 1;
            }
        }
        None
    }

    /// Level for VCPU_ARM64_VIRQ. Sampling it must never acknowledge an event.
    pub fn pending(&self, cpu: usize) -> bool {
        self.next(cpu).is_some()
    }

    fn acknowledge(&mut self, cpu: usize) -> u32 {
        match self.next(cpu) {
            None => 0,
            Some(Event::Irq(line)) => {
                self.masked[line / 32] |= 1 << (line % 32);
                (1 << 16) | line as u32
            }
            Some(Event::Ipi(bit)) => {
                self.ipi[cpu].masked |= bit;
                (4 << 16) | if bit == IPI_OTHER { 1 } else { 2 }
            }
        }
    }

    /// A 32-bit access relative to the AIC base. Unsupported offsets,
    /// directions, widths and vCPUs have no side effects.
    pub fn mmio(&mut self, cpu: usize, offset: u64, size: usize, write: Option<u64>) -> Option<u64> {
        if cpu >= self.ipi.len() || size != 4 || offset % 4 != 0 { return None; }
        let bits = write.map(|v| v as u32);
        let value = match offset {
            INFO if bits.is_none() => LINES as u32,
            CONFIG => {
                if let Some(v) = bits { self.enabled = v & 1 != 0; }
                u32::from(self.enabled)
            }
            WHOAMI if bits.is_none() => cpu as u32,
            EVENT if bits.is_none() => self.acknowledge(cpu),
            IPI_SEND => {
                let send = bits?;
                let mut targets = send & self.cpu_mask();
                if send & IPI_SELF != 0 { self.ipi[cpu].pending |= IPI_SELF; }
                while targets != 0 {
                    self.ipi[targets.trailing_zeros() as usize].pending |= IPI_OTHER;
                    targets &= targets - 1;
                }
                0
            }
            IPI_ACK => {
                if let Some(v) = bits { self.ipi[cpu].pending &= !v; }
                self.ipi[cpu].pending
            }
            IPI_MASK_SET | IPI_MASK_CLR => {
                let mask = &mut self.ipi[cpu].masked;
                if let Some(v) = bits {
                    if offset == IPI_MASK_SET { *mask |= v & IPI_BITS; } else { *mask &= !v; }
                }
                *mask
            }
            TARGET..SW_SET => {
                let line = ((offset - TARGET) / 4) as usize;
                if let Some(v) = bits { self.target[line] = v & self.cpu_mask(); }
                self.target[line]
            }
            SW_SET..=0x427c => {
                let word = ((offset & 0x7f) / 4) as usize;
                let bank = offset & !0x7f;
                let state = match bank {
                    SW_SET | SW_CLR => &mut self.software[word],
                    MASK_SET | MASK_CLR => &mut self.masked[word],
                    HW_STATE if bits.is_none() => &mut self.hardware[word],
                    _ => return None,
                };
                if let Some(v) = bits {
                    if matches!(bank, SW_SET | MASK_SET) { *state |= v; } else { *state &= !v; }
                }
                *state
            }
            _ => return None,
        };
        Some(u64::from(value))
    }
}

/// The containing VM owns the format version and the number of vCPUs.
/// Restore only the source and routing state, then recompute each IRQ level.
impl SaveState for Aic {
    fn save(&self, out: &mut Vec<u8>) -> Result<(), SnapError> {
        save_count(out, self.ipi.len())?;
        self.enabled.save(out)?;
        self.target.save(out)?;
        self.hardware.save(out)?;
        self.software.save(out)?;
        self.masked.save(out)?;
        for ipi in &self.ipi { ipi.save(out)?; }
        Ok(())
    }

    fn load(&mut self, r: &mut StateReader<'_>) -> Result<(), SnapError> {
        if r.read::<u32>()? as usize != self.ipi.len() { return Err(SnapError::Layout); }
        self.enabled.load(r)?;
        self.target.load(r)?;
        self.hardware.load(r)?;
        self.software.load(r)?;
        self.masked.load(r)?;
        if self.target.iter().any(|t| t & !self.cpu_mask() != 0) { return Err(SnapError::Invalid); }
        for ipi in &mut self.ipi {
            ipi.load(r)?;
            if (ipi.pending | ipi.masked) & !IPI_BITS != 0 { return Err(SnapError::Invalid); }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(aic: &mut Aic, cpu: usize, offset: u64, value: u32) {
        assert!(aic.mmio(cpu, offset, 4, Some(value.into())).is_some());
    }

    fn read(aic: &mut Aic, cpu: usize, offset: u64) -> u32 {
        aic.mmio(cpu, offset, 4, None).unwrap() as u32
    }

    #[test]
    fn event_masks_one_routed_line_until_unmask_and_source_clear() {
        let mut a = Aic::new(2).unwrap();
        assert_eq!(read(&mut a, 0, INFO), 1024);
        assert_eq!(read(&mut a, 1, WHOAMI), 1);
        write(&mut a, 0, TARGET + 4 * 33, 2);
        assert!(a.set_level(33, true));
        assert_eq!(read(&mut a, 0, HW_STATE + 4), 2);
        assert_eq!(read(&mut a, 1, EVENT), 0);
        write(&mut a, 1, MASK_CLR + 4, 2);
        assert!(!a.pending(1));
        write(&mut a, 0, CONFIG, 1);
        assert!(!a.pending(0));
        assert!(a.pending(1));
        assert!(a.pending(1));
        assert_eq!(read(&mut a, 0, EVENT), 0);
        assert_eq!(read(&mut a, 1, EVENT), 0x10021);
        assert_eq!(read(&mut a, 1, EVENT), 0);
        assert_eq!(read(&mut a, 0, MASK_SET + 4), u32::MAX);
        write(&mut a, 0, MASK_CLR + 4, 2);
        assert!(a.pending(1));
        write(&mut a, 0, MASK_SET + 4, 2);
        assert!(!a.pending(1));
        assert!(a.set_level(33, false));
        write(&mut a, 1, MASK_CLR + 4, 2);
        assert!(!a.pending(1));
    }

    #[test]
    fn software_and_hardware_are_independent_and_shared_across_targets() {
        let mut a = Aic::new(2).unwrap();
        write(&mut a, 0, CONFIG, 1);
        write(&mut a, 0, TARGET, 3);
        write(&mut a, 0, TARGET + 4 * 1023, 1);
        write(&mut a, 0, SW_SET, 1);
        write(&mut a, 1, SW_SET + 124, 1 << 31);
        write(&mut a, 0, MASK_CLR, 1);
        write(&mut a, 0, MASK_CLR + 124, 1 << 31);
        assert_eq!(read(&mut a, 0, EVENT), 0x10000);
        assert!(!a.pending(1));
        assert_eq!(read(&mut a, 0, EVENT), 0x103ff);
        assert_eq!(read(&mut a, 1, SW_CLR), 1);
        assert!(a.set_level(0, true));
        write(&mut a, 0, SW_CLR, 1);
        write(&mut a, 1, MASK_CLR, 1);
        assert_eq!(read(&mut a, 1, EVENT), 0x10000);
        assert!(a.set_level(0, false));
        write(&mut a, 0, MASK_CLR, 1);
        assert!(!a.pending(0));
    }

    #[test]
    fn ipis_coalesce_and_require_ack_and_rearm_on_the_target() {
        let mut a = Aic::new(3).unwrap();
        write(&mut a, 0, CONFIG, 1);
        for _ in 0..2 { write(&mut a, 0, IPI_SEND, IPI_SELF | 6); }
        assert!(!a.pending(1));
        for cpu in 0..3 { write(&mut a, cpu, IPI_MASK_CLR, IPI_BITS); }
        assert_eq!(read(&mut a, 0, EVENT), 0x40002);
        assert_eq!(read(&mut a, 1, EVENT), 0x40001);
        assert_eq!(read(&mut a, 1, EVENT), 0);
        write(&mut a, 1, IPI_MASK_CLR, IPI_OTHER);
        assert!(a.pending(1));
        write(&mut a, 1, IPI_ACK, IPI_OTHER);
        assert!(!a.pending(1));
        assert!(a.pending(2));
        write(&mut a, 2, IPI_MASK_SET, IPI_OTHER);
        assert!(!a.pending(2));
        write(&mut a, 0, IPI_SEND, 1);
        write(&mut a, 0, IPI_ACK, IPI_SELF);
        assert_eq!(read(&mut a, 0, EVENT), 0x40001);
        assert_eq!(read(&mut a, 0, IPI_ACK), IPI_OTHER);
    }

    #[test]
    fn snapshot_preserves_masked_pending_and_rejects_bad_topology_or_bits() {
        let mut a = Aic::new(2).unwrap();
        write(&mut a, 0, CONFIG, 1);
        write(&mut a, 1, IPI_SEND, 1);
        write(&mut a, 0, TARGET + 4, 2);
        write(&mut a, 0, MASK_CLR, 2);
        write(&mut a, 1, SW_SET, 8);
        a.set_level(1, true);
        let mut b = Aic::new(2).unwrap();
        crate::snapshot::round_trip(&a, &mut b);
        assert_eq!(a, b);
        assert!(b.pending(1));
        assert!(!b.pending(0));
        write(&mut b, 0, IPI_MASK_CLR, IPI_OTHER);
        assert_eq!(read(&mut b, 0, EVENT), 0x40001);
        let mut bytes = Vec::new();
        a.save(&mut bytes).unwrap();
        assert_eq!(Aic::new(1).unwrap().load(&mut StateReader::new(&bytes)), Err(SnapError::Layout));
        assert_eq!(b.load(&mut StateReader::new(&bytes[..bytes.len() - 1])), Err(SnapError::Truncated));
        *bytes.last_mut().unwrap() |= 2;
        assert_eq!(b.load(&mut StateReader::new(&bytes)), Err(SnapError::Invalid));
    }

    #[test]
    fn invalid_mmio_cannot_consume_an_event_or_index_out_of_bounds() {
        assert!(Aic::new(0).is_none());
        assert!(Aic::new(32).is_none());
        let mut a = Aic::new(1).unwrap();
        write(&mut a, 0, CONFIG, 1);
        write(&mut a, 0, IPI_SEND, IPI_SELF);
        write(&mut a, 0, IPI_MASK_CLR, IPI_SELF);
        let before = a.clone();
        assert!(!a.set_level(1024, true));
        assert!(!a.set_level(usize::MAX, true));
        assert!(!a.pending(usize::MAX));
        for (cpu, offset, width) in [(0, EVENT, 8), (0, EVENT, 2), (0, EVENT + 1, 4), (0, 0x4280, 4), (1, EVENT, 4), (0, u64::MAX - 3, 4)] {
            assert_eq!(a.mmio(cpu, offset, width, None), None);
            assert_eq!(a.mmio(cpu, offset, width, Some(1)), None);
        }
        assert_eq!(a.mmio(0, EVENT, 4, Some(0)), None);
        assert_eq!(a.mmio(0, HW_STATE, 4, Some(0)), None);
        assert_eq!(a, before);
        assert!(a.pending(0));
    }
}
