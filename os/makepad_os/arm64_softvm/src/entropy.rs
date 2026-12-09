pub trait EntropySource: Send {
    fn fill_bytes(&mut self, dst: &mut [u8]) -> bool;

    fn next_u64(&mut self) -> Option<u64> {
        let mut bytes = [0; 8];
        self.fill_bytes(&mut bytes).then(|| u64::from_le_bytes(bytes))
    }
}

/// RFC 8439 ChaCha20 with a fixed zero nonce, for deterministic guest runs.
pub struct SeededEntropy {
    state: [u32; 16],
    block: [u8; 64],
    pos: usize,
    exhausted: bool,
}

impl SeededEntropy {
    pub fn new(seed: [u8; 32]) -> Self {
        let mut state = [0; 16];
        state[..4].copy_from_slice(&[0x61707865, 0x3320646e, 0x79622d32, 0x6b206574]);
        for (i, chunk) in seed.chunks_exact(4).enumerate() {
            state[4 + i] = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        }
        Self { state, block: [0; 64], pos: 64, exhausted: false }
    }

    fn refill(&mut self) {
        let mut x = self.state;
        for _ in 0..10 {
            for (a, b, c, d) in [
                (0, 4, 8, 12),
                (1, 5, 9, 13),
                (2, 6, 10, 14),
                (3, 7, 11, 15),
                (0, 5, 10, 15),
                (1, 6, 11, 12),
                (2, 7, 8, 13),
                (3, 4, 9, 14),
            ] {
                x[a] = x[a].wrapping_add(x[b]);
                x[d] = (x[d] ^ x[a]).rotate_left(16);
                x[c] = x[c].wrapping_add(x[d]);
                x[b] = (x[b] ^ x[c]).rotate_left(12);
                x[a] = x[a].wrapping_add(x[b]);
                x[d] = (x[d] ^ x[a]).rotate_left(8);
                x[c] = x[c].wrapping_add(x[d]);
                x[b] = (x[b] ^ x[c]).rotate_left(7);
            }
        }
        for (i, dst) in self.block.chunks_exact_mut(4).enumerate() {
            dst.copy_from_slice(&x[i].wrapping_add(self.state[i]).to_le_bytes());
        }
        self.pos = 0;
        self.exhausted = self.state[12] == u32::MAX;
        self.state[12] = self.state[12].wrapping_add(1);
    }
}

impl EntropySource for SeededEntropy {
    fn fill_bytes(&mut self, mut dst: &mut [u8]) -> bool {
        let blocks_left = if self.exhausted { 0 } else { (1u64 << 32) - u64::from(self.state[12]) };
        if dst.len() as u64 > (64 - self.pos) as u64 + blocks_left * 64 {
            return false;
        }
        while !dst.is_empty() {
            if self.pos == 64 {
                self.refill();
            }
            let n = dst.len().min(64 - self.pos);
            dst[..n].copy_from_slice(&self.block[self.pos..self.pos + n]);
            self.pos += n;
            dst = &mut dst[n..];
        }
        true
    }
}
