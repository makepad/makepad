use super::{handshake, record, MTU};
use std::{collections::VecDeque, io};

pub(super) enum Message {
    ChangeCipherSpec,
    Handshake { epoch: u16, kind: u8, seq: u16, body: Vec<u8> },
}

#[derive(Default)]
pub(super) struct Flight {
    pub messages: Vec<Message>,
    due: Option<u64>,
    interval: u64,
}

impl Flight {
    pub fn new(messages: Vec<Message>, now: u64, timed: bool) -> Self {
        Self { messages, due: timed.then(|| now.saturating_add(1000)), interval: 1000 }
    }
    pub fn next_timeout(&self) -> Option<u64> {
        self.due
    }
    pub fn stop_timer(&mut self) {
        self.due = None;
    }

    pub fn expired(&mut self, now: u64) -> bool {
        if self.due.is_some_and(|due| now >= due) {
            self.interval = (self.interval * 2).min(60_000);
            self.due = Some(now.saturating_add(self.interval));
            true
        } else {
            false
        }
    }

    // Keep only handshake plaintext between flights. A retransmission goes
    // through the record layer again, including the ChangeCipherSpec record.
    pub fn send(&self, records: &mut record::Records, output: &mut VecDeque<Vec<u8>>) -> io::Result<()> {
        let mut datagram = Vec::with_capacity(MTU);
        for message in &self.messages {
            match message {
                Message::ChangeCipherSpec => {
                    if MTU - datagram.len() < record::HEADER + 1 {
                        output.push_back(std::mem::take(&mut datagram));
                    }
                    datagram.extend(records.encode(0, record::CCS, &[1])?);
                }
                Message::Handshake { epoch, kind, seq, body } => {
                    let overhead = record::HEADER + handshake::HEADER + if *epoch == 1 { record::OVERHEAD } else { 0 };
                    let mut offset = 0;
                    loop {
                        if MTU - datagram.len() < overhead + usize::from(!body.is_empty()) {
                            output.push_back(std::mem::take(&mut datagram));
                        }
                        let len = (MTU - datagram.len() - overhead).min(body.len() - offset);
                        let mut fragment = Vec::with_capacity(handshake::HEADER + len);
                        handshake::fragment(&mut fragment, *kind, *seq, body, offset, len);
                        datagram.extend(records.encode(*epoch, record::HANDSHAKE, &fragment)?);
                        offset += len;
                        if offset == body.len() {
                            break;
                        }
                    }
                }
            }
        }
        if !datagram.is_empty() {
            output.push_back(datagram);
        }
        Ok(())
    }
}
