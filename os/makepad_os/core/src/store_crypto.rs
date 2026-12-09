//! Authenticated vault header, per-path records, and store extent blocks.
//! All integers on disk are little-endian. The caller supplies fresh CSPRNG
//! nonces for writes and atomically replaces the whole header after enrollment.
#![deny(unsafe_code)]

use crate::{
    aead::{constant_time_eq, wipe_bytes, RecordCipher, SecretKey},
    hal::HalError,
    kdf::{argon2id_derive, hkdf_sha256, hmac_stream, pbkdf2_hmac_sha256, Argon2Params},
};

pub const VAULT_MAGIC: [u8; 8] = *b"MKPVLT01";
pub const VAULT_VERSION: u16 = 1;
pub const VAULT_MAX_SLOTS: usize = 4;
pub const VAULT_HEADER_KEY: &[u8] = b"/secrets/.vault_hdr";
pub const SECRET_MAGIC: [u8; 8] = *b"MKPSEC01";
pub const SECRET_OVERHEAD: usize = 64;
pub const EXTENT_KIND_SECRET_VAULT: u8 = 7;

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VaultCipher {
    XChaCha20Poly1305 = 1,
    Aes256Gcm = 2,
}

impl VaultCipher {
    fn prepare(self, key: &[u8; 32], nonce: &[u8; 24]) -> RecordCipher {
        match self {
            Self::XChaCha20Poly1305 => RecordCipher::xchacha(key, nonce),
            Self::Aes256Gcm => RecordCipher::aes(key, nonce),
        }
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeySlotKind {
    Empty = 0,
    Argon2idPassphrase = 1,
    Pbkdf2Passphrase = 2,
    Tpm2CrbSealed = 3,
    RecoveryKey = 4,
}

#[derive(Clone, Copy, Debug)]
pub struct KeySlot {
    pub kind: KeySlotKind,
    pub salt: [u8; 16],
    pub param0: u32,
    pub param1: u32,
    pub param2: u32,
    pub wrap_nonce: [u8; 24],
    pub wrapped_dek: [u8; 32],
    pub wrap_tag: [u8; 16],
    pub tpm_blob: [u8; 512],
    pub tpm_blob_len: u16,
}

impl KeySlot {
    pub const EMPTY: Self = Self {
        kind: KeySlotKind::Empty,
        salt: [0; 16],
        param0: 0,
        param1: 0,
        param2: 0,
        wrap_nonce: [0; 24],
        wrapped_dek: [0; 32],
        wrap_tag: [0; 16],
        tpm_blob: [0; 512],
        tpm_blob_len: 0,
    };

    fn valid(&self) -> bool {
        if self.kind == KeySlotKind::Tpm2CrbSealed {
            (1..=512).contains(&self.tpm_blob_len) && u32::from(self.tpm_blob_len) == self.param2
        } else {
            self.tpm_blob_len == 0
        }
    }

    fn wrapping_key(&self, passphrase: &[u8], workspace: &mut [u64], out: &mut [u8; 32]) -> Result<(), HalError> {
        match self.kind {
            KeySlotKind::Argon2idPassphrase => {
                let params = Argon2Params { mem_kib: self.param0, iterations: self.param1, lanes: self.param2 };
                argon2id_derive(passphrase, &self.salt, params, workspace, out)
            }
            KeySlotKind::Pbkdf2Passphrase if self.param0 != 0 => {
                pbkdf2_hmac_sha256(passphrase, &self.salt, self.param0, out);
                Ok(())
            }
            _ => Err(HalError::InvalidArg),
        }
    }

    fn aad(&self, id: &[u8; 16], index: usize) -> [u8; 38] {
        let mut aad = [0; 38];
        aad[..8].copy_from_slice(&VAULT_MAGIC);
        aad[8..24].copy_from_slice(id);
        aad[24] = index as u8;
        aad[25] = self.kind as u8;
        for (dst, n) in aad[26..].chunks_exact_mut(4).zip([self.param0, self.param1, self.param2]) {
            dst.copy_from_slice(&n.to_le_bytes());
        }
        aad
    }
}

pub struct VaultHeader {
    pub version: u16,
    pub cipher: VaultCipher,
    pub vault_id: [u8; 16],
    pub slots: [KeySlot; VAULT_MAX_SLOTS],
    pub header_mac: [u8; 32],
}

impl VaultHeader {
    // Magic, version, suite, id; four fixed slots in declaration order; MAC.
    pub const ENCODED_LEN: usize = 27 + VAULT_MAX_SLOTS * (1 + 16 + 12 + 24 + 32 + 16 + 512 + 2) + 32;

    fn body(&self, mut write: impl FnMut(&[u8])) {
        write(&VAULT_MAGIC);
        write(&self.version.to_le_bytes());
        write(&[self.cipher as u8]);
        write(&self.vault_id);
        for slot in &self.slots {
            write(&[slot.kind as u8]);
            write(&slot.salt);
            for param in [slot.param0, slot.param1, slot.param2] {
                write(&param.to_le_bytes());
            }
            write(&slot.wrap_nonce);
            write(&slot.wrapped_dek);
            write(&slot.wrap_tag);
            write(&slot.tpm_blob);
            write(&slot.tpm_blob_len.to_le_bytes());
        }
    }

    pub fn encode(&self, out: &mut [u8]) -> Result<usize, HalError> {
        if out.len() < Self::ENCODED_LEN || !self.valid() {
            return Err(HalError::InvalidArg);
        }
        let mut pos = 0;
        self.body(|b| {
            out[pos..pos + b.len()].copy_from_slice(b);
            pos += b.len();
        });
        out[pos..pos + 32].copy_from_slice(&self.header_mac);
        Ok(Self::ENCODED_LEN)
    }

    pub fn decode(mut bytes: &[u8]) -> Result<Self, HalError> {
        if bytes.len() != Self::ENCODED_LEN {
            return Err(HalError::Corrupt);
        }
        fn take<const N: usize>(b: &mut &[u8]) -> [u8; N] {
            let (field, rest) = b.split_first_chunk().unwrap();
            *b = rest;
            *field
        }
        if take(&mut bytes) != VAULT_MAGIC {
            return Err(HalError::Corrupt);
        }
        let version = u16::from_le_bytes(take(&mut bytes));
        let cipher = match take(&mut bytes) {
            [1] => VaultCipher::XChaCha20Poly1305,
            [2] => VaultCipher::Aes256Gcm,
            _ => return Err(HalError::Corrupt),
        };
        let vault_id = take(&mut bytes);
        let mut slots = [KeySlot::EMPTY; VAULT_MAX_SLOTS];
        for slot in &mut slots {
            let kind = match take(&mut bytes) {
                [0] => KeySlotKind::Empty,
                [1] => KeySlotKind::Argon2idPassphrase,
                [2] => KeySlotKind::Pbkdf2Passphrase,
                [3] => KeySlotKind::Tpm2CrbSealed,
                [4] => KeySlotKind::RecoveryKey,
                _ => return Err(HalError::Corrupt),
            };
            *slot = KeySlot {
                kind,
                salt: take(&mut bytes),
                param0: u32::from_le_bytes(take(&mut bytes)),
                param1: u32::from_le_bytes(take(&mut bytes)),
                param2: u32::from_le_bytes(take(&mut bytes)),
                wrap_nonce: take(&mut bytes),
                wrapped_dek: take(&mut bytes),
                wrap_tag: take(&mut bytes),
                tpm_blob: take(&mut bytes),
                tpm_blob_len: u16::from_le_bytes(take(&mut bytes)),
            };
        }
        let header = Self { version, cipher, vault_id, slots, header_mac: take(&mut bytes) };
        if !header.valid() {
            return Err(HalError::Corrupt);
        }
        Ok(header)
    }

    fn valid(&self) -> bool {
        self.version == VAULT_VERSION && self.slots.iter().all(KeySlot::valid)
    }

    fn mac(&self, dek: &[u8; 32]) -> [u8; 32] {
        let mut key = [0; 32];
        hkdf_sha256(&self.vault_id, dek, b"MKPVLT1/hdr-mac", &mut key);
        let mac = hmac_stream(&key, |hash| self.body(|part| hash.update(part)));
        wipe_bytes(&mut key);
        mac
    }
}

pub struct VaultSession {
    vault_id: [u8; 16],
    cipher: VaultCipher,
    master_key: SecretKey,
    kv_key: SecretKey,
    blk_key: SecretKey,
}

impl VaultSession {
    fn new(cipher: VaultCipher, vault_id: [u8; 16], dek: &[u8; 32]) -> Self {
        let subkey = |info: &[u8]| {
            let mut raw = [0; 32];
            hkdf_sha256(&vault_id, dek, info, &mut raw);
            let key = SecretKey::from_bytes(raw);
            wipe_bytes(&mut raw);
            key
        };
        Self {
            vault_id,
            cipher,
            master_key: SecretKey::from_bytes(*dek),
            kv_key: subkey(b"MKPVLT1/kv-v1"),
            blk_key: subkey(b"MKPVLT1/blk-v1"),
        }
    }

    pub fn create_with_passphrase(
        cipher: VaultCipher,
        vault_id: [u8; 16],
        mut master_key: [u8; 32],
        passphrase: &[u8],
        salt: [u8; 16],
        wrap_nonce: [u8; 24],
        params: Argon2Params,
        workspace: &mut [u64],
    ) -> Result<(Self, VaultHeader), HalError> {
        let session = Self::new(cipher, vault_id, &master_key);
        let mut header = VaultHeader {
            version: VAULT_VERSION,
            cipher,
            vault_id,
            slots: [KeySlot::EMPTY; VAULT_MAX_SLOTS],
            header_mac: [0; 32],
        };
        header.header_mac = header.mac(&master_key);
        wipe_bytes(&mut master_key);
        session.set_passphrase(&mut header, 0, passphrase, salt, wrap_nonce, params, workspace)?;
        Ok((session, header))
    }

    pub fn unlock_raw_dek(header: &VaultHeader, mut dek: [u8; 32]) -> Result<Self, HalError> {
        let result = if header.valid() && constant_time_eq(&header.mac(&dek), &header.header_mac) {
            Ok(Self::new(header.cipher, header.vault_id, &dek))
        } else {
            Err(HalError::Corrupt)
        };
        wipe_bytes(&mut dek);
        result
    }

    fn unwrap_slot(header: &VaultHeader, index: usize, key: &[u8; 32]) -> Result<Self, HalError> {
        let slot = &header.slots[index];
        let mut dek = slot.wrapped_dek;
        if !header.cipher.prepare(key, &slot.wrap_nonce).open(
            &[&slot.aad(&header.vault_id, index)],
            &mut dek,
            &slot.wrap_tag,
        ) {
            return Err(HalError::Corrupt);
        }
        let result = Self::unlock_raw_dek(header, dek);
        wipe_bytes(&mut dek);
        result
    }

    /// Opening a header from disk performs its declared KDF work before MAC verification.
    /// The mount can inspect the decoded slot costs against its unlock policy first.
    pub fn unlock_passphrase(header: &VaultHeader, passphrase: &[u8], workspace: &mut [u64]) -> Result<Self, HalError> {
        if !header.valid() {
            return Err(HalError::Corrupt);
        }
        let mut error = HalError::Corrupt;
        for (i, slot) in header.slots.iter().enumerate() {
            if !matches!(slot.kind, KeySlotKind::Argon2idPassphrase | KeySlotKind::Pbkdf2Passphrase) {
                continue;
            }
            let mut key = [0; 32];
            if let Err(e) = slot.wrapping_key(passphrase, workspace, &mut key) {
                error = e;
                continue;
            }
            let result = Self::unwrap_slot(header, i, &key);
            wipe_bytes(&mut key);
            if result.is_ok() {
                return result;
            }
        }
        Err(error)
    }

    pub fn unlock_recovery(header: &VaultHeader, index: usize, key: &[u8; 32]) -> Result<Self, HalError> {
        if header.slots.get(index).map(|s| s.kind) != Some(KeySlotKind::RecoveryKey) {
            return Err(HalError::InvalidArg);
        }
        Self::unwrap_slot(header, index, key)
    }

    // Authenticate the previous header before signing any slot edit, including removal.
    fn replace(&self, header: &mut VaultHeader, index: usize, slot: KeySlot) -> Result<(), HalError> {
        if index >= VAULT_MAX_SLOTS || !slot.valid() {
            return Err(HalError::InvalidArg);
        }
        let mut dek = self.master_key.to_bytes();
        let valid = self.vault_id == header.vault_id
            && self.cipher == header.cipher
            && header.valid()
            && constant_time_eq(&header.mac(&dek), &header.header_mac);
        if valid {
            header.slots[index] = slot;
            header.header_mac = header.mac(&dek);
        }
        wipe_bytes(&mut dek);
        if valid {
            Ok(())
        } else {
            Err(HalError::Corrupt)
        }
    }

    fn wrap(&self, header: &mut VaultHeader, index: usize, mut slot: KeySlot, key: &[u8; 32]) -> Result<(), HalError> {
        slot.wrapped_dek = self.master_key.to_bytes();
        slot.wrap_tag =
            self.cipher.prepare(key, &slot.wrap_nonce).seal(&[&slot.aad(&self.vault_id, index)], &mut slot.wrapped_dek);
        self.replace(header, index, slot)
    }

    pub fn set_passphrase(
        &self,
        header: &mut VaultHeader,
        index: usize,
        passphrase: &[u8],
        salt: [u8; 16],
        wrap_nonce: [u8; 24],
        params: Argon2Params,
        workspace: &mut [u64],
    ) -> Result<(), HalError> {
        let slot = KeySlot {
            kind: KeySlotKind::Argon2idPassphrase,
            salt,
            wrap_nonce,
            param0: params.mem_kib,
            param1: params.iterations,
            param2: params.lanes,
            ..KeySlot::EMPTY
        };
        let mut key = [0; 32];
        slot.wrapping_key(passphrase, workspace, &mut key)?;
        let result = self.wrap(header, index, slot, &key);
        wipe_bytes(&mut key);
        result
    }

    pub fn set_pbkdf2_passphrase(
        &self,
        header: &mut VaultHeader,
        index: usize,
        passphrase: &[u8],
        salt: [u8; 16],
        wrap_nonce: [u8; 24],
        iterations: u32,
    ) -> Result<(), HalError> {
        let slot =
            KeySlot { kind: KeySlotKind::Pbkdf2Passphrase, salt, wrap_nonce, param0: iterations, ..KeySlot::EMPTY };
        let mut key = [0; 32];
        slot.wrapping_key(passphrase, &mut [], &mut key)?;
        let result = self.wrap(header, index, slot, &key);
        wipe_bytes(&mut key);
        result
    }

    pub fn set_recovery_key(
        &self,
        header: &mut VaultHeader,
        index: usize,
        key: &[u8; 32],
        wrap_nonce: [u8; 24],
    ) -> Result<(), HalError> {
        self.wrap(header, index, KeySlot { kind: KeySlotKind::RecoveryKey, wrap_nonce, ..KeySlot::EMPTY }, key)
    }

    /// The caller seals the DEK under its SRK and returns the length of the TPM2B_PRIVATE/PUBLIC pair.
    pub fn set_tpm_slot(
        &self,
        header: &mut VaultHeader,
        index: usize,
        srk_handle: u32,
        seal: impl FnOnce(&[u8; 32], &mut [u8; 512]) -> Result<usize, HalError>,
    ) -> Result<(), HalError> {
        let mut slot = KeySlot { kind: KeySlotKind::Tpm2CrbSealed, param1: srk_handle, ..KeySlot::EMPTY };
        let mut dek = self.master_key.to_bytes();
        let result = seal(&dek, &mut slot.tpm_blob);
        wipe_bytes(&mut dek);
        slot.tpm_blob_len = u16::try_from(result?).map_err(|_| HalError::InvalidArg)?;
        slot.param2 = u32::from(slot.tpm_blob_len);
        self.replace(header, index, slot)
    }

    pub fn remove_slot(&self, header: &mut VaultHeader, index: usize) -> Result<(), HalError> {
        self.replace(header, index, KeySlot::EMPTY)
    }

    fn engine(&self, key: &SecretKey, nonce: &[u8; 24]) -> RecordCipher {
        let mut raw = key.to_bytes();
        let engine = self.cipher.prepare(&raw, nonce);
        wipe_bytes(&mut raw);
        engine
    }

    pub fn seal_record(
        &self,
        key_path: &[u8],
        record_seq: u64,
        nonce: [u8; 24],
        plaintext: &[u8],
        out: &mut [u8],
    ) -> Result<usize, HalError> {
        let path_len = u16::try_from(key_path.len()).map_err(|_| HalError::InvalidArg)?.to_le_bytes();
        let len = u32::try_from(plaintext.len()).map_err(|_| HalError::InvalidArg)?;
        let total = plaintext.len().checked_add(SECRET_OVERHEAD).ok_or(HalError::InvalidArg)?;
        let out = out.get_mut(..total).ok_or(HalError::NoSpace)?;
        let (prefix, body) = out.split_at_mut(48);
        prefix[..8].copy_from_slice(&SECRET_MAGIC);
        prefix[8..10].copy_from_slice(&VAULT_VERSION.to_le_bytes());
        prefix[10..12].copy_from_slice(&[self.cipher as u8, 0]);
        prefix[12..20].copy_from_slice(&record_seq.to_le_bytes());
        prefix[20..44].copy_from_slice(&nonce);
        prefix[44..].copy_from_slice(&len.to_le_bytes());
        let (ct, tag) = body.split_at_mut(plaintext.len());
        ct.copy_from_slice(plaintext);
        let aad: &[&[u8]] = &[&prefix[..12], &self.vault_id, &prefix[12..20], &path_len, key_path];
        tag.copy_from_slice(&self.engine(&self.kv_key, &nonce).seal(aad, ct));
        Ok(total)
    }

    pub fn open_record(&self, key_path: &[u8], envelope: &[u8], out: &mut [u8]) -> Result<usize, HalError> {
        let result = (|| {
            let (prefix, body) = envelope.split_first_chunk::<48>().ok_or(HalError::Corrupt)?;
            let len = u32::from_le_bytes(prefix[44..].try_into().unwrap()) as usize;
            if prefix[..8] != SECRET_MAGIC
                || prefix[8..10] != VAULT_VERSION.to_le_bytes()
                || prefix[10..12] != [self.cipher as u8, 0]
                || body.len().checked_sub(16) != Some(len)
            {
                return Err(HalError::Corrupt);
            }
            let path_len = u16::try_from(key_path.len()).map_err(|_| HalError::InvalidArg)?.to_le_bytes();
            let aad: &[&[u8]] = &[&prefix[..12], &self.vault_id, &prefix[12..20], &path_len, key_path];
            let buf = out.get_mut(..len).ok_or(HalError::NoSpace)?;
            buf.copy_from_slice(&body[..len]);
            let cipher = self.engine(&self.kv_key, prefix[20..44].try_into().unwrap());
            if !cipher.open(aad, buf, body[len..].try_into().unwrap()) {
                return Err(HalError::Corrupt);
            }
            Ok(len)
        })();
        if result.is_err() {
            wipe_bytes(out);
        }
        result
    }

    /// Block layout: 8-byte write generation, 24-byte nonce, 4048 ciphertext bytes, 16-byte tag.
    /// The first eight bytes of the fresh random nonce identify this write generation.
    pub fn seal_extent_block(
        &self,
        extent_id: u64,
        lba: u64,
        nonce: [u8; 24],
        plain: &[u8; 4048],
        out_block: &mut [u8; 4096],
    ) {
        let generation = u64::from_le_bytes(nonce[..8].try_into().unwrap());
        self.seal_extent_block_at_generation(extent_id, lba, generation, nonce, plain, out_block)
    }

    /// Use the store's own generation when the extent descriptor carries one.
    pub fn seal_extent_block_at_generation(
        &self,
        extent_id: u64,
        lba: u64,
        generation: u64,
        nonce: [u8; 24],
        plain: &[u8; 4048],
        out_block: &mut [u8; 4096],
    ) {
        let (header, body) = out_block.split_at_mut(32);
        header[..8].copy_from_slice(&generation.to_le_bytes());
        header[8..].copy_from_slice(&nonce);
        let (ct, tag) = body.split_at_mut(4048);
        ct.copy_from_slice(plain);
        let aad: &[&[u8]] = &[&self.vault_id, &extent_id.to_le_bytes(), &lba.to_le_bytes(), &header[..8]];
        tag.copy_from_slice(&self.engine(&self.blk_key, &nonce).seal(aad, ct));
    }

    pub fn open_extent_block(
        &self,
        extent_id: u64,
        lba: u64,
        block: &[u8; 4096],
        out_plain: &mut [u8; 4048],
    ) -> Result<(), HalError> {
        let generation = u64::from_le_bytes(block[..8].try_into().unwrap());
        self.open_extent_block_at_generation(extent_id, lba, generation, block, out_plain)
    }

    /// Bind an externally supplied generation as well as the generation in the block header.
    pub fn open_extent_block_at_generation(
        &self,
        extent_id: u64,
        lba: u64,
        generation: u64,
        block: &[u8; 4096],
        out_plain: &mut [u8; 4048],
    ) -> Result<(), HalError> {
        if block[..8] != generation.to_le_bytes() {
            wipe_bytes(out_plain);
            return Err(HalError::Corrupt);
        }
        let aad: &[&[u8]] = &[&self.vault_id, &extent_id.to_le_bytes(), &lba.to_le_bytes(), &block[..8]];
        let cipher = self.engine(&self.blk_key, block[8..32].try_into().unwrap());
        out_plain.copy_from_slice(&block[32..4080]);
        if cipher.open(aad, out_plain, block[4080..].try_into().unwrap()) {
            Ok(())
        } else {
            Err(HalError::Corrupt)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn vault_create_unlock_seal_open_and_tamper_resistance() {
        let params = Argon2Params { mem_kib: 8, iterations: 1, lanes: 1 };
        let mut ws = [0; 1024];
        let cookie = b"/secrets/browser/cookies.bin";
        let wg = b"/secrets/wireguard/wg0.key";
        for suite in [VaultCipher::XChaCha20Poly1305, VaultCipher::Aes256Gcm] {
            let create = |id, ws: &mut [u64]| {
                VaultSession::create_with_passphrase(suite, [id; 16], [3; 32], b"old", [4; 16], [5; 24], params, ws)
                    .unwrap()
            };
            let (session, mut header) = create(1, &mut ws);
            let (other, _) = create(2, &mut ws);
            let mut record = [0; 68];
            let mut key_record = [0; 67];
            assert_eq!(session.seal_record(cookie, 7, [8; 24], b"data", &mut record), Ok(68));
            session.seal_record(wg, 9, [9; 24], b"key", &mut key_record).unwrap();
            let mut out = [42; 9];
            assert_eq!(session.open_record(wg, &key_record, &mut out), Ok(3));
            assert_eq!(&out[..3], b"key");
            assert!(other.open_record(cookie, &record, &mut out).is_err());
            assert!(session.open_record(wg, &record, &mut out).is_err());
            for offset in [0, 8, 10, 11, 12, 20, 44, 48, 67] {
                let mut bad = record;
                bad[offset] ^= 1;
                out.fill(42);
                assert!(session.open_record(cookie, &bad, &mut out).is_err(), "offset {offset}");
                assert_eq!(out, [0; 9]);
            }
            for len in 0..record.len() {
                assert!(session.open_record(cookie, &record[..len], &mut out).is_err());
            }
            assert!(VaultSession::unlock_passphrase(&header, b"wrong", &mut ws).is_err());
            session
                .set_tpm_slot(&mut header, 1, 0x80000000, |dek, b| {
                    assert_eq!(dek, &[3; 32]);
                    b[..3].copy_from_slice(b"TPM");
                    Ok(3)
                })
                .unwrap();
            session.set_passphrase(&mut header, 0, b"new", [14; 16], [15; 24], params, &mut ws).unwrap();
            session.set_pbkdf2_passphrase(&mut header, 2, b"backup", [16; 16], [17; 24], 2).unwrap();
            session.set_recovery_key(&mut header, 3, &[33; 32], [18; 24]).unwrap();

            let mut disk = [0; VaultHeader::ENCODED_LEN];
            header.encode(&mut disk).unwrap();
            let mut header = VaultHeader::decode(&disk).unwrap();
            assert_eq!(&header.slots[1].tpm_blob[..3], b"TPM");
            assert!(VaultSession::unlock_passphrase(&header, b"old", &mut ws).is_err());
            for unlocked in [
                VaultSession::unlock_passphrase(&header, b"new", &mut ws),
                VaultSession::unlock_passphrase(&header, b"backup", &mut []),
                VaultSession::unlock_recovery(&header, 3, &[33; 32]),
                VaultSession::unlock_raw_dek(&header, [3; 32]),
            ] {
                assert_eq!(unlocked.unwrap().open_record(cookie, &record, &mut out), Ok(4));
                assert_eq!(&out[..4], b"data");
            }
            session.remove_slot(&mut header, 3).unwrap();
            assert!(VaultSession::unlock_recovery(&header, 3, &[33; 32]).is_err());
            header.slots[1].tpm_blob[2] ^= 1;
            assert!(VaultSession::unlock_passphrase(&header, b"new", &mut ws).is_err());
            assert!(session.remove_slot(&mut header, 1).is_err());
            assert!(VaultHeader::decode(&disk[..disk.len() - 1]).is_err());

            let mut block = [0; 4096];
            let mut opened = [0; 4048];
            session.seal_extent_block(3, 4, [9; 24], &[7; 4048], &mut block);
            session.open_extent_block(3, 4, &block, &mut opened).unwrap();
            assert_eq!(opened, [7; 4048]);
            assert!(session.open_extent_block(3, 5, &block, &mut opened).is_err());
            assert_eq!(opened, [0; 4048]);
            session.seal_extent_block_at_generation(3, 4, 10, [10; 24], &[7; 4048], &mut block);
            session.open_extent_block_at_generation(3, 4, 10, &block, &mut opened).unwrap();
            assert!(session.open_extent_block_at_generation(3, 4, 11, &block, &mut opened).is_err());
            block[0] ^= 1;
            assert!(session.open_extent_block(3, 4, &block, &mut opened).is_err());
        }
    }
}
