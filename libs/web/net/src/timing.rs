#![forbid(unsafe_code)]

use makepad_compact_str::CompactStr;

crate::http::http_tokens! {
    HttpProtocol {
        #[default]
        Unknown => "",
        Http10 => "http/1.0",
        Http11 => "http/1.1",
        Http2 => "h2",
        Http3 => "h3",
        Local => "local", // data:, file:, blob:, service-worker
    }
}

impl HttpProtocol {
    pub(crate) fn from_bytes(bytes: &[u8]) -> Option<Self> {
        Self::TOKENS.iter().find_map(|&(name, value)| (name.as_bytes() == bytes).then_some(value))
    }
}

/// Connection details for one response, including the peer actually selected by
/// the transport. Local responses and transports without peer information use None.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ResponseMetadata {
    pub timing: NetTiming,
    pub peer_ip: Option<std::net::IpAddr>,
}

/// Microsecond phase durations for one wire round trip (0 when reused or N/A).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NetTiming {
    pub dns_us: u32,
    pub tcp_us: u32,
    pub tls_us: u32,
    pub ttfb_us: u32,
    pub download_us: u32,
    pub total_us: u32,
    pub conn_id: u64,
    pub tls_version: u16,
    pub tls_cipher: u16,
    pub connection_reused: bool,
    pub protocol: HttpProtocol,
    /// Raw bytes received on the wire before Content-Encoding decompression.
    pub transfer_bytes: usize,
}

impl NetTiming {
    /// Folds a later hop of the same fetch (a redirect) into this one: phases, the total and
    /// the bytes add up; the protocol and the reuse flag are the last hop's.
    pub(crate) fn add_hop(&mut self, hop: NetTiming) {
        self.dns_us = self.dns_us.saturating_add(hop.dns_us);
        self.tcp_us = self.tcp_us.saturating_add(hop.tcp_us);
        self.tls_us = self.tls_us.saturating_add(hop.tls_us);
        self.ttfb_us = self.ttfb_us.saturating_add(hop.ttfb_us);
        self.download_us = self.download_us.saturating_add(hop.download_us);
        self.total_us = self.total_us.saturating_add(hop.total_us);
        self.transfer_bytes = self.transfer_bytes.saturating_add(hop.transfer_bytes);
        self.connection_reused = hop.connection_reused;
        self.protocol = hop.protocol;
        self.conn_id = hop.conn_id;
        self.tls_version = hop.tls_version;
        self.tls_cipher = hop.tls_cipher;
    }

    /// The phases of the connection this round trip ran on; a pooled one reports zero.
    pub(crate) fn set_connect(&mut self, dial: ConnectTiming, reused: bool) {
        self.dns_us = dial.dns_us;
        self.tcp_us = dial.tcp_us;
        self.tls_us = dial.tls_us;
        self.connection_reused = reused;
    }
}

/// Phase durations of one fresh connection, in microseconds.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ConnectTiming {
    pub dns_us: u32,
    pub tcp_us: u32,
    /// The TLS 1.3 handshake, or the whole QUIC handshake for HTTP/3.
    pub tls_us: u32,
}

pub(crate) fn micros(d: std::time::Duration) -> u32 {
    d.as_micros().min(u32::MAX as u128) as u32
}

/// The header block's size as HTTP/1.1 would frame it (`name: value\r\n`).
pub(crate) fn header_bytes(headers: &[(CompactStr, CompactStr)]) -> usize {
    headers.iter().map(|(k, v)| k.len() + v.len() + 4).sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        FetchMetadata, FetchRequest, MockTransport, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse,
        SharedFetchClient, TcpTransport, Url,
    };
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    #[test]
    fn protocol_labels_round_trip_exact_cassette_bytes() {
        use HttpProtocol::*;
        for (protocol, label) in [
            (Unknown, ""), (Http10, "http/1.0"), (Http11, "http/1.1"),
            (Http2, "h2"), (Http3, "h3"), (Local, "local"),
        ] {
            assert_eq!(protocol.as_str(), label);
            assert_eq!(HttpProtocol::from_bytes(label.as_bytes()), Some(protocol));
        }
        for invalid in [b"H2".as_slice(), b"h3 ", b"http/2", b"\xff"] {
            assert_eq!(HttpProtocol::from_bytes(invalid), None);
        }
    }

    #[test]
    fn net_timing_h1_reused_vs_fresh_and_protocol() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let peer = std::thread::spawn(move || {
            // One accepted connection answers both requests: the second can only arrive on it.
            let (socket, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(socket);
            for body in ["first", "second!"] {
                let mut line = String::new();
                while line != "\r\n" {
                    line.clear();
                    assert_ne!(reader.read_line(&mut line).unwrap(), 0, "request head ended early");
                }
                write!(reader.get_mut(), "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
            }
        });
        let transport = TcpTransport::default();
        let get = |path: &str| {
            let url = Url::parse(&format!("http://127.0.0.1:{port}/{path}")).unwrap();
            let req = RawHttpRequest { method: "GET".into(), url, headers: vec![], body: vec![] };
            transport.round_trip_with_metadata(&req, &NetLimits::default()).unwrap()
        };
        let (res, ResponseMetadata { timing: fresh, peer_ip }) = get("a");
        assert_eq!(res.body, b"first");
        assert_eq!(fresh.protocol, HttpProtocol::Http11);
        assert_eq!(peer_ip, Some(std::net::Ipv4Addr::LOCALHOST.into()));
        assert_eq!(fresh.protocol.as_str(), "http/1.1");
        assert!(!fresh.connection_reused, "the first request dials");
        assert_eq!(fresh.tls_us, 0, "plain http has no TLS phase");
        assert!(fresh.ttfb_us + fresh.download_us <= fresh.total_us, "phases exceed the total: {fresh:?}");
        assert!(fresh.dns_us + fresh.tcp_us <= fresh.total_us, "connect exceeds the total: {fresh:?}");
        // "HTTP/1.1 200 OK\r\n" + "Content-Length: 5\r\n" + "\r\n" + the body.
        assert_eq!(fresh.transfer_bytes, 17 + 19 + 2 + 5);

        let (res, ResponseMetadata { timing: reused, peer_ip: reused_peer }) = get("b");
        assert_eq!(res.body, b"second!");
        assert!(reused.connection_reused, "the second request rides the kept-alive connection");
        assert_eq!((reused.dns_us, reused.tcp_us, reused.tls_us), (0, 0, 0));
        assert_eq!(reused.protocol, HttpProtocol::Http11);
        assert_eq!(reused_peer, peer_ip);
        assert!(reused.ttfb_us + reused.download_us <= reused.total_us, "phases exceed the total: {reused:?}");
        peer.join().unwrap();
    }

    #[test]
    fn redirect_metadata_tracks_the_last_peer_only() {
        struct Redirect;
        impl NetTransport for Redirect {
            fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, crate::NetError> {
                self.round_trip_with_metadata(req, limits).map(|(response, _)| response)
            }
            fn round_trip_with_metadata(
                &self, req: &RawHttpRequest, _: &NetLimits,
            ) -> Result<(RawHttpResponse, ResponseMetadata), crate::NetError> {
                let mut response = RawHttpResponse::new(200, []);
                let mut meta = ResponseMetadata::default();
                if req.url.path() == "/start" {
                    response.status = 302;
                    response.headers.push(("Location".into(), "/end".into()));
                    meta.peer_ip = Some(std::net::Ipv4Addr::LOCALHOST.into());
                } else {
                    meta.peer_ip = Some(std::net::Ipv6Addr::LOCALHOST.into());
                }
                Ok((response, meta))
            }
        }
        let client = SharedFetchClient::new(Redirect, NetLimits::default());
        let req = FetchRequest::get(Url::parse("https://example.test/start").unwrap());
        let meta = FetchMetadata::default_for(&req);
        let detail = client.fetch_with_meta_detailed(req, meta).unwrap();
        assert_eq!(detail.redirect_count, 1);
        assert_eq!(detail.peer_ip, Some(std::net::Ipv6Addr::LOCALHOST.into()));
    }

    #[test]
    fn redirect_timing_checks_every_hop_and_uses_the_tainted_origin() {
        let source = Url::parse("https://app.test/").unwrap();
        let start = Url::parse("https://other.test/start").unwrap();
        for (first, last, failed) in [
            ("", "*", true), ("*", "", true), ("*", "https://app.test", true),
            ("https://other.test, https://app.test", "null", false), ("*", "*", false),
        ] {
            let mut mock = MockTransport::default();
            let mut hop = RawHttpResponse::new(302, []);
            hop.headers = vec![("Location".into(), source.to_string().into()), ("Timing-Allow-Origin".into(), first.into())];
            mock.insert("GET", &start, hop);
            let mut end = RawHttpResponse::new(200, []);
            end.headers.push(("Timing-Allow-Origin".into(), last.into()));
            mock.insert("GET", &source, end);
            let client = SharedFetchClient::new(mock, NetLimits::default());
            let req = FetchRequest::no_cors(start.clone(), source.origin());
            let meta = FetchMetadata::default_for(&req);
            let detail = client.fetch_with_meta_detailed(req, meta).unwrap();
            assert_eq!(detail.timing_allow_failed, failed, "{first} then {last}");
            assert_eq!(detail.redirect_count, 1);
        }
    }

    #[test]
    fn detailed_fetch_captures_wire_request_headers_and_raw_response_headers() {
        let start = Url::parse("https://example.test/start").unwrap();
        let end = Url::parse("https://example.test/end").unwrap();
        let plain = b"hello detailed fetch ".repeat(32);
        let coded = makepad_fast_inflate::gzip_compress(&plain, 6);
        assert!(coded.len() < plain.len());
        let mut transport = MockTransport::default();
        let mut hop = RawHttpResponse::new(302, "");
        hop.headers = vec![("Location".into(), "/end".into())];
        transport.insert("GET", &start, hop);
        let mut last = RawHttpResponse::new(200, coded.clone());
        last.headers = vec![
            ("Content-Encoding".into(), "gzip".into()),
            ("Set-Cookie".into(), "sid=1".into()),
            ("X-Wire".into(), "yes".into()),
        ];
        transport.insert("GET", &end, last);
        let client = SharedFetchClient::new(transport, NetLimits::default());
        let fetch = |url: &Url| {
            let req = FetchRequest::get(url.clone());
            let meta = FetchMetadata::default_for(&req);
            client.fetch_with_meta_detailed(req, meta).unwrap()
        };
        let detailed = fetch(&start);
        let sent = |name: &str| detailed.request_headers.iter().any(|(k, v)| k.eq_ignore_ascii_case(name) && !v.is_empty());
        assert!(sent("Accept") && sent("User-Agent") && sent("Accept-Encoding"), "browser headers: {:?}", detailed.request_headers);
        let raw = |name: &str| detailed.raw_response_headers.iter().any(|(k, _)| k.eq_ignore_ascii_case(name));
        assert!(raw("Set-Cookie") && raw("X-Wire") && raw("Content-Encoding"), "the last hop's unfiltered head");
        assert!(!raw("Location"), "not the redirect hop's head");
        assert!(detailed.response.header("set-cookie").is_none(), "the filtered response still hides Set-Cookie");
        assert_eq!(detailed.redirect_count, 1);
        assert_eq!(detailed.response.url.without_fragment(), end.without_fragment());
        assert_eq!(detailed.response.body, plain, "the body is decoded");
        assert_eq!(detailed.timing.transfer_bytes, coded.len(), "transfer size is the coded body");
        assert!(detailed.timing.ttfb_us <= detailed.timing.total_us);

        let local = fetch(&Url::parse("data:text/plain,hi").unwrap());
        assert_eq!(local.peer_ip, None);
        assert_eq!(local.timing.protocol, HttpProtocol::Local);
        assert_eq!((local.response.body.as_slice(), local.timing.transfer_bytes, local.redirect_count), (&b"hi"[..], 2, 0));
    }
}
