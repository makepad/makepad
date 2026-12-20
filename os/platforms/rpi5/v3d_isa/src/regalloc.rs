//! Linear scan over inclusive virtual register lifetimes.
use alloc::{string::String, vec, vec::Vec};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Interval {
    pub start: usize,
    pub end: usize,
}

#[derive(Debug)]
pub struct Allocation {
    /// Physical register for each interval, in the caller's order.
    pub registers: Vec<u8>,
    pub threads: u8,
}

/// `implicit` names instruction positions that clobber rf0. Use the same
/// positions for both halves of a pipelined varying read, including the fadd.
/// `reserved` can pin entry payloads or scratch registers for the whole stage.
pub fn allocate(intervals: &[Interval], implicit: &[usize], reserved: u64) -> Result<Allocation, String> {
    let mut order: Vec<_> = (0..intervals.len()).collect();
    order.sort_unstable_by_key(|&i| (intervals[i].start, i));
    let mut implicit = implicit.to_vec();
    implicit.sort_unstable();
    let mut registers = vec![0; intervals.len()];
    let mut ends = [0; 64];
    let mut busy = 0u64;
    let mut threads = 4;
    for i in order {
        let Interval { start, end } = intervals[i];
        if start > end {
            return Err("reversed live interval".into());
        }
        let mut active = busy;
        while active != 0 {
            let r = active.trailing_zeros() as usize;
            if ends[r] < start {
                busy &= !(1 << r);
            }
            active &= active - 1;
        }
        let mut free = !(busy | reserved);
        if implicit.get(implicit.partition_point(|&p| p < start)).is_some_and(|&p| p <= end) {
            free &= !1;
        }
        let candidates = [free & 0xffff_fff0, free & 14, free & 1, free >> 32 << 32];
        let Some(set) = candidates.into_iter().find(|&set| set != 0) else {
            return Err(alloc::format!("QPU register pressure exceeds the available RF at {start}"));
        };
        let r = set.trailing_zeros() as u8;
        if r >= 32 {
            threads = 2;
        }
        registers[i] = r;
        ends[r as usize] = end;
        busy |= 1 << r;
    }
    Ok(Allocation { registers, threads })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varying_clobber_changes_occupancy() {
        let intervals = [Interval { start: 0, end: 4 }; 64];
        let full = allocate(&intervals[..32], &[], 0).unwrap();
        assert_eq!((full.threads, full.registers[0], full.registers[31]), (4, 4, 0));
        let across = allocate(&intervals[..32], &[2], 0).unwrap();
        assert_eq!(across.threads, 2);
        assert!(!across.registers.contains(&0));
        assert_eq!(allocate(&intervals, &[5], 0).unwrap().registers[63], 63);
        assert!(allocate(&intervals, &[2], 0).is_err());
    }
}
