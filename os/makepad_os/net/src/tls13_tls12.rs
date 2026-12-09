//! TLS 1.2 compatibility handshake for the server.
#![forbid(unsafe_code)]

use super::*;

/// TLS 1.2's PRF with SHA-256 (RFC 5246 5).
pub(super) fn prf12(secret: &[u8], label: &[u8], seed: &[u8], out: &mut [u8]) {
    let mut a = crypto::hmac_sha256(secret, &[label, seed]);
    for chunk in out.chunks_mut(32) {
        let block = crypto::hmac_sha256(secret, &[&a, label, seed]);
        chunk.copy_from_slice(&block[..chunk.len()]);
        a = crypto::hmac_sha256(secret, &[&a]);
    }
}

impl TlsConn {
    pub(super) fn server12_on_client_hello(&mut self, msg: &[u8], hello: ClientHello) -> Result<(), TlsError> {
        let group = if hello.groups.contains(&GROUP_X25519) {
            GROUP_X25519
        } else if hello.groups.is_empty() || hello.groups.contains(&GROUP_P256) {
            GROUP_P256
        } else {
            return Err(TlsError::HandshakeFailure);
        };
        if !hello.sig_algs.is_empty() && !hello.sig_algs.contains(&SIG_ECDSA_P256_SHA256) {
            return Err(TlsError::HandshakeFailure);
        }
        self.group = group;
        self.version = Some(NegotiatedVersion::Tls12Compat);
        self.peer_random = hello.random;
        self.random[24..].copy_from_slice(&DOWNGRADE_TLS12);
        self.transcript.update(msg);
        let ems = hello.ems;
        self.ems12 = ems;
        let cfg = self.server_cfg.clone().ok_or(TlsError::InternalError)?;
        let random = self.random;
        let sh = handshake(HS_SERVER_HELLO, |m| {
            m.extend_from_slice(&[3, 3]);
            m.extend_from_slice(&random);
            m.push(0); // no session id: no resumption
            m.extend_from_slice(&TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256.to_be_bytes());
            m.push(0);
            prefixed(m, 2, |m| {
                if hello.renegotiation {
                    extension(m, EXT_RENEGOTIATION_INFO, |m| m.push(0));
                }
                if ems {
                    extension(m, EXT_EXTENDED_MASTER_SECRET, |_| {});
                }
                if hello.point_formats {
                    extension(m, EXT_EC_POINT_FORMATS, |m| m.extend_from_slice(&[1, 0]));
                }
            });
        });
        let cert = handshake(HS_CERTIFICATE, |m| prefixed(m, 3, |m| prefixed(m, 3, |m| m.extend_from_slice(&cfg.cert_der))));
        let public = self.public_share(group);
        let mut params = vec![3];
        params.extend_from_slice(&group.to_be_bytes());
        params.push(public.len() as u8);
        params.extend_from_slice(&public);
        let signed = [&self.peer_random[..], &self.random[..], &params].concat();
        let d: &[u8; 32] = cfg.key_x963[65..].try_into().unwrap();
        let sig = crypto::p256_sign_rfc6979(d, &signed).ok_or(TlsError::InternalError)?;
        let ske = handshake(HS_SERVER_KEY_EXCHANGE, |m| {
            m.extend_from_slice(&params);
            m.extend_from_slice(&SIG_ECDSA_P256_SHA256.to_be_bytes());
            prefixed(m, 2, |m| m.extend_from_slice(&crypto::ecdsa_der_from_raw(&sig)));
        });
        let done = handshake(HS_SERVER_HELLO_DONE, |_| {});
        for part in [&sh, &cert, &ske, &done] {
            self.transcript.update(part);
        }
        plain_record(&mut self.tx, CT_HANDSHAKE, 0x0303, &[sh, cert, ske, done].concat());
        self.state = State::Server12WaitClientKeyExchange;
        Ok(())
    }

    pub(super) fn server12_on_client_key_exchange(&mut self, msg: &[u8]) -> Result<(), TlsError> {
        let mut r = Reader(&msg[4..]);
        let share = r.vec8()?;
        r.end()?;
        let pms = self.key_exchange(self.group, share)?;
        self.transcript.update(msg);
        let mut master = [0u8; 48];
        if self.ems12 {
            prf12(&pms, b"extended master secret", &self.transcript.sha256_hash(), &mut master);
        } else {
            prf12(&pms, b"master secret", &[&self.peer_random[..], &self.random[..]].concat(), &mut master);
        }
        self.master12 = master;
        let mut block = [0u8; 40];
        prf12(&master, b"key expansion", &[&self.random[..], &self.peer_random[..]].concat(), &mut block);
        let key = |at: usize| -> [u8; 16] { block[at..at + 16].try_into().unwrap() };
        let salt = |at: usize| -> [u8; 4] { block[at..at + 4].try_into().unwrap() };
        let client = Protect::Tls12 { gcm: Aes128Gcm::new(&key(0)), salt: salt(32), seq: 0 };
        let server = Protect::Tls12 { gcm: Aes128Gcm::new(&key(16)), salt: salt(36), seq: 0 };
        self.pending_read12 = Some(client);
        self.pending_write12 = Some(server);
        self.state = State::Server12WaitChangeCipherSpec;
        Ok(())
    }

    pub(super) fn server12_on_finished(&mut self, msg: &[u8]) -> Result<(), TlsError> {
        let mut expected = [0u8; 12];
        prf12(&self.master12, b"client finished", &self.transcript.sha256_hash(), &mut expected);
        if !crypto::constant_time_eq(&msg[4..], &expected) {
            return Err(TlsError::DecryptError);
        }
        self.transcript.update(msg);
        let mut verify = [0u8; 12];
        prf12(&self.master12, b"server finished", &self.transcript.sha256_hash(), &mut verify);
        let write = self.pending_write12.take().ok_or(TlsError::InternalError)?;
        plain_record(&mut self.tx, CT_CHANGE_CIPHER_SPEC, 0x0303, &[1]);
        self.write = Some(write);
        self.send_handshake(&handshake(HS_FINISHED, |m| m.extend_from_slice(&verify)))?;
        self.state = State::Connected;
        Ok(())
    }
}
