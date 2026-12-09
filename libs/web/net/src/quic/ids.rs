//! Connection IDs for the endpoint's single UDP path. Sequence numbers remain
//! meaningful across reordering of NEW_CONNECTION_ID and RETIRE_CONNECTION_ID.
use super::{invalid, wire::Frame, Result};
use makepad_os_net::crypto::constant_time_eq;
use std::collections::{BTreeMap, VecDeque};

pub(super) struct Ids {
    pub initial_peer: Vec<u8>,
    pub current_peer: Vec<u8>,
    peer_sequence: u64,
    peer: BTreeMap<u64, (Vec<u8>, Option<[u8; 16]>)>,
    retire_before: u64,
    local: BTreeMap<u64, Vec<u8>>,
    next_local: u64,
}
impl Ids {
    pub fn new(local: Vec<u8>, peer: Vec<u8>) -> Self {
        Self {
            initial_peer: peer.clone(),
            current_peer: peer.clone(),
            peer_sequence: 0,
            peer: BTreeMap::from([(0, (peer, None))]),
            retire_before: 0,
            local: BTreeMap::from([(0, local)]),
            next_local: 1,
        }
    }
    pub fn first_peer(&mut self, cid: &[u8]) {
        self.initial_peer = cid.to_vec();
        self.current_peer = cid.to_vec();
        self.peer.insert(0, (cid.to_vec(), None));
    }
    pub fn initial_token(&mut self, token: Option<[u8; 16]>) {
        if let Some(p) = self.peer.get_mut(&0) {
            p.1 = token;
        }
    }
    pub fn accepts(&self, id: &[u8]) -> bool {
        self.local.values().any(|c| c == id)
    }
    pub fn reset(&self, datagram: &[u8]) -> bool {
        datagram.len() >= 21
            && self
                .peer
                .values()
                .any(|(_, t)| t.is_some_and(|t| constant_time_eq(&t, &datagram[datagram.len() - 16..])))
    }
    pub fn receive(
        &mut self,
        seq: u64,
        retire: u64,
        cid: Vec<u8>,
        token: [u8; 16],
        limit: u64,
        out: &mut VecDeque<Frame>,
    ) -> Result<()> {
        if self.initial_peer.is_empty() {
            return Err(invalid("NEW_CONNECTION_ID with zero-length initial CID"));
        }
        self.retire_before = self.retire_before.max(retire);
        if seq < self.retire_before {
            out.push_back(Frame::RetireConnectionId(seq));
            return Ok(());
        }
        if let Some((old, t)) = self.peer.get(&seq) {
            if *old != cid || t.is_some_and(|old| old != token) {
                return Err(invalid("inconsistent CID sequence"));
            }
        } else if self.peer.values().any(|(old, t)| *old == cid || *t == Some(token)) {
            return Err(invalid("reused CID or reset token"));
        }
        self.peer.insert(seq, (cid, Some(token)));
        let retained = self.peer.split_off(&self.retire_before);
        for id in self.peer.keys() {
            out.push_back(Frame::RetireConnectionId(*id));
        }
        self.peer = retained;
        if self.peer.len() as u64 > limit {
            return Err(invalid("connection ID limit exceeded"));
        }
        if self.peer_sequence < self.retire_before {
            let (&n, (cid, _)) = self.peer.first_key_value().unwrap();
            self.peer_sequence = n;
            self.current_peer = cid.clone();
        }
        Ok(())
    }
    pub fn issue(&mut self, limit: u64, length: usize) -> Result<Frame> {
        if self.local.len() as u64 >= limit {
            return Err(std::io::ErrorKind::WouldBlock.into());
        }
        let mut cid = vec![0; length];
        let mut token = [0; 16];
        makepad_network::os_random(&mut cid)?;
        makepad_network::os_random(&mut token)?;
        let seq = self.next_local;
        self.next_local += 1;
        self.local.insert(seq, cid.clone());
        Ok(Frame::NewConnectionId { seq, retire: 0, cid, token })
    }
    pub fn retire(&mut self, seq: u64, packet_dcid: &[u8]) -> Result<bool> {
        if seq >= self.next_local || self.local.get(&seq).is_some_and(|id| id == packet_dcid) {
            return Err(invalid("invalid CID retirement"));
        }
        Ok(self.local.remove(&seq).is_some())
    }
}
