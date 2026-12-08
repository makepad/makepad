//! AES-GCM with 96-bit nonces and full 128-bit authentication tags (SP 800-38D).

use super::seal::{ctr_xor, BlockEncrypt};
use crate::tls::{constant_time_eq, Aes128Ecb, Aes256Ecb};
use std::io;

mod keyed {
    pub struct Gcm<A> {
        pub(super) aes: A,
        pub(super) h: [u8; 16],
    }
}

pub type Gcm128 = keyed::Gcm<Aes128Ecb>;
pub type Gcm256 = keyed::Gcm<Aes256Ecb>;

impl<A> Drop for keyed::Gcm<A> {
    fn drop(&mut self) {
        crate::sha3::wipe_words(&mut self.h);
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
    pub fn new(key: &[u8; 16]) -> io::Result<Self> { Self::from_aes(Aes128Ecb::new(key)?) }
}

impl Gcm256 {
    pub fn new(key: &[u8; 32]) -> io::Result<Self> { Self::from_aes(Aes256Ecb::new(key)?) }
}

impl<A: BlockEncrypt> keyed::Gcm<A> {
    fn from_aes(aes: A) -> io::Result<Self> {
        let mut gcm = Self { aes, h: [0; 16] };
        gcm.aes.encrypt_blocks(&mut gcm.h)?;
        Ok(gcm)
    }

    fn tag(&mut self, nonce: &[u8; 12], aad: &[u8], ciphertext: &[u8], lengths: u128) -> io::Result<[u8; 16]> {
        let h = u128::from_be_bytes(self.h);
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
        self.aes.encrypt_blocks(&mut mask)?;
        Ok((hash ^ u128::from_be_bytes(mask)).to_be_bytes())
    }

    /// Returns the ciphertext followed by its tag. The caller must use each nonce only once per key.
    pub fn seal(&mut self, nonce: &[u8; 12], aad: &[u8], plain: &[u8]) -> io::Result<Vec<u8>> {
        let lengths = length_block(aad.len(), plain.len())?;
        let mut sealed = Vec::new();
        sealed.try_reserve_exact(plain.len() + 16).map_err(|_| io::ErrorKind::OutOfMemory)?;
        sealed.extend_from_slice(plain);
        ctr_xor(&mut self.aes, counter(nonce, 2), &mut sealed)?;
        let tag = self.tag(nonce, aad, &sealed, lengths)?;
        sealed.extend_from_slice(&tag);
        Ok(sealed)
    }

    /// Authenticates the ciphertext and associated data before allocating or decrypting plaintext.
    pub fn open(&mut self, nonce: &[u8; 12], aad: &[u8], sealed: &[u8]) -> Option<Vec<u8>> {
        let (ciphertext, tag) = sealed.split_at(sealed.len().checked_sub(16)?);
        let lengths = length_block(aad.len(), ciphertext.len()).ok()?;
        let expected = self.tag(nonce, aad, ciphertext, lengths).ok()?;
        if !constant_time_eq(&expected, tag) {
            return None;
        }
        let mut plain = Vec::new();
        plain.try_reserve_exact(ciphertext.len()).ok()?;
        plain.extend_from_slice(ciphertext);
        ctr_xor(&mut self.aes, counter(nonce, 2), &mut plain).ok()?;
        Some(plain)
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "ios", target_os = "tvos", target_os = "windows", target_os = "linux")))]
mod tests {
    use super::*;
    use crate::tls::from_hex;

    #[test]
    fn gcm256_nist_vectors() {
        fn vector(key: &[u8; 32], nonce: &[u8; 12], aad: &[u8], plain: &[u8], ciphertext: &[u8], tag: &str) {
            let mut gcm = Gcm256::new(key).unwrap();
            let expected = [ciphertext, &from_hex::<16>(tag).unwrap()].concat();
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
            let mut gcm = Gcm128::new(key).unwrap();
            let expected = [ciphertext, &from_hex::<16>(tag).unwrap()].concat();
            assert_eq!(gcm.seal(nonce, aad, plain).unwrap(), expected, "case {case} ciphertext and tag");
            assert_eq!(gcm.open(nonce, aad, &expected).as_deref(), Some(plain), "case {case} authenticated plaintext");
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
