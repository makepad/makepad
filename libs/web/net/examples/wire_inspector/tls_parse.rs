#![forbid(unsafe_code)]
//! Local certificate and the SNI / ALPN negotiation visible in a ClientHello.

use crate::invalid;
use makepad_network::os_random;
use makepad_os_net::crypto::{der_tlv, ecdsa_der_from_raw, p256_key_from_secret, p256_sign_rfc6979, sha256};
use makepad_os_net::tls13::TlsServerConfig;
use std::io::{self, Cursor, Read, Write};
use std::net::TcpStream;

pub fn identity() -> io::Result<TlsServerConfig> {
    let (secret, key_x963) = loop {
        let mut secret = [0; 32];
        os_random(&mut secret)?;
        if let Some(key) = p256_key_from_secret(&secret) {
            break (secret, key);
        }
    };
    fn seq(fields: &[&[u8]]) -> Vec<u8> {
        der_tlv(0x30, &fields.concat())
    }
    fn bits(payload: &[u8]) -> Vec<u8> {
        der_tlv(3, &[&[0][..], payload].concat())
    }
    let name = seq(&[&der_tlv(0x31, &seq(&[&[6, 3, 0x55, 4, 3], &der_tlv(12, b"localhost")]))]);
    let ec = &[6, 7, 0x2a, 0x86, 0x48, 0xce, 0x3d, 2, 1];
    let p256 = &[6, 8, 0x2a, 0x86, 0x48, 0xce, 0x3d, 3, 1, 7];
    let public = seq(&[&seq(&[ec, p256]), &bits(&key_x963[..65])]);
    let signature_alg = seq(&[&[6, 8, 0x2a, 0x86, 0x48, 0xce, 0x3d, 4, 3, 2]]);
    let names = seq(&[&der_tlv(0x82, b"localhost"), &der_tlv(0x87, &[127, 0, 0, 1])]);
    let san = seq(&[&[6, 3, 0x55, 0x1d, 17], &der_tlv(4, &names)]);
    let validity = seq(&[&der_tlv(23, b"250101000000Z"), &der_tlv(24, b"20991231235959Z")]);
    let mut serial = sha256(&public);
    serial[0] = (serial[0] & 0x7f) | 1;
    let tbs = seq(&[
        &der_tlv(0xa0, &[2, 1, 2]),
        &der_tlv(2, &serial[..16]),
        &signature_alg,
        &name,
        &validity,
        &name,
        &public,
        &der_tlv(0xa3, &seq(&[&san])),
    ]);
    let signature = p256_sign_rfc6979(&secret, &tbs).ok_or_else(|| invalid("certificate signing failed"))?;
    Ok(TlsServerConfig {
        key_x963,
        cert_der: seq(&[&tbs, &signature_alg, &bits(&ecdsa_der_from_raw(&signature))]),
    })
}

#[derive(Default, Debug, PartialEq, Eq)]
pub struct Hello {
    pub sni: Option<String>,
    pub alpn: Vec<String>,
}

fn take<'a>(input: &mut &'a [u8], n: usize) -> io::Result<&'a [u8]> {
    let (value, rest) = input
        .split_at_checked(n)
        .ok_or_else(|| invalid("truncated ClientHello"))?;
    *input = rest;
    Ok(value)
}

fn number(input: &mut &[u8], n: usize) -> io::Result<usize> {
    Ok(take(input, n)?.iter().fold(0, |v, b| (v << 8) | usize::from(*b)))
}

fn vector<'a>(input: &mut &'a [u8], n: usize) -> io::Result<&'a [u8]> {
    let size = number(input, n)?;
    take(input, size)
}

fn end(input: &[u8]) -> io::Result<()> {
    if input.is_empty() {
        Ok(())
    } else {
        Err(invalid("trailing ClientHello fields"))
    }
}

pub fn parse_client_hello_handshake(mut input: &[u8]) -> io::Result<Hello> {
    if number(&mut input, 1)? != 1 {
        return Err(invalid("expected ClientHello"));
    }
    let mut body = vector(&mut input, 3)?;
    end(input)?;
    take(&mut body, 34)?; // legacy version and random
    vector(&mut body, 1)?; // session ID
    vector(&mut body, 2)?; // cipher suites
    vector(&mut body, 1)?; // compression methods
    let mut hello = Hello::default();
    if body.is_empty() {
        return Ok(hello);
    }
    let mut extensions = vector(&mut body, 2)?;
    end(body)?;
    while !extensions.is_empty() {
        let kind = number(&mut extensions, 2)?;
        let mut data = vector(&mut extensions, 2)?;
        match kind {
            0 => {
                let mut names = vector(&mut data, 2)?;
                end(data)?;
                while !names.is_empty() {
                    let kind = number(&mut names, 1)?;
                    let name = vector(&mut names, 2)?;
                    if kind == 0 {
                        if hello.sni.is_some() || !name.is_ascii() || name.is_empty() {
                            return Err(invalid("invalid SNI host name"));
                        }
                        hello.sni = Some(String::from_utf8_lossy(name).into_owned());
                    }
                }
            }
            16 => {
                let mut protocols = vector(&mut data, 2)?;
                end(data)?;
                while !protocols.is_empty() {
                    let proto = vector(&mut protocols, 1)?;
                    if proto.is_empty() {
                        return Err(invalid("empty ALPN protocol"));
                    }
                    hello.alpn.push(proto.iter().copied().map(char::from).collect());
                }
            }
            _ => {}
        }
    }
    Ok(hello)
}

/// Replay exactly the records consumed while inspecting the first handshake,
/// including any bytes after its end in the last record.
pub struct SniffStream {
    prefix: Cursor<Vec<u8>>,
    tcp: TcpStream,
}

impl SniffStream {
    pub fn accept(mut tcp: TcpStream) -> io::Result<(Self, Hello)> {
        let mut records = Vec::new();
        let mut handshake = Vec::new();
        loop {
            let mut header = [0; 5];
            tcp.read_exact(&mut header)?;
            let n = u16::from_be_bytes([header[3], header[4]]) as usize;
            if header[0] != 22 || header[1] != 3 || !(1..=16384).contains(&n) {
                return Err(invalid("invalid initial TLS handshake record"));
            }
            records.extend_from_slice(&header);
            let start = records.len();
            records.resize(start + n, 0);
            tcp.read_exact(&mut records[start..])?;
            handshake.extend_from_slice(&records[start..]);
            if handshake[0] != 1 {
                return Err(invalid("expected ClientHello"));
            }
            if let [_, a, b, c, ..] = handshake.as_slice() {
                let end = 4 + u32::from_be_bytes([0, *a, *b, *c]) as usize;
                if handshake.len() >= end {
                    let hello = parse_client_hello_handshake(&handshake[..end])?;
                    return Ok((
                        Self {
                            prefix: Cursor::new(records),
                            tcp,
                        },
                        hello,
                    ));
                }
            }
        }
    }
}

impl Read for SniffStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.prefix.position() < self.prefix.get_ref().len() as u64 {
            self.prefix.read(buf)
        } else {
            self.tcp.read(buf)
        }
    }
}

impl Write for SniffStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.tcp.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.tcp.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_net::x509::{parse_cert, verify_cert_signature, verify_hostname};

    #[test]
    fn ephemeral_certificate_matches_its_key_and_both_loopback_names() {
        let id = identity().unwrap();
        let cert = parse_cert(&id.cert_der).unwrap();
        assert!(verify_cert_signature(&cert, &cert.pub_key));
        for host in ["localhost", "127.0.0.1"] {
            verify_hostname(&cert, host).unwrap();
        }
        assert!(verify_hostname(&cert, "example.test").is_err());
        assert_ne!(id.cert_der, identity().unwrap().cert_der);
    }
}

#[cfg(test)]
mod record_tests {
    use super::*;
    use makepad_os_net::tls13::{TlsClientConfig, TlsConn};
    use std::net::{Ipv4Addr, TcpListener};

    #[test]
    fn fragmented_client_hello_replays_whole_tls_records() -> io::Result<()> {
        let mut cfg = TlsClientConfig::webpki("localhost");
        cfg.alpn = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        let mut client = TlsConn::new_client(cfg, [1; 32], [2; 32], [3; 32])?;
        let mut raw = Vec::new();
        client.take_wire(&mut raw);
        let hs = &raw[5..];
        let mut records = Vec::new();
        for part in hs.chunks(7) {
            records.extend_from_slice(&[22, 3, 1, 0, part.len() as u8]);
            records.extend_from_slice(part);
        }
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let mut sender = TcpStream::connect(listener.local_addr()?)?;
        sender.write_all(&records)?;
        let (mut stream, hello) = SniffStream::accept(listener.accept()?.0)?;
        assert_eq!(hello.sni.as_deref(), Some("localhost"));
        assert_eq!(hello.alpn, ["h2", "http/1.1"]);
        let mut replay = vec![0; records.len()];
        stream.read_exact(&mut replay)?;
        assert_eq!(replay, records);
        for n in 0..hs.len() {
            assert!(parse_client_hello_handshake(&hs[..n]).is_err());
        }
        Ok(())
    }
}
