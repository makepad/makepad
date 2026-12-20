//! The W3C operations chain: the promise methods of a connection run one after another, each in a
//! task of its own, and what they change waits for them.

use super::{RtcPeerConnection, SignalingState};
use crate::{
    peer_state::{IceCandidateInit, OfferOptions, RtcEvent, SdpType, SessionDescription},
    stream::TrackId,
    RtcError,
};
use std::collections::VecDeque;

/// Names an operation in `RtcEvent::OperationDone`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct OperationId(pub u64);

#[derive(Clone, Debug)]
pub enum Operation {
    CreateOffer(OfferOptions),
    CreateAnswer,
    /// Without a type it is the one the state asks for, and without an `sdp` the description
    /// created last, or a new one.
    SetLocalDescription { sdp_type: Option<SdpType>, sdp: String },
    SetRemoteDescription(SessionDescription),
    AddIceCandidate(IceCandidateInit),
    ReplaceTrack { sender_id: u64, track: Option<TrackId> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OperationResult {
    Description(SessionDescription),
    Done,
}

#[derive(Default)]
pub(super) struct Operations {
    next_id: u64,
    queue: VecDeque<(OperationId, Operation)>,
    /// The first of the queue is running.
    running: bool,
    /// Something may need negotiation. Seen to when the chain is empty.
    pub negotiation_due: bool,
    /// Script was asked to negotiate, or is about to be.
    pub negotiation_asked: bool,
}

impl Operations {
    pub fn is_empty(&self) -> bool { self.queue.is_empty() && !self.running }

    /// A closed connection never settles what it still had to do.
    pub fn clear(&mut self) { self.queue.clear(); }
}

impl RtcPeerConnection {
    /// Adds an operation to the chain. `run_operation` runs it and tells the result. An error here is
    /// one script learns at once.
    pub fn chain(&mut self, operation: Operation) -> Result<OperationId, RtcError> {
        self.ensure_open()?;
        match &operation {
            Operation::AddIceCandidate(c) if !c.candidate.is_empty() && c.sdp_mid.is_none() && c.sdp_mline_index.is_none() =>
                return Err(RtcError::TypeError("a candidate needs an sdpMid or an sdpMLineIndex".into())),
            Operation::ReplaceTrack { sender_id, track: Some(track) } => {
                let kind = self.transceivers.iter().chain(&self.removed).find(|t| t.sender.id == *sender_id).map(|t| t.kind);
                if kind != Some(self.known_track(*track)?.kind()) {
                    return Err(RtcError::TypeError("the kind of the track is not that of the sender".into()));
                }
            }
            _ => (),
        }
        if self.operations.is_empty() { self.check_now(&operation)?; }
        // An event that waits for the next task finds the chain in use.
        if self.events.iter().any(|e| matches!(e, RtcEvent::NegotiationNeeded)) {
            self.events.retain(|e| !matches!(e, RtcEvent::NegotiationNeeded));
            (self.operations.negotiation_due, self.operations.negotiation_asked) = (true, false);
        }
        let id = OperationId(self.operations.next_id);
        self.operations.next_id += 1;
        self.operations.queue.push_back((id, operation));
        Ok(id)
    }

    /// Whether `run_operation` has work. No event from the network announces it.
    pub fn has_pending_operations(&self) -> bool { !self.operations.is_empty() || self.operations.negotiation_due }

    /// Whether negotiation is still needed when the task of a `NegotiationNeeded` event runs. If
    /// script chained an operation since, the question waits for that.
    pub fn confirm_negotiation_needed(&mut self) -> bool {
        self.operations.negotiation_due = !self.operations.is_empty();
        self.operations.negotiation_asked = !self.operations.negotiation_due && self.negotiation_needed();
        self.operations.negotiation_asked
    }

    /// What an operation on an empty chain fails with before it takes any time.
    fn check_now(&self, operation: &Operation) -> Result<(), RtcError> {
        use SignalingState::*;
        let state = self.signaling_state;
        let (fits, what) = match operation {
            Operation::CreateOffer(_) => (matches!(state, Stable | HaveLocalOffer), "createOffer"),
            Operation::CreateAnswer => (matches!(state, HaveRemoteOffer | HaveLocalPranswer), "createAnswer"),
            Operation::SetLocalDescription { sdp_type: Some(SdpType::Rollback), .. } => (state == HaveLocalOffer, "setLocalDescription(rollback)"),
            Operation::SetRemoteDescription(d) if d.sdp_type == SdpType::Rollback => (state == HaveRemoteOffer, "setRemoteDescription(rollback)"),
            Operation::AddIceCandidate(_) => (self.descriptions.remote().is_some(), "addIceCandidate before setRemoteDescription"),
            Operation::ReplaceTrack { sender_id, .. } =>
                (self.transceivers.iter().any(|t| t.sender.id == *sender_id && !t.stopped), "replaceTrack on a stopped transceiver"),
            _ => return Ok(()),
        };
        if fits { Ok(()) } else { Err(RtcError::InvalidStateError(format!("{what} in state {}", state.as_str()))) }
    }

    /// Runs the first operation of the chain, whose task comes after those `poll_events` had for
    /// this turn. Its result is the last of its events, but for the negotiation it leaves to do.
    pub fn run_operation(&mut self) -> Vec<RtcEvent> {
        for t in &mut self.transceivers { t.sender.last_parameters = None; }
        self.run_first();
        if self.operations.negotiation_due && self.operations.is_empty() { self.update_negotiation_needed(); }
        self.events.drain(..).collect()
    }

    fn run_first(&mut self) {
        let Some((id, operation)) = self.operations.queue.pop_front() else { return };
        self.operations.running = true;
        let done = |r: Result<(), RtcError>| r.map(|()| OperationResult::Done);
        let result = match operation {
            Operation::CreateOffer(options) => self.create_offer_with(options).map(OperationResult::Description),
            Operation::CreateAnswer => self.create_answer().map(OperationResult::Description),
            Operation::SetLocalDescription { sdp_type, sdp } => {
                let sdp_type = sdp_type.unwrap_or(match self.signaling_state {
                    SignalingState::HaveRemoteOffer | SignalingState::HaveLocalPranswer => SdpType::Answer,
                    _ => SdpType::Offer,
                });
                done(self.set_local_description(SessionDescription { sdp_type, sdp }))
            }
            Operation::SetRemoteDescription(d) if d.sdp_type == SdpType::Offer && self.signaling_state == SignalingState::HaveLocalOffer => {
                // Script sees the connection stable before the offer of the peer takes its place.
                self.roll_back();
                self.operations.queue.push_front((id, Operation::SetRemoteDescription(d)));
                self.operations.running = false;
                return;
            }
            Operation::SetRemoteDescription(d) => done(self.set_remote_description(d)),
            Operation::AddIceCandidate(c) => done(self.add_ice_candidate(c)),
            Operation::ReplaceTrack { sender_id, track } => done(self.replace_track(sender_id, track)),
        };
        self.operations.running = false;
        self.events.push_back(RtcEvent::OperationDone { id, result });
    }
}
