//! Stable hashing with no compiler types: `Sip128` (SipHash-1-3, 128-bit output, the
//! construction rustc's StableHasher uses; streaming, fixed key) and the late-input record
//! (include!/env! inputs read while bodies expand). The type and crate hashes built on it are in
//! stable.rs.

/// SipHash-1-3, 128-bit output. `new_with_rounds` exists for the reference vectors (2-4).
#[derive(Clone)]
pub struct Sip128 {
    v: [u64; 4],
    tail: u64,
    ntail: usize,
    len: u64,
    c: u8,
    d: u8,
}

#[inline(always)]
fn round(v: &mut [u64; 4]) {
    v[0] = v[0].wrapping_add(v[1]);
    v[1] = v[1].rotate_left(13);
    v[1] ^= v[0];
    v[0] = v[0].rotate_left(32);
    v[2] = v[2].wrapping_add(v[3]);
    v[3] = v[3].rotate_left(16);
    v[3] ^= v[2];
    v[0] = v[0].wrapping_add(v[3]);
    v[3] = v[3].rotate_left(21);
    v[3] ^= v[0];
    v[2] = v[2].wrapping_add(v[1]);
    v[1] = v[1].rotate_left(17);
    v[1] ^= v[2];
    v[2] = v[2].rotate_left(32);
}

/// Fixed key: "relax-stable-v1\0" (changing it changes every stable value: a format version).
const K0: u64 = 0x6174_732d_6469_7061;
const K1: u64 = 0x0031_762d_656c_6261;

/// Streams derived `Hash` impls into the 128-bit hash (`finish128`); `finish` is its low half.
/// The fixed-width writes (most of a derived impl's) put their bytes into the tail at once: the
/// same hash as `write` of their native-endian bytes, which is what the trait's defaults pass
/// (so only on little-endian targets, where those are `put`'s order).
impl std::hash::Hasher for Sip128 {
    fn write(&mut self, b: &[u8]) {
        Sip128::write(self, b);
    }
    fn finish(&self) -> u64 {
        self.finish128() as u64
    }
    #[cfg(target_endian = "little")]
    #[inline]
    fn write_u8(&mut self, x: u8) {
        self.put(x as u64, 1);
    }
    #[cfg(target_endian = "little")]
    #[inline]
    fn write_u16(&mut self, x: u16) {
        self.put(x as u64, 2);
    }
    #[cfg(target_endian = "little")]
    #[inline]
    fn write_u32(&mut self, x: u32) {
        self.put(x as u64, 4);
    }
    #[cfg(target_endian = "little")]
    #[inline]
    fn write_u64(&mut self, x: u64) {
        self.put(x, 8);
    }
    #[cfg(target_endian = "little")]
    #[inline]
    fn write_u128(&mut self, x: u128) {
        self.put(x as u64, 8);
        self.put((x >> 64) as u64, 8);
    }
    #[cfg(target_endian = "little")]
    #[inline]
    fn write_usize(&mut self, x: usize) {
        self.put(x as u64, std::mem::size_of::<usize>());
    }
}

/// The 1 to 7 bytes of `b` as a little-endian number, from loads that overlap instead of one per byte.
#[inline(always)]
fn low_bytes(b: &[u8]) -> u64 {
    let n = b.len();
    if let (Some(lo), Some(hi)) = (b.first_chunk::<4>(), b.last_chunk::<4>()) {
        u32::from_le_bytes(*lo) as u64 | (u32::from_le_bytes(*hi) as u64) << (8 * (n - 4))
    } else {
        b[0] as u64 | (b[n / 2] as u64) << (8 * (n / 2)) | (b[n - 1] as u64) << (8 * (n - 1))
    }
}

impl Default for Sip128 {
    fn default() -> Self {
        Sip128::new()
    }
}

impl Sip128 {
    pub fn new() -> Sip128 {
        Sip128::new_with_rounds(K0, K1, 1, 3)
    }

    pub fn new_with_rounds(k0: u64, k1: u64, c: u8, d: u8) -> Sip128 {
        let v = [k0 ^ 0x736f_6d65_7073_6575, k1 ^ 0x646f_7261_6e64_6f6d ^ 0xee, k0 ^ 0x6c79_6765_6e65_7261, k1 ^ 0x7465_6462_7974_6573];
        Sip128 { v, tail: 0, ntail: 0, len: 0, c, d }
    }

    #[inline(always)]
    fn word(&mut self, m: u64) {
        self.v[3] ^= m;
        for _ in 0..self.c {
            round(&mut self.v);
        }
        self.v[0] ^= m;
    }

    /// `write` of the `n` (1 to 8) low bytes of `x`, little-endian; `x` has no bits above them.
    #[inline(always)]
    fn put(&mut self, x: u64, n: usize) {
        self.len = self.len.wrapping_add(n as u64);
        let t = self.ntail;
        self.tail |= x << (8 * t);
        if t + n < 8 {
            self.ntail = t + n;
            return;
        }
        let m = self.tail;
        self.word(m);
        self.tail = if t == 0 { 0 } else { x >> (8 * (8 - t)) };
        self.ntail = t + n - 8;
    }

    pub fn write(&mut self, b: &[u8]) {
        let (words, rest) = b.as_chunks::<8>();
        self.len = self.len.wrapping_add(8 * words.len() as u64);
        let t = 8 * self.ntail as u32;
        if t == 0 {
            for w in words {
                self.word(u64::from_le_bytes(*w));
            }
        } else {
            // every word straddles two of the stream's: its low bytes end one, the others start the next
            for w in words {
                let x = u64::from_le_bytes(*w);
                let m = self.tail | x << t;
                self.word(m);
                self.tail = x >> (64 - t);
            }
        }
        if !rest.is_empty() {
            self.put(low_bytes(rest), rest.len());
        }
    }

    pub fn u8(&mut self, x: u8) {
        self.put(x as u64, 1);
    }
    pub fn u32(&mut self, x: u32) {
        self.put(x as u64, 4);
    }
    pub fn u64(&mut self, x: u64) {
        self.put(x, 8);
    }
    pub fn u128(&mut self, x: u128) {
        self.put(x as u64, 8);
        self.put((x >> 64) as u64, 8);
    }
    /// Length-prefixed, so consecutive strings never run together.
    pub fn str(&mut self, s: &str) {
        self.u64(s.len() as u64);
        self.write(s.as_bytes());
    }

    pub fn finish128(&self) -> u128 {
        let mut v = self.v;
        let b = (self.len << 56) | self.tail;
        v[3] ^= b;
        for _ in 0..self.c {
            round(&mut v);
        }
        v[0] ^= b;
        v[2] ^= 0xee;
        for _ in 0..self.d {
            round(&mut v);
        }
        let lo = v[0] ^ v[1] ^ v[2] ^ v[3];
        v[1] ^= 0xdd;
        for _ in 0..self.d {
            round(&mut v);
        }
        let hi = v[0] ^ v[1] ^ v[2] ^ v[3];
        (hi as u128) << 64 | lo as u128
    }
}

pub fn hash_bytes(b: &[u8]) -> u128 {
    let mut h = Sip128::new();
    h.write(b);
    h.finish128()
}

// ------------------------------------------------------------ late inputs

/// Macro inputs that are not source text: files read by include!/include_str!/include_bytes!
/// and env!/option_env! values. Bodies expand lazily, so these are read during compiles, after
/// the fingerprints. Which inputs a crate reads is fixed by its source; their CONTENTS are not,
/// so the cache keeps, per crate world, the union of inputs seen with their content hashes and
/// re-checks them before trusting the world (C3).
pub const LATE_FILE: u8 = 1;
pub const LATE_ENV: u8 = 2;
/// A proc macro's read of cargo's `[env]` configuration for the crate invoking it
/// (macro_reg::call_krate_env, past the crate's own variables): present or absent, compared with
/// that configuration alone (a confined macro never sees the process environment, as env!'s
/// LATE_ENV value can fall through to).
pub const LATE_CONFIG_ENV: u8 = 3;
/// Or'ed into a late input's kind when read while parsing a hole body: a fn body that is not
/// const, not async and returns no `impl Trait`, outside the items and constants in it (array
/// lengths, repeat counts, inline consts, const arguments: front parser.rs anon_const); no other
/// crate's check sees it.
pub const LATE_HOLE: u8 = 0x80;
/// Or'ed into a late input's kind when read while expanding an item-position macro call (an
/// `include!` of items and its arguments): the expansion is the crate's interface text, so another
/// crate's check sees the input through that text, not through the input.
pub const LATE_ITEMS: u8 = 0x40;

/// A late input's kind without its position bits: LATE_FILE, LATE_ENV or LATE_CONFIG_ENV.
pub fn late_base(kind: u8) -> u8 { kind & !(LATE_HOLE | LATE_ITEMS) }

/// A late input's kind as a word: `file`, `env` or `config env`.
pub fn late_kind_name(kind: u8) -> &'static str {
    match late_base(kind) { LATE_FILE => "file", LATE_CONFIG_ENV => "config env", _ => "env" }
}

/// Whether a late input of a checked dependency can change another crate's check by its value
/// (read in an expression of the dependency's interface: a const, a const fn's body, an array length).
pub fn late_reaches_callers(kind: u8) -> bool { kind & (LATE_HOLE | LATE_ITEMS) == 0 }

static LATE: crate::sync::Mutex<Option<std::collections::HashMap<(String, u8, String), u128>>> = crate::sync::Mutex::new(None);
/// The hash each late input had when this run first read it: a live edit of an included file
/// moves its hash in LATE (the patched code read the new contents), this one stays (late_moved).
static LATE_FIRST: crate::sync::Mutex<Option<std::collections::HashMap<(String, u8, String), u128>>> = crate::sync::Mutex::new(None);

/// The content hash a late input is recorded with.
pub fn late_hash(content: Option<&[u8]>) -> u128 {
    let mut h = Sip128::new();
    h.str("late");
    match content {
        Some(b) => {
            h.u8(1);
            h.write(b);
        }
        None => h.u8(0),
    }
    h.finish128()
}

/// Bumped by each late input seen for the first time (a live session's watcher adds included files).
static LATE_NEW: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Told of each late input seen for the first time: a live session's watcher, which sleeps until
/// something wakes it, watches the included file from then on.
static LATE_WAKE: std::sync::OnceLock<fn()> = std::sync::OnceLock::new();

/// `wake` runs after each late input seen for the first time (set once).
pub fn on_late_new(wake: fn()) {
    let _ = LATE_WAKE.set(wake);
}

pub fn note_late_hash(krate: &str, kind: u8, name: &str, hash: u128) {
    let key = (krate.to_string(), kind, name.to_string());
    let mut g = LATE.lock().unwrap_or_else(|e| e.into_inner());
    if g.get_or_insert_with(Default::default).insert(key.clone(), hash).is_none() {
        LATE_NEW.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        drop(g);
        LATE_FIRST.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).entry(key).or_insert(hash);
        if let Some(wake) = LATE_WAKE.get() { wake(); }
    }
}

/// How many late inputs have been seen (changes when a new one is: `late_files` has more).
pub fn late_count() -> u64 {
    LATE_NEW.load(std::sync::atomic::Ordering::Relaxed)
}

/// The files read by include_str!/include_bytes! so far (any crate), each once.
pub fn late_files() -> Vec<String> {
    let g = LATE.lock().unwrap_or_else(|e| e.into_inner());
    let mut v: Vec<String> = g.as_ref().map_or(Vec::new(), |m| m.keys().filter(|k| late_base(k.1) == LATE_FILE).map(|k| k.2.clone()).collect());
    v.sort();
    v.dedup();
    v
}

/// The included files' records, (crate, path, content hash): what the code compiled so far read.
pub fn late_file_records() -> Vec<(String, String, u128)> {
    let g = LATE.lock().unwrap_or_else(|e| e.into_inner());
    g.as_ref().map_or(Vec::new(), |m| m.iter().filter(|(k, _)| late_base(k.1) == LATE_FILE).map(|((c, _, n), h)| (c.clone(), n.clone(), *h)).collect())
}

/// Puts included files' records back (a live edit whose parse read new contents was not applied:
/// the running code still holds the contents it read).
pub fn restore_late_files(records: &[(String, String, u128)]) {
    let mut g = LATE.lock().unwrap_or_else(|e| e.into_inner());
    let m = g.get_or_insert_with(Default::default);
    for (c, n, h) in records { m.insert((c.clone(), LATE_FILE, n.clone()), *h); }
}

pub fn note_late_input(krate: &str, kind: u8, name: &str, content: Option<&[u8]>) {
    note_late_hash(krate, kind, name, late_hash(content));
}

/// Late inputs by crate-graph node (relax-front `CrateEnv::node`): (node, kind, name) -> content
/// hash. Two crates of one name are two nodes, so neither sees the other's reads here.
static LATE_NODE: crate::sync::Mutex<Option<std::collections::HashMap<(u128, u8, String), u128>>> = crate::sync::Mutex::new(None);
/// Graph nodes of auxiliary worlds (the proc-macro host): their late reads stay out of the
/// name-keyed ledger and main-program check attribution.
static LATE_AUX_NODES: crate::sync::Mutex<Option<std::collections::HashSet<u128>>> = crate::sync::Mutex::new(None);

/// Marks graph node `node` as belonging to an auxiliary world.
pub fn note_auxiliary_node(node: u128) {
    LATE_AUX_NODES.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).insert(node);
}

/// Whether graph node `node` belongs to an auxiliary world.
pub fn is_auxiliary_node(node: u128) -> bool {
    LATE_AUX_NODES.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|nodes| nodes.contains(&node))
}

/// A late input read in graph node `node` (crate `krate`). A main-program read is also noted under
/// the crate's name (note_late_input), so the name-keyed ledgers keep seeing every read; an
/// auxiliary world's read stays out of that ledger.
pub fn note_node_late_input(node: u128, krate: &str, kind: u8, name: &str, content: Option<&[u8]>) {
    let hash = late_hash(content);
    LATE_NODE.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).insert((node, kind, name.to_string()), hash);
    if !is_auxiliary_node(node) {
        note_late_hash(krate, kind, name, hash);
    }
}

/// The node-keyed late inputs seen so far, sorted: (node, kind, name, content hash).
pub fn node_late_inputs() -> Vec<(u128, u8, String, u128)> {
    let g = LATE_NODE.lock().unwrap_or_else(|e| e.into_inner());
    let mut v: Vec<_> = g.as_ref().map_or(Vec::new(), |m| m.iter().map(|((n, k, s), h)| (*n, *k, s.clone(), *h)).collect());
    v.sort();
    v
}

/// The late inputs graph node `node` read, sorted: (kind, name, content hash).
pub fn late_inputs_of_node(node: u128) -> Vec<(u8, String, u128)> {
    let g = LATE_NODE.lock().unwrap_or_else(|e| e.into_inner());
    let mut v: Vec<_> = g.as_ref().map_or(Vec::new(), |m| m.iter().filter(|((n, ..), _)| *n == node).map(|((_, k, s), h)| (*k, s.clone(), *h)).collect());
    v.sort();
    v
}

/// One node's late-read provenance as a hash: the same records in any order give the same value.
pub fn late_digest(records: &[(u8, String, u128)]) -> u128 {
    let mut sorted: Vec<&(u8, String, u128)> = records.iter().collect();
    sorted.sort();
    sorted.dedup();
    let mut h = Sip128::new();
    h.str("relax-late-reads-v1");
    h.u64(sorted.len() as u64);
    for (kind, name, hash) in sorted {
        h.u8(*kind);
        h.str(name);
        h.u128(*hash);
    }
    h.finish128()
}

/// The late inputs seen so far, sorted: (crate, kind, name, content hash).
pub fn late_inputs() -> Vec<(String, u8, String, u128)> {
    let g = LATE.lock().unwrap_or_else(|e| e.into_inner());
    let mut v: Vec<_> = g.as_ref().map_or(Vec::new(), |m| m.iter().map(|((c, k, n), h)| (c.clone(), *k, n.clone(), *h)).collect());
    v.sort();
    v
}

/// The late inputs whose hash moved since this run first read them (a live edit of an included
/// file), as (crate, kind, name): code built since read the new contents and code from before
/// the old, so a cache store whose ledger names one holds neither alone (cache.rs writes none).
pub fn late_moved() -> Vec<(String, u8, String)> {
    let first = LATE_FIRST.lock().unwrap_or_else(|e| e.into_inner());
    let g = LATE.lock().unwrap_or_else(|e| e.into_inner());
    let (Some(first), Some(g)) = (first.as_ref(), g.as_ref()) else { return Vec::new() };
    let mut v: Vec<_> = g.iter().filter(|(k, h)| first.get(*k).is_some_and(|f| f != *h)).map(|(k, _)| k.clone()).collect();
    v.sort();
    v
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
/// Forgets the late inputs noted so far, first hashes included; their count and the wake stay.
/// A check that loads its crates again in the same process (the compiler's cmd_run_inner retry)
/// notes that load's alone, so nothing an abandoned load read counts as moved (late_moved).
pub fn reset_late() {
    *LATE.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *LATE_FIRST.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *LATE_NODE.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *LATE_AUX_NODES.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

pub(crate) unsafe fn reset_statics() {
    use crate::reset_static as reset;
    reset(&LATE, crate::sync::Mutex::new(None));
    reset(&LATE_FIRST, crate::sync::Mutex::new(None));
    reset(&LATE_NODE, crate::sync::Mutex::new(None));
    reset(&LATE_AUX_NODES, crate::sync::Mutex::new(None));
}

#[cfg(test)]
mod sip_tests {
    use super::*;

    /// The hash depends on the bytes alone: every length, cut in two at every place, gives what
    /// one byte at a time gives.
    #[test]
    fn writes_of_any_cut_hash_the_same() {
        let bytes: Vec<u8> = (0..40u8).map(|i| i.wrapping_mul(151) ^ 0xa5).collect();
        for n in 0..=bytes.len() {
            let mut single = Sip128::new();
            for b in &bytes[..n] {
                single.u8(*b);
            }
            let want = single.finish128();
            for cut in 0..=n {
                let mut h = Sip128::new();
                h.write(&bytes[..cut]);
                h.write(&bytes[cut..n]);
                assert_eq!(h.finish128(), want, "{n} bytes cut at {cut}");
            }
        }
    }
}

#[cfg(test)]
mod late_node_tests {
    use super::*;

    /// Two nodes of one crate name keep their own reads; unset and empty stay apart; the
    /// digest ignores record order.
    #[test]
    fn node_late_inputs_never_bleed_between_equal_names() {
        let (a, b) = (0x5e55_0001_u128 << 64, 0x5e55_0002_u128 << 64);
        note_node_late_input(a, "late_node_twin", LATE_ENV, "TWIN_VAR", None);
        note_node_late_input(b, "late_node_twin", LATE_ENV, "TWIN_VAR", Some(b""));
        note_node_late_input(b, "late_node_twin", LATE_FILE, "/twin/b.txt", Some(b"b"));
        let (of_a, of_b) = (late_inputs_of_node(a), late_inputs_of_node(b));
        assert_eq!(of_a, [(LATE_ENV, "TWIN_VAR".to_string(), late_hash(None))]);
        assert_eq!(of_b.len(), 2);
        assert_ne!(late_hash(None), late_hash(Some(b"")), "unset and empty must hash apart");
        assert!(late_inputs().iter().any(|(c, k, n, _)| c == "late_node_twin" && *k == LATE_ENV && n == "TWIN_VAR"), "the name-keyed ledger still sees the read");
        let mut reversed = of_b.clone();
        reversed.reverse();
        assert_eq!(late_digest(&of_b), late_digest(&reversed));
        assert_ne!(late_digest(&of_a), late_digest(&of_b));
        assert!(node_late_inputs().iter().any(|(n, ..)| *n == a));
    }
}
