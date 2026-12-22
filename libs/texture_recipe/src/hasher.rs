/// A 64-bit FNV-1a content hash, the identity of every cached product
/// (textures, meshes). Stable across runs and platforms.
#[derive(Clone, Copy, Debug)]
pub struct Hasher64(pub u64);
impl Default for Hasher64 {
    fn default() -> Self { Hasher64(0xcbf2_9ce4_8422_2325) }
}
impl Hasher64 {
    pub fn bytes(&mut self, b: &[u8]) -> &mut Self {
        for x in b { self.0 ^= *x as u64; self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3); }
        self
    }
    pub fn str(&mut self, s: &str) -> &mut Self { self.bytes(s.as_bytes()).bytes(&[0xff]) }
    pub fn f32(&mut self, v: f32) -> &mut Self { self.bytes(&v.to_bits().to_le_bytes()) }
    pub fn u64(&mut self, v: u64) -> &mut Self { self.bytes(&v.to_le_bytes()) }
    /// Many floats (a level's heights, a mesh's vertices), eight bytes per
    /// step: byte-wise FNV over a 401 x 401 height grid took 1-2 ms of
    /// every road and terrain job. Its own mix, so a run of floats hashes apart from
    /// the same floats fed one by one; a key built on it carries its own version.
    pub fn f32s(&mut self, v: &[f32]) -> &mut Self {
        let mut pairs = v.chunks_exact(2);
        for p in &mut pairs {
            let w = p[0].to_bits() as u64 | (p[1].to_bits() as u64) << 32;
            self.0 = (self.0 ^ w).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            self.0 ^= self.0 >> 29;
        }
        for x in pairs.remainder() { self.f32(*x); }
        self.u64(v.len() as u64)
    }
    pub fn finish(&self) -> u64 { self.0 }
}
