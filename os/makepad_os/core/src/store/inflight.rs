//! A bounded directory of cluster fills. Callers serialize claims and releases.
#![forbid(unsafe_code)]

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Claim {
    Owner(usize),
    Wait { slot: usize, word: u32 },
    Full,
}

#[derive(Clone, Copy, Debug)]
struct Slot {
    seq: u64,
    start: u64,
    len: u64, // Zero denotes a free slot.
}

pub struct InflightTable<const N: usize> {
    slots: [Slot; N],
    words: [u32; N],
}

impl<const N: usize> InflightTable<N> {
    pub const fn new() -> Self {
        Self {
            slots: [Slot { seq: 0, start: 0, len: 0 }; N],
            words: [0; N],
        }
    }

    pub fn claim(&mut self, seq: u64, cluster_va: u64) -> Claim {
        self.claim_span(seq, cluster_va, 1)
    }

    /// An owner publishes into one VA mapping (seq). A waiter replans after release,
    /// including when just the readahead portion of its request overlapped the owner.
    pub fn claim_span(&mut self, seq: u64, start: u64, len: u64) -> Claim {
        assert!(len != 0);
        if let Some(i) = self.slots.iter().position(|s| s.seq == seq &&
            start.saturating_sub(s.start) < s.len && s.start.saturating_sub(start) < len) {
            return Claim::Wait { slot: i, word: self.words[i] };
        }
        let Some(i) = self.slots.iter().position(|s| s.len == 0) else { return Claim::Full };
        self.slots[i] = Slot { seq, start, len };
        Claim::Owner(i)
    }

    pub fn release(&mut self, slot: usize) -> u32 {
        self.slots[slot].len = 0;
        self.words[slot] = self.words[slot].wrapping_add(1);
        self.words[slot]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlapping_variable_size_spans_wait() {
        let mut table = InflightTable::<3>::new();
        let start = 64 << 10;
        let len = 256 << 10;
        assert_eq!(table.claim_span(1, start, len), Claim::Owner(0));
        let waiting = Claim::Wait { slot: 0, word: 0 };
        assert_eq!(table.claim_span(1, start + (128 << 10), 4096), waiting);
        assert_eq!(table.claim_span(1, start - 4096, 8192), waiting);
        assert_eq!(table.claim_span(1, start - 4096, len + 8192), waiting);
        assert_eq!(table.claim_span(1, start + len, 4096), Claim::Owner(1));
        assert_eq!(table.claim_span(2, start, len), Claim::Owner(2));
        table.release(0);
        assert_eq!(table.claim_span(1, start + 4096, 4096), Claim::Owner(0));
    }

    #[test]
    fn second_claim_same_key_waits() {
        let mut table = InflightTable::<2>::new();
        assert_eq!(table.claim(1, 0), Claim::Owner(0));
        assert_eq!(table.claim(1, 4096), Claim::Owner(1));
        table.release(0);
        assert_eq!(table.claim(1, 4096), Claim::Wait { slot: 1, word: 0 });
    }

    #[test]
    fn release_bumps_word_and_frees() {
        let mut table = InflightTable::<1>::new();
        assert_eq!(table.claim(1, 0), Claim::Owner(0));
        assert_eq!(table.release(0), 1);
        assert_eq!(table.claim(1, 0), Claim::Owner(0));
        assert_eq!(table.claim(1, 0), Claim::Wait { slot: 0, word: 1 });
    }

    #[test]
    fn full_table_is_untracked() {
        let mut table = InflightTable::<1>::new();
        assert_eq!(table.claim(1, 0), Claim::Owner(0));
        assert_eq!(table.claim(1, 4096), Claim::Full);
        assert_eq!(table.claim(1, 0), Claim::Wait { slot: 0, word: 0 });
    }

    #[test]
    fn different_seq_same_va_independent() {
        let mut table = InflightTable::<2>::new();
        assert_eq!(table.claim(1, 0), Claim::Owner(0));
        assert_eq!(table.claim(2, 0), Claim::Owner(1));
    }

    #[test]
    fn stale_word_after_reuse_returns_immediately() {
        let mut table = InflightTable::<1>::new();
        assert_eq!(table.claim(1, 0), Claim::Owner(0));
        let Claim::Wait { slot, word } = table.claim(1, 0) else { panic!("expected waiter") };
        let published = table.release(slot);
        assert_eq!(table.claim(2, 0), Claim::Owner(slot));
        assert_ne!(word, published, "late futex waiter must observe a mismatch");
        assert_eq!(table.claim(2, 0), Claim::Wait { slot, word: published });
    }
}
