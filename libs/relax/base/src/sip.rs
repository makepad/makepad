//! Const evaluation of the fixed-key SipHash-1-3-128 stream in relax-session.
//! Front-image descriptors need their keys before a program can run.

pub struct Sip128 {
    v: [u64; 4],
    tail: u64,
    len: usize,
}

impl Sip128 {
    pub const fn new() -> Self {
        const K0: u64 = 0x6174_732d_6469_7061;
        const K1: u64 = 0x0031_762d_656c_6261;
        Self {
            v: [K0 ^ 0x736f_6d65_7073_6575, K1 ^ 0x646f_7261_6e64_6f6d ^ 0xee,
                K0 ^ 0x6c79_6765_6e65_7261, K1 ^ 0x7465_6462_7974_6573],
            tail: 0,
            len: 0,
        }
    }

    const fn round(&mut self) {
        let [mut a, mut b, mut c, mut d] = self.v;
        a = a.wrapping_add(b);
        b = b.rotate_left(13) ^ a;
        c = c.wrapping_add(d);
        d = d.rotate_left(16) ^ c;
        a = a.rotate_left(32).wrapping_add(d);
        d = d.rotate_left(21) ^ a;
        c = c.wrapping_add(b);
        b = b.rotate_left(17) ^ c;
        self.v = [a, b, c.rotate_left(32), d];
    }

    const fn word(&mut self, w: u64) {
        self.v[3] ^= w;
        self.round();
        self.v[0] ^= w;
    }

    pub const fn write(&mut self, bytes: &[u8]) {
        let mut i = 0;
        while i < bytes.len() {
            self.tail |= (bytes[i] as u64) << ((self.len & 7) * 8);
            self.len += 1;
            if self.len & 7 == 0 {
                self.word(self.tail);
                self.tail = 0;
            }
            i += 1;
        }
    }

    pub const fn u32(&mut self, x: u32) { self.write(&x.to_le_bytes()); }
    pub const fn u64(&mut self, x: u64) { self.write(&x.to_le_bytes()); }
    pub const fn str(&mut self, s: &str) {
        self.u64(s.len() as u64);
        self.write(s.as_bytes());
    }

    const fn finish_word(&mut self) -> u64 {
        self.round();
        self.round();
        self.round();
        self.v[0] ^ self.v[1] ^ self.v[2] ^ self.v[3]
    }

    pub const fn finish128(mut self) -> u128 {
        self.word(self.tail | ((self.len as u64) << 56));
        self.v[2] ^= 0xee;
        let lo = self.finish_word();
        self.v[1] ^= 0xdd;
        lo as u128 | ((self.finish_word() as u128) << 64)
    }
}
