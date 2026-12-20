//! RFC 6525. A single request can be in flight in each direction.

use super::assoc::{Association, Cookie, MAX_RETRANS};
use super::chunk::{packet, Chunk};
use super::pr_sctp::*;
use super::{RetryTimer, SctpRichEvent};
use std::collections::{BTreeSet, VecDeque};

#[derive(Clone, Copy)]
enum Change {
    Reset(u16),
    Add(u16),
}

struct Request {
    change: Change,
    body: Vec<u8>,
    timer: RetryTimer,
    in_progress: bool,
}

pub(super) struct Reconfig {
    local_seq: u32,
    peer_seq: u32,
    // Include the in-flight change until the peer responds, so repeated
    // closes coalesce and new data waits for a definitive SSN.
    resets: BTreeSet<u16>,
    additions: u16,
    flight: Option<Request>,
    last_result: Option<u32>,
}

impl Reconfig {
    pub fn new(c: Cookie) -> Self {
        Self {
            local_seq: c.local_tsn, peer_seq: c.peer_tsn,
            resets: BTreeSet::new(), additions: 0, flight: None,
            last_result: None,
        }
    }

    pub fn resetting(&self, stream: u16) -> bool {
        self.resets.contains(&stream)
    }

    pub fn reset(&mut self, stream: u16) {
        self.resets.insert(stream);
    }

    pub fn reset_done(&mut self) -> Vec<u8> {
        self.last_result = Some(RECONFIG_RESULT_SUCCESS_PERFORMED);
        encode_reconfig_response(self.peer_seq.wrapping_sub(1), RECONFIG_RESULT_SUCCESS_PERFORMED)
    }

    pub fn add(&mut self, outbound: u16, count: u16) -> bool {
        if count == 0 || count > u16::MAX - outbound - self.additions {
            return false;
        }
        self.additions += count;
        true
    }
}

impl Association {
    fn ready_change(&self) -> Option<Change> {
        let r = &self.reconfig;
        if r.additions != 0 {
            return Some(Change::Add(r.additions));
        }
        let stream = *r.resets.first()?;
        (self.tx.buffered_for_stream(stream) == 0).then_some(Change::Reset(stream))
    }

    pub fn reconfig_deadline(&self) -> Option<u64> {
        if let Some(req) = &self.reconfig.flight {
            return Some(req.timer.deadline());
        }
        self.ready_change().map(|_| 0)
    }

    pub fn transmit_reconfig(&mut self, now: u64) -> Option<Vec<u8>> {
        if self.reconfig.flight.is_none() {
            let change = self.ready_change()?;
            let r = &mut self.reconfig;
            let body = match change {
                Change::Reset(stream) => encode_reconfig_outgoing_reset(
                    r.local_seq, r.peer_seq.wrapping_sub(1), self.tx.last_assigned_tsn(), &[stream],
                ),
                Change::Add(count) => encode_reconfig_add_outgoing(r.local_seq, count),
            };
            r.flight = Some(Request { change, body, timer: RetryTimer::default(), in_progress: false });
        }
        let req = self.reconfig.flight.as_mut()?;
        let retry = req.timer.sent_at.is_some();
        if !req.timer.due(now, self.tx.rto) {
            return None;
        }
        if retry && !req.in_progress {
            self.tx.errors += 1;
            if self.tx.errors > MAX_RETRANS {
                return None;
            }
        }
        let c = self.cookie;
        Some(packet(c.local_port, c.peer_port, c.peer_tag, &[Chunk::ReConfig(&req.body)]))
    }

    fn reconfig_response(&mut self, seq: u32, result: u32, now: u64) {
        let r = &mut self.reconfig;
        if seq != r.local_seq {
            return;
        }
        let Some(req) = r.flight.as_mut() else { return };
        if result == RECONFIG_RESULT_IN_PROGRESS {
            req.timer.sent_at = Some(now);
            req.in_progress = true;
        } else {
            let success = result <= RECONFIG_RESULT_SUCCESS_PERFORMED;
            match req.change {
                Change::Reset(stream) => {
                    if success { self.tx.reset_stream(stream); }
                    r.resets.remove(&stream);
                }
                Change::Add(count) => {
                    if success { self.tx.outbound += count; }
                    r.additions -= count;
                }
            }
            r.local_seq = r.local_seq.wrapping_add(1);
            r.flight = None;
        }
        self.acknowledged(now);
    }

    pub fn receive_reconfig(&mut self, params: Vec<ReConfigParam>, now: u64, rich: &mut VecDeque<SctpRichEvent>) -> Vec<u8> {
        let mut reply = Vec::new();
        for param in params {
            let seq = match param {
                ReConfigParam::Response { resp_seq, result } => {
                    self.reconfig_response(resp_seq, result, now);
                    continue;
                }
                ReConfigParam::OutgoingSsnReset { req_seq, .. }
                | ReConfigParam::AddOutgoingStreams { req_seq, .. } => req_seq,
            };
            let r = &self.reconfig;
            let result = if seq == r.peer_seq.wrapping_sub(1) {
                // A lost response must not reset a reused stream or add the same streams twice.
                r.last_result.unwrap_or(RECONFIG_RESULT_BAD_SEQUENCE)
            } else if seq != r.peer_seq || r.last_result == Some(RECONFIG_RESULT_IN_PROGRESS) {
                RECONFIG_RESULT_BAD_SEQUENCE
            } else {
                let result = match param {
                    ReConfigParam::OutgoingSsnReset { resp_seq, last_tsn, streams, .. } => {
                        self.reconfig_response(resp_seq, RECONFIG_RESULT_SUCCESS_PERFORMED, now);
                        self.rx.request_reset(last_tsn, streams, rich)
                    }
                    ReConfigParam::AddOutgoingStreams { count, .. } => {
                        if let Some(n) = self.rx.inbound.checked_add(count).filter(|_| count != 0) {
                            self.rx.inbound = n;
                            RECONFIG_RESULT_SUCCESS_PERFORMED
                        } else {
                            RECONFIG_RESULT_DENIED
                        }
                    }
                    ReConfigParam::Response { .. } => unreachable!(),
                };
                self.reconfig.peer_seq = seq.wrapping_add(1);
                self.reconfig.last_result = Some(result);
                result
            };
            reply.extend(encode_reconfig_response(seq, result));
        }
        reply
    }
}
