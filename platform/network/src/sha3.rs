//! FIPS 202 hashes and extendable-output functions over Keccak-f[1600].

use std::{
    ops::{Deref, DerefMut},
    ptr::write_volatile,
    sync::atomic::{compiler_fence, Ordering},
};

/// Owns primitive words that must be cleared on every exit path.
pub(crate) struct Zeroizing<T: Copy + Default, const N: usize>(pub(crate) [T; N]);

impl<T: Copy + Default, const N: usize> Deref for Zeroizing<T, N> {
    type Target = [T; N];
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T: Copy + Default, const N: usize> DerefMut for Zeroizing<T, N> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

pub(crate) fn wipe_words<T: Copy + Default>(words: &mut [T]) {
    for word in words {
        // SAFETY: the live word is exclusively borrowed.
        unsafe { write_volatile(word, T::default()) };
    }
    compiler_fence(Ordering::SeqCst);
}

impl<T: Copy + Default, const N: usize> Drop for Zeroizing<T, N> {
    fn drop(&mut self) {
        wipe_words(&mut self.0);
    }
}

// All hash and XOF objects own this state. Dropping it wipes the cursor and
// then drops the guard that wipes all 25 lanes.
struct KeccakState {
    lanes: Zeroizing<u64, 25>,
    pos: usize,
}

impl Drop for KeccakState {
    fn drop(&mut self) {
        unsafe { write_volatile(&mut self.pos, 0) };
    }
}

impl KeccakState {
    fn new() -> Self {
        Self { lanes: Zeroizing([0; 25]), pos: 0 }
    }

    fn permute(&mut self) {
        const RC: [u64; 24] = [
            0x0000000000000001,
            0x0000000000008082,
            0x800000000000808a,
            0x8000000080008000,
            0x000000000000808b,
            0x0000000080000001,
            0x8000000080008081,
            0x8000000000008009,
            0x000000000000008a,
            0x0000000000000088,
            0x0000000080008009,
            0x000000008000000a,
            0x000000008000808b,
            0x800000000000008b,
            0x8000000000008089,
            0x8000000000008003,
            0x8000000000008002,
            0x8000000000000080,
            0x000000000000800a,
            0x800000008000000a,
            0x8000000080008081,
            0x8000000000008080,
            0x0000000080000001,
            0x8000000080008008,
        ];
        // Rho and pi visit every lane except (0,0) in a single cycle.
        const WALK: [(usize, u32); 24] = [
            (10, 1),
            (7, 3),
            (11, 6),
            (17, 10),
            (18, 15),
            (3, 21),
            (5, 28),
            (16, 36),
            (8, 45),
            (21, 55),
            (24, 2),
            (4, 14),
            (15, 27),
            (23, 41),
            (19, 56),
            (13, 8),
            (12, 25),
            (2, 43),
            (20, 62),
            (14, 18),
            (22, 39),
            (9, 61),
            (6, 20),
            (1, 44),
        ];
        let a = &mut self.lanes;
        let mut scratch = Zeroizing([0; 5]);
        for rc in RC {
            for x in 0..5 {
                scratch[x] = a[x] ^ a[x + 5] ^ a[x + 10] ^ a[x + 15] ^ a[x + 20];
            }
            for x in 0..5 {
                let d = scratch[(x + 4) % 5] ^ scratch[(x + 1) % 5].rotate_left(1);
                for y in 0..5 {
                    a[5 * y + x] ^= d;
                }
            }
            let mut lane = a[1];
            for (dest, rotation) in WALK {
                lane = std::mem::replace(&mut a[dest], lane.rotate_left(rotation));
            }
            for row in a.chunks_exact_mut(5) {
                scratch.copy_from_slice(row);
                for x in 0..5 {
                    row[x] ^= !scratch[(x + 1) % 5] & scratch[(x + 2) % 5];
                }
            }
            a[0] ^= rc;
        }
    }

    fn xor_byte(&mut self, pos: usize, byte: u8) {
        self.lanes[pos / 8] ^= u64::from(byte) << (8 * (pos % 8));
    }

    fn absorb<const RATE: usize>(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            let n = (RATE - self.pos).min(data.len());
            for (i, &byte) in data[..n].iter().enumerate() {
                self.xor_byte(self.pos + i, byte);
            }
            data = &data[n..];
            self.pos += n;
            if self.pos == RATE {
                self.permute();
                self.pos = 0;
            }
        }
    }

    fn finish<const RATE: usize>(&mut self, suffix: u8) -> XofReader<RATE> {
        self.xor_byte(self.pos, suffix);
        self.xor_byte(RATE - 1, 0x80);
        // read() permutes before returning the first output byte.
        let mut state = Self::new();
        state.lanes.copy_from_slice(&self.lanes[..]);
        state.pos = RATE;
        XofReader { state }
    }
}

/// Continues squeezing the same sponge across arbitrary read boundaries.
pub struct XofReader<const RATE: usize> {
    state: KeccakState,
}

impl<const RATE: usize> XofReader<RATE> {
    pub fn read(&mut self, mut out: &mut [u8]) {
        let state = &mut self.state;
        while !out.is_empty() {
            if state.pos == RATE {
                state.permute();
                state.pos = 0;
            }
            let n = (RATE - state.pos).min(out.len());
            for (i, byte) in out[..n].iter_mut().enumerate() {
                let pos = state.pos + i;
                *byte = (state.lanes[pos / 8] >> (8 * (pos % 8))) as u8;
            }
            state.pos += n;
            out = &mut out[n..];
        }
    }
}

macro_rules! sponge {
    ($name:ident, $rate:literal) => {
        pub struct $name {
            state: KeccakState,
        }
        impl $name {
            pub fn new() -> Self {
                Self { state: KeccakState::new() }
            }
            pub fn update(&mut self, data: &[u8]) {
                self.state.absorb::<$rate>(data);
            }
        }
        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }
    };
}

macro_rules! hash {
    ($name:ident, $oneshot:ident, $rate:literal, $len:literal) => {
        sponge!($name, $rate);
        impl $name {
            pub(crate) fn finalise_into(mut self, out: &mut [u8; $len]) {
                self.state.finish::<$rate>(0x06).read(out);
            }
            pub fn finalise(self) -> [u8; $len] {
                let mut out = [0; $len];
                self.finalise_into(&mut out);
                out
            }
        }
        pub fn $oneshot(data: &[u8]) -> [u8; $len] {
            let mut hash = $name::new();
            hash.update(data);
            hash.finalise()
        }
    };
}
hash!(Sha3_256, sha3_256, 136, 32);
hash!(Sha3_512, sha3_512, 72, 64);

macro_rules! xof {
    ($name:ident, $oneshot:ident, $rate:literal) => {
        sponge!($name, $rate);
        impl $name {
            pub fn into_reader(mut self) -> XofReader<$rate> {
                self.state.finish(0x1f)
            }
        }
        pub fn $oneshot(data: &[u8], out: &mut [u8]) {
            let mut hash = $name::new();
            hash.update(data);
            hash.into_reader().read(out);
        }
    };
}
xof!(Shake128, shake128, 168);
xof!(Shake256, shake256, 136);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::digest::sha256_hash;
    use std::fmt::Write;

    fn hex(bytes: &[u8]) -> String {
        let mut out = String::new();
        for b in bytes {
            write!(out, "{b:02x}").unwrap();
        }
        out
    }

    #[test]
    fn fips202_nist_vectors() {
        let messages =
            [vec![], b"abc".to_vec(), vec![0xa3; 200], (0..1675).map(|i| (i % 251) as u8).collect()];
        let vectors = [
            [
                "a7ffc6f8bf1ed76651c14756a061d662f580ff4de43b49fa82d80a4b80f8434a",
                "a69f73cca23a9ac5c8b567dc185a756e97c982164fe25859e0d1dcc1475c80a615b2123af1f5f94c11e3e9402c3ac558f500199d95b6d3e301758586281dcd26",
                "7f9c2ba4e88f827d616045507605853ed73b8093f6efbc88eb1a6eacfa66ef26",
                "1a9a03b0b34ed0fcea4158f40a766b270a71c653e23ab5baa8ad1efe12870e7b",
                "46b9dd2b0ba88d13233b3feb743eeb243fcd52ea62b81b82b50c27646ed5762f",
                "d018698fef76d90be13ccff752556ac41ebe9152d0820b6a49da74a5e63e0e02",
            ],
            [
                "3a985da74fe225b2045c172d6bd390bd855f086e3e9d525b46bfe24511431532",
                "b751850b1a57168a5693cd924b6b096e08f621827444f70d884f5d0240d2712e10e116e9192af3c91a7ec57647e3934057340b4cf408d5a56592f8274eec53f0",
                "5881092dd818bf5cf8a3ddb793fbcba74097d5c526a6d35f97b83351940f2cc8",
                "b048361827dd6bc095ce325c31b403a98df3e799d82f431e0c5f07d2db35dd03",
                "483366601360a8771c6863080cc4114d8db44530f8f1e1ee4f94ea37e78b5739",
                "e938af9e5da2f18d6ee5720f7a7eee74f18731e8ca9530eb014210c8a2e2cb16",
            ],
            [
                "79f38adec5c20307a98ef76e8324afbfd46cfd81b22e3973c65fa1bd9de31787",
                "e76dfad22084a8b1467fcf2ffa58361bec7628edf5f3fdc0e4805dc48caeeca81b7c13c30adf52a3659584739a2df46be589c51ca1a4a8416df6545a1ce8ba00",
                "131ab8d2b594946b9c81333f9bb6e0ce75c3b93104fa3469d3917457385da037",
                "c1134ff48c4e5e770824f32bdcc5b4f80376fa3d2a957297ce5728780bb8551c",
                "cd8a920ed141aa0407a22d59288652e9d9f1a7ee0c1e7c1ca699424da84a904d",
                "5324d170930075b539d5b2752dfe21dca1a2172f5fc7f48ab6f468162ab458ea",
            ],
            [
                "c96b04eb2dc7b3062cabf9debe5c2196bb4ed53876dceca8a0cb4270d81380ff",
                "2b088e7a108543b7b24ea26648ffcd83b858bffd1762ea6fe0cdcb1273b938cb03f3555939e90462d5b155949fb91c0e2039db8f4021fd8251c1d1bb7dfbc1cd",
                "a5f63abd91950dfe537d262b772c0ec4638442e7e8e02c8ef3e452245ea2768e",
                "f62ae340731218ca1e6e893f622caf8f1b5852bf2276a9738c9dcd13e7cdbe4a",
                "a2809f990c1a57633e3ce6cbe0b2316801488f23527946d24bbe27c8af11addc",
                "ebb737080b21dc255b9e868ba6bf367c90ea39587e54d47a0f744e90fd5d48cf",
            ],
        ];
        for (msg, v) in messages.iter().zip(vectors) {
            assert_eq!(hex(&sha3_256(msg)), v[0]);
            assert_eq!(hex(&sha3_512(msg)), v[1]);
            let (mut h256, mut h512) = (Sha3_256::new(), Sha3_512::new());
            let (mut x128, mut x256) = (Shake128::new(), Shake256::new());
            for chunk in msg.chunks(7) {
                h256.update(chunk);
                h512.update(chunk);
                x128.update(chunk);
                x256.update(chunk);
            }
            assert_eq!(hex(&h256.finalise()), v[0]);
            assert_eq!(hex(&h512.finalise()), v[1]);

            fn check<const RATE: usize>(
                mut reader: XofReader<RATE>,
                oneshot: &[u8; 512],
                prefix: &str,
                digest: &str,
            ) {
                let mut out = [0; 512];
                let mut pos = 0;
                for size in [1, 7, 169].into_iter().cycle() {
                    let end = (pos + size).min(out.len());
                    reader.read(&mut []);
                    reader.read(&mut out[pos..end]);
                    pos = end;
                    if end == out.len() {
                        break;
                    }
                }
                assert_eq!(&out, oneshot);
                assert_eq!(hex(&out[..32]), prefix);
                assert_eq!(hex(&sha256_hash(&out)), digest);
            }
            let mut out = [0; 512];
            shake128(msg, &mut out);
            check(x128.into_reader(), &out, v[2], v[3]);
            shake256(msg, &mut out);
            check(x256.into_reader(), &out, v[4], v[5]);
        }
    }
}
