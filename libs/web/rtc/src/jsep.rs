//! Offer, answer and rollback: RFC 8829 Unified Plan over one bundled transport, with the W3C
//! rules for transceivers, remote tracks and `negotiationneeded`.
//!
//! Remote ICE and DTLS parameters reach the transport once both sides have described themselves,
//! so a pending remote offer can be rolled back without a trace.

use super::{sdp, IceCredentials, RtcPeerConnection, TransportCmd};
use crate::{
    paths::LocalCandidate,
    peer_state::{
        IceCandidateInit, IceGatheringState, OfferOptions, RtcEvent, RtpTransceiver, SdpType, SessionDescription, SignalingState,
        TransceiverDirection,
    },
    sdp::{LocalSection, LocalSession, ParsedSdp},
    stream::TrackKind,
    DataChannelState, RtcError,
};
use makepad_webrtc::{
    ice_full::{is_target_allowed, IceCandidate, IceRole},
    sdp_jsep::{CodecInfo, Direction, ExtmapEntry, JsepMedia, MediaKind, SetupRole},
};

const RTP_PROTO: &str = "UDP/TLS/RTP/SAVPF";
const SCTP_PROTO: &str = "UDP/DTLS/SCTP";

pub(super) struct Description {
    pub desc: SessionDescription,
    pub sdp: ParsedSdp,
}

#[derive(Default)]
pub(super) struct Descriptions {
    pub current_local: Option<Description>,
    pub pending_local: Option<Description>,
    pub current_remote: Option<Description>,
    pub pending_remote: Option<Description>,
}

impl Descriptions {
    pub fn local(&self) -> Option<&Description> { self.pending_local.as_ref().or(self.current_local.as_ref()) }
    pub fn remote(&self) -> Option<&Description> { self.pending_remote.as_ref().or(self.current_remote.as_ref()) }

    /// A candidate belongs to every local description of its ICE generation.
    fn add_candidate(&mut self, ufrag: &str, line: &str) {
        for d in [&mut self.pending_local, &mut self.current_local].into_iter().flatten() {
            if d.sdp.ufrag() != Some(ufrag) { continue; }
            if let Some((i, _)) = d.sdp.transport() {
                sdp::add_candidate_line(&mut d.desc.sdp, i, line);
            }
        }
    }
}

fn media_of(desc: Option<&Description>) -> &[JsepMedia] {
    desc.map(|d| d.sdp.session.media.as_slice()).unwrap_or_default()
}

fn same_sections(offer: &[JsepMedia], answer: &[JsepMedia]) -> bool {
    offer.len() == answer.len() && offer.iter().zip(answer).all(|(o, m)| o.media_type == m.media_type && o.mid == m.mid)
}

/// What a section of a created offer stands for.
pub(super) struct OfferSlot {
    mid: String,
    kind: MediaKind,
    media_type: String,
    what: Slot,
}

impl OfferSlot {
    fn new(mid: String, kind: MediaKind, what: Slot) -> Self { Self { mid, kind, media_type: kind.as_str().into(), what } }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Slot { Transceiver(u64), Data, Rejected }

/// What a description does to the remote tracks, as script is told: what goes before what comes.
#[derive(Default)]
struct RemoteTracks { gone: Vec<RtcEvent>, come: Vec<RtcEvent> }

impl RemoteTracks {
    /// The peer has the track of `t` in `streams`, or (`None`) does not send it.
    fn note(&mut self, t: &mut RtpTransceiver, streams: Option<&[String]>) {
        let (transceiver_id, track_id) = (t.id, t.receiver.track.id());
        let now = streams.unwrap_or_default();
        let new = now.iter().any(|s| !t.receiver.stream_ids.contains(s));
        if t.receiver.stream_ids != now {
            let mut left = std::mem::replace(&mut t.receiver.stream_ids, now.to_vec());
            left.retain(|s| !now.contains(s));
            if !left.is_empty() { self.gone.push(RtcEvent::TrackRemoved { transceiver_id, track_id, stream_ids: left }); }
        }
        if streams.is_some() && (new || !t.remote_track_announced) {
            let mid = t.mid.clone().unwrap_or_default();
            self.come.push(RtcEvent::Track { transceiver_id, mid, track_id, stream_ids: now.to_vec() });
        }
        t.announce_remote(streams.is_some());
    }

    fn events(self) -> impl Iterator<Item = RtcEvent> { self.gone.into_iter().chain(self.come) }
}

fn invalid_access(why: impl Into<String>) -> RtcError { RtcError::InvalidAccessError(why.into()) }
fn invalid_state(why: impl Into<String>) -> RtcError { RtcError::InvalidStateError(why.into()) }

fn track_kind(kind: MediaKind) -> Option<TrackKind> {
    match kind {
        MediaKind::Audio => Some(TrackKind::Audio),
        MediaKind::Video => Some(TrackKind::Video),
        MediaKind::Application | MediaKind::Other => None,
    }
}

impl RtcPeerConnection {
    pub fn local_description(&self) -> Option<&SessionDescription> { self.descriptions.local().map(|d| &d.desc) }
    pub fn remote_description(&self) -> Option<&SessionDescription> { self.descriptions.remote().map(|d| &d.desc) }
    pub fn current_local_description(&self) -> Option<&SessionDescription> { self.descriptions.current_local.as_ref().map(|d| &d.desc) }
    pub fn pending_local_description(&self) -> Option<&SessionDescription> { self.descriptions.pending_local.as_ref().map(|d| &d.desc) }
    pub fn current_remote_description(&self) -> Option<&SessionDescription> { self.descriptions.current_remote.as_ref().map(|d| &d.desc) }
    pub fn pending_remote_description(&self) -> Option<&SessionDescription> { self.descriptions.pending_remote.as_ref().map(|d| &d.desc) }

    /// W3C `pc.canTrickleIceCandidates`: unknown before there is a remote description.
    pub fn can_trickle_ice_candidates(&self) -> Option<bool> { self.descriptions.remote().map(|d| d.sdp.trickles()) }

    // ----- Creating -----

    /// W3C `pc.createOffer()`.
    pub fn create_offer(&mut self) -> Result<SessionDescription, RtcError> {
        self.create_offer_with(OfferOptions::default())
    }

    /// W3C `pc.createOffer(options)`.
    pub fn create_offer_with(&mut self, options: OfferOptions) -> Result<SessionDescription, RtcError> {
        self.ensure_open()?;
        if !matches!(self.signaling_state, SignalingState::Stable | SignalingState::HaveLocalOffer) {
            return Err(invalid_state("createOffer needs a stable or have-local-offer state"));
        }
        let regather = std::mem::take(&mut self.regather) && self.descriptions.local().is_some();
        if (regather || options.ice_restart && self.descriptions.current_local.is_some()) && self.next_ice.is_none() {
            self.next_ice = Some(IceCredentials::generate());
        }
        for (kind, receive) in [(TrackKind::Audio, options.offer_to_receive_audio), (TrackKind::Video, options.offer_to_receive_video)] {
            let Some(receive) = receive else { continue };
            let mut receives = false;
            for t in self.transceivers.iter_mut().filter(|t| t.kind == kind && !t.stopped) {
                if !receive {
                    t.direction = match t.direction {
                        TransceiverDirection::SendRecv => TransceiverDirection::SendOnly,
                        TransceiverDirection::RecvOnly => TransceiverDirection::Inactive,
                        other => other,
                    };
                }
                receives |= t.direction.to_sdp().receives();
            }
            if receive && !receives {
                self.make_transceiver(kind, TransceiverDirection::RecvOnly, None, None, Vec::new())?;
            }
        }
        let slots = self.plan_offer();
        let sdp = self.write_offer(&slots);
        self.last_offer = Some(slots);
        Ok(self.created(SdpType::Offer, sdp))
    }

    /// W3C `pc.restartIce()`: the next offer starts a new ICE generation. Before the first local
    /// description there is none to replace.
    pub fn restart_ice(&mut self) {
        if self.signaling_state == SignalingState::Closed || self.next_ice.is_some() || self.descriptions.local().is_none() { return; }
        self.next_ice = Some(IceCredentials::generate());
        self.update_negotiation_needed();
    }

    /// Sections keep their place for the life of the connection. New ones take over those that were
    /// refused, else follow at the end, data last.
    fn plan_offer(&mut self) -> Vec<OfferSlot> {
        let base = media_of(self.descriptions.local());
        let mut slots: Vec<OfferSlot> = base.iter().map(|m| {
            let what = match m.kind {
                MediaKind::Application if m.port != 0 => Slot::Data,
                MediaKind::Application | MediaKind::Other => Slot::Rejected,
                _ => self.transceivers.iter().find(|t| !t.stopped && t.mid.as_deref() == Some(&m.mid))
                    .map_or(Slot::Rejected, |t| Slot::Transceiver(t.id)),
            };
            OfferSlot { mid: m.mid.clone(), kind: m.kind, media_type: m.media_type.clone(), what }
        }).collect();
        let mut free: Vec<usize> = (0..slots.len()).filter(|i| slots[*i].what == Slot::Rejected && self.is_rejected(&slots[*i].mid)).rev().collect();
        let add_data = self.wants_data_section && !slots.iter().any(|s| s.what == Slot::Data);
        let wanted = self.transceivers.iter().filter(|t| t.mid.is_none() && !t.stopped)
            .map(|t| (t.media_kind(), Slot::Transceiver(t.id)));
        for (kind, what) in wanted.chain(add_data.then_some((MediaKind::Application, Slot::Data))) {
            // Creating an offer twice gives one transceiver the same mid.
            let before = self.last_offer.iter().flatten().find(|s| s.what == what && s.kind == kind).map(|s| s.mid.clone())
                .filter(|mid| !slots.iter().any(|s| s.mid == *mid));
            let mid = before.unwrap_or_else(|| loop {
                let mid = self.next_mid_num.to_string();
                self.next_mid_num += 1;
                if !slots.iter().chain(self.last_offer.iter().flatten()).any(|s| s.mid == mid) { break mid; }
            });
            let slot = OfferSlot::new(mid, kind, what);
            match free.pop() {
                Some(i) => slots[i] = slot,
                None => slots.push(slot),
            }
        }
        slots
    }

    /// Whether the place of section `mid` is free: one side refused it, or it was never negotiated.
    fn is_rejected(&self, mid: &str) -> bool {
        let Descriptions { current_local, current_remote, .. } = &self.descriptions;
        let mut known = [current_local, current_remote].into_iter().flatten().filter_map(|d| d.sdp.section(mid)).peekable();
        known.peek().is_none() || known.any(|(m, _)| m.port == 0)
    }

    fn write_offer(&self, slots: &[OfferSlot]) -> String {
        let current = self.descriptions.local().map(|d| &d.sdp);
        let live: Vec<&JsepMedia> = slots.iter().filter(|s| s.what != Slot::Rejected)
            .filter_map(|s| Some(current?.section(&s.mid)?.0)).filter(|m| m.port != 0).collect();
        let mut pts: Vec<u8> = live.iter().flat_map(|m| &m.codecs).flat_map(|c| [Some(c.pt), c.rtx_pt]).flatten().collect();
        let mut exts: Vec<_> = live.iter().flat_map(|m| &m.extmaps).map(|e| (e.id, e.uri.as_str())).collect();
        let (mut audio, mut video) = (None, None);
        let sections = slots.iter().map(|slot| {
            let proto = if slot.kind == MediaKind::Application { SCTP_PROTO } else { RTP_PROTO };
            let t = match slot.what {
                Slot::Data | Slot::Rejected => None,
                Slot::Transceiver(id) => self.transceivers.iter().find(|t| t.id == id),
            };
            let Some(t) = t else {
                // Only a section of the last description can be given up.
                let old = current.and_then(|d| d.section(&slot.mid)).filter(|_| slot.what == Slot::Rejected);
                return old.map_or_else(|| LocalSection::new(slot.mid.clone(), slot.kind, proto.into()), |(m, _)| LocalSection::refusing(m));
            };
            let old = live.iter().find(|m| m.mid == slot.mid);
            let table = match t.kind {
                TrackKind::Audio => &mut audio,
                TrackKind::Video => &mut video,
            };
            let mut codecs = table.get_or_insert_with(|| sdp::codec_table(self.media_profile, slot.kind, &live, &mut pts)).clone();
            // RFC 8829 section 5.2.2: what was agreed keeps its order, the rest follows.
            let place = |c: &CodecInfo| old.and_then(|m| m.codecs.iter().position(|o| o.pt == c.pt)).unwrap_or(usize::MAX);
            codecs.sort_by_key(place);
            let codecs = sdp::prefer(t.kind, codecs, &t.codec_preferences);
            let mut extmaps = old.map_or_else(|| sdp::offered_extmaps(slot.kind, &exts), |m| sdp::supported_extmaps(m));
            if old.is_none() && self.media_profile == sdp::MediaProfile::Baseline { extmaps.retain(|(_, uri)| *uri != sdp::EXT_TWCC); }
            for (id, uri) in &extmaps {
                if !exts.iter().any(|(_, u)| u == uri) { exts.push((*id, *uri)); }
            }
            LocalSection {
                extmaps, codecs, ..self.section_of(t, slot.mid.clone(), proto.into(), t.direction.to_sdp())
            }
        }).collect();
        self.write(sections, SetupRole::ActPass, None, true)
    }

    fn section_of(&self, t: &RtpTransceiver, mid: String, proto: String, direction: Direction) -> LocalSection {
        LocalSection {
            direction, streams: t.sender.stream_ids.clone(), sender: t.sender.msid_track.clone(),
            ssrc: t.sender.encodings[0].ssrc, rtx_ssrc: t.sender.encodings[0].rtx_ssrc,
            rids: t.sender.encodings.iter().filter_map(|e| e.parameters.rid.clone()).collect(),
            ..LocalSection::new(mid, t.media_kind(), proto)
        }
    }

    /// `bundle` limits the group to the mids the remote offer bundled. `restart` uses the next ICE
    /// generation where one waits.
    fn write(&self, sections: Vec<LocalSection>, setup: SetupRole, bundle: Option<&[String]>, restart: bool) -> String {
        let mids = sections.iter().filter(|s| !s.rejected && bundle.is_none_or(|b| b.contains(&s.mid)))
            .map(|s| s.mid.clone()).collect();
        let next = self.next_ice.as_ref().filter(|_| restart);
        let transport = sections.iter().position(|s| !s.rejected);
        let mut text = LocalSession {
            id: self.session_id, version: self.session_version, ice: next.unwrap_or(&self.ice), fingerprints: &self.local_fingerprints,
            cname: &self.cname, setup, bundle: mids, sections,
        }.write();
        if let (None, Some(i)) = (next, transport) {
            for c in &self.local_candidates {
                let line = sdp::candidate_line(&c.candidate, &self.ice.ufrag, self.hide_addresses);
                sdp::add_candidate_line(&mut text, i, &line);
            }
            if self.ice_gathering_state == IceGatheringState::Complete { sdp::add_candidate_line(&mut text, i, "end-of-candidates"); }
        }
        text
    }

    /// W3C `pc.createAnswer()`.
    pub fn create_answer(&mut self) -> Result<SessionDescription, RtcError> {
        self.ensure_open()?;
        if !matches!(self.signaling_state, SignalingState::HaveRemoteOffer | SignalingState::HaveLocalPranswer) {
            return Err(invalid_state("createAnswer needs a remote offer"));
        }
        let offer = &self.descriptions.remote().ok_or_else(|| invalid_state("missing remote offer"))?.sdp;
        let restart = self.remote_restarts(offer);
        if restart && self.next_ice.is_none() {
            self.next_ice = Some(IceCredentials::generate());
        }
        let mut transport = None;
        let sections = offer.session.media.iter().map(|m| {
            // One transport: a section outside the bundle would need its own.
            let bundled = transport.is_none_or(|first: &String| {
                let group = &offer.session.bundle_mids;
                group.contains(first) && group.contains(&m.mid)
            });
            if m.port == 0 || !bundled || m.kind == MediaKind::Other { return LocalSection::refusing(m); }
            let section = if m.kind == MediaKind::Application {
                if !m.proto.contains("SCTP") { return LocalSection::refusing(m); }
                LocalSection::new(m.mid.clone(), m.kind, m.proto.clone())
            } else {
                // One that script stopped goes inactive; only this side's next offer can refuse it.
                let t = self.transceivers.iter().find(|t| !t.is_over() && t.mid.as_deref() == Some(&m.mid));
                let Some(t) = t else { return LocalSection::refusing(m) };
                let codecs = sdp::prefer(t.kind, sdp::supported_codecs(self.media_profile, m), &t.codec_preferences);
                if sdp::send_codec(&codecs).is_none() { return LocalSection::refusing(m); }
                let section = self.section_of(t, m.mid.clone(), m.proto.clone(), Direction::negotiate(m.direction, t.direction.to_sdp()));
                let accepted = Self::accepted_layers(offer, &m.mid);
                LocalSection {
                    codecs, extmaps: sdp::supported_extmaps(m),
                    rids: section.rids.iter().filter(|rid| accepted.contains(&rid.as_str())).cloned().collect(), ..section
                }
            };
            transport.get_or_insert(&m.mid);
            section
        }).collect();
        // A role that is settled stays; changing it would mean a new DTLS association.
        let setup = SetupRole::answer_for(offer.setup().unwrap_or(SetupRole::ActPass), self.dtls_client.unwrap_or(true));
        let sdp = self.write(sections, setup, Some(&offer.session.bundle_mids), restart);
        Ok(self.created(SdpType::Answer, sdp))
    }

    fn created(&mut self, sdp_type: SdpType, sdp: String) -> SessionDescription {
        self.session_version += 1;
        self.last_created.insert(SessionDescription { sdp_type, sdp }).clone()
    }

    /// Whether `remote` starts another ICE generation than the one in use.
    fn remote_restarts(&self, remote: &ParsedSdp) -> bool {
        self.remote_ufrag.as_deref().is_some_and(|u| remote.ufrag().is_some_and(|r| r != u))
    }

    // ----- Applying -----

    fn parse_description(&self, sdp: &str) -> Result<ParsedSdp, RtcError> {
        if sdp.len() > self.policy.max_sdp_bytes {
            return Err(RtcError::OperationError("SDP exceeds max_sdp_bytes".into()));
        }
        let parsed = sdp::parse(sdp)?;
        let active = parsed.session.media.iter().filter(|m| m.port != 0 && matches!(m.kind, MediaKind::Video | MediaKind::Audio));
        if active.count() > self.policy.max_transceivers_per_pc {
            return Err(RtcError::QuotaExceededError("SDP exceeds the active transceiver budget".into()));
        }
        Ok(parsed)
    }

    /// W3C `pc.setLocalDescription(desc)`. An empty `sdp` stands for what `createOffer` /
    /// `createAnswer` gave last, or would give now.
    pub fn set_local_description(&mut self, mut desc: SessionDescription) -> Result<(), RtcError> {
        use SignalingState::*;
        self.ensure_open()?;
        let allowed = match desc.sdp_type {
            SdpType::Offer => matches!(self.signaling_state, Stable | HaveLocalOffer),
            SdpType::Answer | SdpType::Pranswer => matches!(self.signaling_state, HaveRemoteOffer | HaveLocalPranswer),
            SdpType::Rollback => self.signaling_state == HaveLocalOffer,
        };
        if !allowed {
            return Err(invalid_state(format!("setLocalDescription({}) in state {}", desc.sdp_type.as_str(), self.signaling_state.as_str())));
        }
        if desc.sdp_type == SdpType::Rollback {
            self.roll_back();
            return Ok(());
        }
        let edited = !desc.sdp.is_empty() && self.last_created.as_ref().is_none_or(|l| l.sdp != desc.sdp);
        if let Some(name) = sdp::unknown_attribute(&desc.sdp).filter(|_| edited) {
            return Err(RtcError::InvalidModificationError(format!("the attribute {name:?} was added to a description made here")));
        }
        if desc.sdp.is_empty() {
            // What script created last stands for as long as it would come out the same.
            let last = self.last_created.take();
            let now = if desc.sdp_type == SdpType::Offer { self.create_offer()? } else { self.create_answer()? };
            desc.sdp = last.filter(|l| l.sdp_type == now.sdp_type && sdp::same_content(&l.sdp, &now.sdp)).unwrap_or(now).sdp;
        }
        let parsed = self.parse_description(&desc.sdp)?;
        self.check_local(&parsed, desc.sdp_type)?;
        if desc.sdp_type == SdpType::Offer {
            if self.signaling_state == Stable { self.save_rollback(); }
            for (slot, m) in self.last_offer.iter().flatten().zip(&parsed.session.media) {
                let Slot::Transceiver(id) = slot.what else { continue };
                if let Some(t) = self.transceivers.iter_mut().find(|t| t.id == id) { t.mid = Some(m.mid.clone()); }
            }
            self.descriptions.pending_local = Some(Description { desc, sdp: parsed });
            self.set_signaling_state(HaveLocalOffer);
            self.take_ice_role(IceRole::Controlling);
            self.expect_early_media();
        } else {
            let client = parsed.setup() != Some(SetupRole::Passive);
            let answer = desc.sdp_type == SdpType::Answer;
            self.descriptions.pending_local = Some(Description { desc, sdp: parsed });
            self.take_ice_role(IceRole::Controlled);
            self.start_transport(client);
            if answer { self.settle(true); } else { self.set_signaling_state(HaveLocalPranswer); }
        }
        self.gather();
        self.update_negotiation_needed();
        Ok(())
    }

    /// The offerer controls ICE. Who does is settled once.
    fn take_ice_role(&mut self, role: IceRole) {
        if self.dtls_client.is_some() { return; }
        self.ice_role = Some(role);
        self.command(TransportCmd::SetIceRole(role));
    }

    /// A description made here may be edited before it is applied, but not into another one.
    fn check_local(&self, sdp: &ParsedSdp, ty: SdpType) -> Result<(), RtcError> {
        let media = &sdp.session.media;
        let same_sections = if ty == SdpType::Offer {
            let slots = self.last_offer.as_deref().unwrap_or_default();
            slots.len() == media.len() && slots.iter().zip(media).all(|(s, m)| s.media_type == m.media_type)
        } else {
            same_sections(media_of(self.descriptions.remote()), media)
        };
        let ours = sdp.transport().is_none() || (*sdp.fingerprints() == self.local_fingerprints.iter().copied().collect()
            && [Some(&self.ice), self.next_ice.as_ref()].into_iter().flatten()
                .any(|i| sdp.ufrag() == Some(&i.ufrag) && sdp.pwd() == Some(&i.pwd)));
        if same_sections && ours { return Ok(()); }
        Err(RtcError::InvalidModificationError(format!("the {} is not the last one created here", ty.as_str())))
    }

    /// W3C `pc.setRemoteDescription(desc)`. An offer that meets our own pending one rolls it back.
    pub fn set_remote_description(&mut self, desc: SessionDescription) -> Result<(), RtcError> {
        use SignalingState::*;
        self.ensure_open()?;
        let allowed = match desc.sdp_type {
            SdpType::Offer => matches!(self.signaling_state, Stable | HaveLocalOffer | HaveRemoteOffer),
            SdpType::Answer | SdpType::Pranswer => matches!(self.signaling_state, HaveLocalOffer | HaveRemotePranswer),
            SdpType::Rollback => self.signaling_state == HaveRemoteOffer,
        };
        if !allowed {
            return Err(invalid_state(format!("setRemoteDescription({}) in state {}", desc.sdp_type.as_str(), self.signaling_state.as_str())));
        }
        if desc.sdp_type == SdpType::Rollback {
            self.roll_back();
            return Ok(());
        }
        let mut parsed = self.parse_description(&desc.sdp)?;
        self.name_sections(&mut parsed, desc.sdp_type);
        self.check_remote(&parsed, desc.sdp_type)?;
        if desc.sdp_type == SdpType::Offer {
            if self.signaling_state == HaveLocalOffer { self.restore(); }
            if self.signaling_state == Stable { self.save_rollback(); }
        }
        if self.descriptions.remote().and_then(|d| d.sdp.ufrag()) != parsed.ufrag() {
            self.remote_candidates_count = 0;
            self.held_candidates.clear();
        }
        let (offer, answer) = (desc.sdp_type == SdpType::Offer, desc.sdp_type == SdpType::Answer);
        let client = parsed.setup() == Some(SetupRole::Passive);
        let tracks = match self.apply_remote_media(&parsed, offer) {
            Ok(tracks) => tracks,
            Err(e) => {
                if offer { self.roll_back(); }
                return Err(e);
            }
        };
        // Script reads candidates from the SDP text, including later trickle updates.
        // Hand the parsed candidates to ICE only once, after the track events.
        let candidates: Vec<_> = parsed.session.media.iter_mut().flat_map(|m| std::mem::take(&mut m.candidates)).collect();
        let complete = parsed.session.media.iter().any(|m| m.end_of_candidates);
        self.descriptions.pending_remote = Some(Description { desc, sdp: parsed });
        if offer {
            self.set_signaling_state(HaveRemoteOffer);
        } else {
            self.start_transport(client);
            if answer { self.settle(false); } else { self.set_signaling_state(HaveRemotePranswer); }
        }
        self.events.extend(tracks);
        self.update_negotiation_needed();
        for c in candidates { self.remote_candidate(Some(c)); }
        if complete { self.remote_candidate(None); }
        Ok(())
    }

    /// Sections that came without a mid: an answer means those of the offer, an offer keeps the
    /// mids known for them and gets new ones for the rest.
    fn name_sections(&mut self, sdp: &mut ParsedSdp, ty: SdpType) {
        let known = if ty == SdpType::Offer { &self.descriptions.current_local } else { &self.descriptions.pending_local };
        let known = media_of(known.as_ref());
        for i in 0..sdp.session.media.len() {
            if sdp.session.media[i].names_mid { continue; }
            let mid = known.get(i).map(|m| m.mid.clone()).unwrap_or_else(|| loop {
                let mid = self.next_mid_num.to_string();
                self.next_mid_num += 1;
                if !sdp.session.media.iter().any(|m| m.names_mid && m.mid == mid) && !known.iter().any(|m| m.mid == mid) { break mid; }
            });
            sdp.session.media[i].mid = mid;
        }
    }

    fn check_remote(&self, sdp: &ParsedSdp, ty: SdpType) -> Result<(), RtcError> {
        let media = &sdp.session.media;
        if sdp.transport().is_some() {
            if !sdp.names_certificate() {
                return Err(invalid_access("the remote description has no certificate fingerprint"));
            }
            let valid = |s: Option<&str>, min: usize| s.is_some_and(|s| sdp::is_ice_credential(s, min));
            if !valid(sdp.ufrag(), 4) || !valid(sdp.pwd(), 22) {
                return Err(invalid_access("the remote description has no valid ICE credentials"));
            }
            if self.dtls_client.is_some() && *sdp.fingerprints() != self.remote_fingerprints && !self.remote_restarts(sdp) {
                return Err(invalid_access("another certificate takes an ICE restart"));
            }
        }
        let rtp = || media.iter().filter(|m| m.port != 0 && track_kind(m.kind).is_some());
        if rtp().any(|m| !m.rtcp_mux) {
            return Err(invalid_access("RTP and RTCP have to share a port (rtcp-mux)"));
        }
        // RFC 5761 section 4: next to RTCP these read as packet types 192 to 223.
        if rtp().any(|m| m.formats.split_whitespace().any(|f| f.parse().is_ok_and(|pt: u8| (64..=95).contains(&pt)))) {
            return Err(invalid_access("payload types 64 to 95 cannot be told from RTCP"));
        }
        let Descriptions { pending_local, current_local, current_remote, .. } = &self.descriptions;
        let uses = |d: &Option<Description>, mid: &str, e: &ExtmapEntry| d.as_ref().and_then(|d| d.sdp.section(mid))
            .is_some_and(|(k, _)| k.port != 0 && k.extmaps.iter().any(|k| k.id == e.id && k.uri == e.uri));
        for m in media.iter().filter(|m| m.port != 0) {
            // An answer keeps to the offer, and an offer to what both sides use already.
            let known = if ty == SdpType::Offer { current_remote } else { pending_local };
            let Some((k, _)) = known.as_ref().and_then(|d| d.sdp.section(&m.mid)).filter(|(k, _)| k.port != 0) else { continue };
            let moved = |k: &&ExtmapEntry| m.extmaps.iter().any(|e| k.id == e.id && k.uri != e.uri);
            if k.extmaps.iter().filter(moved).any(|k| ty != SdpType::Offer || uses(current_local, &m.mid, k)) {
                return Err(invalid_access("a header extension id changed its meaning"));
            }
        }
        if ty == SdpType::Offer {
            // Sections are never dropped. One changes its mid only after it was refused.
            let known = media_of(current_local.as_ref());
            if media.len() < known.len() || known.iter().zip(media).any(|(k, m)| (k.mid != m.mid || k.media_type != m.media_type) && !self.is_rejected(&k.mid)) {
                return Err(invalid_access("the order of m-lines in the offer does not match the previous descriptions"));
            }
            return Ok(());
        }
        let offer = media_of(pending_local.as_ref());
        if !same_sections(offer, media) {
            return Err(invalid_access("the order of m-lines in the answer does not match the offer"));
        }
        let wrong_way = |(o, m): (&JsepMedia, &JsepMedia)| m.port != 0 && track_kind(m.kind).is_some()
            && (m.direction.sends() && !o.direction.receives() || m.direction.receives() && !o.direction.sends());
        if offer.iter().zip(media).any(wrong_way) {
            return Err(invalid_access("a direction in the answer does not fit the offer"));
        }
        if sdp.setup() == Some(SetupRole::ActPass) {
            return Err(invalid_access("an answer must choose active or passive DTLS setup"));
        }
        Ok(())
    }

    /// Both sides are described: ICE checks and DTLS may start, or move to a new ICE generation.
    fn start_transport(&mut self, client: bool) {
        let (Some(local), Some(remote)) = (self.descriptions.local(), self.descriptions.remote()) else { return };
        let (Some(ufrag), Some(pwd)) = (remote.sdp.ufrag(), remote.sdp.pwd()) else { return };
        let (ufrag, pwd, fingerprints) = (ufrag.to_string(), pwd.to_string(), remote.sdp.fingerprints().clone());
        let data = remote.sdp.data().filter(|_| local.sdp.data().is_some()).map(|m| m.sctp_port.unwrap_or(sdp::SCTP_PORT));
        let restart = self.next_ice.as_ref().is_some_and(|n| local.sdp.ufrag() == Some(&n.ufrag));
        if let Some(next) = self.next_ice.take_if(|_| restart) {
            self.command(TransportCmd::RestartIce { ufrag: next.ufrag.clone(), pwd: next.pwd.clone() });
            self.ice = next;
        }
        if restart || self.remote_ufrag.as_ref() != Some(&ufrag) {
            self.command(TransportCmd::SetRemoteIce { ufrag: ufrag.clone(), pwd });
            self.remote_ufrag = Some(ufrag);
        }
        for c in std::mem::take(&mut self.held_candidates) {
            self.command(c.map_or(TransportCmd::RemoteEndOfCandidates, TransportCmd::AddRemoteCandidate));
        }
        if self.dtls_client.is_none() || self.remote_fingerprints != fingerprints {
            self.dtls_client = Some(client);
            self.remote_fingerprints = fingerprints.clone();
            self.command(TransportCmd::ConfigureDtls { fingerprints, is_client: client });
        }
        if let Some(remote_port) = data {
            self.command(TransportCmd::StartSctp { remote_port });
            // Out of streams closes the channels; nobody is left here to throw to.
            let _ = self.assign_stream_ids();
        }
    }

    fn gather(&mut self) {
        let Some(ufrag) = self.descriptions.local().and_then(|d| d.sdp.ufrag()).map(str::to_string) else { return };
        if self.gathered.as_ref() == Some(&ufrag) {
            for c in &self.local_candidates {
                let line = sdp::candidate_line(&c.candidate, &ufrag, self.hide_addresses);
                self.descriptions.add_candidate(&ufrag, &line);
            }
            if self.ice_gathering_state == IceGatheringState::Complete { self.finish_local_candidates(); }
            return;
        }
        self.gathered = Some(ufrag);
        self.local_candidates.clear();
        self.gathering_round += 1;
        let (round, policy) = (self.gathering_round, self.gathering.clone());
        self.command(TransportCmd::StartGathering { round, servers: policy.servers, relay_only: policy.relay_only });
    }

    /// When no local description has a section in use, there is nothing to gather for.
    fn abandon_gathering(&mut self) {
        let in_use = |d: &Option<Description>| d.as_ref().is_some_and(|d| d.sdp.transport().is_some());
        if in_use(&self.descriptions.pending_local) || in_use(&self.descriptions.current_local) { return; }
        self.gathered = None;
        self.local_candidates.clear();
        self.gathering_round += 1;
        if self.ice_gathering_state != IceGatheringState::New {
            self.ice_gathering_state = IceGatheringState::New;
            self.events.push_back(RtcEvent::IceGatheringStateChange(IceGatheringState::New));
        }
    }

    /// An answer completed the exchange: both pending descriptions become current.
    fn settle(&mut self, local_answer: bool) {
        self.descriptions.current_local = self.descriptions.pending_local.take().or(self.descriptions.current_local.take());
        self.descriptions.current_remote = self.descriptions.pending_remote.take().or(self.descriptions.current_remote.take());
        self.rollback = None;
        self.last_offer = None;
        for t in &mut self.transceivers { t.by_pending_offer = false; }
        self.sync_transceivers_to_transport(local_answer);
        self.close_refused_channels();
        self.abandon_gathering();
        self.operations.negotiation_asked = false;
        self.set_signaling_state(SignalingState::Stable);
    }

    /// The other side took no data channel section: channels that wait for it never open.
    fn close_refused_channels(&mut self) {
        let has = |d: &Option<Description>, live: bool| d.as_ref()
            .is_some_and(|d| d.sdp.session.media.iter().any(|m| m.kind == MediaKind::Application && (m.port != 0 || !live)));
        if !has(&self.descriptions.current_local, false) || has(&self.descriptions.current_remote, true) { return; }
        let ids: Vec<_> = self.data_channels.values().filter(|c| c.state != DataChannelState::Closed).map(|c| c.id).collect();
        for id in ids {
            if let Some(c) = self.data_channels.get_mut(&id) { c.state = DataChannelState::Closed; }
            self.events.push_back(RtcEvent::DataChannelState { id, state: DataChannelState::Closed });
            self.command(TransportCmd::CloseDataChannel { id });
        }
        self.wants_data_section = false;
    }

    fn save_rollback(&mut self) {
        self.rollback = Some(self.transceivers.clone());
    }

    pub(super) fn roll_back(&mut self) {
        self.restore();
        self.update_negotiation_needed();
    }

    /// Undoes the pending descriptions. What the app did to transceivers since then stays.
    fn restore(&mut self) {
        let Some(saved) = self.rollback.take() else { return };
        let mut tracks = RemoteTracks::default();
        for t in self.transceivers.iter_mut().filter(|t| t.by_pending_offer && !t.by_add_track) { tracks.note(t, None); }
        self.remove_transceivers(|t| t.by_pending_offer && !t.by_add_track);
        for t in &mut self.transceivers {
            t.by_pending_offer = false;
            if let Some(old) = saved.iter().find(|o| o.id == t.id) {
                t.mid = old.mid.clone();
                t.restore_layers(Some(&old.sender.encodings));
                t.receiver.remote_ssrc = old.receiver.remote_ssrc;
                t.receiver.remote_rtx_ssrc = old.receiver.remote_rtx_ssrc;
                tracks.note(t, old.remote_track_announced.then_some(&old.receiver.stream_ids[..]));
            } else {
                tracks.note(t, None);
                t.restore_layers(None);
                t.mid = None;
            }
        }
        self.descriptions.pending_local = None;
        self.descriptions.pending_remote = None;
        self.held_candidates.clear();
        self.abandon_gathering();
        self.operations.negotiation_asked = false;
        self.set_signaling_state(SignalingState::Stable);
        self.events.extend(tracks.events());
    }

    /// Matches the sections of a remote description to transceivers. Returns the events of the
    /// remote tracks that come and go.
    fn apply_remote_media(&mut self, remote: &ParsedSdp, offer: bool) -> Result<impl Iterator<Item = RtcEvent>, RtcError> {
        let mut tracks = RemoteTracks::default();
        for (m, streams) in remote.session.media.iter().zip(&remote.streams) {
            let Some(kind) = track_kind(m.kind) else {
                self.wants_data_section |= m.kind == MediaKind::Application && m.port != 0;
                continue;
            };
            let known = self.transceivers.iter().position(|t| t.mid.as_deref() == Some(&m.mid));
            let idx = match known {
                Some(i) => i,
                None if !offer => continue,
                // A section that was given up stays in every later offer.
                None if m.port == 0 && self.descriptions.current_remote.as_ref().is_some_and(|d| d.sdp.section(&m.mid).is_some()) => continue,
                None => {
                    // A track given to `addTrack` goes out on the first section that asks for one.
                    let free = |t: &RtpTransceiver| t.by_add_track && t.mid.is_none() && t.kind == kind && !t.stopped;
                    match self.transceivers.iter().position(free).filter(|_| m.port != 0 && m.direction.receives()) {
                        Some(i) => { self.transceivers[i].mid = Some(m.mid.clone()); i }
                        None => {
                            let i = self.make_transceiver(kind, TransceiverDirection::RecvOnly, Some(m.mid.clone()), None, Vec::new())?;
                            self.transceivers[i].by_pending_offer = true;
                            i
                        }
                    }
                }
            };
            let t = &mut self.transceivers[idx];
            if m.port == 0 {
                self.ending.extend(t.end());
                tracks.note(t, None);
                continue;
            }
            if offer { t.propose_layers(&Self::accepted_layers(remote, &m.mid)); }
            let (ssrc, rtx_ssrc) = m.primary_and_rtx_ssrc();
            t.receiver.remote_ssrc = ssrc.or(t.receiver.remote_ssrc);
            t.receiver.remote_rtx_ssrc = rtx_ssrc.or(t.receiver.remote_rtx_ssrc);
            let sends = m.direction.sends() && !t.is_over();
            tracks.note(t, sends.then_some(&streams[..]));
        }
        Ok(tracks.events())
    }

    // ----- negotiationneeded -----

    /// W3C "update the negotiation-needed flag": asks once, until an exchange is over.
    pub(super) fn update_negotiation_needed(&mut self) {
        self.operations.negotiation_due = !self.operations.is_empty();
        if self.operations.negotiation_due { return; }
        let needed = self.negotiation_needed();
        if !needed { self.events.retain(|e| !matches!(e, RtcEvent::NegotiationNeeded)); }
        if needed && !self.operations.negotiation_asked { self.events.push_back(RtcEvent::NegotiationNeeded); }
        if self.signaling_state == SignalingState::Stable { self.operations.negotiation_asked = needed; }
    }

    pub(super) fn negotiation_needed(&self) -> bool { self.signaling_state == SignalingState::Stable && self.check_negotiation_needed() }

    fn check_negotiation_needed(&self) -> bool {
        if self.next_ice.is_some() { return true; }
        let (Some(local), Some(remote)) = (&self.descriptions.current_local, &self.descriptions.current_remote) else {
            return self.wants_data_section || self.transceivers.iter().any(|t| !t.stopped);
        };
        if self.wants_data_section && (local.sdp.data().is_none() || remote.sdp.data().is_none())
            && self.data_channels.values().any(|c| c.state != DataChannelState::Closed) { return true; }
        self.transceivers.iter().any(|t| {
            let mid = t.mid.as_deref().unwrap_or_default();
            let (Some((l, streams)), Some((r, _))) = (local.sdp.section(mid), remote.sdp.section(mid)) else { return !t.stopped };
            if t.stopped { return l.port != 0 && r.port != 0; }
            let want = t.direction.to_sdp();
            if want.sends() {
                if !l.direction.sends() { return true; }
                let has: Vec<&String> = streams.iter().collect();
                if has.len() != t.sender.stream_ids.len() || !t.sender.stream_ids.iter().all(|s| has.contains(&s)) { return true; }
            }
            if local.desc.sdp_type == SdpType::Offer {
                l.direction != want && Direction::negotiate(r.direction, Direction::SendRecv) != want
            } else {
                l.direction != Direction::negotiate(r.direction, want)
            }
        })
    }

    // ----- Candidates -----

    /// W3C `pc.addIceCandidate(cand)`. An empty candidate ends the list.
    pub fn add_ice_candidate(&mut self, cand: IceCandidateInit) -> Result<(), RtcError> {
        self.ensure_open()?;
        let Some(remote) = self.descriptions.remote() else {
            return Err(invalid_state("cannot addIceCandidate before setRemoteDescription"));
        };
        let at = sdp::candidate_sections(&remote.sdp, &cand)
            .ok_or_else(|| RtcError::OperationError("the candidate names no section of the remote description".into()))?;
        let line = cand.candidate.trim();
        if !line.is_empty() && !sdp::is_candidate(line) {
            return Err(RtcError::OperationError("malformed ICE candidate".into()));
        }
        let text = if line.is_empty() { "end-of-candidates" } else { line };
        let Descriptions { pending_remote, current_remote, .. } = &mut self.descriptions;
        if let Some(d) = pending_remote.as_mut().or(current_remote.as_mut()) {
            for i in at { sdp::add_candidate_line(&mut d.desc.sdp, i, text); }
        }
        // TCP and named candidates are valid but of no use to a UDP agent.
        if line.is_empty() { self.remote_candidate(None); }
        else if let Some(c) = IceCandidate::parse_sdp(line) { self.remote_candidate(Some(c)); }
        Ok(())
    }

    /// Hands a candidate (`None`: no more) to the transport when its ICE generation is in use.
    fn remote_candidate(&mut self, cand: Option<IceCandidate>) {
        if let Some(c) = &cand {
            if c.mdns_host.is_none() && !is_target_allowed(c.addr, &self.ice_security) { return; }
            if self.remote_candidates_count >= self.policy.max_ice_candidates_per_pc {
                if self.remote_candidates_count == self.policy.max_ice_candidates_per_pc {
                    eprintln!("RTC: remote candidate quota reached, dropping further candidates for this ICE generation");
                    self.remote_candidates_count = self.remote_candidates_count.saturating_add(1);
                }
                return;
            }
            self.remote_candidates_count += 1;
        }
        if self.descriptions.remote().and_then(|d| d.sdp.ufrag()) != self.remote_ufrag.as_deref() {
            self.held_candidates.push(cand);
        } else {
            self.command(cand.map_or(TransportCmd::RemoteEndOfCandidates, TransportCmd::AddRemoteCandidate));
        }
    }

    /// The ICE generation that gathers: a restart's, once its offer is applied.
    pub(super) fn gathering_ufrag(&self) -> String {
        let local = self.descriptions.local().and_then(|d| d.sdp.ufrag());
        local.map_or_else(|| self.ice.ufrag.clone(), str::to_string)
    }

    pub(super) fn on_local_candidate(&mut self, cand: LocalCandidate) {
        let ufrag = self.gathering_ufrag();
        let candidate = sdp::candidate_line(&cand.candidate, &ufrag, self.hide_addresses);
        self.descriptions.add_candidate(&ufrag, &candidate);
        self.events.push_back(RtcEvent::IceCandidate(Some(IceCandidateInit {
            candidate, username_fragment: Some(ufrag),
            ..self.transport_section()
        })));
        self.local_candidates.push(cand);
    }

    /// Gathering ended: the descriptions name the default candidate.
    pub(super) fn finish_local_candidates(&mut self) {
        let Descriptions { pending_local, current_local, .. } = &mut self.descriptions;
        for d in [pending_local, current_local].into_iter().flatten() {
            let Some((i, _)) = d.sdp.transport() else { continue };
            sdp::set_default_candidate(&mut d.desc.sdp, i, self.local_candidates.iter().map(|c| &c.candidate));
            sdp::add_candidate_line(&mut d.desc.sdp, i, "end-of-candidates");
        }
    }
}
