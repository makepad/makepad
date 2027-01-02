//! Optional AES-GCM and QUIC header protection exports for the resident. No Rust ABI or
//! JIT vector support is required. 1 = success, 0 = unavailable, -1 = bad tag.

#[cfg(not(test))]
use crate::apple_aes as native;
#[cfg(test)]
#[path = "apple_aes.rs"]
mod native;

#[cfg(test)]
pub(super) fn available() -> bool {
    native::available()
}

/// Called once at boot, before any app: a program keeps the first answer of its `dlsym`.
#[cfg(not(test))]
pub fn register_symbols() -> Result<(), String> {
    let gcm = native::available();
    eprintln!("[hw-aes] aes={} pmull={}", native::aes_available(), native::ghash_available());
    for (enabled, name, addr) in [
        (gcm, "mkp_aes128_gcm_seal_v1", mkp_aes128_gcm_seal_v1 as *const () as usize),
        (gcm, "mkp_aes128_gcm_open_v1", mkp_aes128_gcm_open_v1 as *const () as usize),
        (gcm, "mkp_aes256_gcm_seal_v1", mkp_aes256_gcm_seal_v1 as *const () as usize),
        (gcm, "mkp_aes256_gcm_open_v1", mkp_aes256_gcm_open_v1 as *const () as usize),
        (native::aes_available(), "mkp_aes128_ecb_v1", mkp_aes128_ecb_v1 as *const () as usize),
    ] {
        if enabled && !makepad_os_std_shim::register_host_symbol(name, addr) {
            return Err(format!("no host symbol slot for {name}"));
        }
    }
    Ok(())
}

/// The CPU's AES-GCM for the image's own TLS connections, whose code is native: K is 11 round
/// keys for AES-128 or 15 for AES-256. None: this CPU has no such instructions.
#[cfg(any(test, target_arch = "x86_64"))]
pub fn gcm_backend<const K: usize>() -> Option<makepad_os_net::crypto::AesGcmBackend<K>> {
    native::available().then_some(makepad_os_net::crypto::AesGcmBackend { seal: native::seal, open: native::open })
}

/// # Safety
/// The caller lends K expanded 16-byte round keys, 12 nonce bytes, AAD and
/// exclusive payload buffers of the indicated lengths and a disjoint
/// 16-byte tag for this call. The tag is writable for seal.
unsafe fn record<const K: usize, const OPEN: bool>(
    keys: *const u8, nonce: *const u8, aad: *const u8, aad_len: usize,
    data: *mut u8, len: usize, tag: *mut u8,
) -> i32 {
    // SP 800-38D 5.2.1: at most 2^32 - 2 data blocks and a 64-bit AAD bit count.
    if keys.is_null() || nonce.is_null() || aad.is_null() || data.is_null() || tag.is_null()
        || len as u64 > (u32::MAX as u64 - 1) * 16 || aad_len as u64 > u64::MAX / 8 {
        return 0;
    }
    // SAFETY: the caller's buffers are disjoint and valid for this call.
    // The JIT's expanded keys need not share the host's u128 alignment.
    let (keys, nonce, aad, data) = unsafe {
        (keys.cast::<[u128; K]>().read_unaligned(), &*nonce.cast::<[u8; 12]>(),
         std::slice::from_raw_parts(aad, aad_len), std::slice::from_raw_parts_mut(data, len))
    };
    if OPEN {
        // SAFETY: read-only tag, never modified on open.
        let tag = unsafe { &*tag.cast::<[u8; 16]>() };
        match native::open(&keys, nonce, aad, data, tag) {
            Some(true) => 1,
            Some(false) => -1,
            None => 0,
        }
    } else {
        // SAFETY: seal has exclusive access to the output tag.
        let tag = unsafe { &mut *tag.cast::<[u8; 16]>() };
        i32::from(native::seal(&keys, nonce, aad, data, tag))
    }
}

/// # Safety
/// The buffer contract is that of `record`, with 176 key bytes and an exclusive output tag.
pub unsafe extern "C" fn mkp_aes128_gcm_seal_v1(
    keys: *const u8, nonce: *const u8, aad: *const u8, aad_len: usize,
    data: *mut u8, len: usize, tag: *mut u8,
) -> i32 {
    // SAFETY: forwarded unchanged under the same contract.
    unsafe { record::<11, false>(keys, nonce, aad, aad_len, data, len, tag) }
}

/// # Safety
/// The buffer contract is that of `record`, with 176 key bytes and a read-only input tag.
pub unsafe extern "C" fn mkp_aes128_gcm_open_v1(
    keys: *const u8, nonce: *const u8, aad: *const u8, aad_len: usize,
    data: *mut u8, len: usize, tag: *const u8,
) -> i32 {
    // SAFETY: OPEN only reads the tag.
    unsafe { record::<11, true>(keys, nonce, aad, aad_len, data, len, tag.cast_mut()) }
}

/// # Safety
/// The buffer contract is that of `record`, with 240 key bytes and an exclusive output tag.
pub unsafe extern "C" fn mkp_aes256_gcm_seal_v1(
    keys: *const u8, nonce: *const u8, aad: *const u8, aad_len: usize,
    data: *mut u8, len: usize, tag: *mut u8,
) -> i32 {
    // SAFETY: forwarded unchanged under the same contract.
    unsafe { record::<15, false>(keys, nonce, aad, aad_len, data, len, tag) }
}

/// # Safety
/// The buffer contract is that of `record`, with 240 key bytes and a read-only input tag.
pub unsafe extern "C" fn mkp_aes256_gcm_open_v1(
    keys: *const u8, nonce: *const u8, aad: *const u8, aad_len: usize,
    data: *mut u8, len: usize, tag: *const u8,
) -> i32 {
    // SAFETY: OPEN only reads the tag.
    unsafe { record::<15, true>(keys, nonce, aad, aad_len, data, len, tag.cast_mut()) }
}

/// # Safety
/// Lend 176 expanded key bytes and a disjoint, writable 16-byte sample.
pub unsafe extern "C" fn mkp_aes128_ecb_v1(keys: *const u8, block: *mut u8) -> i32 {
    if keys.is_null() || block.is_null() {
        return 0;
    }
    // SAFETY: the schedule may be unaligned, and the sample is exclusively borrowed.
    let keys = unsafe { keys.cast::<[u128; 11]>().read_unaligned() };
    let block = unsafe { &mut *block.cast::<[u8; 16]>() };
    i32::from(native::ecb(&keys, block))
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_net::aead_ext::{Aes256Gcm, Aes256GcmBackend};
    use makepad_os_net::crypto::{Aes128, Aes128Gcm, Aes128GcmBackend};

    #[test]
    fn nist_aes128_ecb() {
        // FIPS 197 C.1, with a deliberately unaligned expanded key.
        let aes = Aes128::new(&core::array::from_fn(|i| i as u8));
        let sample = 0x00112233445566778899aabbccddeeffu128.to_be_bytes();
        let encrypted = aes.encrypt_block_with(&sample, |keys, block| {
            let mut bytes = vec![0x5a];
            for key in keys {
                bytes.extend_from_slice(&key.to_le_bytes());
            }
            // SAFETY: lend all 11 keys and one disjoint writable block.
            let rc = unsafe { mkp_aes128_ecb_v1(bytes[1..].as_ptr(), block.as_mut_ptr()) };
            assert_eq!(rc, i32::from(native::aes_available()));
            rc == 1
        });
        assert_eq!(encrypted, 0x69c4e0d86a7b0430d8cdb78070b4c55au128.to_be_bytes());
    }

    fn seal<const K: usize>(keys: &[u128; K], nonce: &[u8; 12], aad: &[u8], data: &mut [u8], tag: &mut [u8; 16]) -> bool {
        const { assert!(K == 11 || K == 15) };
        let call = if K == 11 { mkp_aes128_gcm_seal_v1 } else { mkp_aes256_gcm_seal_v1 };
        // SAFETY: the schedule matches the selected export and all buffers are disjoint.
        let rc = unsafe { call(keys.as_ptr().cast(), nonce.as_ptr(), aad.as_ptr(), aad.len(), data.as_mut_ptr(), data.len(), tag.as_mut_ptr()) };
        assert_eq!(rc, i32::from(available()));
        rc == 1
    }

    fn open<const K: usize>(keys: &[u128; K], nonce: &[u8; 12], aad: &[u8], data: &mut [u8], tag: &[u8; 16]) -> Option<bool> {
        const { assert!(K == 11 || K == 15) };
        let call = if K == 11 { mkp_aes128_gcm_open_v1 } else { mkp_aes256_gcm_open_v1 };
        let before = data.to_vec();
        // SAFETY: the schedule matches the selected export, only the payload is writable.
        let rc = unsafe { call(keys.as_ptr().cast(), nonce.as_ptr(), aad.as_ptr(), aad.len(), data.as_mut_ptr(), data.len(), tag.as_ptr()) };
        assert_eq!(rc != 0, available());
        if rc != 1 {
            assert_eq!(data, before.as_slice());
        }
        match rc {
            1 => Some(true),
            -1 => Some(false),
            0 => None,
            _ => panic!("unexpected GCM status {rc}"),
        }
    }

    #[test]
    fn nist_gcm_zero_block() {
        let mut aes128 = Aes128Gcm::new(&[0; 16]);
        aes128.set_backend(Aes128GcmBackend { seal, open });
        let mut aes256 = Aes256Gcm::new(&[0; 32]);
        aes256.set_backend(Aes256GcmBackend { seal, open });
        let mut sealed = Vec::new();
        let mut opened = Vec::new();
        aes128.seal(&[0; 12], &[], &[0; 16], &mut sealed);
        assert_eq!(sealed[..16], 0x0388dace60b6a392f328c2b971b2fe78u128.to_be_bytes());
        assert_eq!(sealed[16..], 0xab6e47d42cec13bdf53a67b21257bddfu128.to_be_bytes());
        assert!(aes128.open(&[0; 12], &[], &sealed, &mut opened));
        sealed.clear();
        aes256.seal(&[0; 12], &[], &[0; 16], &mut sealed);
        assert_eq!(sealed[..16], 0xcea7403d4d606b6e074ec5d3baf39d18u128.to_be_bytes());
        assert_eq!(sealed[16..], 0xd0d1c8a799996bf0265b98b5d48ab919u128.to_be_bytes());
        assert!(aes256.open(&[0; 12], &[], &sealed, &mut opened));
        assert_eq!(opened, [0; 32]);
    }

    /// A Desk Link server's TLS on this CPU's AES against a viewer on the portable cipher.
    #[test]
    fn a_tls_server_runs_its_records_on_the_cpu_across_key_updates() {
        use makepad_os_net::crypto::{self, AesGcmBackend};
        use makepad_os_net::tls13::{TlsCipherSuite, TlsClientConfig, TlsConn, TlsError, TlsServerConfig};
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
        static SEALED: AtomicUsize = AtomicUsize::new(0);
        static OPENED: AtomicUsize = AtomicUsize::new(0);
        /// `gcm_backend`, counting the records the CPU did.
        fn counted<const K: usize>() -> Option<AesGcmBackend<K>> {
            gcm_backend::<K>().map(|_| AesGcmBackend {
                seal: |k, n, a, d, t| {
                    let done = gcm_backend().is_some_and(|b| (b.seal)(k, n, a, d, t));
                    SEALED.fetch_add(usize::from(done), Relaxed);
                    done
                },
                open: |k, n, a, d, t| {
                    let done = gcm_backend().and_then(|b| (b.open)(k, n, a, d, t));
                    OPENED.fetch_add(usize::from(done.is_some()), Relaxed);
                    done
                },
            })
        }
        fn pump(a: &mut TlsConn, b: &mut TlsConn) {
            loop {
                let (mut ab, mut ba) = (Vec::new(), Vec::new());
                a.take_wire(&mut ab);
                b.take_wire(&mut ba);
                if ab.is_empty() && ba.is_empty() {
                    return;
                }
                b.feed_wire(&ab).unwrap();
                a.feed_wire(&ba).unwrap();
            }
        }

        assert_eq!((gcm_backend::<11>().is_some(), gcm_backend::<15>().is_some()), (available(), available()));
        let each = usize::from(available());
        let key = crypto::p256_key_from_secret(&[7; 32]).unwrap();
        let cfg = TlsServerConfig { cert_der: crypto::build_p256_x509_cert(&key, "desktop", None), key_x963: key };
        let data: Vec<u8> = (0..5000).map(|i| (i * 37) as u8).collect();
        for suite in [TlsCipherSuite::Aes128GcmSha256, TlsCipherSuite::Aes256GcmSha384] {
            let pinned = TlsClientConfig::pinned(None, crypto::sha256(&cfg.cert_der));
            let mut viewer = TlsConn::new_client(pinned, [1; 32], [2; 32], [3; 32]).unwrap();
            let mut server = TlsConn::new_server(cfg.clone(), [4; 32], [5; 32], [6; 32]).unwrap();
            server.prefer_server_suites(&[suite]);
            server.set_gcm_backends(counted(), counted());
            pump(&mut viewer, &mut server);
            assert_eq!((server.cipher_suite(), server.has_record_backend()), (Some(suite), available()));
            for _ in 0..3 {
                SEALED.store(0, Relaxed);
                OPENED.store(0, Relaxed);
                let mut got = vec![0; data.len()];
                viewer.write_app(&data).unwrap();
                pump(&mut viewer, &mut server);
                assert_eq!(server.read_app(&mut got).unwrap(), data.len());
                assert_eq!(got, data);
                got.fill(0);
                server.write_app(&data).unwrap();
                pump(&mut viewer, &mut server);
                assert_eq!(viewer.read_app(&mut got).unwrap(), data.len());
                assert_eq!(got, data);
                assert_eq!((SEALED.load(Relaxed), OPENED.load(Relaxed)), (each, each));
                viewer.request_key_update().unwrap();
                pump(&mut viewer, &mut server);
            }
            let mut wire = Vec::new();
            viewer.write_app(&data).unwrap();
            viewer.take_wire(&mut wire);
            *wire.last_mut().unwrap() ^= 1;
            assert_eq!(server.feed_wire(&wire), Err(TlsError::BadRecordMac));
            assert_eq!(server.read_app(&mut [0; 16]), Err(TlsError::BadRecordMac));
        }
    }

    #[test]
    fn aes256_gcm_matches_portable_and_authenticates_before_decrypting() {
        let portable = Aes256Gcm::new(&core::array::from_fn(|i| (i * 13) as u8));
        let mut accelerated = portable.clone();
        accelerated.set_backend(Aes256GcmBackend { seal, open });
        let aad = [0x5a; 77];
        for len in [0, 1, 15, 17, 63, 64, 65, 127, 128, 129, 4097] {
            let plain: Vec<u8> = (0..len).map(|i| (i * 37) as u8).collect();
            let mut nonce = [0; 12];
            nonce[..4].copy_from_slice(&(len as u32).to_be_bytes());
            let mut expected = Vec::new();
            portable.seal(&nonce, &aad, &plain, &mut expected);
            let mut sealed = vec![0x5a];
            accelerated.seal(&nonce, &aad, &plain, &mut sealed);
            assert_eq!(sealed[1..], expected);
            let mut out = vec![0x7f];
            *sealed.last_mut().unwrap() ^= 1;
            assert!(!accelerated.open(&nonce, &aad, &sealed[1..], &mut out));
            assert_eq!(out, [0x7f]);
            assert!(accelerated.open(&nonce, &aad, &expected, &mut out));
            assert_eq!(out[1..], plain);
        }
    }
}
