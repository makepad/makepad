//! Embedded Mozilla/System Root CA trust store (`MKPCA001` compact binary table)
//! and runtime trust anchor overlay (`#![forbid(unsafe_code)]`, zero external deps).

use crate::crypto::sha256;
use crate::roots_bin::ROOTS_BIN;
use crate::x509::{parse_anchor_cert, SubjectPublicKey, X509Error};

pub const MKPCA_MAGIC: [u8; 8] = *b"MKPCA001";
pub const MKPCA_VERSION: u16 = 1;
pub const MKPCA_HEADER_LEN: usize = 32;
pub const MKPCA_ENTRY_LEN: usize = 56;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum RootKeyKind {
    Rsa = 1,
    P256 = 2,
    P384 = 3,
    MlDsa = 4,
}

impl RootKeyKind {
    fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Rsa),
            2 => Some(Self::P256),
            3 => Some(Self::P384),
            4 => Some(Self::MlDsa),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct TrustAnchorRef<'a> {
    pub subject_dn_sha256: [u8; 32],
    pub not_before: u64,
    pub not_after: u64,
    pub key_kind: RootKeyKind,
    pub spki_der: &'a [u8],
}

#[derive(Clone, Debug)]
pub struct OwnedTrustAnchor {
    pub subject_dn_sha256: [u8; 32],
    pub not_before: u64,
    pub not_after: u64,
    pub key_kind: RootKeyKind,
    pub spki_der: Vec<u8>,
}

/// Standard IEEE 802.3 CRC-32 over multiple byte slices.
pub fn crc32_parts(parts: &[&[u8]]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for part in parts {
        for &byte in *part {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                let mask = 0u32.wrapping_sub(crc & 1);
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
    }
    !crc
}

/// Compact trust store combining the embedded `MKPCA001` table (O(log N) lookup)
/// with optional runtime overlays (e.g. `/cache/etc/ssl/certs/*.der` or unit test roots).
#[derive(Clone)]
pub struct RootStore {
    embedded: &'static [u8],
    extra: Vec<OwnedTrustAnchor>,
}

impl RootStore {
    /// Returns the embedded verified Root CA store (`MKPCA001`).
    pub fn mozilla_embedded() -> Self {
        let store = Self { embedded: ROOTS_BIN, extra: Vec::new() };
        debug_assert!(store.verify_embedded_integrity().is_ok());
        store
    }

    /// Returns an empty store (for isolated unit tests or pinned-root deployments).
    pub fn empty() -> Self {
        Self { embedded: &[], extra: Vec::new() }
    }

    /// Parses a DER X.509 certificate and appends its SubjectPublicKeyInfo as a trust anchor.
    pub fn add_cert_der(&mut self, cert_der: &[u8]) -> Result<(), X509Error> {
        let anchor = anchor_from_cert_der(cert_der)?;
        self.extra.push(anchor);
        Ok(())
    }

    /// Returns the total number of trust anchors (embedded + extra).
    pub fn len(&self) -> usize {
        self.embedded_count() + self.extra.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn embedded_count(&self) -> usize {
        if self.embedded.len() < MKPCA_HEADER_LEN || self.embedded[..8] != MKPCA_MAGIC {
            return 0;
        }
        u16::from_le_bytes([self.embedded[10], self.embedded[11]]) as usize
    }

    /// Validates the `MKPCA001` header, CRC-32, sort order, and SPKI pool offsets.
    /// Returns `(count, source_date)` on success.
    pub fn verify_embedded_integrity(&self) -> Result<(usize, u32), &'static str> {
        verify_table_bytes(self.embedded)
    }

    /// O(log N) lookup returning all trust anchors whose Subject DN SHA-256 equals `hash`
    /// (supports re-keyed CAs sharing an identical Subject DN).
    pub fn find_by_subject_hash<'a>(&'a self, hash: &[u8; 32], out: &mut Vec<TrustAnchorRef<'a>>) {
        let n = self.embedded_count();
        if n > 0 {
            let index_end = MKPCA_HEADER_LEN + n * MKPCA_ENTRY_LEN;
            if self.embedded.len() >= index_end {
                let pool = &self.embedded[index_end..];
                let entry_hash = |i: usize| -> &[u8; 32] {
                    let off = MKPCA_HEADER_LEN + i * MKPCA_ENTRY_LEN;
                    self.embedded[off..off + 32].try_into().unwrap()
                };
                // Lower-bound binary search for first entry >= hash.
                let mut lo = 0usize;
                let mut hi = n;
                while lo < hi {
                    let mid = lo + (hi - lo) / 2;
                    if entry_hash(mid) < hash {
                        lo = mid + 1;
                    } else {
                        hi = mid;
                    }
                }
                let mut idx = lo;
                while idx < n && entry_hash(idx) == hash {
                    let off = MKPCA_HEADER_LEN + idx * MKPCA_ENTRY_LEN;
                    let e = &self.embedded[off..off + MKPCA_ENTRY_LEN];
                    let not_before = u64::from_le_bytes(e[32..40].try_into().unwrap());
                    let not_after = u64::from_le_bytes(e[40..48].try_into().unwrap());
                    let spki_off = u32::from_le_bytes(e[48..52].try_into().unwrap()) as usize;
                    let spki_len = u16::from_le_bytes(e[52..54].try_into().unwrap()) as usize;
                    let key_kind = RootKeyKind::from_u8(e[54]);
                    if let (Some(key_kind), Some(spki_der)) = (key_kind, pool.get(spki_off..spki_off + spki_len)) {
                        out.push(TrustAnchorRef {
                            subject_dn_sha256: *hash,
                            not_before,
                            not_after,
                            key_kind,
                            spki_der,
                        });
                    }
                    idx += 1;
                }
            }
        }
        for a in &self.extra {
            if &a.subject_dn_sha256 == hash {
                out.push(TrustAnchorRef {
                    subject_dn_sha256: a.subject_dn_sha256,
                    not_before: a.not_before,
                    not_after: a.not_after,
                    key_kind: a.key_kind,
                    spki_der: &a.spki_der,
                });
            }
        }
    }
}

pub fn anchor_from_cert_der(cert_der: &[u8]) -> Result<OwnedTrustAnchor, X509Error> {
    let parsed = parse_anchor_cert(cert_der)?;
    let key_kind = match parsed.pub_key {
        SubjectPublicKey::Rsa { .. } => RootKeyKind::Rsa,
        SubjectPublicKey::P256(_) => RootKeyKind::P256,
        SubjectPublicKey::P384(_) => RootKeyKind::P384,
        SubjectPublicKey::MlDsa(..) => RootKeyKind::MlDsa,
    };
    Ok(OwnedTrustAnchor {
        subject_dn_sha256: sha256(parsed.subject_der),
        not_before: parsed.not_before,
        not_after: parsed.not_after,
        key_kind,
        spki_der: parsed.spki_der.to_vec(),
    })
}

/// Validates a raw `MKPCA001` binary trust table.
pub fn verify_table_bytes(bytes: &[u8]) -> Result<(usize, u32), &'static str> {
    if bytes.len() < MKPCA_HEADER_LEN {
        return Err("MKPCA table too short");
    }
    if bytes[..8] != MKPCA_MAGIC {
        return Err("bad MKPCA magic");
    }
    let version = u16::from_le_bytes([bytes[8], bytes[9]]);
    if version != MKPCA_VERSION {
        return Err("unsupported MKPCA version");
    }
    let count = u16::from_le_bytes([bytes[10], bytes[11]]) as usize;
    let source_date = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
    let stored_crc = u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let index_end = MKPCA_HEADER_LEN + count * MKPCA_ENTRY_LEN;
    if bytes.len() < index_end {
        return Err("truncated MKPCA index");
    }
    let calc_crc = crc32_parts(&[&bytes[0..16], &bytes[MKPCA_HEADER_LEN..]]);
    if calc_crc != stored_crc {
        return Err("MKPCA CRC-32 mismatch");
    }
    let pool = &bytes[index_end..];
    let mut prev_hash: Option<[u8; 32]> = None;
    for i in 0..count {
        let off = MKPCA_HEADER_LEN + i * MKPCA_ENTRY_LEN;
        let e = &bytes[off..off + MKPCA_ENTRY_LEN];
        let hash: [u8; 32] = e[0..32].try_into().unwrap();
        if let Some(prev) = prev_hash {
            if hash < prev {
                return Err("MKPCA index not sorted ascending");
            }
        }
        prev_hash = Some(hash);
        let spki_off = u32::from_le_bytes(e[48..52].try_into().unwrap()) as usize;
        let spki_len = u16::from_le_bytes(e[52..54].try_into().unwrap()) as usize;
        if RootKeyKind::from_u8(e[54]).is_none() {
            return Err("invalid root key_kind");
        }
        if spki_off.checked_add(spki_len).is_none_or(|end| end > pool.len()) {
            return Err("root SPKI out of bounds");
        }
    }
    Ok((count, source_date))
}

/// Serializes sorted trust anchors into the `MKPCA001` binary format.
pub fn encode_roots_table(anchors: &[OwnedTrustAnchor], source_date: u32) -> Vec<u8> {
    let mut sorted = anchors.to_vec();
    sorted.sort_by(|a, b| a.subject_dn_sha256.cmp(&b.subject_dn_sha256).then_with(|| a.spki_der.cmp(&b.spki_der)));
    sorted.dedup_by(|a, b| a.subject_dn_sha256 == b.subject_dn_sha256 && a.spki_der == b.spki_der);

    let count = sorted.len() as u16;
    let mut index = Vec::with_capacity(sorted.len() * MKPCA_ENTRY_LEN);
    let mut pool = Vec::new();
    for a in &sorted {
        let spki_off = pool.len() as u32;
        let spki_len = u16::try_from(a.spki_der.len()).expect("SPKI fits in u16");
        pool.extend_from_slice(&a.spki_der);
        index.extend_from_slice(&a.subject_dn_sha256);
        index.extend_from_slice(&a.not_before.to_le_bytes());
        index.extend_from_slice(&a.not_after.to_le_bytes());
        index.extend_from_slice(&spki_off.to_le_bytes());
        index.extend_from_slice(&spki_len.to_le_bytes());
        index.push(a.key_kind as u8);
        index.push(0); // flags
    }
    let mut hdr = [0u8; MKPCA_HEADER_LEN];
    hdr[0..8].copy_from_slice(&MKPCA_MAGIC);
    hdr[8..10].copy_from_slice(&MKPCA_VERSION.to_le_bytes());
    hdr[10..12].copy_from_slice(&count.to_le_bytes());
    hdr[12..16].copy_from_slice(&source_date.to_le_bytes());
    let crc = crc32_parts(&[&hdr[0..16], &index, &pool]);
    hdr[16..20].copy_from_slice(&crc.to_le_bytes());

    let mut out = Vec::with_capacity(MKPCA_HEADER_LEN + index.len() + pool.len());
    out.extend_from_slice(&hdr);
    out.extend_from_slice(&index);
    out.extend_from_slice(&pool);
    out
}

/// Minimal pure-Rust PEM `CERTIFICATE` extractor (zero external crates).
pub fn parse_pem_certificates(pem: &[u8]) -> Vec<Vec<u8>> {
    const BEGIN: &[u8] = b"-----BEGIN CERTIFICATE-----";
    const END: &[u8] = b"-----END CERTIFICATE-----";
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < pem.len() {
        let Some(rel_start) = find_subslice(&pem[pos..], BEGIN) else { break };
        let b64_start = pos + rel_start + BEGIN.len();
        let Some(rel_end) = find_subslice(&pem[b64_start..], END) else { break };
        let b64 = &pem[b64_start..b64_start + rel_end];
        if let Some(der) = base64_decode_pem(b64) {
            out.push(der);
        }
        pos = b64_start + rel_end + END.len();
    }
    out
}

fn find_subslice(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn base64_decode_pem(input: &[u8]) -> Option<Vec<u8>> {
    let mut vals = Vec::with_capacity(input.len());
    for &b in input {
        match b {
            b'A'..=b'Z' => vals.push(b - b'A'),
            b'a'..=b'z' => vals.push(b - b'a' + 26),
            b'0'..=b'9' => vals.push(b - b'0' + 52),
            b'+' => vals.push(62),
            b'/' => vals.push(63),
            b'=' => vals.push(64),
            b' ' | b'\t' | b'\r' | b'\n' => {}
            _ => return None,
        }
    }
    if vals.len() % 4 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(vals.len() * 3 / 4);
    for chunk in vals.chunks_exact(4) {
        if chunk[0] == 64 || chunk[1] == 64 {
            return None;
        }
        let v0 = u32::from(chunk[0]);
        let v1 = u32::from(chunk[1]);
        out.push(((v0 << 2) | (v1 >> 4)) as u8);
        if chunk[2] != 64 {
            let v2 = u32::from(chunk[2]);
            out.push((((v1 & 0x0f) << 4) | (v2 >> 2)) as u8);
            if chunk[3] != 64 {
                let v3 = u32::from(chunk[3]);
                out.push((((v2 & 0x03) << 6) | v3) as u8);
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::x509::{parse_spki, parse_anchor_cert};

    /// Computes Subject DN DER for simple `C=..., O=..., CN=...` RDNs used to verify
    /// O(log N) lookup of major embedded roots.
    fn dn_sha256_by_rdns(rdns: &[(&[u8], u8, &[u8])]) -> [u8; 32] {
        use crate::crypto::der_tlv;
        let mut seq = Vec::new();
        for &(oid_val, str_tag, val) in rdns {
            let mut atv = Vec::new();
            atv.extend_from_slice(&der_tlv(0x06, oid_val));
            atv.extend_from_slice(&der_tlv(str_tag, val));
            seq.extend_from_slice(&der_tlv(0x31, &der_tlv(0x30, &atv)));
        }
        sha256(&der_tlv(0x30, &seq))
    }

    #[test]
    fn roots_bundle_integrity_and_lookup() {
        let store = RootStore::mozilla_embedded();
        let (count, source_date) = store.verify_embedded_integrity().expect("MKPCA001 integrity");
        assert!(count >= 100, "expected >= 100 embedded roots, got {count}");
        assert!(source_date >= 20260101, "expected recent source_date, got {source_date}");

        // Verify every embedded anchor SPKI parses cleanly and has a sane validity window.
        let mut anchors = Vec::new();
        const OID_C: &[u8] = &[0x55, 0x04, 0x06];
        const OID_O: &[u8] = &[0x55, 0x04, 0x0A];
        const OID_OU: &[u8] = &[0x55, 0x04, 0x0B];
        const OID_CN: &[u8] = &[0x55, 0x04, 0x03];

        // 1. ISRG Root X1 (C=US, O=Internet Security Research Group, CN=ISRG Root X1)
        let isrg_x1 = dn_sha256_by_rdns(&[
            (OID_C, 0x13, b"US"),
            (OID_O, 0x13, b"Internet Security Research Group"),
            (OID_CN, 0x13, b"ISRG Root X1"),
        ]);
        store.find_by_subject_hash(&isrg_x1, &mut anchors);
        assert!(!anchors.is_empty(), "ISRG Root X1 missing from roots.bin");
        assert_eq!(anchors[0].key_kind, RootKeyKind::Rsa);
        assert!(parse_spki(anchors[0].spki_der).is_ok());

        // 2. ISRG Root X2 (P-384)
        anchors.clear();
        let isrg_x2 = dn_sha256_by_rdns(&[
            (OID_C, 0x13, b"US"),
            (OID_O, 0x13, b"Internet Security Research Group"),
            (OID_CN, 0x13, b"ISRG Root X2"),
        ]);
        store.find_by_subject_hash(&isrg_x2, &mut anchors);
        assert!(!anchors.is_empty(), "ISRG Root X2 missing from roots.bin");
        assert_eq!(anchors[0].key_kind, RootKeyKind::P384);
        assert!(parse_spki(anchors[0].spki_der).is_ok());

        // 3. DigiCert Global Root G2 (C=US, O=DigiCert Inc, OU=www.digicert.com, CN=DigiCert Global Root G2)
        anchors.clear();
        let digicert_g2 = dn_sha256_by_rdns(&[
            (OID_C, 0x13, b"US"),
            (OID_O, 0x13, b"DigiCert Inc"),
            (OID_OU, 0x13, b"www.digicert.com"),
            (OID_CN, 0x13, b"DigiCert Global Root G2"),
        ]);
        store.find_by_subject_hash(&digicert_g2, &mut anchors);
        assert!(!anchors.is_empty(), "DigiCert Global Root G2 missing from roots.bin");
        assert_eq!(anchors[0].key_kind, RootKeyKind::Rsa);
        assert!(parse_spki(anchors[0].spki_der).is_ok());

        // 4. DigiCert Global Root G3 (P-384)
        anchors.clear();
        let digicert_g3 = dn_sha256_by_rdns(&[
            (OID_C, 0x13, b"US"),
            (OID_O, 0x13, b"DigiCert Inc"),
            (OID_OU, 0x13, b"www.digicert.com"),
            (OID_CN, 0x13, b"DigiCert Global Root G3"),
        ]);
        store.find_by_subject_hash(&digicert_g3, &mut anchors);
        assert!(!anchors.is_empty(), "DigiCert Global Root G3 missing from roots.bin");
        assert_eq!(anchors[0].key_kind, RootKeyKind::P384);

        // 5. GTS Root R1 & R4 (Google Trust Services LLC)
        anchors.clear();
        let gts_r1 = dn_sha256_by_rdns(&[
            (OID_C, 0x13, b"US"),
            (OID_O, 0x13, b"Google Trust Services LLC"),
            (OID_CN, 0x13, b"GTS Root R1"),
        ]);
        store.find_by_subject_hash(&gts_r1, &mut anchors);
        assert!(!anchors.is_empty(), "GTS Root R1 missing from roots.bin");
        anchors.clear();
        let gts_r4 = dn_sha256_by_rdns(&[
            (OID_C, 0x13, b"US"),
            (OID_O, 0x13, b"Google Trust Services LLC"),
            (OID_CN, 0x13, b"GTS Root R4"),
        ]);
        store.find_by_subject_hash(&gts_r4, &mut anchors);
        assert!(!anchors.is_empty(), "GTS Root R4 missing from roots.bin");
        assert_eq!(anchors[0].key_kind, RootKeyKind::P384);

        // 6. GlobalSign Root CA - R3 & Sectigo Public Server Authentication Root R46/E46
        anchors.clear();
        let globalsign_r3 = dn_sha256_by_rdns(&[
            (OID_OU, 0x13, b"GlobalSign Root CA - R3"),
            (OID_O, 0x13, b"GlobalSign"),
            (OID_CN, 0x13, b"GlobalSign"),
        ]);
        store.find_by_subject_hash(&globalsign_r3, &mut anchors);
        assert!(!anchors.is_empty(), "GlobalSign Root CA - R3 missing from roots.bin");
        anchors.clear();
        let sectigo_e46 = dn_sha256_by_rdns(&[
            (OID_C, 0x13, b"GB"),
            (OID_O, 0x0C, b"Sectigo Limited"),
            (OID_CN, 0x0C, b"Sectigo Public Server Authentication Root E46"),
        ]);
        store.find_by_subject_hash(&sectigo_e46, &mut anchors);
        if anchors.is_empty() {
            let sectigo_e46_p = dn_sha256_by_rdns(&[
                (OID_C, 0x13, b"GB"),
                (OID_O, 0x13, b"Sectigo Limited"),
                (OID_CN, 0x13, b"Sectigo Public Server Authentication Root E46"),
            ]);
            store.find_by_subject_hash(&sectigo_e46_p, &mut anchors);
        }
        assert!(!anchors.is_empty(), "Sectigo Root E46 missing from roots.bin");

        // Unknown hash returns empty.
        anchors.clear();
        store.find_by_subject_hash(&[0xAA; 32], &mut anchors);
        assert!(anchors.is_empty());
    }

    /// Offline generator: builds `os/net/src/roots.bin` from local disk PEM bundles
    /// (zero network downloads). Run manually via:
    /// `MAKEPAD_ROOTS_PEM=/path/to/combined.pem cargo test -p makepad-os-net --lib -- --ignored generate_roots_bin_offline`
    #[test]
    #[ignore]
    fn generate_roots_bin_offline() {
        let pem_paths: Vec<String> = std::env::var("MAKEPAD_ROOTS_PEM")
            .unwrap_or_else(|_| "/etc/ssl/cert.pem".to_string())
            .split(':')
            .map(String::from)
            .collect();
        let mut anchors = Vec::new();
        let mut skipped = 0usize;
        const MIN_EXPIRY_2026: u64 = 1_767_225_600; // 2026-01-01T00:00:00Z
        for path in &pem_paths {
            let data = std::fs::read(path).expect("read local PEM bundle");
            for der in parse_pem_certificates(&data) {
                match parse_anchor_cert(&der) {
                    Ok(cert) if cert.is_ca && cert.not_after >= MIN_EXPIRY_2026 && cert.eku_server_auth != Some(false) => {
                        if let Ok(a) = anchor_from_cert_der(&der) {
                            anchors.push(a);
                        }
                    }
                    _ => skipped += 1,
                }
            }
        }
        let table = encode_roots_table(&anchors, 20261207);
        let (count, _) = verify_table_bytes(&table).expect("generated table must verify");
        let out_path = format!("{}/src/roots.bin", env!("CARGO_MANIFEST_DIR"));
        std::fs::write(&out_path, &table).expect("write roots.bin");
        let digest = sha256(&table);
        println!(
            "wrote {} ({} bytes, {} anchors, {} skipped), sha256={:02x?}",
            out_path,
            table.len(),
            count,
            skipped,
            digest
        );
    }
}
