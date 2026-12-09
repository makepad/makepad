use super::{crypto::PacketKeys, recovery::MTU, streams::Reassembly, wire::Frame};
use std::collections::{BTreeMap, VecDeque};
#[derive(Default)]
pub(super) struct Space {
    pub(super) keys: Option<(PacketKeys, PacketKeys)>,
    pub(super) next_expected: u64,
    pub(super) received: BTreeMap<u64, u64>,
    ignored_before: u64,
    pub(super) ack: bool,
    pub(super) pending: VecDeque<Frame>,
    pub(super) crypto: Reassembly,
    pub(super) handshake_buf: Vec<u8>,
    pub(super) tx_offset: u64,
}
impl Space {
    pub(super) fn record(&mut self, pn: u64) -> bool {
        if pn < self.ignored_before {
            return false;
        }
        let mut start = pn;
        let mut end = pn;
        if let Some((&a, &b)) = self.received.range(..=pn).next_back() {
            if pn <= b {
                return false;
            }
            if b + 1 == pn {
                start = a;
                self.received.remove(&a);
            }
        }
        if let Some(b) = self.received.remove(&(pn + 1)) {
            end = b;
        }
        self.received.insert(start, end);
        // Old ranges that no longer fit an ACK are discarded together with a
        // replay watermark. Reliable data in a lost range gets a fresh number.
        if self.received.len() > (MTU - 160) / 16 {
            let (_, end) = self.received.pop_first().unwrap();
            self.ignored_before = end + 1;
        }
        self.next_expected = self.next_expected.max(pn + 1);
        true
    }
    pub(super) fn acknowledgment(&self) -> Frame {
        // Even maximum-width gap and range integers fit in one minimum-MTU packet.
        Frame::Ack {
            delay: 0,
            ecn: None,
            ranges: self.received.iter().rev().take((MTU - 160) / 16).map(|(&a, &b)| (a, b)).collect(),
        }
    }
}
