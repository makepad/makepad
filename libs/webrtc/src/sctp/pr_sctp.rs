//! RFC 3758 / RFC 7496 Partial Reliability (`FORWARD-TSN`, chunk 192) and
//! RFC 6525 Stream Reconfiguration (`RE-CONFIG`, chunk 130) codecs and policies.
//! Zero panics on untrusted input.

use super::chunk::{put_tlv, u16_at, u32_at, Records};

pub const CHUNK_RE_CONFIG: u8 = 130;
pub const CHUNK_FORWARD_TSN: u8 = 192;

pub const PARAM_FORWARD_TSN_SUPPORTED: u16 = 0xC000;
pub const PARAM_SUPPORTED_EXTENSIONS: u16 = 0x8008;

pub const RECONFIG_OUTGOING_SSN_RESET: u16 = 13;
pub const RECONFIG_RESPONSE: u16 = 16;
pub const RECONFIG_ADD_OUTGOING_STREAMS: u16 = 17;

pub const RECONFIG_RESULT_SUCCESS_PERFORMED: u32 = 1;
pub const RECONFIG_RESULT_DENIED: u32 = 2;
pub const RECONFIG_RESULT_BAD_SEQUENCE: u32 = 5;
pub const RECONFIG_RESULT_IN_PROGRESS: u32 = 6;

/// Per-message delivery policy (RFC 3758 / RFC 7496 / W3C `RTCDataChannelInit`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SendPolicy {
    pub unordered: bool,
    pub max_retransmits: Option<u16>,
    pub max_packet_life_time_ms: Option<u32>,
}

impl SendPolicy {
    pub const RELIABLE_ORDERED: Self = Self {
        unordered: false,
        max_retransmits: None,
        max_packet_life_time_ms: None,
    };

    pub fn is_partial_reliability(self) -> bool {
        self.max_retransmits.is_some() || self.max_packet_life_time_ms.is_some()
    }
}

/// RFC 3758 §3.2 `FORWARD-TSN` chunk body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForwardTsn {
    pub new_cum_tsn: u32,
    /// `(stream_id, stream_sequence_number)` pairs for skipped ordered streams.
    pub streams: Vec<(u16, u16)>,
}

impl ForwardTsn {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(4 + self.streams.len() * 4);
        out.extend_from_slice(&self.new_cum_tsn.to_be_bytes());
        for &(stream, ssn) in self.streams.iter().take(64) {
            out.extend_from_slice(&stream.to_be_bytes());
            out.extend_from_slice(&ssn.to_be_bytes());
        }
        out
    }

    pub fn decode(body: &[u8]) -> Option<Self> {
        if body.len() < 4 || (body.len() - 4) % 4 != 0 {
            return None;
        }
        let new_cum_tsn = u32_at(body, 0);
        let mut streams = Vec::new();
        for pair in body[4..].chunks_exact(4).take(128) {
            streams.push((u16_at(pair, 0), u16_at(pair, 2)));
        }
        Some(Self { new_cum_tsn, streams })
    }
}

/// RFC 6525 `RE-CONFIG` parameters supported by WebRTC DataChannels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReConfigParam {
    OutgoingSsnReset {
        req_seq: u32,
        resp_seq: u32,
        last_tsn: u32,
        streams: Vec<u16>,
    },
    AddOutgoingStreams {
        req_seq: u32,
        count: u16,
    },
    Response {
        resp_seq: u32,
        result: u32,
    },
}

pub fn encode_reconfig_outgoing_reset(req_seq: u32, resp_seq: u32, last_tsn: u32, streams: &[u16]) -> Vec<u8> {
    let mut val = Vec::with_capacity(12 + streams.len() * 2);
    val.extend_from_slice(&req_seq.to_be_bytes());
    val.extend_from_slice(&resp_seq.to_be_bytes());
    val.extend_from_slice(&last_tsn.to_be_bytes());
    for &s in streams.iter().take(64) {
        val.extend_from_slice(&s.to_be_bytes());
    }
    let mut out = Vec::new();
    put_tlv(&mut out, RECONFIG_OUTGOING_SSN_RESET, &val);
    out
}

pub fn encode_reconfig_response(resp_seq: u32, result: u32) -> Vec<u8> {
    let mut val = [0u8; 8];
    val[..4].copy_from_slice(&resp_seq.to_be_bytes());
    val[4..8].copy_from_slice(&result.to_be_bytes());
    let mut out = Vec::new();
    put_tlv(&mut out, RECONFIG_RESPONSE, &val);
    out
}

pub fn encode_reconfig_add_outgoing(req_seq: u32, count: u16) -> Vec<u8> {
    let mut val = [0u8; 8];
    val[..4].copy_from_slice(&req_seq.to_be_bytes());
    val[4..6].copy_from_slice(&count.to_be_bytes());
    let mut out = Vec::new();
    put_tlv(&mut out, RECONFIG_ADD_OUTGOING_STREAMS, &val);
    out
}

/// Decodes RFC 6525 `RE-CONFIG` parameters safely. Never panics on malformed input.
pub fn decode_reconfig(body: &[u8]) -> Option<Vec<ReConfigParam>> {
    let mut params = Vec::new();
    for rec in Records(body) {
        // RFC 6525 section 3.1 permits at most two parameters.
        if params.len() == 2 {
            return None;
        }
        let tlv = rec.ok()?;
        match tlv.kind {
            RECONFIG_OUTGOING_SSN_RESET => {
                if tlv.value.len() < 12 || (tlv.value.len() - 12) % 2 != 0 {
                    return None;
                }
                let req_seq = u32_at(tlv.value, 0);
                let resp_seq = u32_at(tlv.value, 4);
                let last_tsn = u32_at(tlv.value, 8);
                let mut streams = Vec::new();
                for pair in tlv.value[12..].chunks_exact(2) {
                    streams.push(u16::from_be_bytes([pair[0], pair[1]]));
                }
                params.push(ReConfigParam::OutgoingSsnReset {
                    req_seq,
                    resp_seq,
                    last_tsn,
                    streams,
                });
            }
            RECONFIG_ADD_OUTGOING_STREAMS => {
                if tlv.value.len() != 8 {
                    return None;
                }
                params.push(ReConfigParam::AddOutgoingStreams {
                    req_seq: u32_at(tlv.value, 0),
                    count: u16_at(tlv.value, 4),
                });
            }
            RECONFIG_RESPONSE => {
                if tlv.value.len() != 8 {
                    return None;
                }
                params.push(ReConfigParam::Response {
                    resp_seq: u32_at(tlv.value, 0),
                    result: u32_at(tlv.value, 4),
                });
            }
            _ => {}
        }
    }
    Some(params)
}

pub(super) fn supports_reconfig(params: &[u8]) -> bool {
    Records(params).flatten().any(|p| p.kind == PARAM_SUPPORTED_EXTENSIONS && p.value.contains(&CHUNK_RE_CONFIG))
}

/// Appends WebRTC SCTP INIT/INIT-ACK extension parameters (`Forward-TSN-Supported` + `Supported Extensions`).
pub(super) fn append_webrtc_init_params(params: &mut Vec<u8>) {
    put_tlv(params, PARAM_FORWARD_TSN_SUPPORTED, &[]);
    put_tlv(params, PARAM_SUPPORTED_EXTENSIONS, &[CHUNK_FORWARD_TSN, CHUNK_RE_CONFIG]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sctp::{
        dcep::{self, ChannelType, DcepMessage, DcepOpen, PPID_BINARY, PPID_BINARY_EMPTY, PPID_STRING, PPID_STRING_EMPTY},
        Sctp, SctpRichEvent,
    };

    fn pump(a: &mut Sctp, b: &mut Sctp, now: u64) {
        for _ in 0..8 {
            let mut moved = false;
            while let Some(p) = a.transmit(now) {
                moved = true;
                b.receive(&p, now);
            }
            while let Some(p) = b.transmit(now) {
                moved = true;
                a.receive(&p, now);
            }
            if !moved {
                break;
            }
        }
    }

    #[test]
    fn sctp_dcep_ordered_unordered_and_pr_sctp() {
        let mut init = Sctp::initiator_webrtc(5000, 5000, [1, 2, 3, 4, 5, 6, 7, 8], 0);
        let mut resp = Sctp::responder_webrtc(5000, [9; 32], 0);
        pump(&mut init, &mut resp, 0);
        assert_eq!(init.poll_rich(), Some(SctpRichEvent::Open));
        assert_eq!(resp.poll_rich(), Some(SctpRichEvent::Open));

        // 1. DCEP OPEN / ACK on PPID 50 establishes channel on stream 0.
        let open_bytes = dcep::encode_open(&DcepOpen {
            channel_type: ChannelType::ReliableOrdered,
            priority: 256,
            reliability_param: 0,
            label: "chat".into(),
            protocol: "v1".into(),
        })
        .unwrap();
        init.send_dcep(0, &open_bytes, 10).unwrap();
        assert!(init.buffered_amount(0) > 0);
        pump(&mut init, &mut resp, 10);
        assert_eq!(
            resp.poll_rich(),
            Some(SctpRichEvent::Dcep { stream: 0, bytes: open_bytes.clone() })
        );
        assert_eq!(
            dcep::decode(&open_bytes),
            Some(DcepMessage::Open(DcepOpen {
                channel_type: ChannelType::ReliableOrdered,
                priority: 256,
                reliability_param: 0,
                label: "chat".into(),
                protocol: "v1".into(),
            }))
        );
        resp.send_dcep(0, &dcep::encode_ack(), 20).unwrap();
        pump(&mut init, &mut resp, 20);
        assert_eq!(
            init.poll_rich(),
            Some(SctpRichEvent::Dcep { stream: 0, bytes: vec![dcep::MSG_ACK] })
        );
        assert_eq!(init.buffered_amount(0), 0);

        // 2. UTF-8 (PPID 51/56) and binary (PPID 53/57) messages arrive intact.
        for (ppid, payload, binary) in [
            (PPID_STRING, &b"hello"[..], false),
            (PPID_STRING_EMPTY, &b""[..], false),
            (PPID_BINARY, &b"\x01\x02\x03"[..], true),
            (PPID_BINARY_EMPTY, &b""[..], true),
        ] {
            init.send_with_policy(0, ppid, payload, SendPolicy::RELIABLE_ORDERED, 30)
                .unwrap();
            pump(&mut init, &mut resp, 30);
            assert_eq!(
                resp.poll_rich(),
                Some(SctpRichEvent::Message {
                    stream: 0,
                    binary,
                    bytes: payload.to_vec()
                })
            );
        }

        // 3. PR-SCTP max_retransmits = 0 drops lost message and advances peer via FORWARD-TSN
        //    without head-of-line blocking subsequent message on the same ordered stream!
        let pr = SendPolicy {
            unordered: false,
            max_retransmits: Some(0),
            max_packet_life_time_ms: None,
        };
        init.send_with_policy(2, PPID_STRING, b"lost-msg", pr, 100).unwrap();
        init.send_with_policy(2, PPID_STRING, b"after-lost", SendPolicy::RELIABLE_ORDERED, 100)
            .unwrap();
        // Drop first DATA packet ("lost-msg"), deliver second ("after-lost").
        let _dropped = init.transmit(100).unwrap();
        let second = init.transmit(100).unwrap();
        resp.receive(&second, 100);
        assert_eq!(resp.poll_rich(), None, "ordered second message waits behind lost first");
        // Advance past RTO so PR-SCTP abandons lost-msg and emits FORWARD-TSN!
        pump(&mut init, &mut resp, 2000);
        assert_eq!(
            resp.poll_rich(),
            Some(SctpRichEvent::Message {
                stream: 2,
                binary: false,
                bytes: b"after-lost".to_vec()
            }),
            "FORWARD-TSN unblocks head-of-line message"
        );

        // 4. Unordered delivery arrives immediately out of order.
        let unord = SendPolicy { unordered: true, max_retransmits: None, max_packet_life_time_ms: None };
        init.send_with_policy(4, PPID_BINARY, b"u1", unord, 2100).unwrap();
        init.send_with_policy(4, PPID_BINARY, b"u2", unord, 2100).unwrap();
        let p1 = init.transmit(2100).unwrap();
        let p2 = init.transmit(2100).unwrap();
        resp.receive(&p2, 2100);
        assert_eq!(
            resp.poll_rich(),
            Some(SctpRichEvent::Message { stream: 4, binary: true, bytes: b"u2".to_vec() })
        );
        resp.receive(&p1, 2100);
        assert_eq!(
            resp.poll_rich(),
            Some(SctpRichEvent::Message { stream: 4, binary: true, bytes: b"u1".to_vec() })
        );

        // 5. RE-CONFIG resets closed stream cleanly.
        assert!(init.reset_stream(0));
        pump(&mut init, &mut resp, 2200);
        assert_eq!(resp.poll_rich(), Some(SctpRichEvent::StreamReset { stream: 0 }));
    }
}
