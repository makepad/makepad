//! What senders send and how: `addTransceiver` with its encodings, `getParameters` and
//! `setParameters`, codec preferences, and the simulcast layers a description agrees on.

use super::{random_u32, RtcPeerConnection};
use crate::{
    peer_state::{RtpTransceiver, TransceiverDirection},
    sdp::{self, ParsedSdp, RtpCodecCapability},
    stream::{uuid_v4, MediaStreamTrack, TrackKind},
    RtcError,
};
use makepad_webrtc::sdp_jsep::CodecInfo;
use std::sync::Arc;

/// Simulcast layers of one sender. Each is an encoder of its own.
pub const MAX_ENCODINGS: usize = 3;

/// W3C `RTCRtpEncodingParameters`.
#[derive(Clone, Debug, PartialEq)]
pub struct RtpEncoding {
    /// Names a simulcast layer. It cannot be changed.
    pub rid: Option<String>,
    pub active: bool,
    /// Bits per second.
    pub max_bitrate: Option<u32>,
    pub max_framerate: Option<f64>,
    /// At least 1. Video always has one.
    pub scale_resolution_down_by: Option<f64>,
    /// The codec to use instead of the first that was negotiated.
    pub codec: Option<RtpCodecCapability>,
}

impl Default for RtpEncoding {
    fn default() -> Self {
        Self { rid: None, active: true, max_bitrate: None, max_framerate: None, scale_resolution_down_by: None, codec: None }
    }
}

/// One stream of a sender: how it is encoded, and what it is sent as.
#[derive(Clone, Debug, PartialEq)]
pub struct SenderEncoding {
    pub parameters: RtpEncoding,
    pub ssrc: u32,
    pub rtx_ssrc: Option<u32>,
}

impl SenderEncoding {
    pub(super) fn new(kind: TrackKind, parameters: RtpEncoding) -> Self {
        Self { parameters, ssrc: random_u32(), rtx_ssrc: (kind == TrackKind::Video).then(random_u32) }
    }
}

/// W3C `RTCRtpCodecParameters`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RtpCodecParameters {
    pub payload_type: u8,
    pub codec: RtpCodecCapability,
}

/// W3C `RTCRtpHeaderExtensionParameters`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RtpHeaderExtension {
    pub uri: String,
    pub id: u8,
}

/// W3C `RTCRtpSendParameters`, or `RTCRtpReceiveParameters` without a transaction, encodings and a
/// canonical name.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RtpParameters {
    pub transaction_id: String,
    pub encodings: Vec<RtpEncoding>,
    pub codecs: Vec<RtpCodecParameters>,
    pub header_extensions: Vec<RtpHeaderExtension>,
    pub cname: Option<String>,
    pub reduced_size: bool,
}

/// W3C `RTCRtpTransceiverInit`.
#[derive(Clone, Debug)]
pub struct TransceiverInit {
    pub direction: TransceiverDirection,
    pub stream_ids: Vec<String>,
    pub send_encodings: Vec<RtpEncoding>,
}

impl Default for TransceiverInit {
    fn default() -> Self {
        Self { direction: TransceiverDirection::SendRecv, stream_ids: Vec::new(), send_encodings: Vec::new() }
    }
}

/// The rules an encoding has to meet wherever it comes from. Audio has no size and no pictures.
/// `odd_codec` makes the error for a codec this side does not have.
fn check_encodings(profile: sdp::MediaProfile, kind: TrackKind, encodings: &mut [RtpEncoding], odd_codec: fn(String) -> RtcError) -> Result<(), RtcError> {
    for e in encodings.iter_mut() {
        if kind == TrackKind::Audio { (e.scale_resolution_down_by, e.max_framerate) = (None, None); }
        if e.scale_resolution_down_by.is_some_and(|s| !(s >= 1.0)) {
            return Err(RtcError::RangeError("scaleResolutionDownBy is less than 1".into()));
        }
        if e.max_framerate.is_some_and(|f| !(f >= 0.0)) {
            return Err(RtcError::RangeError("maxFramerate is negative".into()));
        }
        if let Some(codec) = &e.codec {
            let known = sdp::capabilities(profile, kind).codecs;
            if !codec.is_media() || !known.iter().any(|k| k.matches(codec)) {
                return Err(odd_codec(format!("{} cannot be sent", codec.mime_type)));
            }
        }
    }
    Ok(())
}

/// Sizes halve from layer to layer, the last one whole, unless the app gave one.
fn default_scales(encodings: &mut [RtpEncoding]) {
    let given = encodings.iter().any(|e| e.scale_resolution_down_by.is_some());
    let count = encodings.len();
    for (i, e) in encodings.iter_mut().enumerate() {
        e.scale_resolution_down_by.get_or_insert(if given { 1.0 } else { f64::from(1u32 << (count - 1 - i)) });
    }
}

/// The encodings a new sender starts with.
pub(super) fn initial_encodings(profile: sdp::MediaProfile, kind: TrackKind, mut encodings: Vec<RtpEncoding>) -> Result<Vec<RtpEncoding>, RtcError> {
    let invalid = |why: &str| Err(RtcError::TypeError(format!("sendEncodings: {why}")));
    for (i, e) in encodings.iter().enumerate() {
        match &e.rid {
            // RFC 8851 section 10; a longer one does not fit a one-byte header extension.
            Some(rid) if rid.is_empty() || rid.len() > 16 || !rid.bytes().all(|b| b.is_ascii_alphanumeric()) => return invalid("not a rid"),
            Some(rid) if encodings[..i].iter().any(|o| o.rid.as_ref() == Some(rid)) => return invalid("two have the same rid"),
            None if encodings.len() > 1 => return invalid("each of several needs a rid"),
            _ => (),
        }
    }
    check_encodings(profile, kind, &mut encodings, RtcError::OperationError)?;
    encodings.truncate(if kind == TrackKind::Video { MAX_ENCODINGS } else { 1 });
    if encodings.is_empty() { encodings.push(RtpEncoding::default()); }
    if let [only] = &mut encodings[..] { only.rid = None; }
    if kind == TrackKind::Video { default_scales(&mut encodings); }
    Ok(encodings)
}

impl RtpTransceiver {
    /// A remote offer wants these layers of a sender that has none yet.
    pub(super) fn propose_layers(&mut self, rids: &[&str]) {
        let [only] = &self.sender.encodings[..] else { return };
        if rids.is_empty() || only.parameters.rid.is_some() || self.kind != TrackKind::Video { return; }
        let mut layers: Vec<RtpEncoding> = rids.iter().take(MAX_ENCODINGS)
            .map(|rid| RtpEncoding { rid: Some(rid.to_string()), ..RtpEncoding::default() }).collect();
        default_scales(&mut layers);
        self.sender.encodings = layers.into_iter().map(|e| SenderEncoding::new(self.kind, e)).collect();
        self.sender.last_parameters = None;
    }

    /// An answer settles which layers are sent: the ones the peer takes, and without simulcast the
    /// first.
    pub(super) fn narrow_layers(&mut self, accepted: &[&str]) {
        if self.sender.encodings.len() < 2 { return; }
        let takes = |e: &SenderEncoding| e.parameters.rid.as_deref().is_some_and(|rid| accepted.contains(&rid));
        if self.sender.encodings.iter().any(takes) { self.sender.encodings.retain(takes); } else { self.sender.encodings.truncate(1); }
        self.sender.last_parameters = None;
    }

    /// Takes back the layers a description brought. What the app changed on the same ones stays.
    pub(super) fn restore_layers(&mut self, before: Option<&[SenderEncoding]>) {
        let current = &self.sender.encodings;
        match before {
            Some(before) => {
                if current.iter().map(|e| &e.parameters.rid).eq(before.iter().map(|e| &e.parameters.rid)) { return; }
                self.sender.encodings = before.to_vec();
            }
            None => {
                if current.len() == 1 && current[0].parameters.rid.is_none() { return; }
                let mut initial = initial_encodings(sdp::MediaProfile::Baseline, self.kind, Vec::new()).unwrap_or_default();
                self.sender.encodings = vec![SenderEncoding::new(self.kind, initial.remove(0))];
            }
        }
        self.sender.last_parameters = None;
    }

    /// A codec the app chose is gone once it is no longer among those `negotiated`.
    pub(super) fn forget_codecs(&mut self, negotiated: &[CodecInfo]) {
        let kind = self.kind;
        for e in &mut self.sender.encodings {
            e.parameters.codec = e.parameters.codec.take().filter(|w| negotiated.iter().any(|c| w.names(kind, c)));
        }
    }

    /// The codec stream `i` is sent as, among those negotiated for sending.
    pub(super) fn codec_of<'a>(&self, i: usize, negotiated: &'a [CodecInfo]) -> Option<&'a CodecInfo> {
        let wanted = self.sender.encodings.get(i).and_then(|e| e.parameters.codec.as_ref());
        wanted.and_then(|w| negotiated.iter().find(|c| w.names(self.kind, c)))
            .or_else(|| self.codec_preferences.iter().filter(|p| p.is_media())
                .find_map(|p| negotiated.iter().find(|c| p.names(self.kind, c))))
            .or_else(|| sdp::send_codec(negotiated))
    }
}

impl RtcPeerConnection {
    /// W3C `pc.addTransceiver(trackOrKind, init)`.
    pub fn add_transceiver_with(
        &mut self, kind: TrackKind, track: Option<Arc<MediaStreamTrack>>, init: TransceiverInit,
    ) -> Result<u64, RtcError> {
        let encodings = initial_encodings(self.media_profile, kind, init.send_encodings)?;
        self.ensure_open()?;
        if let Some(track) = &track { self.track_registry.insert(track); }
        let i = self.make_transceiver(kind, init.direction, None, track, Vec::new())?;
        let t = &mut self.transceivers[i];
        t.sender.encodings = encodings.into_iter().map(|e| SenderEncoding::new(kind, e)).collect();
        let (id, sender) = (t.id, t.sender.id);
        self.set_streams(sender, init.stream_ids)?;
        Ok(id)
    }

    /// The codecs and header extensions section `mid` settled on: what is sent, as the peer ordered
    /// it, or what is taken.
    pub(super) fn negotiated(&self, t: &RtpTransceiver, sending: bool) -> (Vec<CodecInfo>, Vec<(u8, &'static str)>) {
        let sections = [&self.descriptions.current_local, &self.descriptions.current_remote];
        let [Some(local), Some(remote)] = sections.map(|d| {
            let (m, _) = d.as_ref()?.sdp.section(t.mid.as_deref()?)?;
            (m.port != 0).then_some(m)
        }) else { return Default::default() };
        let (ordered, peer) = if sending { (remote, local) } else { (local, remote) };
        let codecs = ordered.codecs.iter()
            .filter(|c| !sending || sdp::supports(self.media_profile, ordered.kind, c))
            .filter(|c| peer.codecs.iter().any(|p| p.pt == c.pt && p.name.eq_ignore_ascii_case(&c.name) || sdp::same_codec(p, c)))
            .cloned().collect();
        let mut extensions = sdp::supported_extmaps(remote);
        extensions.retain(|(_, uri)| local.extmaps.iter().any(|e| e.uri == *uri));
        (codecs, extensions)
    }

    pub(super) fn parameters(&self, t: &RtpTransceiver, sending: bool) -> RtpParameters {
        let (codecs, extensions) = self.negotiated(t, sending);
        let codecs = codecs.iter().flat_map(|c| {
            let codec = RtpCodecParameters { payload_type: c.pt, codec: RtpCodecCapability::of(t.kind, c) };
            let repeats = c.rtx_pt.map(|pt| RtpCodecParameters { payload_type: pt, codec: RtpCodecCapability::repeating(t.kind, c) });
            std::iter::once(codec).chain(repeats)
        }).collect();
        RtpParameters {
            codecs, header_extensions: extensions.into_iter().map(|(id, uri)| RtpHeaderExtension { uri: uri.into(), id }).collect(),
            reduced_size: true, ..RtpParameters::default()
        }
    }

    /// W3C `sender.getParameters()`. What it returns can be given back to `setParameters` until the
    /// next task, that is the next `run_operation`, or the second `poll_events`.
    pub fn sender_parameters(&mut self, sender_id: u64) -> Option<RtpParameters> {
        let t = self.transceivers.iter().chain(&self.removed).find(|t| t.sender.id == sender_id)?;
        if let Some(last) = &t.sender.last_parameters { return Some(last.clone()); }
        let parameters = RtpParameters {
            transaction_id: uuid_v4(), encodings: t.sender.encodings.iter().map(|e| e.parameters.clone()).collect(),
            cname: Some(self.cname.clone()), ..self.parameters(t, true)
        };
        let t = self.transceivers.iter_mut().chain(&mut self.removed).find(|t| t.sender.id == sender_id)?;
        (t.sender.last_parameters, t.sender.parameters_spent) = (Some(parameters.clone()), false);
        Some(parameters)
    }

    /// W3C `receiver.getParameters()`.
    pub fn receiver_parameters(&self, receiver_id: u64) -> Option<RtpParameters> {
        let t = self.transceivers.iter().chain(&self.removed).find(|t| t.receiver.id == receiver_id)?;
        Some(self.parameters(t, false))
    }

    /// W3C `sender.setParameters(parameters)`: takes what `sender_parameters` gave, with other
    /// limits.
    pub fn set_sender_parameters(&mut self, sender_id: u64, mut parameters: RtpParameters) -> Result<(), RtcError> {
        self.ensure_open()?;
        let t = self.transceivers.iter().chain(&self.removed).find(|t| t.sender.id == sender_id)
            .ok_or_else(|| RtcError::InvalidAccessError("unknown sender".into()))?;
        if t.stopped { return Err(RtcError::InvalidStateError("the transceiver is stopped".into())); }
        let Some(last) = &t.sender.last_parameters else {
            return Err(RtcError::InvalidStateError("getParameters has to come first, in the same task".into()));
        };
        let rids = |p: &RtpParameters| -> Vec<Option<String>> { p.encodings.iter().map(|e| e.rid.clone()).collect() };
        let same = RtpParameters { encodings: Vec::new(), ..last.clone() } == RtpParameters { encodings: Vec::new(), ..parameters.clone() };
        if !same || rids(last) != rids(&parameters) {
            return Err(RtcError::InvalidModificationError("only the limits of the encodings can change".into()));
        }
        check_encodings(self.media_profile, t.kind, &mut parameters.encodings, RtcError::InvalidModificationError)?;
        if t.kind == TrackKind::Video {
            for e in &mut parameters.encodings { e.scale_resolution_down_by.get_or_insert(1.0); }
        }
        let (codecs, _) = self.negotiated(t, true);
        let unknown = |e: &RtpEncoding| e.codec.as_ref().is_some_and(|w| !codecs.iter().any(|c| w.names(t.kind, c)));
        if !codecs.is_empty() && parameters.encodings.iter().any(unknown) {
            return Err(RtcError::InvalidModificationError("the codec was not negotiated".into()));
        }
        let Some(i) = self.transceivers.iter().position(|t| t.sender.id == sender_id) else { return Ok(()) };
        let sender = &mut self.transceivers[i].sender;
        sender.parameters_spent = true;
        for (e, new) in sender.encodings.iter_mut().zip(parameters.encodings) { e.parameters = new; }
        self.sync_sender(i);
        Ok(())
    }

    /// W3C `transceiver.setCodecPreferences(codecs)`. An empty list goes back to the defaults.
    pub fn set_codec_preferences(&mut self, transceiver_id: u64, codecs: Vec<RtpCodecCapability>) -> Result<(), RtcError> {
        let t = self.transceivers.iter_mut().chain(&mut self.removed).find(|t| t.id == transceiver_id)
            .ok_or_else(|| RtcError::InvalidAccessError("unknown transceiver".into()))?;
        let known = sdp::capabilities(self.media_profile, t.kind).codecs;
        let mut preferences: Vec<RtpCodecCapability> = Vec::new();
        for codec in codecs {
            if !known.iter().any(|k| k.matches(&codec)) {
                return Err(RtcError::InvalidModificationError(format!("{} is not among the codecs this side has", codec.mime_type)));
            }
            if !preferences.iter().any(|p| p.matches(&codec)) { preferences.push(codec); }
        }
        if !preferences.is_empty() && !preferences.iter().any(RtpCodecCapability::is_media) {
            return Err(RtcError::InvalidModificationError("no codec among them carries media".into()));
        }
        t.codec_preferences = preferences;
        Ok(())
    }

    /// The layers of section `mid` that the peer said it takes.
    pub(super) fn accepted_layers<'a>(remote: &'a ParsedSdp, mid: &str) -> Vec<&'a str> {
        let Some((m, _)) = remote.section(mid).filter(|(m, _)| m.extmap_id(sdp::EXT_RID).is_some()) else { return Vec::new() };
        m.simulcast_rids(false).into_iter().map(|(rid, _)| rid).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layers(list: &[(&str, Option<f64>)]) -> Vec<RtpEncoding> {
        list.iter().map(|(rid, scale)| RtpEncoding { rid: Some(rid.to_string()), scale_resolution_down_by: *scale, ..Default::default() }).collect()
    }

    #[test]
    fn new_encodings_are_checked_and_completed() {
        let scales = |e: Vec<RtpEncoding>| -> Vec<Option<f64>> { e.into_iter().map(|e| e.scale_resolution_down_by).collect() };
        let video = |list: &[(&str, Option<f64>)]| initial_encodings(sdp::MediaProfile::Baseline, TrackKind::Video, layers(list));
        assert_eq!(scales(video(&[("a", None), ("b", None), ("c", None), ("d", None)]).unwrap()), [Some(4.0), Some(2.0), Some(1.0)]);
        assert_eq!(scales(video(&[("a", None), ("b", Some(3.0))]).unwrap()), [Some(1.0), Some(3.0)]);
        assert_eq!(video(&[("a", None)]).unwrap(), [RtpEncoding { scale_resolution_down_by: Some(1.0), ..Default::default() }], "one needs no rid");
        assert_eq!(initial_encodings(sdp::MediaProfile::Baseline, TrackKind::Audio, layers(&[("a", Some(-1.0)), ("b", None)])).unwrap(), [RtpEncoding::default()]);
        let long = "a".repeat(17);
        for rid in ["", "a-b", "a_b", "é", long.as_str()] { assert!(matches!(video(&[(rid, None)]), Err(RtcError::TypeError(_))), "{rid}"); }
        assert!(matches!(video(&[("a", None), ("a", None)]), Err(RtcError::TypeError(_))));
        assert!(matches!(initial_encodings(sdp::MediaProfile::Baseline, TrackKind::Video, vec![RtpEncoding::default(); 2]), Err(RtcError::TypeError(_))));
        for scale in [0.5, 0.0, -1.0, f64::NAN] { assert!(matches!(video(&[("a", Some(scale))]), Err(RtcError::RangeError(_)))); }
        let odd = RtpEncoding { codec: Some(RtpCodecCapability { mime_type: "video/rtx".into(), ..sdp::rtp_capabilities(TrackKind::Video).codecs[0].clone() }), ..Default::default() };
        assert!(matches!(initial_encodings(sdp::MediaProfile::Baseline, TrackKind::Video, vec![odd]), Err(RtcError::OperationError(_))));
    }
}
