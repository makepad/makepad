//! TLS records and the blocking byte-stream adapter.
#![forbid(unsafe_code)]

use super::*;
use crate::aead_ext::{Aes256Gcm, Aes256GcmBackend};

/// The protection of one direction's records. `plain` is the storage the reading side opens
/// its records in.
pub(super) enum Protect {
    /// TLS 1.3: the nonce is the IV xor the record number; the content type is inside.
    Tls13 { aead: RecordAead, iv: [u8; 12], seq: u64, plain: Vec<u8> },
    /// TLS 1.2: a zero-padded GCM salt or the full ChaCha20 IV.
    Tls12 { aead: RecordAead, iv: [u8; 12], seq: u64, plain: Vec<u8> },
}

fn sequence_nonce(mut iv: [u8; 12], seq: u64) -> [u8; 12] {
    for (n, s) in iv[4..].iter_mut().zip(seq.to_be_bytes()) {
        *n ^= s;
    }
    iv
}

fn aad12(seq: u64, kind: u8, len: usize) -> [u8; 13] {
    let mut aad = [0; 13];
    aad[..8].copy_from_slice(&seq.to_be_bytes());
    aad[8..11].copy_from_slice(&[kind, 3, 3]);
    aad[11..].copy_from_slice(&(len as u16).to_be_bytes());
    aad
}

impl Protect {
    pub(super) fn tls12(suite: TlsCipherSuite, key: &[u8], fixed_iv: &[u8]) -> Self {
        let mut iv = [0; 12];
        iv[..fixed_iv.len()].copy_from_slice(fixed_iv);
        Self::Tls12 { aead: RecordAead::from_key(suite, key), iv, seq: 0, plain: Vec::new() }
    }

    fn aead(&mut self) -> &mut RecordAead {
        match self {
            Self::Tls12 { aead, .. } | Self::Tls13 { aead, .. } => aead,
        }
    }

    pub(super) fn aes128_gcm(&mut self) -> Option<&mut Aes128Gcm> {
        match self.aead() {
            RecordAead::Aes128Gcm(gcm) => Some(gcm),
            _ => None,
        }
    }

    pub(super) fn aes256_gcm(&mut self) -> Option<&mut Aes256Gcm> {
        match self.aead() {
            RecordAead::Aes256Gcm(gcm) => Some(gcm),
            _ => None,
        }
    }

    pub(super) fn with_backends(mut self, cfg: &TlsClientConfig) -> Self {
        match self.aead() {
            RecordAead::Aes128Gcm(gcm) => gcm.backend = cfg.aes128_gcm,
            RecordAead::Aes256Gcm(gcm) => gcm.backend = cfg.aes256_gcm,
            RecordAead::ChaCha20Poly1305(_) => {}
        }
        self
    }

    pub(super) fn tls13(suite: TlsCipherSuite, secret: &HashBuf) -> Protect {
        let (aead, iv) = RecordAead::from_secret(suite, secret);
        Protect::Tls13 { aead, iv, seq: 0, plain: Vec::new() }
    }

    fn rekey(current: &mut Option<Self>, suite: TlsCipherSuite, secret: &HashBuf) {
        let mut next = Self::tls13(suite, secret);
        match (current.as_mut().map(Self::aead), next.aead()) {
            (Some(RecordAead::Aes128Gcm(old)), RecordAead::Aes128Gcm(new)) => {
                new.ctr = old.ctr;
                new.backend = old.backend;
            }
            (Some(RecordAead::Aes256Gcm(old)), RecordAead::Aes256Gcm(new)) => new.backend = old.backend,
            _ => {}
        }
        *current = Some(next);
    }

    fn seq(&self) -> u64 {
        match self {
            Protect::Tls13 { seq, .. } | Protect::Tls12 { seq, .. } => *seq,
        }
    }

    fn next_seq(&mut self) -> Result<u64, TlsError> {
        let (Protect::Tls13 { seq, .. } | Protect::Tls12 { seq, .. }) = self;
        let now = *seq;
        *seq = now.checked_add(1).ok_or(TlsError::SequenceExhausted)?;
        Ok(now)
    }

    fn plain(&mut self) -> &mut Vec<u8> {
        let (Protect::Tls13 { plain, .. } | Protect::Tls12 { plain, .. }) = self;
        plain
    }

    /// Appends one protected record of `kind` holding `plain` (at most `MAX_PLAINTEXT`).
    pub(super) fn seal(&mut self, kind: u8, plain: &[u8], out: &mut Vec<u8>) -> Result<(), TlsError> {
        let seq = self.next_seq()?;
        match self {
            Protect::Tls13 { aead, iv, .. } => {
                let nonce = sequence_nonce(*iv, seq);
                let len = plain.len() + 1 + 16;
                let header = [CT_APPLICATION_DATA, 3, 3, (len >> 8) as u8, len as u8];
                out.reserve(header.len() + len);
                out.extend_from_slice(&header);
                let start = out.len();
                out.extend_from_slice(plain);
                out.push(kind);
                let inner = &mut out[start..];
                let tag = match aead {
                    RecordAead::Aes128Gcm(gcm) => gcm.seal_in_place(&nonce, &header, inner),
                    RecordAead::Aes256Gcm(gcm) => gcm.seal_in_place(&nonce, &header, inner),
                    RecordAead::ChaCha20Poly1305(chacha) => chacha.seal_in_place(&nonce, &header, inner),
                };
                out.extend_from_slice(&tag);
            }
            Protect::Tls12 { aead, iv, .. } => {
                // GCM sends the sequence number explicitly. ChaCha20 carries no nonce.
                let nonce = sequence_nonce(*iv, seq);
                let explicit = if matches!(aead, RecordAead::ChaCha20Poly1305(_)) { &[][..] } else { &nonce[4..] };
                let len = explicit.len() + plain.len() + 16;
                out.extend_from_slice(&[kind, 3, 3, (len >> 8) as u8, len as u8]);
                out.extend_from_slice(explicit);
                aead.seal(&nonce, &aad12(seq, kind, plain.len()), plain, out);
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn open(&mut self, header: &[u8; 5], payload: &[u8]) -> Result<(u8, Vec<u8>), TlsError> {
        let mut plain = Vec::new();
        Ok((self.open_into(header, payload, &mut plain)?, plain))
    }

    /// The content type of the record (`header` and `payload` as received), its plaintext in
    /// `plain`.
    fn open_into(&mut self, header: &[u8; 5], payload: &[u8], plain: &mut Vec<u8>) -> Result<u8, TlsError> {
        let seq = self.next_seq()?;
        plain.clear();
        match self {
            Protect::Tls13 { aead, iv, .. } => {
                if header[0] != CT_APPLICATION_DATA {
                    return Err(TlsError::UnexpectedMessage);
                }
                let nonce = sequence_nonce(*iv, seq);
                if !aead.open(&nonce, header, payload, plain) {
                    return Err(TlsError::BadRecordMac);
                }
                // The content type is the last byte that is not padding.
                let end = plain.iter().rposition(|&b| b != 0).ok_or(TlsError::UnexpectedMessage)?;
                let kind = plain[end];
                plain.truncate(end);
                if plain.len() > MAX_PLAINTEXT {
                    return Err(TlsError::RecordOverflow);
                }
                Ok(kind)
            }
            Protect::Tls12 { aead, iv, .. } => {
                let (nonce, sealed) = match aead {
                    RecordAead::ChaCha20Poly1305(_) => (sequence_nonce(*iv, seq), payload),
                    _ => {
                        let (explicit, sealed) = payload.split_at_checked(8).ok_or(TlsError::BadRecordMac)?;
                        let mut nonce = *iv;
                        nonce[4..].copy_from_slice(explicit);
                        (nonce, sealed)
                    }
                };
                let len = sealed.len().checked_sub(16).ok_or(TlsError::BadRecordMac)?;
                if len > MAX_PLAINTEXT {
                    return Err(TlsError::RecordOverflow);
                }
                if !aead.open(&nonce, &aad12(seq, header[0], len), sealed, plain) {
                    return Err(TlsError::BadRecordMac);
                }
                Ok(header[0])
            }
        }
    }
}

impl TlsConn {
    pub(super) fn traffic_keys(&self, secret: &HashBuf) -> Protect {
        Protect::tls13(self.suite, secret).with_backends(&self.client_cfg)
    }

    /// Accelerate both directions of an established AES-128-GCM connection,
    /// including subsequent TLS 1.3 traffic keys.
    pub fn set_aes128_gcm_backend(&mut self, backend: crypto::Aes128GcmBackend) {
        for keys in [&mut self.read, &mut self.write] {
            if let Some(gcm) = keys.as_mut().and_then(Protect::aes128_gcm) {
                gcm.set_backend(backend);
            }
        }
    }

    /// `set_aes128_gcm_backend` for an AES-256-GCM connection.
    pub fn set_aes256_gcm_backend(&mut self, backend: Aes256GcmBackend) {
        for keys in [&mut self.read, &mut self.write] {
            if let Some(gcm) = keys.as_mut().and_then(Protect::aes256_gcm) {
                gcm.set_backend(backend);
            }
        }
    }

    /// Whole-record AES-GCM for every protected record of a connection that has no keys yet:
    /// its handshake, its data under either key size, and its later traffic keys.
    pub fn set_gcm_backends(&mut self, aes128: Option<crypto::Aes128GcmBackend>, aes256: Option<Aes256GcmBackend>) {
        // `traffic_keys` reads these for a server's keys too.
        (self.client_cfg.aes128_gcm, self.client_cfg.aes256_gcm) = (aes128, aes256);
    }

    /// Whether a whole-record AES-GCM backend is installed in both directions.
    pub fn has_record_backend(&self) -> bool {
        [&self.read, &self.write].into_iter().all(|keys| match keys {
            Some(Protect::Tls12 { aead, .. } | Protect::Tls13 { aead, .. }) => match aead {
                RecordAead::Aes128Gcm(gcm) => gcm.backend.is_some(),
                RecordAead::Aes256Gcm(gcm) => gcm.backend.is_some(),
                RecordAead::ChaCha20Poly1305(_) => false,
            },
            None => false,
        })
    }

    /// Optional outbound CTR fallback on hosts without full record acceleration.
    pub fn set_aes128_ctr(&mut self, ctr: crypto::Aes128Ctr) {
        if let Some(gcm) = self.write.as_mut().and_then(Protect::aes128_gcm) {
            gcm.ctr = Some(ctr);
        }
    }

    /// Plaintext bytes already decrypted and buffered for reading.
    pub fn buffered_app_len(&self) -> usize {
        self.app_in.len()
    }

    /// Whether the peer sent close_notify: no more application data comes.
    pub fn peer_closed(&self) -> bool {
        self.peer_closed
    }

    /// Moves the bytes waiting for the wire to `out`.
    pub fn take_wire(&mut self, out: &mut Vec<u8>) {
        if out.is_empty() {
            // The stream returns its drained allocation for the next record.
            if !self.tx.is_empty() {
                std::mem::swap(out, &mut self.tx);
            }
        } else {
            out.append(&mut self.tx);
        }
    }

    /// Takes bytes from the wire: records are processed as they complete. An error ends the
    /// connection (its alert is in `take_wire`).
    pub fn feed_wire(&mut self, bytes: &[u8]) -> Result<(), TlsError> {
        if let State::Failed(e) = self.state {
            return Err(e);
        }
        // Out of `self`, so that a record is processed where it arrived.
        let mut rx = std::mem::take(&mut self.rx);
        rx.extend_from_slice(bytes);
        let mut at = 0;
        let result = loop {
            let rest = &rx[at..];
            if rest.len() < 5 {
                break Ok(());
            }
            let len = u16::from_be_bytes([rest[3], rest[4]]) as usize;
            if len > MAX_RECORD {
                break Err(TlsError::RecordOverflow);
            }
            if rest.len() < 5 + len {
                break Ok(());
            }
            let header: [u8; 5] = rest[..5].try_into().unwrap();
            at += 5 + len;
            if let Err(e) = self.on_record(&header, &rest[5..5 + len]) {
                break Err(e);
            }
        };
        rx.drain(..at);
        self.rx = rx;
        result.map_err(|e| self.fail(e))
    }

    /// Ends the connection for `e`: the alert goes out (protected when keys are in place).
    fn fail(&mut self, e: TlsError) -> TlsError {
        if let Some(alert) = e.alert() {
            self.send_alert(2, alert);
        }
        self.state = State::Failed(e);
        e
    }

    fn send_alert(&mut self, level: u8, description: u8) {
        let body = [level, description];
        match self.write.as_mut() {
            Some(write) => {
                let _ = write.seal(CT_ALERT, &body, &mut self.tx);
            }
            None => plain_record(&mut self.tx, CT_ALERT, 0x0303, &body),
        }
    }

    /// Sends handshake bytes: protected once there are keys.
    pub(super) fn send_handshake(&mut self, msg: &[u8]) -> Result<(), TlsError> {
        match self.write.as_mut() {
            Some(write) => {
                for chunk in msg.chunks(MAX_PLAINTEXT) {
                    write.seal(CT_HANDSHAKE, chunk, &mut self.tx)?;
                }
            }
            None => plain_record(&mut self.tx, CT_HANDSHAKE, 0x0303, msg),
        }
        Ok(())
    }

    fn on_record(&mut self, header: &[u8; 5], payload: &[u8]) -> Result<(), TlsError> {
        if self.version == Some(NegotiatedVersion::Tls12Compat) && header[1..3] != [3, 3] {
            return Err(TlsError::ProtocolVersion);
        }
        if header[0] == CT_CHANGE_CIPHER_SPEC {
            if payload != [1] {
                return Err(TlsError::UnexpectedMessage);
            }
            return match self.state {
                State::Client12WaitChangeCipherSpec | State::Server12WaitChangeCipherSpec => {
                    self.key_change_aligned()?;
                    self.read = Some(self.pending_read12.take().ok_or(TlsError::InternalError)?);
                    self.state = if self.is_client { State::Client12WaitFinished } else { State::Server12WaitFinished };
                    Ok(())
                }
                // TLS 1.3's middlebox compatibility: ignored during the handshake.
                State::Connected | State::Failed(_) => Err(TlsError::UnexpectedMessage),
                _ if self.version != Some(NegotiatedVersion::Tls12Compat) => Ok(()),
                _ => Err(TlsError::UnexpectedMessage),
            };
        }
        let Some(read) = self.read.as_mut() else {
            if payload.len() > MAX_PLAINTEXT {
                return Err(TlsError::RecordOverflow);
            }
            return self.on_plain(header[0], payload);
        };
        let mut plain = std::mem::take(read.plain());
        let kind = read.open_into(header, payload, &mut plain)?;
        let result = self.on_plain(kind, &plain);
        // To the keys of the next record, which this one may have changed.
        if let Some(read) = self.read.as_mut() {
            *read.plain() = plain;
        }
        result
    }

    /// Processes the content of one record, of content type `kind`.
    fn on_plain(&mut self, kind: u8, plain: &[u8]) -> Result<(), TlsError> {
        match kind {
            CT_ALERT => {
                if plain.len() != 2 {
                    return Err(TlsError::DecodeError);
                }
                match plain[1] {
                    0 => {
                        self.peer_closed = true;
                        Ok(())
                    }
                    90 if plain[0] == 1 => Ok(()), // user_canceled, a warning
                    code => Err(TlsError::PeerAlert(code)),
                }
            }
            CT_HANDSHAKE => {
                if plain.is_empty() {
                    return Err(TlsError::UnexpectedMessage);
                }
                self.hs_buf.extend_from_slice(plain);
                while self.hs_buf.len() >= 4 {
                    let len = (self.hs_buf[1] as usize) << 16 | (self.hs_buf[2] as usize) << 8 | self.hs_buf[3] as usize;
                    if len > MAX_HANDSHAKE_MESSAGE {
                        return Err(TlsError::DecodeError);
                    }
                    if self.hs_buf.len() < 4 + len {
                        break;
                    }
                    let msg: Vec<u8> = self.hs_buf.drain(..4 + len).collect();
                    self.on_handshake(&msg)?;
                }
                Ok(())
            }
            CT_APPLICATION_DATA => {
                if self.state != State::Connected || self.read.is_none() {
                    return Err(TlsError::UnexpectedMessage);
                }
                self.app_in.extend(plain);
                Ok(())
            }
            _ => Err(TlsError::UnexpectedMessage),
        }
    }

    pub(super) fn on_key_update(&mut self, body: &[u8]) -> Result<(), TlsError> {
        let requested = match body {
            [0] => false,
            [1] => true,
            _ => return Err(TlsError::DecodeError),
        };
        self.key_change_aligned()?;
        let mut next = [0u8; 48];
        let n = self.suite.hash_len();
        self.suite.hkdf_expand_label(&self.read_secret, "traffic upd", &[], &mut next[..n]);
        self.read_secret = HashBuf::from_slice(&next[..n]);
        Protect::rekey(&mut self.read, self.suite, &self.read_secret);
        if requested && !self.write_closed {
            self.update_write_key(false)?;
        }
        Ok(())
    }

    /// Sends a KeyUpdate under the current key, then switches to the next one.
    fn update_write_key(&mut self, request_peer: bool) -> Result<(), TlsError> {
        let msg = handshake(HS_KEY_UPDATE, |m| m.push(u8::from(request_peer)));
        self.send_handshake(&msg)?;
        let mut next = [0u8; 48];
        let n = self.suite.hash_len();
        self.suite.hkdf_expand_label(&self.write_secret, "traffic upd", &[], &mut next[..n]);
        self.write_secret = HashBuf::from_slice(&next[..n]);
        Protect::rekey(&mut self.write, self.suite, &self.write_secret);
        Ok(())
    }

    /// TLS 1.3: updates this side's sending key and asks the peer to update its own.
    pub fn request_key_update(&mut self) -> Result<(), TlsError> {
        if self.state != State::Connected || self.version != Some(NegotiatedVersion::Tls13) {
            return Err(TlsError::NotReady);
        }
        self.update_write_key(true)
    }

    /// Protects `plain` for the wire (in records of at most 16 KiB). Returns its length.
    pub fn write_app(&mut self, plain: &[u8]) -> Result<usize, TlsError> {
        if let State::Failed(e) = self.state {
            return Err(e);
        }
        if self.state != State::Connected {
            return Err(TlsError::NotReady);
        }
        if self.write_closed {
            return Err(TlsError::Closed);
        }
        for chunk in plain.chunks(MAX_PLAINTEXT) {
            if self.version == Some(NegotiatedVersion::Tls13) && self.write.as_ref().is_some_and(|w| w.seq() >= self.key_update_after) {
                self.update_write_key(false)?;
            }
            let write = self.write.as_mut().ok_or(TlsError::InternalError)?;
            if let Err(e) = write.seal(CT_APPLICATION_DATA, chunk, &mut self.tx) {
                return Err(self.fail(e));
            }
        }
        Ok(plain.len())
    }

    /// Copies received application data to `out`. 0: none waiting (see `peer_closed`).
    pub fn read_app(&mut self, out: &mut [u8]) -> Result<usize, TlsError> {
        let n = out.len().min(self.app_in.len());
        for (o, b) in out.iter_mut().zip(self.app_in.drain(..n)) {
            *o = b;
        }
        if n == 0 {
            if let State::Failed(e) = self.state {
                return Err(e);
            }
        }
        Ok(n)
    }

    /// Sends close_notify: this side writes no more.
    pub fn close_notify(&mut self) {
        if !self.write_closed && !matches!(self.state, State::Failed(_)) {
            self.send_alert(1, 0);
            self.write_closed = true;
        }
    }
}

/// A `TlsConn` over a byte stream: the handshake runs in the constructor; then `Read` and
/// `Write` carry application data.
///
/// Protected bytes the socket has not taken yet (a write that timed out or would block part
/// way) stay in `wire_out` from `wire_off` on and go first on the next write or flush: a record
/// is never cut short on the wire.
pub struct TlsStream<S: Read + Write> {
    pub(super) conn: TlsConn,
    pub(super) sock: S,
    pub(super) buf: Vec<u8>,
    pub(super) wire_out: Vec<u8>,
    pub(super) wire_off: usize,
}

/// A write that only has to wait (the protected bytes are kept for the next try).
fn is_retry(e: &std::io::Error) -> bool {
    matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)
}

/// Splits 96 random bytes: the hello's random, the X25519 and the P-256 ephemeral secrets.
fn split_random(random: &[u8; 96]) -> ([u8; 32], [u8; 32], [u8; 32]) {
    (random[..32].try_into().unwrap(), random[32..64].try_into().unwrap(), random[64..].try_into().unwrap())
}

impl<S: Read + Write> TlsStream<S> {
    /// Connects as a client over `sock` (96 bytes of `random` for its secrets).
    pub fn connect(sock: S, cfg: TlsClientConfig, random: &[u8; 96]) -> std::io::Result<Self> {
        let (r, x, p) = split_random(random);
        TlsStream { conn: TlsConn::new_client(cfg, r, x, p)?, sock, buf: vec![0; 1 << 14], wire_out: Vec::new(), wire_off: 0 }.handshake()
    }

    /// Accepts a client over `sock` (96 bytes of `random` for its secrets).
    pub fn accept(sock: S, cfg: TlsServerConfig, random: &[u8; 96]) -> std::io::Result<Self> {
        Self::accept_alpn(sock, cfg, random, &[])
    }

    /// `accept` with this host's AES-GCM, if any (`TlsConn::set_gcm_backends`).
    pub fn accept_with_gcm(
        sock: S, cfg: TlsServerConfig, random: &[u8; 96], aes128: Option<crypto::Aes128GcmBackend>, aes256: Option<Aes256GcmBackend>,
    ) -> std::io::Result<Self> {
        Self::accept_alpn_with_gcm(sock, cfg, random, &[], aes128, aes256)
    }

    /// `accept_alpn` with this host's AES-GCM, as `accept_with_gcm`.
    pub fn accept_alpn_with_gcm(
        sock: S, cfg: TlsServerConfig, random: &[u8; 96], alpn: &[&[u8]], aes128: Option<crypto::Aes128GcmBackend>, aes256: Option<Aes256GcmBackend>,
    ) -> std::io::Result<Self> {
        let (r, x, p) = split_random(random);
        let mut conn = TlsConn::new_server(cfg, r, x, p)?;
        conn.set_server_alpn(alpn);
        conn.set_gcm_backends(aes128, aes256);
        TlsStream { conn, sock, buf: vec![0; 1 << 14], wire_out: Vec::new(), wire_off: 0 }.handshake()
    }

    pub fn set_aes128_gcm_backend(&mut self, backend: crypto::Aes128GcmBackend) {
        self.conn.set_aes128_gcm_backend(backend);
    }

    /// Accelerate only the server's outbound AES-128-GCM application records.
    /// The backend receives this connection's expanded write key.
    pub fn accept_with_aes128_ctr(sock: S, cfg: TlsServerConfig, random: &[u8; 96], ctr: crypto::Aes128Ctr) -> std::io::Result<Self> {
        let mut stream = Self::accept(sock, cfg, random)?;
        stream.conn.set_aes128_ctr(ctr);
        Ok(stream)
    }

    /// `accept`, choosing from `alpn` (most preferred first) the protocol the client offers.
    pub fn accept_alpn(sock: S, cfg: TlsServerConfig, random: &[u8; 96], alpn: &[&[u8]]) -> std::io::Result<Self> {
        Self::accept_alpn_with_gcm(sock, cfg, random, alpn, None, None)
    }

    /// Writes what is kept of earlier records, then what the connection has made since. An
    /// error leaves every byte not yet written in `wire_out[wire_off..]`.
    fn flush_wire(&mut self) -> std::io::Result<()> {
        loop {
            if self.wire_off == self.wire_out.len() {
                self.wire_out.clear();
                self.wire_off = 0;
                self.conn.take_wire(&mut self.wire_out);
                if self.wire_out.is_empty() {
                    return Ok(());
                }
            }
            match self.sock.write(&self.wire_out[self.wire_off..]) {
                Ok(0) => return Err(std::io::Error::new(std::io::ErrorKind::WriteZero, "peer closed during TLS write")),
                Ok(n) => self.wire_off += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    }

    /// Reads once from the socket and feeds what came. False at its end.
    fn pull(&mut self) -> std::io::Result<bool> {
        let n = loop {
            match self.sock.read(&mut self.buf) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                r => break r?,
            }
        };
        if n == 0 {
            return Ok(false);
        }
        let fed = self.conn.feed_wire(&self.buf[..n]);
        if fed.is_err() {
            // The alert goes out if it can; the error reported is the connection's own.
            let _ = self.flush_wire();
            fed?;
        }
        // An alert, a KeyUpdate answer, the next flight. One that has to wait is kept.
        match self.flush_wire() {
            Err(e) if !is_retry(&e) => return Err(e),
            _ => {}
        }
        Ok(true)
    }

    fn handshake(mut self) -> std::io::Result<Self> {
        self.flush_wire()?;
        while !self.conn.handshake_done() {
            if !self.pull()? {
                return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "the peer closed the connection during the TLS handshake"));
            }
        }
        Ok(self)
    }

    pub fn conn(&self) -> &TlsConn {
        &self.conn
    }

    pub fn take_session_tickets(&mut self) -> Vec<TlsSessionTicket> {
        self.conn.take_session_tickets()
    }

    pub fn get_ref(&self) -> &S {
        &self.sock
    }

    pub fn get_mut(&mut self) -> &mut S {
        &mut self.sock
    }

    /// Decrypted plaintext bytes buffered inside the TLS connection.
    pub fn buffered(&self) -> usize {
        self.conn.buffered_app_len()
    }

    /// Sends close_notify.
    pub fn close(&mut self) -> std::io::Result<()> {
        self.conn.close_notify();
        self.flush_wire()?;
        self.sock.flush()
    }
}

impl<S: Read + Write> Read for TlsStream<S> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        loop {
            let n = self.conn.read_app(out)?;
            if n > 0 || self.conn.peer_closed() {
                return Ok(n);
            }
            if !self.pull()? {
                return Ok(0);
            }
        }
    }
}

impl<S: Read + Write> Write for TlsStream<S> {
    /// Accept one record at a time so a stalled socket holds only one record
    /// and duplex callers can service ready input between records. A short
    /// socket write leaves the accepted record queued for the next call.
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.flush_wire()?;
        if data.is_empty() {
            return Ok(0);
        }
        let n = self.conn.write_app(&data[..data.len().min(MAX_PLAINTEXT)])?;
        match self.flush_wire() {
            Err(e) if !is_retry(&e) => Err(e),
            _ => Ok(n),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.flush_wire()?;
        self.sock.flush()
    }
}

#[test]
fn whole_record_backend_survives_rekey_and_can_decline() {
    let suite = TlsCipherSuite::Aes128GcmSha256;
    let initial = HashBuf::from_slice(&[0x72; 32]);
    let next = HashBuf::from_slice(&[0x31; 32]);
    let mut keys = Some(Protect::tls13(suite, &initial));
    keys.as_mut().unwrap().aes128_gcm().unwrap().set_backend(crypto::Aes128GcmBackend {
        seal: |_, _, _, _, _| false,
        open: |_, _, _, _, _| None,
    });
    Protect::rekey(&mut keys, suite, &next);
    let gcm = keys.as_mut().unwrap().aes128_gcm().unwrap();
    assert!(gcm.backend.is_some());
    let mut wire = vec![3];
    gcm.seal(&[1; 12], b"header", b"data", &mut wire);
    let mut out = vec![7];
    assert!(gcm.open(&[1; 12], b"header", &wire[1..], &mut out));
    assert_eq!(out, b"\x07data");
    // A definitive rejection must never be retried by the portable path.
    gcm.backend.as_mut().unwrap().open = |_, _, _, _, _| Some(false);
    assert!(!gcm.open(&[1; 12], b"header", &wire[1..], &mut out));
    assert_eq!(out, b"\x07data");
}

#[test]
fn draining_records_reuses_storage_and_preserves_a_wire_prefix() {
    let mut conn = TlsConn::new(false, [1; 32], [2; 32], [3; 32]);
    conn.tx.extend_from_slice(b"one");
    let record = conn.tx.as_ptr();
    let mut wire = Vec::with_capacity(8);
    let spare = wire.as_ptr();
    conn.take_wire(&mut wire);
    assert_eq!(wire.as_ptr(), record);
    assert_eq!(conn.tx.as_ptr(), spare);
    assert!(conn.tx.is_empty());
    conn.tx.extend_from_slice(b"two");
    conn.take_wire(&mut wire);
    assert_eq!(wire, b"onetwo");
    assert!(conn.tx.is_empty());
}

#[test]
fn every_suite_seals_and_opens_in_kept_storage() {
    use TlsCipherSuite::*;
    let data: Vec<u8> = (0..MAX_PLAINTEXT).map(|i| (i * 7) as u8).collect();
    for (suite, key_len, iv_len) in [(Aes128GcmSha256, 16, 4), (Aes256GcmSha384, 32, 4), (ChaCha20Poly1305Sha256, 32, 12)] {
        let tls12 = || Protect::tls12(suite, &[0x31; 32][..key_len], &[0x55; 12][..iv_len]);
        let secret = HashBuf::from_slice(&[0x72; 48][..suite.hash_len()]);
        let tls13 = || Protect::tls13(suite, &secret);
        for (mut write, mut read) in [(tls12(), tls12()), (tls13(), tls13())] {
            let (mut wire, mut plain) = (Vec::new(), Vec::new());
            let mut kept = None;
            for len in [MAX_PLAINTEXT, 0, 1, 4096, MAX_PLAINTEXT] {
                wire.clear();
                write.seal(CT_APPLICATION_DATA, &data[..len], &mut wire).unwrap();
                let (header, payload) = wire.split_first_chunk().unwrap();
                assert_eq!(read.open_into(header, payload, &mut plain), Ok(CT_APPLICATION_DATA));
                assert_eq!(plain, data[..len]);
                let storage = [&wire, &plain].map(|v| (v.as_ptr(), v.capacity()));
                assert_eq!(*kept.get_or_insert(storage), storage);
            }
        }
    }
}
