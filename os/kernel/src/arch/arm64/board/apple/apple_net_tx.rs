//! One outstanding PAL frame, owned by the polling thread until the NIC accepts it.
#![forbid(unsafe_code)]

use makepad_os_core::net_proto::ETH_MAX_FRAME;

#[derive(Default)]
pub struct Traffic {
    pub elapsed_ns: u64,
    pub polls: u64,
    pub max_gap_ns: u64,
    pub sent: u64,
    pub bytes: u64,
    pub full_batches: u64,
    pub refused: u64,
    pub max_retry_ns: u64,
    pub received: u64,
    pub rx_lost: u64,
}

pub struct RawTx {
    frame: [u8; ETH_MAX_FRAME],
    pending: usize,
    refused_at: Option<u64>,
    start_ns: u64,
    last_ns: u64,
    traffic: Traffic,
}

impl RawTx {
    pub fn new(now_ns: u64) -> Self {
        Self { frame: [0; ETH_MAX_FRAME], pending: 0, refused_at: None, start_ns: now_ns, last_ns: now_ns, traffic: Traffic::default() }
    }

    /// The PAL validates frame lengths before enqueueing. Neither NIC consumes
    /// a refused frame. Yield to RX and retry it first on the next service pass.
    pub fn drain(&mut self, now_ns: u64, budget: usize, mut pop: impl FnMut(&mut [u8]) -> Option<usize>, mut send: impl FnMut(&[u8]) -> bool) {
        let t = &mut self.traffic;
        t.polls += 1;
        t.max_gap_ns = t.max_gap_ns.max(now_ns.saturating_sub(self.last_ns));
        self.last_ns = now_ns;
        if let Some(at) = self.refused_at {
            t.max_retry_ns = t.max_retry_ns.max(now_ns.saturating_sub(at));
        }
        for _ in 0..budget {
            if self.pending == 0 {
                let Some(len) = pop(&mut self.frame) else { return };
                self.pending = len;
            }
            if !send(&self.frame[..self.pending]) {
                self.refused_at.get_or_insert(now_ns);
                t.refused += 1;
                return;
            }
            t.sent += 1;
            t.bytes += self.pending as u64;
            self.pending = 0;
            self.refused_at = None;
        }
        t.full_batches += 1;
    }

    pub fn report(&mut self, received: u64, rx_lost: u64) -> Option<Traffic> {
        self.traffic.received += received;
        self.traffic.rx_lost += rx_lost;
        let elapsed = self.last_ns.saturating_sub(self.start_ns);
        if elapsed < 1_000_000_000 { return None }
        self.start_ns = self.last_ns;
        let mut t = core::mem::take(&mut self.traffic);
        t.elapsed_ns = elapsed;
        (t.sent != 0 || t.refused != 0 || t.rx_lost != 0).then_some(t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_once_per_pass_and_retries_before_dequeueing() {
        let mut tx = RawTx::new(0);
        let mut input = [b"a".as_slice(), b"second", b"3"].into_iter();
        let mut pop = |out: &mut [u8]| {
            let frame = input.next()?;
            out[..frame.len()].copy_from_slice(frame);
            Some(frame.len())
        };
        let mut attempts = 0;
        let mut send = |frame: &[u8]| {
            let expected = [b"a".as_slice(), b"second", b"second", b"second", b"3"];
            assert_eq!(frame, expected[attempts]);
            attempts += 1;
            !matches!(attempts, 2 | 3)
        };
        tx.drain(100, 8, &mut pop, &mut send);
        assert_eq!((tx.pending, tx.traffic.refused), (6, 1));
        assert!(tx.report(2, 0).is_none());
        tx.drain(1_000_000_100, 8, &mut pop, &mut send);
        let first = tx.report(1, 1).unwrap();
        assert_eq!((first.polls, first.sent, first.bytes, first.refused), (2, 1, 1, 2));
        assert_eq!((first.received, first.rx_lost, first.max_gap_ns), (3, 1, 1_000_000_000));
        tx.drain(2_000_000_100, 8, pop, send);
        let next = tx.report(0, 0).unwrap();
        assert_eq!((next.elapsed_ns, next.max_retry_ns), (1_000_000_000, 2_000_000_000));
        assert_eq!((tx.pending, next.sent, next.bytes, next.refused), (0, 2, 7, 0));
        assert_eq!(attempts, 5);
    }

    #[test]
    fn bounded_batch_and_no_idle_logs() {
        let mut tx = RawTx::new(0);
        tx.drain(1_000_000_000, 4, |_| None, |_| panic!());
        assert!(tx.report(0, 0).is_none());
        tx.drain(2_000_000_000, 4, |_| Some(1), |_| true);
        let t = tx.report(0, 0).unwrap();
        assert_eq!((t.sent, t.full_batches, t.polls), (4, 1, 1));
        tx.drain(3_000_000_000, 4, |_| None, |_| panic!());
        assert_eq!(tx.report(2, 1).unwrap().rx_lost, 1);
    }
}
