//! `RTCIceCandidate`: what a `candidate:` line says, member by member.

use crate::peer_state::IceCandidateInit;
use makepad_webrtc::ice_full::CandidateKind;

/// The members an `RTCIceCandidate` has besides those it was made of. A line that is no candidate
/// has none of them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CandidateFields {
    pub foundation: Option<String>,
    /// `RTCIceComponent`.
    pub component: Option<&'static str>,
    pub priority: Option<u32>,
    pub address: Option<String>,
    pub protocol: Option<&'static str>,
    pub port: Option<u16>,
    /// `RTCIceCandidateType`.
    pub kind: Option<&'static str>,
    pub tcp_type: Option<&'static str>,
    pub related_address: Option<String>,
    pub related_port: Option<u16>,
    pub username_fragment: Option<String>,
    /// How a local relay candidate reaches its server, and the URL of the server a local candidate
    /// came from.
    pub relay_protocol: Option<&'static str>,
    pub url: Option<String>,
}

/// A number in the digits RFC 8839 allows, without a sign.
fn digits<T: std::str::FromStr>(word: &str) -> Option<T> {
    word.bytes().all(|b| b.is_ascii_digit()).then(|| word.parse().ok())?
}

fn one_of(word: &str, names: &[&'static str]) -> Option<&'static str> { names.iter().copied().find(|n| word.eq_ignore_ascii_case(n)) }

impl CandidateFields {
    /// Reads an RFC 8839 candidate attribute, without `a=`. One that breaks the grammar has no
    /// members, though `addIceCandidate` may still make something of it.
    pub fn parse(line: &str) -> Self { Self::read(line).unwrap_or_default() }

    fn read(line: &str) -> Option<Self> {
        let mut words = line.strip_prefix("candidate:").filter(|l| !l.starts_with(char::is_whitespace))?.split_whitespace();
        let foundation = words.next()?;
        let ice_chars = foundation.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/'));
        if !ice_chars || foundation.len() > 32 { return None; }
        let component = match digits(words.next()?)? {
            1u16 => Some("rtp"),
            2 => Some("rtcp"),
            3..=256 => None,
            _ => return None,
        };
        let protocol = one_of(words.next()?, &["udp", "tcp"]);
        let priority = digits(words.next()?).filter(|p| (1..1 << 31).contains(p))?;
        let address = words.next()?;
        let port = digits(words.next()?)?;
        if !words.next()?.eq_ignore_ascii_case("typ") { return None; }
        let kind = CandidateKind::parse_sdp(words.next()?)?;
        let mut fields = Self {
            foundation: Some(foundation.into()), component, priority: Some(priority), address: Some(address.into()), protocol, port: Some(port),
            kind: Some(kind.as_sdp()), ..Self::default()
        };
        let mut rest = words.peekable();
        if rest.next_if_eq(&"raddr").is_some() {
            fields.related_address = Some(rest.next()?.into());
            rest.next_if_eq(&"rport")?;
            fields.related_port = Some(digits(rest.next()?)?);
        } else if kind != CandidateKind::Host {
            return None;
        }
        // RFC 6544 section 4.5: ahead of all other extensions. A relay's side of it is its server's.
        if rest.next_if_eq(&"tcptype").is_some() {
            fields.tcp_type = Some(one_of(rest.next()?, &["active", "passive", "so"])?);
        } else if protocol == Some("tcp") && kind != CandidateKind::Relay {
            return None;
        }
        while let (Some(name), Some(value)) = (rest.next(), rest.next()) {
            if name == "ufrag" { fields.username_fragment = Some(value.into()); }
        }
        Some(fields)
    }
}

/// An `RTCIceCandidate` made here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CandidateInfo {
    pub init: IceCandidateInit,
    pub fields: CandidateFields,
}

impl CandidateInfo {
    pub fn new(init: IceCandidateInit) -> Self { Self { fields: CandidateFields::parse(&init.candidate), init } }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidate_lines_are_read_member_by_member() {
        let tcp = CandidateFields::parse("candidate:435653019 2 TCP 1845501695 192.0.2.7 9 typ SRFLX raddr 198.51.100.4 rport 23 tcptype Active ufrag ab generation 0");
        assert_eq!(tcp, CandidateFields {
            foundation: Some("435653019".into()), component: Some("rtcp"), priority: Some(1845501695), address: Some("192.0.2.7".into()),
            protocol: Some("tcp"), port: Some(9), kind: Some("srflx"), tcp_type: Some("active"), related_address: Some("198.51.100.4".into()),
            related_port: Some(23), username_fragment: Some("ab".into()), ..Default::default()
        });
        let named = CandidateFields::parse("candidate:1 1 udp 5 host.example.com 3 typ host");
        assert_eq!((named.component, named.address.as_deref(), named.kind), (Some("rtp"), Some("host.example.com"), Some("host")));
        for bad in ["", "candidate:", "1 1 udp 5 192.0.2.7 9 typ host", "candidate:1 0 udp 5 192.0.2.7 9 typ host", "candidate:1 1 udp -5 192.0.2.7 9 typ host",
            "candidate:1 1 udp 5 192.0.2.7 99999 typ host", "candidate:1 1 udp 5 192.0.2.7 9 typ guest", "candidate:1 1 udp 5 192.0.2.7 9 host",
            " candidate:1 1 udp 5 192.0.2.7 9 typ host", "a=candidate:1 1 udp 5 192.0.2.7 9 typ host", "candidate: 1 1 udp 5 192.0.2.7 9 typ host",
            "candidate:a-b 1 udp 5 192.0.2.7 9 typ host", "candidate:1 1 udp 0 192.0.2.7 9 typ host", "candidate:1 1 udp 2147483648 192.0.2.7 9 typ host",
            "candidate:1 +1 udp 5 192.0.2.7 9 typ host", "candidate:1 1 udp 5 192.0.2.7 9 typ relay", "candidate:1 1 udp 5 192.0.2.7 9 typ host raddr 192.0.2.8",
            "candidate:1 1 udp 5 192.0.2.7 9 typ srflx raddr 192.0.2.8 rport 9x", "candidate:1 1 tcp 5 192.0.2.7 9 typ host",
            "candidate:1 1 tcp 5 192.0.2.7 9 typ host tcptype", "candidate:1 1 tcp 5 192.0.2.7 9 typ host tcptype none",
            "candidate:1 1 tcp 5 192.0.2.7 9 typ host generation 0 tcptype so"] {
            assert_eq!(CandidateFields::parse(bad), CandidateFields::default(), "{bad}");
        }
    }
}
