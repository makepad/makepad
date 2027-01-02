//! Hardware AES-GCM for programs under the JIT, which emits no AES or carryless-multiply
//! instructions. The loader answers a program's `dlsym(RTLD_DEFAULT, "mkp_aes256_gcm_seal_v1")`
//! (jit/link.rs loader_symbol) with these functions, the C contract the MakepadOS resident
//! registers (os/relax_host/src/hw_aes.rs): 1 = done, 0 = declined (the program's portable code
//! runs instead), -1 = bad tag. Round keys are the little-endian lanes makepad-os-net expands.

#[cfg(all(not(relax), not(feature = "makepados"), any(target_arch = "aarch64", target_arch = "x86_64")))]
pub(crate) use exports::symbol;

/// No natively compiled AES here (a JIT-compiled or MakepadOS build of the loader, another CPU).
#[cfg(not(all(not(relax), not(feature = "makepados"), any(target_arch = "aarch64", target_arch = "x86_64"))))]
pub(crate) fn symbol(_name: &[u8]) -> Option<usize> {
    None
}

#[cfg(all(not(relax), not(feature = "makepados"), any(target_arch = "aarch64", target_arch = "x86_64")))]
#[path = "../../../../os/relax_host/src/apple_aes.rs"]
mod native;

#[cfg(all(not(relax), not(feature = "makepados"), any(target_arch = "aarch64", target_arch = "x86_64")))]
mod exports {
    use super::native;

    /// A host function by its C name, when this CPU has the instructions it needs.
    pub(crate) fn symbol(name: &[u8]) -> Option<usize> {
        let (needs_gcm, addr) = match name {
            b"mkp_aes128_gcm_seal_v1" => (true, mkp_aes128_gcm_seal_v1 as *const () as usize),
            b"mkp_aes128_gcm_open_v1" => (true, mkp_aes128_gcm_open_v1 as *const () as usize),
            b"mkp_aes256_gcm_seal_v1" => (true, mkp_aes256_gcm_seal_v1 as *const () as usize),
            b"mkp_aes256_gcm_open_v1" => (true, mkp_aes256_gcm_open_v1 as *const () as usize),
            b"mkp_aes128_ecb_v1" => (false, mkp_aes128_ecb_v1 as *const () as usize),
            _ => return None,
        };
        let usable = if needs_gcm { native::available() } else { native::aes_available() };
        usable.then_some(addr)
    }

    /// # Safety
    /// The caller lends K expanded 16-byte round keys (any alignment), 12 nonce bytes, AAD and
    /// an exclusive payload of the given lengths, and a disjoint 16-byte tag, writable on seal.
    unsafe fn record<const K: usize, const OPEN: bool>(
        keys: *const u8, nonce: *const u8, aad: *const u8, aad_len: usize, data: *mut u8, len: usize, tag: *mut u8,
    ) -> i32 {
        // SP 800-38D 5.2.1: at most 2^32 - 2 data blocks and a 64-bit AAD bit count.
        if keys.is_null() || nonce.is_null() || aad.is_null() || data.is_null() || tag.is_null()
            || len as u64 > (u32::MAX as u64 - 1) * 16 || aad_len as u64 > u64::MAX / 8 {
            return 0;
        }
        // SAFETY: the caller's buffers are live and disjoint for this call (the contract above).
        let (keys, nonce, aad, data) = unsafe {
            (keys.cast::<[u128; K]>().read_unaligned(), &*nonce.cast::<[u8; 12]>(),
             std::slice::from_raw_parts(aad, aad_len), std::slice::from_raw_parts_mut(data, len))
        };
        if OPEN {
            // SAFETY: open only reads the tag.
            match native::open(&keys, nonce, aad, data, unsafe { &*tag.cast::<[u8; 16]>() }) {
                Some(true) => 1,
                Some(false) => -1,
                None => 0,
            }
        } else {
            // SAFETY: seal has the tag to itself.
            i32::from(native::seal(&keys, nonce, aad, data, unsafe { &mut *tag.cast::<[u8; 16]>() }))
        }
    }

    /// # Safety
    /// `record`'s contract with 176 key bytes.
    pub unsafe extern "C" fn mkp_aes128_gcm_seal_v1(keys: *const u8, nonce: *const u8, aad: *const u8, aad_len: usize, data: *mut u8, len: usize, tag: *mut u8) -> i32 {
        // SAFETY: forwarded under the same contract.
        unsafe { record::<11, false>(keys, nonce, aad, aad_len, data, len, tag) }
    }

    /// # Safety
    /// `record`'s contract with 176 key bytes and a read-only tag.
    pub unsafe extern "C" fn mkp_aes128_gcm_open_v1(keys: *const u8, nonce: *const u8, aad: *const u8, aad_len: usize, data: *mut u8, len: usize, tag: *const u8) -> i32 {
        // SAFETY: forwarded under the same contract; open never writes the tag.
        unsafe { record::<11, true>(keys, nonce, aad, aad_len, data, len, tag.cast_mut()) }
    }

    /// # Safety
    /// `record`'s contract with 240 key bytes.
    pub unsafe extern "C" fn mkp_aes256_gcm_seal_v1(keys: *const u8, nonce: *const u8, aad: *const u8, aad_len: usize, data: *mut u8, len: usize, tag: *mut u8) -> i32 {
        // SAFETY: forwarded under the same contract.
        unsafe { record::<15, false>(keys, nonce, aad, aad_len, data, len, tag) }
    }

    /// # Safety
    /// `record`'s contract with 240 key bytes and a read-only tag.
    pub unsafe extern "C" fn mkp_aes256_gcm_open_v1(keys: *const u8, nonce: *const u8, aad: *const u8, aad_len: usize, data: *mut u8, len: usize, tag: *const u8) -> i32 {
        // SAFETY: forwarded under the same contract; open never writes the tag.
        unsafe { record::<15, true>(keys, nonce, aad, aad_len, data, len, tag.cast_mut()) }
    }

    /// # Safety
    /// Lend 176 expanded key bytes (any alignment) and a disjoint, writable 16-byte block.
    pub unsafe extern "C" fn mkp_aes128_ecb_v1(keys: *const u8, block: *mut u8) -> i32 {
        if keys.is_null() || block.is_null() {
            return 0;
        }
        // SAFETY: both buffers are live for this call and the block is exclusively borrowed.
        let (keys, block) = unsafe { (keys.cast::<[u128; 11]>().read_unaligned(), &mut *block.cast::<[u8; 16]>()) };
        i32::from(native::ecb(&keys, block))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        type Seal = unsafe extern "C" fn(*const u8, *const u8, *const u8, usize, *mut u8, usize, *mut u8) -> i32;
        type Open = unsafe extern "C" fn(*const u8, *const u8, *const u8, usize, *mut u8, usize, *const u8) -> i32;

        // SP 800-38D test case 4 (AES-128, 60 bytes, 20 bytes of AAD), its key expanded as
        // makepad-os-net does (crypto::Aes128::new: little-endian lanes).
        const KEYS: [u128; 11] = [
            0x08833067948f6a6d1c73658692e9fffe, 0x97a62c779f251c100baa767d17d913fb,
            0xe178719276de5de5e9fb41f5e2513788, 0xd3f4e6ad328c973f4452cadaada98b2f,
            0x9de58fe14e11694c7c9dfe7338cf34a9, 0x6ff8f514f21d7af5bc0c13b9c091edca,
            0x1bd030547428c5408635bfb53a39ac0c, 0xf35b96e9e88ba6bd9ca363fd1a96dc48,
            0x83e8b6f170b32018983886a5049be558, 0xce146e414dfcd8b03d4ff8a8a5777e0d,
            0x985bcafd564fa4bc1bb37c0c26fc84a4,
        ];

        #[test]
        fn programs_find_the_hardware_gcm_and_it_matches_the_standard() {
            let Some(seal) = symbol(b"mkp_aes128_gcm_seal_v1") else {
                assert!(!native::available(), "a CPU with AES and carryless multiply exports GCM");
                return;
            };
            let open = symbol(b"mkp_aes128_gcm_open_v1").unwrap();
            assert!(symbol(b"mkp_aes256_gcm_seal_v1").is_some() && symbol(b"mkp_aes256_gcm_open_v1").is_some());
            assert_eq!(symbol(b"mkp_aes512_gcm_seal_v1"), None);
            // SAFETY: the symbols above have these signatures.
            let (seal, open) = unsafe { (std::mem::transmute::<usize, Seal>(seal), std::mem::transmute::<usize, Open>(open)) };
            let nonce = 0xcafebabefacedbaddecaf888u128.to_be_bytes();
            let aad = [0xfeedfacedeadbeeffeedfacedeadbeefu128.to_be_bytes().as_slice(), &[0xab, 0xad, 0xda, 0xd2]].concat();
            let plain = [0xd9313225f88406e5a55909c5aff5269au128, 0x86a7a9531534f7da2e4c303d8a318a72,
                0x1c3c0c95956809532fcf0e2449a6b525, 0xb16aedf5aa0de657ba637b391aafd255].map(u128::to_be_bytes).concat();
            let cipher = [0x42831ec2217774244b7221b784d0d49cu128, 0xe3aa212f2c02a4e035c17e2329aca12e,
                0x21d514b25466931c7d8f6a5aac84aa05, 0x1ba30b396a0aac973d58e091473f5985].map(u128::to_be_bytes).concat();
            // an unaligned key schedule, as a program's may be
            let keys = [&[0u8][..], &KEYS.map(u128::to_le_bytes).concat()].concat();
            let mut data = plain[..60].to_vec();
            let mut tag = [0; 16];
            // SAFETY: 176 key bytes, the nonce, the AAD, the payload and the tag are live and disjoint.
            assert_eq!(unsafe { seal(keys[1..].as_ptr(), nonce[4..].as_ptr(), aad.as_ptr(), aad.len(), data.as_mut_ptr(), data.len(), tag.as_mut_ptr()) }, 1);
            assert_eq!(data, cipher[..60]);
            assert_eq!(tag, 0x5bc94fbc3221a5db94fae95ae7121a47u128.to_be_bytes());
            // SAFETY: as above, with a read-only tag.
            assert_eq!(unsafe { open(keys[1..].as_ptr(), nonce[4..].as_ptr(), aad.as_ptr(), aad.len(), data.as_mut_ptr(), data.len(), tag.as_ptr()) }, 1);
            assert_eq!(data, plain[..60]);
            let mut forged = cipher[..60].to_vec();
            tag[0] ^= 1;
            // SAFETY: as above.
            assert_eq!(unsafe { open(keys[1..].as_ptr(), nonce[4..].as_ptr(), aad.as_ptr(), aad.len(), forged.as_mut_ptr(), forged.len(), tag.as_ptr()) }, -1);
            assert_eq!(forged, cipher[..60], "a forgery is never decrypted");
        }
    }
}
