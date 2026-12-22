//! AES-GCM with 96-bit nonces and full 128-bit authentication tags (SP 800-38D).
//! Whole records go to hardware AES-GCM when the CPU has it, or under Relax the
//! JIT host (tls.rs); otherwise the portable implementation below runs.

use super::seal::{ctr_xor, BlockEncrypt};
use crate::tls::{constant_time_eq, Aes128Ecb, Aes256Ecb};
use std::io;

mod keyed {
    pub struct Gcm<A> {
        pub(super) engine: super::Engine<A>,
    }
}

pub type Gcm128 = keyed::Gcm<Aes128Ecb>;
pub type Gcm256 = keyed::Gcm<Aes256Ecb>;

enum Engine<A> {
    Portable { aes: A, h: [u8; 16] },
    #[cfg(any(makepad_os, feature = "pure-rust-tls", feature = "makepados"))]
    Hardware(Hardware),
}

impl<A> Drop for keyed::Gcm<A> {
    fn drop(&mut self) {
        if let Engine::Portable { h, .. } = &mut self.engine {
            crate::sha3::wipe_words(h);
        }
    }
}

#[cfg(any(makepad_os, feature = "pure-rust-tls", feature = "makepados"))]
enum Hardware {
    Aes128(makepad_os_net::crypto::Aes128Gcm),
    Aes256(makepad_os_net::aead_ext::Aes256Gcm),
}

#[cfg(any(makepad_os, feature = "pure-rust-tls", feature = "makepados"))]
impl Hardware {
    fn seal(&self, nonce: &[u8; 12], aad: &[u8], plain: &[u8], out: &mut Vec<u8>) {
        match self {
            Self::Aes128(gcm) => gcm.seal(nonce, aad, plain, out),
            Self::Aes256(gcm) => gcm.seal(nonce, aad, plain, out),
        }
    }

    fn open(&self, nonce: &[u8; 12], aad: &[u8], sealed: &[u8], out: &mut Vec<u8>) -> bool {
        match self {
            Self::Aes128(gcm) => gcm.open(nonce, aad, sealed, out),
            Self::Aes256(gcm) => gcm.open(nonce, aad, sealed, out),
        }
    }
}

fn counter(nonce: &[u8; 12], low: u8) -> [u8; 16] {
    let mut block = [0; 16];
    block[..12].copy_from_slice(nonce);
    block[15] = low;
    block
}

// The final GHASH block encodes the two bit lengths as big-endian u64s.
fn length_block(aad: usize, data: usize) -> io::Result<u128> {
    let aad_bits = (aad as u64).checked_mul(8).ok_or(io::ErrorKind::InvalidInput)?;
    // The low 32 bits of the data counter run from 2 through 0xffffffff.
    if data as u64 > (u64::from(u32::MAX) - 1) * 16 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok((u128::from(aad_bits) << 64) | (data as u128 * 8))
}

// SP 800-38D, Algorithm 1. The most significant bit is the coefficient of x^0.
fn multiply(mut x: u128, mut v: u128) -> u128 {
    const R: u128 = 0xe1 << 120;
    let mut product = 0;
    for _ in 0..128 {
        product ^= v & 0u128.wrapping_sub(x >> 127);
        x <<= 1;
        v = (v >> 1) ^ (R & 0u128.wrapping_sub(v & 1));
    }
    product
}

impl Gcm128 {
    pub fn new(key: &[u8; 16]) -> io::Result<Self> {
        #[cfg(any(makepad_os, feature = "pure-rust-tls", feature = "makepados"))]
        if let Some(backend) = crate::tls::aes128_gcm_backend() {
            let mut gcm = makepad_os_net::crypto::Aes128Gcm::new(key);
            gcm.set_backend(backend);
            return Ok(Self { engine: Engine::Hardware(Hardware::Aes128(gcm)) });
        }
        Self::portable(Aes128Ecb::new(key)?)
    }
}

impl Gcm256 {
    pub fn new(key: &[u8; 32]) -> io::Result<Self> {
        #[cfg(any(makepad_os, feature = "pure-rust-tls", feature = "makepados"))]
        if let Some(backend) = crate::tls::aes256_gcm_backend() {
            let mut gcm = makepad_os_net::aead_ext::Aes256Gcm::new(key);
            gcm.set_backend(backend);
            return Ok(Self { engine: Engine::Hardware(Hardware::Aes256(gcm)) });
        }
        Self::portable(Aes256Ecb::new(key)?)
    }
}

impl<A: BlockEncrypt> keyed::Gcm<A> {
    fn portable(aes: A) -> io::Result<Self> {
        let mut gcm = Self { engine: Engine::Portable { aes, h: [0; 16] } };
        if let Engine::Portable { aes, h } = &mut gcm.engine {
            aes.encrypt_blocks(h)?;
        }
        Ok(gcm)
    }

    /// Returns the ciphertext followed by its tag. The caller must use each nonce only once per key.
    pub fn seal(&mut self, nonce: &[u8; 12], aad: &[u8], plain: &[u8]) -> io::Result<Vec<u8>> {
        let lengths = length_block(aad.len(), plain.len())?;
        let mut sealed = Vec::new();
        sealed.try_reserve_exact(plain.len() + 16).map_err(|_| io::ErrorKind::OutOfMemory)?;
        match &mut self.engine {
            Engine::Portable { aes, h } => {
                sealed.extend_from_slice(plain);
                ctr_xor(aes, counter(nonce, 2), &mut sealed)?;
                let tag = tag(aes, h, nonce, aad, &sealed, lengths)?;
                sealed.extend_from_slice(&tag);
            }
            #[cfg(any(makepad_os, feature = "pure-rust-tls", feature = "makepados"))]
            Engine::Hardware(gcm) => gcm.seal(nonce, aad, plain, &mut sealed),
        }
        Ok(sealed)
    }

    /// Authenticates the ciphertext and associated data before decrypting any plaintext.
    pub fn open(&mut self, nonce: &[u8; 12], aad: &[u8], sealed: &[u8]) -> Option<Vec<u8>> {
        let (ciphertext, tag_bytes) = sealed.split_at(sealed.len().checked_sub(16)?);
        let lengths = length_block(aad.len(), ciphertext.len()).ok()?;
        let mut plain = Vec::new();
        match &mut self.engine {
            Engine::Portable { aes, h } => {
                let expected = tag(aes, h, nonce, aad, ciphertext, lengths).ok()?;
                if !constant_time_eq(&expected, tag_bytes) {
                    return None;
                }
                plain.try_reserve_exact(ciphertext.len()).ok()?;
                plain.extend_from_slice(ciphertext);
                ctr_xor(aes, counter(nonce, 2), &mut plain).ok()?;
            }
            // The whole-record engine checks the tag before it decrypts in place.
            #[cfg(any(makepad_os, feature = "pure-rust-tls", feature = "makepados"))]
            Engine::Hardware(gcm) => {
                plain.try_reserve_exact(ciphertext.len()).ok()?;
                if !gcm.open(nonce, aad, sealed, &mut plain) {
                    return None;
                }
            }
        }
        Some(plain)
    }
}

fn tag(aes: &mut impl BlockEncrypt, h: &[u8; 16], nonce: &[u8; 12], aad: &[u8], ciphertext: &[u8], lengths: u128) -> io::Result<[u8; 16]> {
    let h = u128::from_be_bytes(*h);
    let mut hash = 0;
    // Each input is padded independently, only when its last block is partial.
    for input in [aad, ciphertext] {
        for chunk in input.chunks(16) {
            let mut block = [0; 16];
            block[..chunk.len()].copy_from_slice(chunk);
            hash = multiply(hash ^ u128::from_be_bytes(block), h);
        }
    }
    hash = multiply(hash ^ lengths, h);
    let mut mask = counter(nonce, 1);
    aes.encrypt_blocks(&mut mask)?;
    Ok((hash ^ u128::from_be_bytes(mask)).to_be_bytes())
}

#[cfg(all(test, any(target_os = "macos", target_os = "ios", target_os = "tvos", target_os = "windows", target_os = "linux")))]
mod tests {
    use super::*;
    use crate::tls::from_hex;

    fn xorshift(seed: u64) -> impl FnMut() -> u64 {
        let mut state = seed;
        move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        }
    }

    #[test]
    fn portable_and_dispatched_engines_agree_at_every_length() {
        let mut next = xorshift(0xb420_94c6_d07f_8c31);
        let mut lengths: Vec<usize> = (0..=33).collect();
        lengths.extend([63, 64, 65, 255, 256, 257, 4095, 4096, 4097]);
        for len in lengths {
            let key: [u8; 32] = core::array::from_fn(|_| next() as u8);
            let nonce: [u8; 12] = core::array::from_fn(|_| next() as u8);
            let aad: Vec<u8> = (0..next() % 41).map(|_| next() as u8).collect();
            let plain: Vec<u8> = (0..len).map(|_| next() as u8).collect();
            let mut portable = Gcm256::portable(Aes256Ecb::new(&key).unwrap()).unwrap();
            let mut dispatched = Gcm256::new(&key).unwrap();
            let sealed = portable.seal(&nonce, &aad, &plain).unwrap();
            assert_eq!(dispatched.seal(&nonce, &aad, &plain).unwrap(), sealed, "AES-256 seal {len}");
            assert_eq!(dispatched.open(&nonce, &aad, &sealed).as_deref(), Some(&plain[..]));
            let mut forged = sealed.clone();
            forged[len / 2] ^= 0x10;
            assert!(dispatched.open(&nonce, &aad, &forged).is_none() && portable.open(&nonce, &aad, &forged).is_none());

            let key: &[u8; 16] = key[..16].try_into().unwrap();
            let sealed = Gcm128::portable(Aes128Ecb::new(key).unwrap()).unwrap().seal(&nonce, &aad, &plain).unwrap();
            let mut dispatched = Gcm128::new(key).unwrap();
            assert_eq!(dispatched.seal(&nonce, &aad, &plain).unwrap(), sealed, "AES-128 seal {len}");
            assert_eq!(dispatched.open(&nonce, &aad, &sealed).as_deref(), Some(&plain[..]));
        }
    }

    /// `MAKEPAD_AES_BENCH=1`: a 4 KiB paged_store page, keyed and opened per page
    /// as encryption.rs does, by the portable and the dispatched engine.
    #[test]
    fn page_open_timings() {
        if std::env::var_os("MAKEPAD_AES_BENCH").is_none() {
            return;
        }
        let key = [0x5c; 32];
        let nonce = [7; 12];
        let aad = [0x3a; 40];
        let plain = vec![0xa5; 4096];
        let sealed = Gcm256::new(&key).unwrap().seal(&nonce, &aad, &plain).unwrap();
        let time = |name: &str, open: &mut dyn FnMut() -> Vec<u8>| {
            let start = std::time::Instant::now();
            let mut pages = 0u32;
            while start.elapsed().as_millis() < 300 {
                assert_eq!(std::hint::black_box(open()), plain);
                pages += 1;
            }
            eprintln!("AES-256-GCM 4 KiB page open, {name}: {:.2} us", start.elapsed().as_secs_f64() * 1e6 / f64::from(pages));
        };
        time("portable", &mut || Gcm256::portable(Aes256Ecb::new(&key).unwrap()).unwrap().open(&nonce, &aad, &sealed).unwrap());
        time("dispatched", &mut || Gcm256::new(&key).unwrap().open(&nonce, &aad, &sealed).unwrap());
    }

    #[test]
    fn gcm256_nist_vectors() {
        fn vector(key: &[u8; 32], nonce: &[u8; 12], aad: &[u8], plain: &[u8], ciphertext: &[u8], tag: &str) {
            let expected = [ciphertext, &from_hex::<16>(tag).unwrap()].concat();
            let mut portable = Gcm256::portable(Aes256Ecb::new(key).unwrap()).unwrap();
            assert_eq!(portable.seal(nonce, aad, plain).unwrap(), expected);
            assert_eq!(portable.open(nonce, aad, &expected).as_deref(), Some(plain));
            let mut gcm = Gcm256::new(key).unwrap();
            assert_eq!(gcm.seal(nonce, aad, plain).unwrap(), expected);
            assert_eq!(gcm.open(nonce, aad, &expected).as_deref(), Some(plain));
            let mut bad = expected.clone();
            *bad.last_mut().unwrap() ^= 1;
            assert!(gcm.open(nonce, aad, &bad).is_none());
            if !ciphertext.is_empty() {
                let mut bad = expected.clone();
                bad[0] ^= 1;
                assert!(gcm.open(nonce, aad, &bad).is_none());
            }
            if !aad.is_empty() {
                let mut bad = aad.to_vec();
                bad[0] ^= 1;
                assert!(gcm.open(nonce, &bad, &expected).is_none());
            }
        }
        vector(&[0; 32], &[0; 12], &[], &[], &[], "530f8afbc74536b9a963b4f1c4cb738b");
        vector(&[0; 32], &[0; 12], &[], &[0; 16], &from_hex::<16>("cea7403d4d606b6e074ec5d3baf39d18").unwrap(),
            "d0d1c8a799996bf0265b98b5d48ab919");
        let key = from_hex("feffe9928665731c6d6a8f9467308308feffe9928665731c6d6a8f9467308308").unwrap();
        let nonce = from_hex("cafebabefacedbaddecaf888").unwrap();
        let plain = from_hex::<64>(concat!(
            "d9313225f88406e5a55909c5aff5269a86a7a9531534f7da2e4c303d8a318a72",
            "1c3c0c95956809532fcf0e2449a6b525b16aedf5aa0de657ba637b391aafd255")).unwrap();
        let ct = from_hex::<64>(concat!(
            "522dc1f099567d07f47f37a32a84427d643a8cdcbfe5c0c97598a2bd2555d1aa",
            "8cb08e48590dbb3da7b08b1056828838c5f61e6393ba7a0abcc9f662898015ad")).unwrap();
        vector(&key, &nonce, &[], &plain, &ct, "b094dac5d93471bdec1a502270e3cc6c");
        let aad = from_hex::<20>("feedfacedeadbeeffeedfacedeadbeefabaddad2").unwrap();
        vector(&key, &nonce, &aad, &plain[..60], &ct[..60], "76fc6ece0f4e1768cddf8853bb2d551b");
    }

    #[test]
    fn gcm_nist_vectors() {
        fn vector(case: u8, key: &[u8; 16], nonce: &[u8; 12], aad: &[u8], plain: &[u8], ciphertext: &[u8], tag: &str) {
            let expected = [ciphertext, &from_hex::<16>(tag).unwrap()].concat();
            for mut gcm in [Gcm128::new(key).unwrap(), Gcm128::portable(Aes128Ecb::new(key).unwrap()).unwrap()] {
                assert_eq!(gcm.seal(nonce, aad, plain).unwrap(), expected, "case {case} ciphertext and tag");
                assert_eq!(gcm.open(nonce, aad, &expected).as_deref(), Some(plain), "case {case} authenticated plaintext");
            }
        }
        vector(1, &[0; 16], &[0; 12], &[], &[], &[], "58e2fccefa7e3061367f1d57a4e7455a");
        vector(2, &[0; 16], &[0; 12], &[], &[0; 16], &from_hex::<16>("0388dace60b6a392f328c2b971b2fe78").unwrap(),
            "ab6e47d42cec13bdf53a67b21257bddf");
        let key = from_hex("feffe9928665731c6d6a8f9467308308").unwrap();
        let nonce = from_hex("cafebabefacedbaddecaf888").unwrap();
        let plain = from_hex::<64>(concat!(
            "d9313225f88406e5a55909c5aff5269a86a7a9531534f7da2e4c303d8a318a72",
            "1c3c0c95956809532fcf0e2449a6b525b16aedf5aa0de657ba637b391aafd255")).unwrap();
        let ciphertext = from_hex::<64>(concat!(
            "42831ec2217774244b7221b784d0d49ce3aa212f2c02a4e035c17e2329aca12e",
            "21d514b25466931c7d8f6a5aac84aa051ba30b396a0aac973d58e091473f5985")).unwrap();
        vector(3, &key, &nonce, &[], &plain, &ciphertext, "4d5c2af327cd64a62cf35abd2ba6fab4");
        let aad = from_hex::<20>("feedfacedeadbeeffeedfacedeadbeefabaddad2").unwrap();
        vector(4, &key, &nonce, &aad, &plain[..60], &ciphertext[..60], "5bc94fbc3221a5db94fae95ae7121a47");
    }

    #[test]
    fn gcm_open_rejects_any_flipped_bit() {
        let mut gcm = Gcm128::new(&[7; 16]).unwrap();
        let nonce = [0; 12];
        let aad = b"header";
        let mut sealed = gcm.seal(&nonce, aad, b"payload").unwrap();
        for bit in 0..sealed.len() * 8 {
            sealed[bit / 8] ^= 1 << (bit % 8);
            assert!(gcm.open(&nonce, aad, &sealed).is_none(), "reject flipped ciphertext or tag bit {bit}");
            sealed[bit / 8] ^= 1 << (bit % 8);
        }
        assert!(gcm.open(&nonce, b"Header", &sealed).is_none(), "reject changed associated data");
        for len in 0..16 {
            assert!(gcm.open(&nonce, aad, &sealed[..len]).is_none(), "reject {len} bytes, shorter than a tag");
        }
        let input: [u8; 33] = std::array::from_fn(|i| i as u8);
        for len in [0, 1, 15, 16, 17, 31, 32, 33] {
            let nonce = [len as u8 + 1; 12];
            let packet = gcm.seal(&nonce, aad, &input[..len]).unwrap();
            assert_eq!(gcm.open(&nonce, aad, &packet).as_deref(), Some(&input[..len]), "round trip at length {len}");
        }
    }
}
