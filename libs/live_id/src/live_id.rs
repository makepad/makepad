#![allow(dead_code)]
use relax_api::relax_api;

use std::{
    collections::{HashMap, HashSet},
    fmt,
    ops::{Deref, DerefMut, Index, IndexMut},
    sync::atomic::{AtomicU64, Ordering},
    sync::Once,
};
use relax_api::sync::Mutex;

impl LiveIdInterner {
    pub fn add(&mut self, val: &str) {
        self.id_to_string
            .insert(LiveId::from_str(val), val.to_string());
    }

    pub fn contains(&mut self, val: &str) -> bool {
        self.id_to_string.contains_key(&LiveId::from_str(val))
    }

    pub(crate) fn with<F, R>(f: F) -> R
    where
        F: FnOnce(&mut Self) -> R,
    {
        // (the process's table, whichever program's op interns a name)
        relax_api::process_heap(|| Self::with_table(f))
    }

    fn with_table<F, R>(f: F) -> R
    where
        F: FnOnce(&mut Self) -> R,
    {
        static IDMAP: Mutex<Option<LiveIdInterner>> = Mutex::new(None);
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            let mut map = LiveIdInterner {
                //alloc: 0,
                id_to_string: LiveIdMap::default(),
            };
            // pre-seed list for debugging purposes
            let fill = [
                "buffer", "this", "native", "vec2", "assert", "Range", "start", "end", "sin", "ty",
                "step", "import", "retain", "extend", "push", "pop", "number", "nan", "bool",
                "nil", "color", "string", "object", "factory", "opcode", "mod", "global", "scope",
                "fn", "id", "default", "true", "false", "exp", "void", "use", "#", "$", "@", "^",
                "^=", "|", "||", "|=", "%", "%=", "!=", "!", "&&", "*=", "*", "+=", "+", ",", "-=",
                "->", "-", "..", "...", "..=", ".", "/=", "/", "::", ":", ":=", ";", "<=", "<",
                "<<", "<<=", "==", "=", ">=", "=>", ">", ">>", ">>=", "?", "tracks", "state",
                "state_id", "user", "play", "ended", "geom_pos", "geom_id", "geom_uv",
            ];
            for item in &fill {
                if map.contains(item) {
                    eprintln!("WE HAVE AN ID COLLISION!");
                }
                map.add(item);
            }
            *IDMAP.lock().unwrap() = Some(map)
        });
        let mut idmap = IDMAP.lock().unwrap();
        f(idmap.as_mut().unwrap())
    }
}

/// Bumped when [`LiveId::lut_insert`] with `replace` puts another name where the table held one:
/// a name a thread found before may no longer be the table's ([`KNOWN_NAMES`]).
static NAMES_REPLACED: AtomicU64 = AtomicU64::new(0);

thread_local! {
    /// The names this thread found in the table, by id, and the [`NAMES_REPLACED`] count they
    /// hold for. The table only gains names, and a name it holds changes only by a replace,
    /// which bumps that count: until then a name found once is still the table's, read again
    /// without the table's lock. Every identifier a lexer reads asks the table; with its one
    /// lock, 16 threads lexing a 140 KB text at once took 42 ms each, one alone 2.9 ms; with
    /// these, 3.9 ms each (11-07).
    static KNOWN_NAMES: std::cell::RefCell<(u64, LiveIdMap<LiveId, String>)> = std::cell::RefCell::new((0, LiveIdMap::default()));
}

/// `f` of `id`'s name as this thread found it in the table, if it did and no name was replaced
/// since; None sends the caller to the table.
fn known_name<R>(id: LiveId, f: impl FnOnce(&str) -> R) -> Option<R> {
    // (the process's blocks, like the table's: a program's op can fill them on a thread that
    // outlives the program)
    relax_api::process_heap(|| {
        KNOWN_NAMES
            .try_with(|known| {
                let mut known = known.borrow_mut();
                let replaced = NAMES_REPLACED.load(Ordering::Acquire);
                if known.0 != replaced {
                    known.1.clear();
                    known.0 = replaced;
                    return None;
                }
                known.1.get(&id).map(|name| f(name))
            })
            .ok()
            .flatten()
    })
}

/// Notes `name`, read from the table under its lock, as `id`'s for this thread; `replaced` is
/// the [`NAMES_REPLACED`] count read before the table was: after a replace it is not noted.
fn remember_name(id: LiveId, name: &str, replaced: u64) {
    relax_api::process_heap(|| {
        let _ = KNOWN_NAMES.try_with(|known| {
            let mut known = known.borrow_mut();
            if known.0 == replaced && known.1.try_reserve(1).is_ok() {
                if let Some(copy) = try_copy_name(name) {
                    known.1.insert(id, copy);
                }
            }
        });
    })
}

fn try_copy_name(name: &str) -> Option<String> {
    let mut copy = String::new();
    copy.try_reserve_exact(name.len()).ok()?;
    copy.push_str(name);
    Some(copy)
}

#[relax_api(plain)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum NameInsert {
    Recorded,
    Collision,
    Refused,
}

#[relax_api(plain)]
#[derive(Clone, Default, Eq, Hash, Copy, Ord, PartialOrd, PartialEq)]
#[repr(transparent)]
pub struct LiveId(pub u64);

#[relax_api]
impl LiveId {
    pub const SEED: u64 = 0xd6e8_feb8_6659_fd93;

    pub fn empty() -> Self {
        Self(0)
    }
    pub fn from_lo_hi(lo: u32, hi: u32) -> Self {
        Self((lo as u64) | ((hi as u64) << 32))
    }
    pub fn lo(&self) -> u32 {
        (self.0 & 0xffff_ffff) as u32
    }
    pub fn hi(&self) -> u32 {
        (self.0 >> 32) as u32
    }

    pub fn seeded() -> Self {
        Self(Self::SEED)
    }
    /*
    pub fn is_unique(&self) -> bool {
        (self.0 & 0x8000_0000_0000_0000) == 0 && self.0 != 0
    }

    pub fn is_ident(&self) -> bool {
        (self.0 & 0x8000_0000_0000_0000) != 0
    }*/

    pub fn is_empty(&self) -> bool {
        self.0 == 0
    }

    pub fn get_value(&self) -> u64 {
        self.0
    }

    // from https://nullprogram.com/blog/2018/07/31/
    // i have no idea what im doing with start value and finalisation.
    pub const fn from_bytes(seed: u64, id_bytes: &[u8], start: usize, end: usize, or: u64) -> Self {
        let mut x = seed;
        let mut i = start;
        while i < end {
            x = x.overflowing_add(id_bytes[i] as u64).0;
            x ^= x >> 32;
            x = x.overflowing_mul(0xd6e8_feb8_6659_fd93).0;
            x ^= x >> 32;
            x = x.overflowing_mul(0xd6e8_feb8_6659_fd93).0;
            x ^= x >> 32;
            i += 1;
        }
        Self((x & 0x0000_3fff_ffff_ffff) | or)
    }

    pub fn add(&self, what: u64) -> Self {
        Self(self.0 + what)
    }

    pub fn xor(&self, what: u64) -> Self {
        Self((self.0 ^ what) | 0x8000_0000_0000_0000)
    }

    pub fn sub(&self, what: u64) -> Self {
        Self(self.0 - what)
    }

    pub const fn from_str(id_str: &str) -> Self {
        let bytes = id_str.as_bytes();
        Self::from_bytes(Self::SEED, bytes, 0, bytes.len(), 0)
    }

    pub const fn from_bytes_lc(
        seed: u64,
        id_bytes: &[u8],
        start: usize,
        end: usize,
        or: u64,
    ) -> Self {
        let mut x = seed;
        let mut i = start;
        while i < end {
            let byte = id_bytes[i];
            let byte = if byte >= 65 && byte <= 90 {
                byte + 32
            } else {
                byte
            };
            x = x.overflowing_add(byte as u64).0;
            x ^= x >> 32;
            x = x.overflowing_mul(0xd6e8_feb8_6659_fd93).0;
            x ^= x >> 32;
            x = x.overflowing_mul(0xd6e8_feb8_6659_fd93).0;
            x ^= x >> 32;
            i += 1;
        }
        // mark high bit as meaning that this is a hash id
        Self((x & 0x0000_3fff_ffff_ffff) | or)
    }

    pub const fn from_str_lc(id_str: &str) -> Self {
        let bytes = id_str.as_bytes();
        Self::from_bytes_lc(Self::SEED, bytes, 0, bytes.len(), 0)
    }

    pub const fn str_append(self, id_str: &str) -> Self {
        let bytes = id_str.as_bytes();
        Self::from_bytes(self.0, bytes, 0, bytes.len(), 0)
    }

    pub const fn bytes_append(self, bytes: &[u8]) -> Self {
        Self::from_bytes(self.0, bytes, 0, bytes.len(), 0)
    }

    pub const fn id_append(self, id: LiveId) -> Self {
        let bytes = id.0.to_be_bytes();
        Self::from_bytes(self.0, &bytes, 0, bytes.len(), 0)
    }

    pub const fn from_str_num(id_str: &str, num: u64) -> Self {
        let bytes = id_str.as_bytes();
        let id = Self::from_bytes(Self::SEED, bytes, 0, bytes.len(), 0);
        Self::from_bytes(id.0, &num.to_be_bytes(), 0, 8, 0)
    }

    pub const fn from_num(seed: u64, num: u64) -> Self {
        Self::from_bytes(seed, &num.to_be_bytes(), 0, 8, 0)
    }

    // The name table is one per process: the functions below are non-generic with C-shaped
    // signatures, so under `makepad run` (this crate provided by the loader, loader-core.md
    // section 8) every caller reaches the loader's copy.

    /// Records `id_str` as the name of `id`. `replace`: overwrite an existing name; otherwise an
    /// existing different name is kept and false returned.
    #[relax_api]
    pub fn lut_insert(id: LiveId, id_str: &str, replace: bool) -> bool {
        if !replace {
            if let Some(same) = known_name(id, |name| name == id_str) {
                return same;
            }
        }
        let replaced = NAMES_REPLACED.load(Ordering::Acquire);
        LiveIdInterner::with(|idmap| {
            if !replace {
                if let Some(stored) = idmap.id_to_string.get(&id) {
                    remember_name(id, stored, replaced);
                    return stored == id_str;
                }
            }
            let before = idmap.id_to_string.insert(id, id_str.to_string());
            // A name the table held, now another: what threads found before no longer holds.
            if before.is_some_and(|before| before != id_str) {
                NAMES_REPLACED.fetch_add(1, Ordering::Release);
            }
            remember_name(id, id_str, replaced);
            true
        })
    }

    /// Records a name without replacing an existing spelling. A refused grow leaves the id unnamed.
    #[relax_api]
    pub fn lut_try_insert(id: LiveId, id_str: &str) -> NameInsert {
        let compare = |name: &str| if name == id_str { NameInsert::Recorded } else { NameInsert::Collision };
        if let Some(result) = known_name(id, compare) {
            return result;
        }
        LiveIdInterner::with(|table| {
            let names = &mut table.id_to_string;
            if let Some(stored) = names.get(&id) {
                return compare(stored);
            }
            if names.try_reserve(1).is_err() {
                return NameInsert::Refused;
            }
            let Some(copy) = try_copy_name(id_str) else { return NameInsert::Refused };
            names.insert(id, copy);
            NameInsert::Recorded
        })
    }

    /// The byte length of `id`'s recorded name; usize::MAX when it has none.
    #[relax_api]
    pub fn lut_name_len(id: LiveId) -> usize {
        if let Some(len) = known_name(id, str::len) {
            return len;
        }
        let replaced = NAMES_REPLACED.load(Ordering::Acquire);
        LiveIdInterner::with(|idmap| match idmap.id_to_string.get(&id) {
            Some(s) => {
                remember_name(id, s, replaced);
                s.len()
            }
            None => usize::MAX,
        })
    }

    /// Copies `id`'s recorded name into `out` (as much as fits); returns the bytes copied.
    #[relax_api]
    pub fn lut_name_copy(id: LiveId, out: &mut [u8]) -> usize {
        let copy = |s: &str, out: &mut [u8]| {
            let n = s.len().min(out.len());
            out[..n].copy_from_slice(&s.as_bytes()[..n]);
            n
        };
        if let Some(n) = known_name(id, |s| copy(s, &mut *out)) {
            return n;
        }
        let replaced = NAMES_REPLACED.load(Ordering::Acquire);
        LiveIdInterner::with(|idmap| match idmap.id_to_string.get(&id) {
            Some(s) => {
                remember_name(id, s, replaced);
                copy(s, out)
            }
            None => 0,
        })
    }

    pub fn from_str_with_lut(id_str: &str) -> Result<Self, String> {
        let id = Self::from_str(id_str);
        if Self::lut_insert(id, id_str, false) {
            Ok(id)
        } else {
            Err(id.as_string(|s| s.unwrap_or("").to_string()))
        }
    }

    pub fn from_str_with_intern(id_str: &str, intern: InternLiveId) -> Self {
        let id = Self::from_str(id_str);
        if let InternLiveId::Yes = intern {
            Self::lut_insert(id, id_str, true);
        }
        id
    }

    pub fn from_str_num_with_lut(id_str: &str, num: u64) -> Result<Self, String> {
        let id = Self::from_str_num(id_str, num);
        Self::lut_insert(id, &format!("{}{}", id_str, num), true);
        Ok(id)
    }

    pub fn as_string<F, R>(&self, f: F) -> R
    where
        F: FnOnce(Option<&str>) -> R,
    {
        let n = Self::lut_name_len(*self);
        if n == usize::MAX {
            return f(None);
        }
        // A stack buffer for ordinary names: ids are printed per frame
        // (labels, logs, script keys) and a heap copy per call added up.
        let mut stack = [0u8; 128];
        let mut heap;
        let buf: &mut [u8] = if n <= stack.len() { &mut stack[..n] } else { heap = vec![0u8; n]; &mut heap };
        let m = Self::lut_name_copy(*self, buf);
        f(Some(std::str::from_utf8(&buf[..m]).unwrap_or("")))
    }

    pub fn not_empty(&self) -> bool {
        self.0 != 0
    }

    #[relax_api]
    pub fn unique() -> Self {
        LiveId(UNIQUE_LIVE_ID.fetch_add(1, Ordering::SeqCst))
    }
}

#[relax_api(plain)]
#[derive(Clone, Copy)]
#[repr(u8)]
pub enum InternLiveId {
    Yes,
    No,
}

pub(crate) static UNIQUE_LIVE_ID: AtomicU64 = AtomicU64::new(1);
/*
impl Ord for LiveId {
    fn cmp(&self, other: &LiveId) -> cmp::Ordering {
        LiveIdInterner::with( | idmap | {
            if let Some(id1) = idmap.id_to_string.get(self) {
                if let Some(id2) = idmap.id_to_string.get(other) {
                    return id1.cmp(id2)
                }
            }
            cmp::Ordering::Equal
        })
    }
}

impl PartialOrd for LiveId {
    fn partial_cmp(&self, other: &LiveId) -> Option<cmp::Ordering> {
        Some(self.cmp(other))
    }
}*/

impl fmt::Debug for LiveId {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl fmt::Display for LiveId {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        if *self == LiveId::empty() {
            write!(f, "0")
        }
        //else if self.is_unique(){
        //    write!(f, "UniqueId {}", self.0)
        //}
        else {
            self.as_string(|string| {
                if let Some(id) = string {
                    f.write_str(id)
                } else {
                    write!(f, "{:016x}", self.0)
                }
            })
        }
    }
}

impl fmt::LowerHex for LiveId {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

pub struct LiveIdInterner {
    //alloc: u64,
    id_to_string: LiveIdMap<LiveId, String>,
}

// ----------------------------------------------------------------------------

/// Odd SplitMix64 multiplier: multiplying by it is a bijection that spreads both low and high bits.
const HASH_MULTIPLIER: u64 = 0xbf58_476d_1ce4_e5b9;

/// A hasher for keys made of [`LiveId`]s. An id is a hash or a counter already, so it takes one
/// multiply and high-to-low fold: `HashMap` tells entries apart by the hash's top 7 bits, which are 0 in every id.
#[relax_api(plain)]
#[derive(Default)]
pub struct LiveIdHasher(u64);

impl std::hash::Hasher for LiveIdHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut chunks = bytes.chunks_exact(8);
        for chunk in &mut chunks {
            self.write_u64(u64::from_ne_bytes(chunk.try_into().unwrap()));
        }
        let rem = chunks.remainder();
        if !rem.is_empty() {
            let mut tail = [0u8; 8];
            tail[..rem.len()].copy_from_slice(rem);
            self.write_u64(u64::from_ne_bytes(tail));
        }
    }

    #[inline(always)]
    fn write_u8(&mut self, n: u8) { self.write_u64(n as u64); }
    #[inline(always)]
    fn write_u16(&mut self, n: u16) { self.write_u64(n as u64); }
    #[inline(always)]
    fn write_u32(&mut self, n: u32) { self.write_u64(n as u64); }

    #[inline(always)]
    fn write_u64(&mut self, n: u64) {
        // One id (after the initial 0) passes as it is; the ids of a tuple fold in order.
        self.0 = self.0.wrapping_mul(HASH_MULTIPLIER).rotate_left(32) ^ n;
    }

    #[inline(always)]
    fn write_usize(&mut self, n: usize) { self.write_u64(n as u64); }
    #[inline(always)]
    fn write_i8(&mut self, n: i8) { self.write_u64(n as u64); }
    #[inline(always)]
    fn write_i16(&mut self, n: i16) { self.write_u64(n as u64); }
    #[inline(always)]
    fn write_i32(&mut self, n: i32) { self.write_u64(n as u64); }
    #[inline(always)]
    fn write_i64(&mut self, n: i64) { self.write_u64(n as u64); }
    #[inline(always)]
    fn write_isize(&mut self, n: isize) { self.write_u64(n as u64); }

    #[inline(always)]
    fn finish(&self) -> u64 {
        let h = self.0.wrapping_mul(HASH_MULTIPLIER);
        h ^ (h >> 32)
    }
}

#[relax_api(plain)]
#[derive(Copy, Clone, Default)]
pub struct LiveIdHasherBuilder {}

impl std::hash::BuildHasher for LiveIdHasherBuilder {
    type Hasher = LiveIdHasher;

    #[inline(always)]
    fn build_hasher(&self) -> LiveIdHasher {
        LiveIdHasher::default()
    }
}

/// A set of [`LiveId`]s, hashed as [`LiveIdMap`] hashes its keys.
pub type LiveIdSet<K = LiveId> = HashSet<K, LiveIdHasherBuilder>;

#[derive(Clone, Debug)]
pub struct LiveIdMap<K, V> {
    map: HashMap<K, V, LiveIdHasherBuilder>,
    //alloc_set: HashSet<K, LiveIdHasherBuilder>
}

impl<K, V> Default for LiveIdMap<K, V>
where
    K: std::cmp::Eq + std::hash::Hash + Copy + From<LiveId> + std::fmt::Debug,
{
    fn default() -> Self {
        Self {
            map: HashMap::with_hasher(LiveIdHasherBuilder {}),
            //alloc_set: HashSet::with_hasher(LiveIdHasherBuilder {})
        }
    }
}
/*
impl<K, V> LiveIdMap<K, V>
where K: std::cmp::Eq + std::hash::Hash + Copy + From<LiveId> + std::fmt::Debug
{
    pub fn new() -> Self {Self::default()}

    pub fn alloc_key(&mut self) -> K {
        loop {
            let new_id = LiveId::unique().into();
            if self.map.get(&new_id).is_none() && !self.alloc_set.contains(&new_id) {
                self.alloc_set.insert(new_id);
                return new_id
            }
        }
    }

    pub fn insert_unique(&mut self, value: V) -> K {
        loop {
            let new_id = LiveId::unique().into();
            if self.alloc_set.contains(&new_id) {
                continue
            }
            match self.map.entry(new_id) {
                Entry::Occupied(_) => continue,
                Entry::Vacant(v) => {

                    v.insert(value);
                    return new_id
                }
            }
        }
    }

    pub fn insert(&mut self, k: impl Into<K>, value: V) {
        let k = k.into();
        self.alloc_set.remove(&k);
        match self.map.entry(k) {
            Entry::Occupied(_) => panic!("Item {:?} already inserted",k),
            Entry::Vacant(v) => v.insert(value)
        };
    }
}
*/
impl<K, V> Deref for LiveIdMap<K, V>
where
    K: std::cmp::Eq + std::hash::Hash + Copy + From<LiveId>,
{
    type Target = HashMap<K, V, LiveIdHasherBuilder>;
    fn deref(&self) -> &Self::Target {
        &self.map
    }
}

impl<K, V> DerefMut for LiveIdMap<K, V>
where
    K: std::cmp::Eq + std::hash::Hash + Copy + From<LiveId>,
{
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.map
    }
}

impl<K, V> Index<K> for LiveIdMap<K, V>
where
    K: std::cmp::Eq + std::hash::Hash + Copy + From<LiveId>,
{
    type Output = V;
    fn index(&self, index: K) -> &Self::Output {
        self.map.get(&index).unwrap()
    }
}

impl<K, V> IndexMut<K> for LiveIdMap<K, V>
where
    K: std::cmp::Eq + std::hash::Hash + Copy + From<LiveId>,
{
    fn index_mut(&mut self, index: K) -> &mut Self::Output {
        self.map.get_mut(&index).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name_of(id: LiveId) -> Option<String> {
        id.as_string(|s| s.map(str::to_string))
    }

    /// `live_id!` is the long form of `id!`, kept for code outside this repository.
    #[test]
    fn live_id_is_an_alias_of_id() {
        assert_eq!(makepad_live_id_macros::live_id!(foo), makepad_live_id_macros::id!(foo));
    }

    /// `HashMap` compares an entry's key only when its 7-bit tag matches, and starts its search
    /// at the low bits: ids must spread over both, however they were made.
    #[test]
    fn ids_spread_over_the_tag_and_bucket_bits() {
        use std::hash::BuildHasher;
        const TAGS: usize = 128;
        const PER_TAG: usize = 64;
        let count = TAGS * PER_TAG;
        let hash = |key: LiveId| LiveIdHasherBuilder {}.hash_one(key);
        let first = LiveId::unique().0;
        let named = (0..count).map(|i| hash(LiveId::from_str(&format!("widget_{i}")))).collect::<Vec<_>>();
        let unique = (0..count as u64).map(|i| hash(LiveId(first + i))).collect::<Vec<_>>();
        let pairs = (0..count as u64).map(|i| LiveIdHasherBuilder {}.hash_one((LiveId(first + i / 64), LiveId(first + i % 64)))).collect::<Vec<_>>();
        let grid = (0..count as u32).map(|i| hash(LiveId::from_lo_hi(i % 128 + 1, i / 128 + 1))).collect::<Vec<_>>();
        for (made, hashes) in [("from_str", named), ("unique", unique), ("pairs", pairs), ("from_lo_hi", grid)] {
            // a 64-bit `usize` takes the tag from bit 57 up, wasm32 from bit 25 up
            for (bits, shift) in [("tag", 57), ("wasm32 tag", 25), ("bucket", 0)] {
                let mut used = [0usize; TAGS];
                for hash in &hashes {
                    used[(hash >> shift) as usize % TAGS] += 1;
                }
                let (min, max) = (*used.iter().min().unwrap(), *used.iter().max().unwrap());
                assert!(min >= PER_TAG / 4 && max <= PER_TAG * 2, "{made}: {min}..={max} ids per {bits} value, {PER_TAG} is even");
            }
        }
        let diag_buckets: HashSet<u32> = (1..=64u32).map(|k| hash(LiveId::from_lo_hi(k, k)) as u32 % 128).collect();
        assert!(diag_buckets.len() >= 32, "from_lo_hi diagonal collapsed to {} buckets", diag_buckets.len());
        let (a, b) = (LiveId(1), LiveId(2));
        assert_eq!([(a, b), (b, a), (a, a), (b, b)].into_iter().collect::<LiveIdSet<_>>().len(), 4);
        assert_ne!(LiveIdHasherBuilder {}.hash_one((a, b)), LiveIdHasherBuilder {}.hash_one((b, a)), "both ids of a pair count, in order");
        assert_eq!([(a, 1u32), (a, 2u32), (b, 1u32)].into_iter().collect::<LiveIdSet<_>>().len(), 3);
        assert_eq!([None, Some(a), Some(b)].into_iter().collect::<LiveIdSet<_>>().len(), 3);
    }

    /// Names interned from many threads at once, some shared by all of them, each read back as
    /// itself, by its own thread (from what it found) and by another (from the table).
    #[test]
    fn names_interned_from_many_threads_read_back() {
        let threads: Vec<_> = (0..16)
            .map(|t| {
                std::thread::spawn(move || {
                    for round in 0..2 {
                        for i in 0..2000 {
                            let own = format!("interner_test_{t}_{i}");
                            let shared = format!("interner_shared_{i}");
                            assert_eq!(LiveId::from_str_with_lut(&own), Ok(LiveId::from_str(&own)), "round {round}");
                            assert_eq!(LiveId::from_str_with_lut(&shared), Ok(LiveId::from_str(&shared)), "round {round}");
                            assert_eq!(name_of(LiveId::from_str(&own)), Some(own));
                        }
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        for t in 0..16 {
            for i in (0..2000).step_by(97) {
                let own = format!("interner_test_{t}_{i}");
                assert_eq!(name_of(LiveId::from_str(&own)), Some(own));
            }
        }
        assert_eq!(name_of(LiveId::from_str("buffer")), Some("buffer".to_string()));
        assert_eq!(name_of(LiveId::from_str("interner_never_named")), None);
    }

    /// A name replaced in the table is the new one for a thread that found the old one before.
    #[test]
    fn a_replaced_name_is_read_anew() {
        let id = LiveId::from_str("interner_replaced");
        assert!(LiveId::lut_insert(id, "interner_replaced", false));
        assert!(LiveId::lut_insert(id, "interner_replaced", false), "found again");
        assert_eq!(name_of(id), Some("interner_replaced".to_string()));
        let elsewhere = std::thread::spawn(move || LiveId::lut_insert(id, "interner_replacement", true));
        assert!(elsewhere.join().unwrap());
        assert!(!LiveId::lut_insert(id, "interner_replaced", false), "the table holds the replacement");
        assert!(LiveId::lut_insert(id, "interner_replacement", false));
        assert_eq!(name_of(id), Some("interner_replacement".to_string()));
    }
}
