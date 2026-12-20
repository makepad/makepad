//! Collected graph encoding. Unlike a crate's parse record this preserves resolved IDs.
//! Only the exact compiler build and a validated input certificate may restore it.
use crate::crate_image::{Codec, Decode};
use std::sync::{Arc, OnceLock};
use relax_session::sync::Mutex;

/// An immutable image component whose first reader may need owned strings/maps. Keeping
/// its bytes mapped avoids eagerly rebuilding macro scopes that warm code never asks for.
pub struct Deferred<T> {
    bytes: Option<&'static [u8]>,
    value: OnceLock<T>,
}
impl<T: Default> Default for Deferred<T> {
    fn default() -> Self { Self { bytes: None, value: OnceLock::from(T::default()) } }
}
impl<T: Codec> Deferred<T> {
    pub fn mapped(bytes: &'static [u8]) -> Self { Self { bytes: Some(bytes), value: OnceLock::new() } }
    pub fn image(&self) -> Vec<u8> {
        let Some(value) = self.value.get() else { return self.bytes.expect("mapped component").to_vec() };
        let raw = crate::crate_image::encode(value);
        let frame = crate::lz4::compress_framed(&raw);
        let (tag, data) = if frame.len() < raw.len() { (1, frame) } else { (0, raw) };
        let mut bytes = Vec::with_capacity(data.len() + 1);
        bytes.push(tag);
        bytes.extend_from_slice(&data);
        bytes
    }
    pub fn write_image(&self, image: &mut crate::image::Writer<'_>, id: u32) {
        if let Some(bytes) = self.bytes.filter(|_| self.value.get().is_none()) {
            image.add_mapped(id, bytes);
        } else {
            image.add_bytes(id, self.image());
        }
    }

    fn decode(bytes: &[u8]) -> Option<T> {
        let (tag, data) = bytes.split_first()?;
        match tag {
            0 => crate::crate_image::decode(data),
            1 => crate::crate_image::decode(&crate::lz4::decompress_framed(data, u32::MAX as usize)?),
            _ => None,
        }
    }
}
impl<T: Codec> std::ops::Deref for Deferred<T> {
    type Target = T;
    fn deref(&self) -> &T {
        self.value.get_or_init(|| Self::decode(self.bytes.expect("mapped component"))
            .expect("checksummed collected component"))
    }
}
impl<T: Codec> std::ops::DerefMut for Deferred<T> {
    fn deref_mut(&mut self) -> &mut T {
        let _ = &**self;
        self.bytes = None;
        self.value.get_mut().unwrap()
    }
}

#[macro_export]
macro_rules! collected_fields {
    ($t:ty, $($f:ident),+ $(,)?) => {
        impl $crate::crate_image::Codec for $t {
            fn put(&self, w: &mut Vec<u8>) {
                $( $crate::crate_image::Codec::put(&self.$f, w); )+
            }
            fn get(r: &mut $crate::crate_image::Decode<'_>) -> Option<Self> {
                Some(Self { $( $f: $crate::crate_image::Codec::get(r)?, )+ })
            }
        }
    };
}

#[macro_export]
macro_rules! collected_enum {
    ($t:ty; $($tag:literal => $v:ident $(($($f:ident),+))?),+ $(,)?) => {
        impl $crate::crate_image::Codec for $t {
            fn put(&self, w: &mut Vec<u8>) {
                match self {
                    $(Self::$v $(($($f),+))? => {
                        $crate::crate_image::Codec::put(&($tag as u8), w);
                        $($( $crate::crate_image::Codec::put($f, w); )+)?
                    })+
                }
            }
            fn get(r: &mut $crate::crate_image::Decode<'_>) -> Option<Self> {
                Some(match <u8 as $crate::crate_image::Codec>::get(r)? {
                    $($tag => Self::$v $(($( { let $f = $crate::crate_image::Codec::get(r)?; $f } ),+))?,)+
                    _ => return None,
                })
            }
        }
    };
}

#[macro_export]
macro_rules! collected_id {
    ($($t:ty),+ $(,)?) => { $(
        impl $crate::crate_image::Codec for $t {
            fn put(&self, w: &mut Vec<u8>) { $crate::crate_image::Codec::put(&self.0, w); }
            fn get(r: &mut $crate::crate_image::Decode<'_>) -> Option<Self> {
                Some(Self($crate::crate_image::Codec::get(r)?))
            }
        }
    )+ };
}

impl Codec for () {
    fn put(&self, _: &mut Vec<u8>) {}
    fn get(_: &mut Decode<'_>) -> Option<Self> { Some(()) }
}
impl<A: Codec, B: Codec, C: Codec> Codec for (A, B, C) {
    fn put(&self, w: &mut Vec<u8>) { self.0.put(w); self.1.put(w); self.2.put(w); }
    fn get(r: &mut Decode<'_>) -> Option<Self> { Some((Codec::get(r)?, Codec::get(r)?, Codec::get(r)?)) }
}
impl<A: Codec, B: Codec, C: Codec, D: Codec> Codec for (A, B, C, D) {
    fn put(&self, w: &mut Vec<u8>) { self.0.put(w); self.1.put(w); self.2.put(w); self.3.put(w); }
    fn get(r: &mut Decode<'_>) -> Option<Self> { Some((Codec::get(r)?, Codec::get(r)?, Codec::get(r)?, Codec::get(r)?)) }
}
impl<T: Codec> Codec for OnceLock<T> {
    fn put(&self, w: &mut Vec<u8>) {
        // read once: another thread may fill the cell meanwhile (an image written under a front
        // read, beside lazy compiles); two reads wrote its empty flag and then its value
        let v = self.get();
        v.is_some().put(w);
        if let Some(v) = v { v.put(w); }
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> {
        Some(if bool::get(r)? { Self::from(T::get(r)?) } else { Self::new() })
    }
}
impl<T: Codec> Codec for Mutex<T> {
    fn put(&self, w: &mut Vec<u8>) { self.lock().unwrap_or_else(|e| e.into_inner()).put(w); }
    fn get(r: &mut Decode<'_>) -> Option<Self> { Some(Self::new(Codec::get(r)?)) }
}
impl<T: Codec> Codec for Arc<[T]> {
    fn put(&self, w: &mut Vec<u8>) {
        self.len().put(w);
        for v in self.iter() { v.put(w); }
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> { Some(Vec::<T>::get(r)?.into()) }
}
impl<T: Codec> Codec for Box<[T]> {
    fn put(&self, w: &mut Vec<u8>) {
        self.len().put(w);
        for v in self.iter() { v.put(w); }
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> { Some(Vec::<T>::get(r)?.into()) }
}
impl<T: Codec + 'static> Codec for crate::arena::Arena<T> {
    fn put(&self, w: &mut Vec<u8>) {
        self.len().put(w);
        for v in self.iter() { v.put(w); }
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> { Some(Vec::<T>::get(r)?.into()) }
}

impl Codec for std::sync::atomic::AtomicU32 {
    fn put(&self, w: &mut Vec<u8>) { self.load(std::sync::atomic::Ordering::Relaxed).put(w); }
    fn get(r: &mut Decode<'_>) -> Option<Self> { Some(Self::new(u32::get(r)?)) }
}
impl<T> Codec for crate::ast::List<T> {
    fn put(&self, w: &mut Vec<u8>) { self.lo.put(w); self.len.put(w); }
    fn get(r: &mut Decode<'_>) -> Option<Self> { Some(Self::new(u32::get(r)?, u32::get(r)?)) }
}
impl<K: Codec + Ord + std::hash::Hash + Clone, V: Codec + Clone> Codec for crate::conc::MemoMap<K, V> {
    fn put(&self, w: &mut Vec<u8>) { self.snapshot().put(w); }
    fn get(r: &mut Decode<'_>) -> Option<Self> {
        let out = Self::default();
        for (k, v) in <crate::fxhash::HashMap<K, V> as Codec>::get(r)? { out.insert(k, v); }
        Some(out)
    }
}
impl<K: Codec + Ord + std::hash::Hash + Clone, V: Codec + Clone> Codec for crate::conc::ShardMap<K, V> {
    fn put(&self, w: &mut Vec<u8>) { self.snapshot().put(w); }
    fn get(r: &mut Decode<'_>) -> Option<Self> {
        let out = Self::default();
        for (k, v) in <crate::fxhash::HashMap<K, V> as Codec>::get(r)? { out.insert(k, v); }
        Some(out)
    }
}

crate::collected_id!(crate::program::DefId, crate::ast::TyId, crate::ast::ExprId);
crate::collected_enum!(crate::program::Prim;
    0 => Bool, 1 => Char, 2 => Str, 3 => I8, 4 => I16, 5 => I32, 6 => I64,
    7 => I128, 8 => Isize, 9 => U8, 10 => U16, 11 => U32, 12 => U64,
    13 => U128, 14 => Usize, 15 => F32, 16 => F64);
crate::collected_enum!(crate::program::DefKind;
    0 => Mod, 1 => Fn, 2 => Struct, 3 => Union, 4 => Enum, 5 => Variant,
    6 => Const, 7 => Static, 8 => Trait, 9 => Impl, 10 => TypeAlias,
    11 => AssocFn, 12 => AssocConst, 13 => AssocTy, 14 => ForeignFn,
    15 => ForeignStatic, 16 => MacroRules, 17 => Prim(p), 18 => AnonConst, 19 => OpaqueTy, 20 => Closure, 21 => ForeignTy, 22 => Field);
crate::collected_enum!(crate::ast::SegKind; 0 => Ident, 1 => SelfValue, 2 => SelfType, 3 => Super, 4 => Crate);
crate::collected_fields!(crate::ast::Path, segs, lo);
impl Codec for crate::ast::SegList {
    fn put(&self, w: &mut Vec<u8>) { self.lo.put(w); self.len().put(w); self.global().put(w); self.has_qself().put(w); }
    fn get(r: &mut Decode<'_>) -> Option<Self> {
        let lo = u32::get(r)?;
        let len = u32::get(r)?;
        if len >= 1 << 30 { return None; }
        let global = bool::get(r)?;
        let segs = Self::new(lo, len, global);
        Some(if bool::get(r)? { segs.with_qself() } else { segs })
    }
}

// Snapshot lookup caches are transient; retain the existing image representation.
impl Codec for crate::macros::MacroTable {
    fn put(&self, w: &mut Vec<u8>) {
        self.defs.put(w); self.aliases.put(w); self.macro_use.put(w); self.renames.put(w);
        self.mod_names.put(w); self.crates.put(w); self.s2_fmt.put(w); self.exp_uses.put(w); self.sealed.put(w);
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> {
        let mut table = Self::default();
        table.defs = Codec::get(r)?; table.aliases = Codec::get(r)?; table.macro_use = Codec::get(r)?;
        table.renames = Codec::get(r)?; table.mod_names = Codec::get(r)?; table.crates = Codec::get(r)?;
        table.s2_fmt = Codec::get(r)?; table.exp_uses = Codec::get(r)?; table.sealed = Codec::get(r)?;
        Some(table)
    }
}

impl Codec for crate::lang_items::LangItem {
    fn put(&self, w: &mut Vec<u8>) { self.name().to_string().put(w); }
    fn get(r: &mut Decode<'_>) -> Option<Self> { Self::from_name(&String::get(r)?) }
}
crate::collected_fields!(crate::lang_items::LangItems, items, by_def);

/// One lazily decoded value per image entry: a zeroed array of pointers (null: not decoded),
/// so a fresh allocation's pages stay untouched until their entries are used.
pub struct LazySlots<T> {
    slots: Box<[std::sync::atomic::AtomicPtr<T>]>,
    _owns: std::marker::PhantomData<Box<T>>,
}
// As OnceLock<T>: any thread may decode a value that every thread then shares.
unsafe impl<T: Send> Send for LazySlots<T> {}
unsafe impl<T: Send + Sync> Sync for LazySlots<T> {}
impl<T> LazySlots<T> {
    pub fn new(n: usize) -> Self {
        // all-zero bytes are null pointers
        let slots = unsafe { Box::<[std::sync::atomic::AtomicPtr<T>]>::new_zeroed_slice(n).assume_init() };
        Self { slots, _owns: std::marker::PhantomData }
    }
    pub fn get(&self, i: usize) -> Option<&T> {
        let p = self.slots[i].load(std::sync::atomic::Ordering::Acquire);
        // SAFETY: a published pointer stays valid and unchanged while &self lives
        (!p.is_null()).then(|| unsafe { &*p })
    }
    pub fn get_or_init(&self, i: usize, f: impl FnOnce() -> T) -> &T {
        if let Some(v) = self.get(i) { return v; }
        let new = Box::into_raw(Box::new(f()));
        match self.slots[i].compare_exchange(std::ptr::null_mut(), new, std::sync::atomic::Ordering::AcqRel, std::sync::atomic::Ordering::Acquire) {
            Ok(_) => unsafe { &*new },
            // another thread decoded it first: keep theirs
            Err(theirs) => { drop(unsafe { Box::from_raw(new) }); unsafe { &*theirs } }
        }
    }
    pub fn take(&mut self, i: usize) -> Option<T> {
        let p = std::mem::replace(self.slots[i].get_mut(), std::ptr::null_mut());
        (!p.is_null()).then(|| *unsafe { Box::from_raw(p) })
    }
    pub fn decoded(&self) -> impl Iterator<Item = &T> + '_ { (0..self.slots.len()).filter_map(|i| self.get(i)) }
    pub fn decoded_mut(&mut self) -> impl Iterator<Item = &mut T> + '_ {
        self.slots.iter_mut().filter_map(|p| { let p = *p.get_mut(); (!p.is_null()).then(|| unsafe { &mut *p }) })
    }
}
impl<T> Drop for LazySlots<T> {
    fn drop(&mut self) {
        for p in self.slots.iter_mut() {
            let p = *p.get_mut();
            if !p.is_null() { drop(unsafe { Box::from_raw(p) }); }
        }
    }
}

/// Coalesce unchanged contiguous records into references to their immutable image.
/// Generated records keep their normal Codec bytes; no entry is decoded just to copy it.
#[derive(Default)]
struct ImageEntries {
    chunks: Vec<crate::image::Chunk<'static>>,
    generated: Vec<u8>,
    flushed: usize,
}
impl ImageEntries {
    fn len(&self) -> usize { self.flushed + self.generated.len() }
    fn raw(&mut self, base: &'static [u8], start: usize, end: usize) {
        self.flush();
        if let Some(crate::image::Chunk::Mapped(last)) = self.chunks.last_mut() {
            let first = (last.as_ptr() as usize).wrapping_sub(base.as_ptr() as usize);
            if first <= start && first + last.len() == start {
                *last = &base[first..end];
                self.flushed += end - start;
                return;
            }
        }
        self.chunks.push(crate::image::Chunk::Mapped(&base[start..end]));
        self.flushed += end - start;
    }
    fn flush(&mut self) {
        if !self.generated.is_empty() {
            self.flushed += self.generated.len();
            self.chunks.push(crate::image::Chunk::Owned(std::mem::take(&mut self.generated)));
        }
    }
    fn finish(mut self) -> Vec<crate::image::Chunk<'static>> { self.flush(); self.chunks }
}

/// LEB128 unsigned varint for compact collected-graph entry encodings.
#[inline]
pub(crate) fn put_var(w: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        w.push(v as u8 | 0x80);
        v >>= 7;
    }
    w.push(v as u8);
}

#[inline]
pub(crate) fn get_var(r: &mut Decode<'_>) -> Option<u64> {
    let mut v = 0u64;
    let mut shift = 0u32;
    loop {
        let b = r.take(1)?[0];
        if shift > 63 { return None; }
        v |= u64::from(b & 0x7f) << shift;
        if b & 0x80 == 0 { return Some(v); }
        shift += 7;
    }
}

#[inline]
pub(crate) fn zz32(v: u32) -> u64 {
    (((v as i32) << 1) ^ ((v as i32) >> 31)) as u32 as u64
}

#[inline]
pub(crate) fn unzz32(v: u64) -> u32 {
    let v = v as u32;
    (v >> 1) ^ (v & 1).wrapping_neg()
}

/// Injective sort key of a table key in a collected image (DefId, (TyKey, Sym), ..).
pub trait ImageKey: Sized {
    /// Bit width of `image_key()`. Tuple keys pack `(A << B::BITS) | B`.
    const BITS: u32 = 64;
    /// True when `from_image_key(k.image_key()) == Some(k)` for every value of `Self`,
    /// allowing mapped table entries to store only `V` and reconstruct `K` from `keys[i]`.
    const RECONSTRUCT: bool = false;
    fn image_key(&self) -> u128;
    fn from_image_key(_key: u128) -> Option<Self> { None }
}
impl ImageKey for u32 {
    const BITS: u32 = 32;
    const RECONSTRUCT: bool = true;
    fn image_key(&self) -> u128 { *self as u128 }
    fn from_image_key(key: u128) -> Option<Self> { u32::try_from(key).ok() }
}
impl ImageKey for crate::program::DefId {
    const BITS: u32 = 32;
    const RECONSTRUCT: bool = true;
    fn image_key(&self) -> u128 { self.0 as u128 }
    fn from_image_key(key: u128) -> Option<Self> { u32::try_from(key).ok().map(Self) }
}
impl<A: ImageKey, B: ImageKey> ImageKey for (A, B) {
    const BITS: u32 = if A::BITS + B::BITS <= 128 { A::BITS + B::BITS } else { 128 };
    const RECONSTRUCT: bool = A::RECONSTRUCT && B::RECONSTRUCT;
    fn image_key(&self) -> u128 {
        debug_assert!(B::BITS < 128);
        (self.0.image_key() << B::BITS) | self.1.image_key()
    }
    fn from_image_key(key: u128) -> Option<Self> {
        if !Self::RECONSTRUCT { return None; }
        let mask = if B::BITS >= 128 { u128::MAX } else { (1u128 << B::BITS) - 1 };
        Some((A::from_image_key(key >> B::BITS)?, B::from_image_key(key & mask)?))
    }
}

// The containing image guarantees 8-byte alignment; u128 may need 16.
#[derive(Clone, Copy)]
#[repr(C)]
struct KeyRow { lo: u64, hi: u64 }
unsafe impl crate::image::Pod for KeyRow {}
impl KeyRow { fn get(self) -> u128 { self.lo as u128 | ((self.hi as u128) << 64) } }

/// Sorted table keys in the narrowest integer width that holds `max_key`.
#[derive(Clone, Copy)]
enum MappedKeys {
    U32(&'static [u32]),
    U64(&'static [u64]),
    U128(&'static [KeyRow]),
}
impl MappedKeys {
    #[inline]
    fn len(&self) -> usize {
        match self { Self::U32(s) => s.len(), Self::U64(s) => s.len(), Self::U128(s) => s.len() }
    }
    #[inline]
    fn get(&self, i: usize) -> u128 {
        match self { Self::U32(s) => s[i] as u128, Self::U64(s) => s[i] as u128, Self::U128(s) => s[i].get() }
    }
    #[inline]
    fn binary_search(&self, key: u128) -> Option<usize> {
        match self {
            Self::U32(s) => u32::try_from(key).ok().and_then(|k| s.binary_search(&k).ok()),
            Self::U64(s) => u64::try_from(key).ok().and_then(|k| s.binary_search(&k).ok()),
            Self::U128(s) => s.binary_search_by_key(&key, |k| k.get()).ok(),
        }
    }
    #[inline]
    fn partition_point_lt(&self, lo: u128) -> usize {
        match self {
            Self::U32(s) => match u32::try_from(lo) { Ok(k) => s.partition_point(|&x| x < k), Err(_) => s.len() },
            Self::U64(s) => match u64::try_from(lo) { Ok(k) => s.partition_point(|&x| x < k), Err(_) => s.len() },
            Self::U128(s) => s.partition_point(|k| k.get() < lo),
        }
    }
    fn write(keys: &[u128], image: &mut crate::image::Writer<'_>, id: u32) {
        let max = keys.last().copied().unwrap_or(0);
        if max <= u32::MAX as u128 {
            let v: Vec<u32> = keys.iter().map(|&k| k as u32).collect();
            image.add_owned(id, &v);
        } else if max <= u64::MAX as u128 {
            let v: Vec<u64> = keys.iter().map(|&k| k as u64).collect();
            image.add_owned(id, &v);
        } else {
            let v: Vec<KeyRow> = keys.iter().map(|&k| KeyRow { lo: k as u64, hi: (k >> 64) as u64 }).collect();
            image.add_owned(id, &v);
        }
    }
    fn read(image: &crate::image::Reader, k: usize, id: u32) -> Option<Self> {
        if let Some(s) = image.slice::<u32>(k, id) { return Some(Self::U32(s)); }
        if let Some(s) = image.slice::<u64>(k, id) { return Some(Self::U64(s)); }
        if let Some(s) = image.slice::<KeyRow>(k, id) { return Some(Self::U128(s)); }
        None
    }
}

const IDX_BUCKETS: u32 = 1;
const IDX_HASH: u32 = 2;

/// Compact lookup accelerator stored in section `+3` of an `ImageMap`:
/// - `None` (0 B) for small tables (`n < 256`), where binary search touches 1–2 cache lines.
/// - `Buckets` (~16–64 KB) for uniform sorted key spaces (`DefId`, `(file, item)`, etc.):
///   one subtract + shift narrows the search to ~16–32 keys (1–2 cache lines).
/// - `Hash` (75%-load compact `u32` open-addressed table) for skewed key spaces (`TyKey`, `(TyKey, DefId)`).
#[derive(Clone, Copy)]
enum MappedIndex {
    None,
    Buckets { shift: u32, starts: &'static [u32] },
    Hash(&'static [u32]),
}

#[inline]
fn key_hash64(key: u128) -> u64 {
    ((key as u64) ^ ((key >> 64) as u64).rotate_left(29)).wrapping_mul(0x9e37_79b9_7f4a_7c15)
}
#[inline]
fn fast_range64(h: u64, size: usize) -> usize {
    ((h as u128 * size as u128) >> 64) as usize
}

impl MappedKeys {
    #[inline]
    fn binary_search_range(&self, lo: usize, hi: usize, key: u128) -> Option<usize> {
        match self {
            Self::U32(s) => u32::try_from(key).ok().and_then(|k| s[lo..hi].binary_search(&k).ok().map(|i| lo + i)),
            Self::U64(s) => u64::try_from(key).ok().and_then(|k| s[lo..hi].binary_search(&k).ok().map(|i| lo + i)),
            Self::U128(s) => s[lo..hi].binary_search_by_key(&key, |k| k.get()).ok().map(|i| lo + i),
        }
    }
}

impl MappedIndex {
    fn build(keys: &[u128], stop: &dyn Fn() -> bool) -> Option<Vec<u32>> {
        let n = keys.len();
        if n < 256 {
            return Some(Vec::new());
        }
        let min_k = keys[0];
        let max_k = keys[n - 1];
        let span = max_k - min_k;
        if span > 0 {
            let b_count = (n / 16).next_power_of_two().clamp(16, 16384);
            let b_bits = b_count.trailing_zeros();
            let width = 128 - span.leading_zeros();
            let shift = width.saturating_sub(b_bits);
            let mut starts = vec![0u32; b_count + 1];
            let mut max_bucket = 0usize;
            let mut cur = 0usize;
            for b in 0..b_count {
                starts[b] = cur as u32;
                let prev = cur;
                while cur < n && (((keys[cur] - min_k) >> shift) as usize) <= b {
                    cur += 1;
                }
                max_bucket = max_bucket.max(cur - prev);
            }
            starts[b_count] = n as u32;
            if cur == n && max_bucket <= 128 {
                let mut out = Vec::with_capacity(2 + starts.len());
                out.push(IDX_BUCKETS);
                out.push(shift);
                out.extend_from_slice(&starts);
                return Some(out);
            }
        }
        // Skewed key space (e.g. TyKey tag bits): compact 75%-load hash table (~5.3 B/entry).
        let size = ((n * 4) / 3).max(n + 1);
        let mut out = vec![0u32; 1 + size];
        out[0] = IDX_HASH;
        let slots = &mut out[1..];
        for (i, &k) in keys.iter().enumerate() {
            if i % 4096 == 4095 && stop() { return None; }
            let mut at = fast_range64(key_hash64(k), size);
            while slots[at] != 0 {
                at += 1;
                if at == size { at = 0; }
            }
            slots[at] = i as u32 + 1;
        }
        Some(out)
    }

    fn read(raw: &'static [u32], keys: MappedKeys) -> Option<Self> {
        let n = keys.len();
        if raw.is_empty() {
            return Some(Self::None);
        }
        if n == 0 { return None; }
        match raw[0] {
            IDX_BUCKETS => {
                if raw.len() < 4 { return None; }
                let shift = raw[1];
                let starts = &raw[2..];
                let b_count = starts.len() - 1;
                if shift >= 128 || !b_count.is_power_of_two() || starts[0] != 0 || starts[b_count] as usize != n {
                    return None;
                }
                let span = keys.get(n - 1).checked_sub(keys.get(0))?;
                if (span >> shift) >= b_count as u128 { return None; }
                Some(Self::Buckets { shift, starts })
            }
            IDX_HASH => {
                let slots = &raw[1..];
                if slots.len() <= n { return None; }
                Some(Self::Hash(slots))
            }
            _ => None,
        }
    }
}

/// Entry byte ranges: either a single constant stride (no per-row offset array) or `(n + 1)` u32 offsets.
#[derive(Clone, Copy)]
enum MappedOffsets {
    Fixed(usize),
    Var(&'static [u32]),
}
impl MappedOffsets {
    #[inline]
    fn range(&self, i: usize) -> (usize, usize) {
        match *self {
            Self::Fixed(stride) => (i * stride, (i + 1) * stride),
            Self::Var(s) => (s[i] as usize, s[i + 1] as usize),
        }
    }
}

/// A declaration table of a restored collected graph, read in place: the image holds sorted
/// compact keys (`u32`/`u64`/`u128`), fixed-stride or variable offsets, and encoded entries
/// (value-only when `K::RECONSTRUCT`); binary search finds a row and decodes it once on demand.
/// Inserting, removing or changing one entry moves it to the owned map (an image row it replaces
/// is gone); an operation over every entry (retain, values_mut) turns the whole table into the
/// owned HashMap. A key is in one of the two at most.
pub struct ImageMap<K, V> {
    owned: crate::fxhash::HashMap<K, V>,
    mapped: Option<MappedTable<K, V>>,
    /// write_image ran on this owned table and nothing has taken `&mut` access since: its
    /// entries are what the image holds (adopt). Interior state of a value (lazy cells) is
    /// derived and may differ.
    snap: std::sync::atomic::AtomicBool,
}
/// What `adopt` did with a table: the live heap table became a view of the image just written
/// from it, or why not.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Adopt {
    /// the heap table was freed; n entries are read in place from now on
    Adopted(usize),
    /// already read in place (a warm restore, or adopted before)
    Mapped,
    /// empty: nothing to free
    Empty,
    /// mutated since the image was written from it (or never written)
    Dirty,
    /// the image does not hold this table's entries
    Mismatch,
}
pub struct MappedTable<K, V> {
    /// sorted ascending (write_image)
    keys: MappedKeys,
    index: MappedIndex,
    offsets: MappedOffsets,
    entries: &'static [u8],
    slots: LazySlots<(K, V)>,
    /// rows whose entry left the image (removed, or moved to the owned map), as bits; empty: none
    gone: Vec<u64>,
    /// the rows not gone
    live: usize,
}
impl<K, V> Default for ImageMap<K, V> {
    fn default() -> Self { Self { owned: Default::default(), mapped: None, snap: Default::default() } }
}
impl<K: Codec + ImageKey, V: Codec> MappedTable<K, V> {
    fn entry(&self, i: usize) -> &(K, V) {
        self.slots.get_or_init(i, || self.decode(i))
    }
    fn decode(&self, i: usize) -> (K, V) {
        let (start, end) = self.offsets.range(i);
        let bytes = self.entries.get(start..end);
        if K::RECONSTRUCT {
            let k = K::from_image_key(self.keys.get(i)).expect("checksummed collected table key");
            let v = bytes.and_then(crate::crate_image::decode).expect("checksummed collected table");
            (k, v)
        } else {
            bytes.and_then(crate::crate_image::decode).expect("checksummed collected table")
        }
    }
    /// The live row of `key`.
    fn find(&self, key: u128) -> Option<usize> {
        let n = self.keys.len();
        if n == 0 { return None; }
        let row = match self.index {
            MappedIndex::None => self.keys.binary_search(key)?,
            MappedIndex::Buckets { shift, starts } => {
                let min_k = self.keys.get(0);
                let max_k = self.keys.get(n - 1);
                if key < min_k || key > max_k { return None; }
                let b = ((key - min_k) >> shift) as usize;
                let lo = starts[b] as usize;
                let hi = starts[b + 1] as usize;
                self.keys.binary_search_range(lo, hi, key)?
            }
            MappedIndex::Hash(slots) => {
                let size = slots.len();
                let mut at = fast_range64(key_hash64(key), size);
                loop {
                    let e = slots[at];
                    if e == 0 { return None; }
                    let i = e as usize - 1;
                    if self.keys.get(i) == key { break i; }
                    at += 1;
                    if at == size { at = 0; }
                }
            }
        };
        (!self.is_gone(row)).then_some(row)
    }
    fn is_gone(&self, i: usize) -> bool { self.gone.get(i / 64).is_some_and(|w| w >> (i % 64) & 1 == 1) }
    /// Row `i`'s entry, out of the image (the row is gone).
    fn take_row(&mut self, i: usize) -> (K, V) {
        match self.drop_row(i) { Some(kv) => kv, None => self.decode(i) }
    }
    /// Row `i` leaves the image; its entry if it was decoded (one nobody decoded stays encoded).
    fn drop_row(&mut self, i: usize) -> Option<(K, V)> {
        if self.gone.is_empty() { self.gone = vec![0; self.keys.len().div_ceil(64)]; }
        self.gone[i / 64] |= 1 << (i % 64);
        self.live -= 1;
        self.slots.take(i)
    }
    /// The live rows from the first whose key is at least `lo`.
    fn live_from(&self, lo: u128) -> impl Iterator<Item = usize> + '_ {
        (self.keys.partition_point_lt(lo)..self.keys.len()).filter(|&i| !self.is_gone(i))
    }
}
impl<K: Codec + ImageKey + std::hash::Hash + Eq, V: Codec> ImageMap<K, V> {
    /// Sections of a collected image: keys, offsets (or fixed-stride header), entries, reserved index.
    pub fn write_image(&self, image: &mut crate::image::Writer<'_>, id: &mut u32) {
        self.write_image_with(image, id, &|| false);
    }
    /// write_image, asking `stop` every 1024 rows (None: it said yes, nothing was added)
    pub fn write_image_with(&self, image: &mut crate::image::Writer<'_>, id: &mut u32, stop: &dyn Fn() -> bool) -> Option<()> {
        self.snap.store(true, std::sync::atomic::Ordering::Relaxed);
        let mut rows: Vec<(u128, Option<(usize, usize)>, Option<(&K, &V)>)> = match &self.mapped {
            // An entry nobody decoded is unchanged; a decoded one may have filled a lazy cell.
            Some(m) => (0..m.keys.len()).filter(|&i| !m.is_gone(i)).map(|i| match m.slots.get(i) {
                Some(kv) => (m.keys.get(i), None, Some((&kv.0, &kv.1))),
                None => (m.keys.get(i), Some(m.offsets.range(i)), None),
            }).collect(),
            None => Vec::new(),
        };
        rows.extend(self.owned.iter().map(|(k, v)| (k.image_key(), None, Some((k, v)))));
        if stop() { return None; }
        rows.sort_unstable_by_key(|r| r.0);
        if stop() { return None; }
        let mut keys = Vec::with_capacity(rows.len());
        let mut offsets = Vec::with_capacity(rows.len() + 1);
        let mut entries = ImageEntries::default();
        let mut fixed_stride: Option<usize> = None;
        let mut is_fixed = true;
        for (i, (key, raw, kv)) in rows.into_iter().enumerate() {
            if i % 1024 == 1023 && stop() { return None; }
            keys.push(key);
            let start = entries.len();
            offsets.push(u32::try_from(start).expect("collected table size"));
            match (raw, kv) {
                (Some((s, e)), _) => entries.raw(self.mapped.as_ref().unwrap().entries, s, e),
                (None, Some((k, v))) => {
                    if !K::RECONSTRUCT { k.put(&mut entries.generated); }
                    v.put(&mut entries.generated);
                }
                (None, None) => unreachable!(),
            }
            let len = entries.len() - start;
            match fixed_stride {
                None => fixed_stride = Some(len),
                Some(s) if s != len => is_fixed = false,
                _ => {}
            }
        }
        offsets.push(u32::try_from(entries.len()).expect("collected table size"));
        let index = MappedIndex::build(&keys, stop)?;
        if stop() { return None; }
        MappedKeys::write(&keys, image, *id);
        if keys.is_empty() {
            image.add_owned::<u32>(*id + 1, &[]);
        } else if is_fixed {
            let stride = u32::try_from(fixed_stride.unwrap()).expect("collected table stride");
            image.add_owned::<u32>(*id + 1, &[u32::MAX, stride]);
        } else {
            image.add_owned(*id + 1, &offsets);
        }
        image.add_chunks(*id + 2, entries.finish());
        image.add_owned::<u32>(*id + 3, &index);
        *id += 4;
        Some(())
    }
    pub fn read_image(image: &crate::image::Reader, k: &mut usize, id: &mut u32) -> Option<Self> {
        let keys = MappedKeys::read(image, *k, *id)?;
        let raw_offsets: &'static [u32] = image.slice(*k + 1, *id + 1)?;
        let entries = image.bytes(*k + 2, *id + 2)?;
        let raw_index: &'static [u32] = image.slice(*k + 3, *id + 3)?;
        let n = keys.len();
        let index = MappedIndex::read(raw_index, keys)?;
        let offsets = if n == 0 {
            if !raw_offsets.is_empty() || !entries.is_empty() { return None; }
            MappedOffsets::Fixed(0)
        } else if raw_offsets.len() == 2 && raw_offsets[0] == u32::MAX {
            let stride = raw_offsets[1] as usize;
            if n.checked_mul(stride) != Some(entries.len()) { return None; }
            MappedOffsets::Fixed(stride)
        } else {
            if raw_offsets.len() != n + 1 || raw_offsets[0] != 0 || *raw_offsets.last()? as usize != entries.len() { return None; }
            MappedOffsets::Var(raw_offsets)
        };
        *k += 4; *id += 4;
        Some(Self { owned: Default::default(), mapped: Some(MappedTable { keys, index, offsets, entries, slots: LazySlots::new(n), gone: Vec::new(), live: n }), snap: Default::default() })
    }

    /// Replace this heap table by `image` (read_image of the image `write_image` made from
    /// it), when it has not been mutated since: the same entries, now read in place, decoded on
    /// first use like a warm restore's. Needs exclusive access, as any mutation does.
    /// The freed heap table goes to `retired`: the caller drops it outside its locks.
    pub fn adopt(&mut self, image: Self, retired: &mut Vec<Box<dyn Send>>) -> Adopt where K: Send + 'static, V: Send + 'static {
        if self.is_mapped() { return Adopt::Mapped; }
        if self.is_empty() { return Adopt::Empty; }
        if !*self.snap.get_mut() { return Adopt::Dirty; }
        let Some(m) = image.mapped else { return Adopt::Mismatch };
        if m.keys.len() != self.len() { return Adopt::Mismatch; }
        let n = m.keys.len();
        retired.push(Box::new(std::mem::take(&mut self.owned)));
        if let Some(old) = self.mapped.replace(m) { retired.push(Box::new(old)); }
        Adopt::Adopted(n)
    }

    pub fn get(&self, k: &K) -> Option<&V> {
        if let Some(v) = self.owned.get(k) { return Some(v); }
        let m = self.mapped.as_ref()?;
        Some(&m.entry(m.find(k.image_key())?).1)
    }
    pub fn contains_key(&self, k: &K) -> bool {
        self.owned.contains_key(k) || self.mapped.as_ref().is_some_and(|m| m.find(k.image_key()).is_some())
    }
    pub fn len(&self) -> usize { self.owned.len() + self.mapped.as_ref().map_or(0, |m| m.live) }
    pub fn is_empty(&self) -> bool { self.len() == 0 }
    pub fn capacity(&self) -> usize { self.owned.capacity() + self.mapped.as_ref().map_or(0, |m| m.live) }
    pub fn iter(&self) -> ImageMapIter<'_, K, V> {
        ImageMapIter { owned: self.owned.iter(), mapped: self.mapped.as_ref().map(|m| (m, 0..m.keys.len())) }
    }
    /// The keys whose image key is at least `lo`, decoding only those of the image's rows.
    pub fn keys_from(&self, lo: u128) -> Vec<&K> {
        let mut out: Vec<&K> = self.owned.keys().filter(|k| k.image_key() >= lo).collect();
        if let Some(m) = &self.mapped { out.extend(m.live_from(lo).map(|i| &m.entry(i).0)); }
        out
    }
    /// Removes every entry whose image key is at least `lo` (a table keyed by DefId: the definitions
    /// from `lo` on), without decoding the image's other rows.
    pub fn remove_from(&mut self, lo: u128) {
        if self.owned.keys().any(|k| k.image_key() >= lo) { self.owned.retain(|k, _| k.image_key() < lo); *self.snap.get_mut() = false; }
        if let Some(m) = &mut self.mapped {
            let rows: Vec<usize> = m.live_from(lo).collect();
            if !rows.is_empty() { *self.snap.get_mut() = false; }
            for i in rows { drop(m.drop_row(i)); }
        }
    }
    /// Removes the entries with an image key in `lo..hi` for which `f` says so, decoding only the
    /// image's rows in that range.
    pub fn remove_in(&mut self, lo: u128, hi: u128, mut f: impl FnMut(&K, &V) -> bool) {
        let inside = |k: &K| (lo..hi).contains(&k.image_key());
        if self.owned.iter().any(|(k, v)| inside(k) && f(k, v)) { self.owned.retain(|k, v| !(inside(k) && f(k, v))); *self.snap.get_mut() = false; }
        if let Some(m) = &mut self.mapped {
            let rows: Vec<usize> = m.live_from(lo).take_while(|&i| m.keys.get(i) < hi).filter(|&i| { let (k, v) = m.entry(i); f(k, v) }).collect();
            if !rows.is_empty() { *self.snap.get_mut() = false; }
            for i in rows { drop(m.drop_row(i)); }
        }
    }
    /// Key `k`'s entry in the owned map (moved there from the image).
    fn own(&mut self, k: &K) {
        *self.snap.get_mut() = false;
        if let Some(m) = &mut self.mapped {
            if self.owned.contains_key(k) { return; }
            if let Some(i) = m.find(k.image_key()) { let (k, v) = m.take_row(i); self.owned.insert(k, v); }
        }
    }
    pub fn keys(&self) -> impl Iterator<Item = &K> + '_ { self.iter().map(|(k, _)| k) }
    pub fn values(&self) -> impl Iterator<Item = &V> + '_ { self.iter().map(|(_, v)| v) }

    /// An operation over every entry needs the owned map: decode every live row once, keeping
    /// the decoded ones.
    fn owned(&mut self) -> &mut crate::fxhash::HashMap<K, V> {
        *self.snap.get_mut() = false;
        if let Some(mut m) = self.mapped.take() {
            self.owned.reserve(m.live);
            for i in 0..m.keys.len() {
                if m.is_gone(i) { continue; }
                let (k, v) = match m.slots.take(i) { Some(kv) => kv, None => m.decode(i) };
                self.owned.insert(k, v);
            }
        }
        &mut self.owned
    }
    pub fn insert(&mut self, k: K, v: V) -> Option<V> {
        // (an image row of the key is gone: the key is in one of the two at most)
        self.own(&k);
        self.owned.insert(k, v)
    }
    pub fn remove(&mut self, k: &K) -> Option<V> {
        // (an absent key changes nothing: the table stays as it is)
        if !self.contains_key(k) { return None; }
        self.own(k);
        self.owned.remove(k)
    }
    pub fn get_mut(&mut self, k: &K) -> Option<&mut V> { self.own(k); self.owned.get_mut(k) }
    pub fn entry(&mut self, k: K) -> std::collections::hash_map::Entry<'_, K, V> { self.own(&k); self.owned.entry(k) }
    pub fn retain(&mut self, f: impl FnMut(&K, &mut V) -> bool) { self.owned().retain(f) }
    pub fn values_mut(&mut self) -> std::collections::hash_map::ValuesMut<'_, K, V> { self.owned().values_mut() }
    /// Whether every entry is still read from the image (no mutation since the restore).
    pub fn is_mapped(&self) -> bool { self.mapped.as_ref().is_some_and(|m| m.live == m.keys.len()) && self.owned.is_empty() }
    /// decoded_values_mut, read only
    pub fn decoded_values(&self) -> Box<dyn Iterator<Item = &V> + '_> {
        match &self.mapped {
            None => Box::new(self.owned.values()),
            // (a gone row's slot is empty)
            Some(m) => Box::new(self.owned.values().chain(m.slots.decoded().map(|kv| &kv.1))),
        }
    }
    /// The values a reader can have changed through a lazy cell: all of the owned map, only
    /// the decoded entries of the image's rows (the others are as the image holds them).
    pub fn decoded_values_mut(&mut self) -> Box<dyn Iterator<Item = &mut V> + '_> {
        match &mut self.mapped {
            None => Box::new(self.owned.values_mut()),
            Some(m) => Box::new(self.owned.values_mut().chain(m.slots.decoded_mut().map(|kv| &mut kv.1))),
        }
    }
    pub fn iter_mut(&mut self) -> std::collections::hash_map::IterMut<'_, K, V> { self.owned().iter_mut() }
    pub fn clear(&mut self) { *self.snap.get_mut() = false; self.mapped = None; self.owned.clear() }
}
impl<K: Codec + ImageKey + std::hash::Hash + Eq, V: Codec> Extend<(K, V)> for ImageMap<K, V> {
    fn extend<I: IntoIterator<Item = (K, V)>>(&mut self, it: I) {
        let it = it.into_iter();
        if self.mapped.is_none() && self.owned.is_empty() { self.owned.reserve(it.size_hint().0); }
        for (k, v) in it { self.insert(k, v); }
    }
}
impl<K: Codec + ImageKey + std::hash::Hash + Eq, V: Codec> FromIterator<(K, V)> for ImageMap<K, V> {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(it: I) -> Self { Self { owned: it.into_iter().collect(), mapped: None, snap: Default::default() } }
}
impl<K: Codec + ImageKey + std::hash::Hash + Eq, V: Codec> std::ops::Index<&K> for ImageMap<K, V> {
    type Output = V;
    // (the caller's position in the panic: an internal error names the lookup that missed)
    #[track_caller]
    fn index(&self, k: &K) -> &V { self.get(k).expect("key in collected table") }
}
impl<'a, K: Codec + ImageKey + std::hash::Hash + Eq, V: Codec> IntoIterator for &'a ImageMap<K, V> {
    type Item = (&'a K, &'a V);
    type IntoIter = ImageMapIter<'a, K, V>;
    fn into_iter(self) -> Self::IntoIter { self.iter() }
}
/// Entries: the owned map's in hash order, then the image's live rows in key order; neither is semantic.
pub struct ImageMapIter<'a, K, V> {
    owned: std::collections::hash_map::Iter<'a, K, V>,
    mapped: Option<(&'a MappedTable<K, V>, std::ops::Range<usize>)>,
}
impl<'a, K: Codec + ImageKey, V: Codec> Iterator for ImageMapIter<'a, K, V> {
    type Item = (&'a K, &'a V);
    fn next(&mut self) -> Option<Self::Item> {
        if let Some(kv) = self.owned.next() { return Some(kv); }
        let (m, r) = self.mapped.as_mut()?;
        let m: &'a MappedTable<K, V> = m;
        r.find(|&i| !m.is_gone(i)).map(|i| { let kv = m.entry(i); (&kv.0, &kv.1) })
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        let (lo, hi) = self.owned.size_hint();
        let rest = self.mapped.as_ref().map_or(0, |(_, r)| r.len());
        (lo, hi.map(|h| h + rest))
    }
}
/// Same encoding as a HashMap (verification compares tables across restore and rebuild).
impl<K: Codec + ImageKey + Ord + std::hash::Hash + Eq, V: Codec> Codec for ImageMap<K, V> {
    fn put(&self, w: &mut Vec<u8>) {
        let mut v: Vec<_> = self.iter().collect();
        v.sort_by(|a, b| a.0.cmp(b.0));
        v.len().put(w);
        for (k, v) in v { k.put(w); v.put(w); }
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> {
        Some(Vec::<(K, V)>::get(r)?.into_iter().collect())
    }
}

/// A collected image's list of encoded records (modules, impls, imports), read in place:
/// an element is decoded on first access, once. The first mutation makes it an owned Vec.
pub struct ImageVec<T> {
    owned: Vec<T>,
    mapped: Option<MappedList<T>>,
    /// as ImageMap::snap
    snap: std::sync::atomic::AtomicBool,
}
pub struct MappedList<T> {
    offsets: &'static [u32],
    entries: &'static [u8],
    slots: LazySlots<T>,
}
impl<T> Default for ImageVec<T> {
    fn default() -> Self { Self { owned: Vec::new(), mapped: None, snap: Default::default() } }
}
impl<T: Codec> MappedList<T> {
    fn len(&self) -> usize { self.offsets.len() - 1 }
    fn get(&self, i: usize) -> Option<&T> {
        if i >= self.len() { return None; }
        Some(self.slots.get_or_init(i, || self.decode(i)))
    }
    fn decode(&self, i: usize) -> T {
        let bytes = self.entries.get(self.offsets[i] as usize..self.offsets[i + 1] as usize);
        bytes.and_then(crate::crate_image::decode).expect("checksummed collected list")
    }
}
impl<T: Codec> ImageVec<T> {
    /// Sections of a collected image: offsets, entries.
    pub fn write_image(&self, image: &mut crate::image::Writer<'_>, id: &mut u32) {
        self.write_image_with(image, id, &|| false);
    }
    /// write_image, asking `stop` every 1024 elements (None: it said yes, nothing was added)
    pub fn write_image_with(&self, image: &mut crate::image::Writer<'_>, id: &mut u32, stop: &dyn Fn() -> bool) -> Option<()> {
        self.snap.store(true, std::sync::atomic::Ordering::Relaxed);
        let mut offsets = Vec::with_capacity(self.len() + 1);
        let mut entries = ImageEntries::default();
        for i in 0..self.len() {
            if i % 1024 == 1023 && stop() { return None; }
            offsets.push(u32::try_from(entries.len()).expect("collected list size"));
            match &self.mapped {
                // An element nobody decoded is unchanged; copy its bytes.
                Some(m) if m.slots.get(i).is_none() =>
                    entries.raw(m.entries, m.offsets[i] as usize, m.offsets[i + 1] as usize),
                _ => self[i].put(&mut entries.generated),
            }
        }
        offsets.push(u32::try_from(entries.len()).expect("collected list size"));
        image.add_owned(*id, &offsets); image.add_chunks(*id + 1, entries.finish());
        *id += 2;
        Some(())
    }
    pub fn read_image(image: &crate::image::Reader, k: &mut usize, id: &mut u32) -> Option<Self> {
        let offsets: &'static [u32] = image.slice(*k, *id)?;
        let entries = image.bytes(*k + 1, *id + 1)?;
        if offsets.is_empty() || *offsets.last()? as usize != entries.len() { return None; }
        *k += 2; *id += 2;
        Some(Self { owned: Vec::new(), mapped: Some(MappedList { offsets, entries, slots: LazySlots::new(offsets.len() - 1) }), snap: Default::default() })
    }
    /// As ImageMap::adopt.
    pub fn adopt(&mut self, image: Self, retired: &mut Vec<Box<dyn Send>>) -> Adopt where T: Send + 'static {
        if self.mapped.is_some() { return Adopt::Mapped; }
        if self.owned.is_empty() { return Adopt::Empty; }
        if !*self.snap.get_mut() { return Adopt::Dirty; }
        let Some(m) = image.mapped else { return Adopt::Mismatch };
        if m.len() != self.owned.len() { return Adopt::Mismatch; }
        let n = m.len();
        retired.push(Box::new(std::mem::take(&mut self.owned)));
        self.mapped = Some(m);
        Adopt::Adopted(n)
    }
    pub fn len(&self) -> usize { self.mapped.as_ref().map_or(self.owned.len(), |m| m.len()) }
    pub fn is_empty(&self) -> bool { self.len() == 0 }
    pub fn get(&self, i: usize) -> Option<&T> {
        match &self.mapped { None => self.owned.get(i), Some(m) => m.get(i) }
    }
    pub fn last(&self) -> Option<&T> { self.len().checked_sub(1).and_then(|i| self.get(i)) }
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &T> + ExactSizeIterator + '_ { (0..self.len()).map(|i| &self[i]) }
    /// Mutation needs the owned Vec: decode every element once, keeping the decoded ones.
    pub fn owned(&mut self) -> &mut Vec<T> {
        *self.snap.get_mut() = false;
        if let Some(mut m) = self.mapped.take() {
            self.owned = (0..m.len()).map(|i| match m.slots.take(i) {
                Some(x) => x,
                None => m.decode(i),
            }).collect();
        }
        &mut self.owned
    }
    /// owned elements' shallow heap bytes (mapped ones live in the image)
    pub fn heap_bytes(&self) -> usize { self.owned.capacity() * std::mem::size_of::<T>() }
    pub fn get_mut(&mut self, i: usize) -> Option<&mut T> { self.owned().get_mut(i) }
    pub fn iter_mut(&mut self) -> std::slice::IterMut<'_, T> { self.owned().iter_mut() }
    pub fn push(&mut self, x: T) { self.owned().push(x) }
    pub fn truncate(&mut self, n: usize) { self.owned().truncate(n) }
    pub fn retain(&mut self, f: impl FnMut(&T) -> bool) { self.owned().retain(f) }
}
impl<T: Codec> std::ops::Index<usize> for ImageVec<T> {
    type Output = T;
    fn index(&self, i: usize) -> &T { self.get(i).expect("index in collected list") }
}
impl<T: Codec> std::ops::IndexMut<usize> for ImageVec<T> {
    fn index_mut(&mut self, i: usize) -> &mut T { &mut self.owned()[i] }
}
impl<T: Codec> Extend<T> for ImageVec<T> {
    fn extend<I: IntoIterator<Item = T>>(&mut self, it: I) { self.owned().extend(it) }
}
impl<'a, T: Codec> IntoIterator for &'a ImageVec<T> {
    type Item = &'a T;
    type IntoIter = std::iter::Map<std::ops::Range<usize>, Box<dyn Fn(usize) -> &'a T + 'a>>;
    fn into_iter(self) -> Self::IntoIter { (0..self.len()).map(Box::new(move |i| &self[i])) }
}
impl<'a, T: Codec> IntoIterator for &'a mut ImageVec<T> {
    type Item = &'a mut T;
    type IntoIter = std::slice::IterMut<'a, T>;
    fn into_iter(self) -> Self::IntoIter { self.owned().iter_mut() }
}
impl<T: Codec> From<Vec<T>> for ImageVec<T> {
    fn from(owned: Vec<T>) -> Self { Self { owned, mapped: None, snap: Default::default() } }
}
/// Same encoding as a Vec.
impl<T: Codec> Codec for ImageVec<T> {
    fn put(&self, w: &mut Vec<u8>) {
        self.len().put(w);
        for x in self.iter() { x.put(w); }
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> { Some(Vec::<T>::get(r)?.into()) }
}

// DefId is one u32: a dense table's key rows are read in place as DefIds.
unsafe impl crate::image::Pod for crate::program::DefId {}

/// A plain array of a collected table: a heap Vec while the table is built, the image's own
/// bytes once read in place (a restore, or `adopt`). The first mutation of a mapped array copies
/// it to the heap; cutting a suffix off a mapped one shortens the view (no copy).
pub enum PodStore<T: Copy + 'static> {
    Owned(Vec<T>),
    Mapped(&'static [T]),
}
impl<T: Copy + 'static> Default for PodStore<T> {
    fn default() -> Self { Self::Owned(Vec::new()) }
}
impl<T: crate::image::Pod> PodStore<T> {
    #[inline(always)]
    pub fn as_slice(&self) -> &[T] {
        match self { Self::Owned(v) => v, Self::Mapped(s) => s }
    }
    #[inline]
    pub fn len(&self) -> usize { self.as_slice().len() }
    pub fn is_empty(&self) -> bool { self.len() == 0 }
    pub fn is_mapped(&self) -> bool { matches!(self, Self::Mapped(_)) }
    /// The heap Vec (a mapped array is copied first).
    pub fn to_mut(&mut self) -> &mut Vec<T> {
        if let Self::Mapped(s) = *self { *self = Self::Owned(s.to_vec()); }
        match self { Self::Owned(v) => v, Self::Mapped(_) => unreachable!() }
    }
    /// At least `n` elements, the new ones `fill`.
    pub fn grow(&mut self, n: usize, fill: T) {
        if self.len() < n { self.to_mut().resize(n, fill); }
    }
    /// The first `n` elements (a mapped array: a shorter view of the same bytes).
    pub fn truncate(&mut self, n: usize) {
        match self { Self::Owned(v) => v.truncate(n), Self::Mapped(s) => *s = &s[..n.min(s.len())] }
    }
    /// Heap bytes (a mapped array has none).
    pub fn heap_bytes(&self) -> usize {
        match self { Self::Owned(v) => v.capacity() * std::mem::size_of::<T>(), Self::Mapped(_) => 0 }
    }
    /// One section: the elements' bytes (a mapped array's by reference).
    pub fn write_image(&self, image: &mut crate::image::Writer<'_>, id: u32) {
        match self { Self::Owned(v) => image.add_owned(id, v), Self::Mapped(s) => image.add_mapped(id, s) }
    }
    pub fn read_image(image: &crate::image::Reader, k: usize, id: u32) -> Option<Self> {
        Some(Self::Mapped(image.slice(k, id)?))
    }
    /// The heap array becomes `image`'s (read_image of the array `write_image` wrote from it):
    /// the caller knows nothing changed since. The freed Vec goes to `retired`.
    pub fn adopt(&mut self, image: Self, retired: &mut Vec<Box<dyn Send>>) -> Adopt where T: Send {
        let Self::Owned(v) = self else { return Adopt::Mapped };
        if v.is_empty() { return Adopt::Empty; }
        let Self::Mapped(m) = image else { return Adopt::Mismatch };
        if m.len() != v.len() { return Adopt::Mismatch; }
        retired.push(Box::new(std::mem::take(v)));
        *self = Self::Mapped(m);
        Adopt::Adopted(m.len())
    }
}

/// A value of a `DensePodMap`: plain bytes, with one value that means "no entry".
pub trait DensePodVal: Copy + PartialEq + crate::image::Pod + 'static {
    const ABSENT: Self;
}
impl DensePodVal for crate::program::DefId {
    const ABSENT: Self = crate::program::NO_DEF;
}

/// A table keyed by DefId whose values are plain bytes: one slot per definition, `ABSENT` where
/// there is no entry. A lookup is one array load (no hash, no search); the image is the array
/// itself, read in place.
pub struct DensePodMap<V: DensePodVal> {
    store: PodStore<V>,
    live: usize,
    /// as ImageMap::snap
    snap: std::sync::atomic::AtomicBool,
}
impl<V: DensePodVal> Default for DensePodMap<V> {
    fn default() -> Self { Self { store: PodStore::default(), live: 0, snap: Default::default() } }
}
impl<V: DensePodVal> DensePodMap<V> {
    #[inline(always)]
    pub fn get(&self, k: &crate::program::DefId) -> Option<&V> {
        let v = self.store.as_slice().get(k.0 as usize)?;
        (*v != V::ABSENT).then_some(v)
    }
    #[inline]
    pub fn contains_key(&self, k: &crate::program::DefId) -> bool { self.get(k).is_some() }
    pub fn len(&self) -> usize { self.live }
    pub fn is_empty(&self) -> bool { self.live == 0 }
    pub fn is_mapped(&self) -> bool { self.store.is_mapped() }
    pub fn heap_bytes(&self) -> usize { self.store.heap_bytes() }
    pub fn insert(&mut self, k: crate::program::DefId, v: V) -> Option<V> {
        debug_assert!(v != V::ABSENT, "a dense table's absent value is no entry");
        *self.snap.get_mut() = false;
        let i = k.0 as usize;
        let s = self.store.to_mut();
        if s.len() <= i { s.resize(i + 1, V::ABSENT); }
        let old = std::mem::replace(&mut s[i], v);
        if old == V::ABSENT { self.live += 1; None } else { Some(old) }
    }
    pub fn remove(&mut self, k: &crate::program::DefId) -> Option<V> {
        // (an absent key changes nothing: a mapped array stays mapped)
        if !self.contains_key(k) { return None; }
        *self.snap.get_mut() = false;
        self.live -= 1;
        Some(std::mem::replace(&mut self.store.to_mut()[k.0 as usize], V::ABSENT))
    }
    /// Removes every entry from definition `lo` on: the array is cut there (a mapped one by its view).
    pub fn remove_from(&mut self, lo: u128) {
        let cut = usize::try_from(lo).unwrap_or(usize::MAX);
        if cut >= self.store.len() { return; }
        let dropped = self.store.as_slice()[cut..].iter().filter(|v| **v != V::ABSENT).count();
        *self.snap.get_mut() = false;
        self.store.truncate(cut);
        self.live -= dropped;
    }
    /// Keeps the entries `f` says so; an array none of whose entries goes stays as it is.
    pub fn retain(&mut self, mut f: impl FnMut(&crate::program::DefId, &V) -> bool) {
        let gone: Vec<usize> = self.iter().filter(|(d, v)| !f(d, v)).map(|(d, _)| d.0 as usize).collect();
        if gone.is_empty() { return; }
        *self.snap.get_mut() = false;
        let s = self.store.to_mut();
        for i in gone { s[i] = V::ABSENT; }
        self.live = s.iter().filter(|v| **v != V::ABSENT).count();
    }
    pub fn clear(&mut self) {
        *self.snap.get_mut() = false;
        self.store = PodStore::default();
        self.live = 0;
    }
    /// Entries in key order.
    pub fn iter(&self) -> impl Iterator<Item = (crate::program::DefId, &V)> + '_ {
        self.store.as_slice().iter().enumerate().filter(|(_, v)| **v != V::ABSENT).map(|(i, v)| (crate::program::DefId(i as u32), v))
    }
    pub fn keys(&self) -> impl Iterator<Item = crate::program::DefId> + '_ { self.iter().map(|(k, _)| k) }
    pub fn values(&self) -> impl Iterator<Item = &V> + '_ { self.iter().map(|(_, v)| v) }
    /// One section: the slot array.
    pub fn write_image_with(&self, image: &mut crate::image::Writer<'_>, id: &mut u32, stop: &dyn Fn() -> bool) -> Option<()> {
        if stop() { return None; }
        self.snap.store(true, std::sync::atomic::Ordering::Relaxed);
        self.store.write_image(image, *id);
        *id += 1;
        Some(())
    }
    pub fn read_image(image: &crate::image::Reader, k: &mut usize, id: &mut u32) -> Option<Self> {
        let store = PodStore::read_image(image, *k, *id)?;
        let live = store.as_slice().iter().filter(|v| **v != V::ABSENT).count();
        *k += 1; *id += 1;
        Some(Self { store, live, snap: Default::default() })
    }
    /// As ImageMap::adopt.
    pub fn adopt(&mut self, image: Self, retired: &mut Vec<Box<dyn Send>>) -> Adopt where V: Send {
        if self.store.is_mapped() { return Adopt::Mapped; }
        if self.live == 0 { return Adopt::Empty; }
        if !*self.snap.get_mut() { return Adopt::Dirty; }
        if image.live != self.live || image.store.len() != self.store.len() { return Adopt::Mismatch; }
        match self.store.adopt(image.store, retired) { Adopt::Adopted(_) => Adopt::Adopted(self.live), how => how }
    }
}
/// Same encoding as an ImageMap<DefId, V> (verification compares tables across restore and rebuild).
impl<V: DensePodVal + Codec> Codec for DensePodMap<V> {
    fn put(&self, w: &mut Vec<u8>) {
        self.live.put(w);
        for (k, v) in self.iter() { k.put(w); v.put(w); }
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> {
        let mut out = Self::default();
        for (k, v) in Vec::<(crate::program::DefId, V)>::get(r)? { out.insert(k, v); }
        Some(out)
    }
}

/// A table keyed by DefId whose values are encoded records (signatures, ADTs): a direct
/// `DefId -> row` index, so a lookup neither hashes nor searches.
/// - Built in the heap: `index[d] = row` (u32::MAX: none) into `owned` (a removed key's row
///   keeps its place, empty, for the key's next insert).
/// - Read in place from a collected image: the image's index, keys and entries, each row decoded
///   once on first use. A change of a single entry then goes to `overlay` (None: removed), which
///   every lookup asks first while it holds anything; the image's other rows stay undecoded.
pub struct DenseImageMap<V> {
    index: Vec<u32>,
    owned: Vec<(crate::program::DefId, Option<V>)>,
    mapped: Option<DenseMapped<V>>,
    overlay: crate::fxhash::HashMap<crate::program::DefId, Option<V>>,
    live: usize,
    /// as ImageMap::snap
    snap: std::sync::atomic::AtomicBool,
}
struct DenseMapped<V> {
    /// `DefId.0 -> row` (u32::MAX: none); cut at the first removed definition (remove_from)
    index: &'static [u32],
    /// row -> its key, ascending
    keys: &'static [crate::program::DefId],
    /// the rows still in the table: a prefix (remove_from drops a suffix of definitions)
    rows: usize,
    offsets: MappedOffsets,
    entries: &'static [u8],
    slots: LazySlots<V>,
}
impl<V: Codec> DenseMapped<V> {
    #[inline]
    fn row(&self, k: crate::program::DefId) -> Option<usize> {
        let r = *self.index.get(k.0 as usize)? as usize;
        (r < self.rows).then_some(r)
    }
    #[inline]
    fn entry(&self, i: usize) -> &V { self.slots.get_or_init(i, || self.decode(i)) }
    fn decode(&self, i: usize) -> V {
        let (start, end) = self.offsets.range(i);
        self.entries.get(start..end).and_then(crate::crate_image::decode).expect("checksummed collected table")
    }
    /// Row `i`'s value out of the image (its decoded value if there is one).
    fn take(&mut self, i: usize) -> V { match self.slots.take(i) { Some(v) => v, None => self.decode(i) } }
}
impl<V> Default for DenseImageMap<V> {
    fn default() -> Self {
        Self { index: Vec::new(), owned: Vec::new(), mapped: None, overlay: Default::default(), live: 0, snap: Default::default() }
    }
}
impl<V: Codec> DenseImageMap<V> {
    #[inline]
    pub fn get(&self, k: &crate::program::DefId) -> Option<&V> {
        if !self.overlay.is_empty() {
            if let Some(ov) = self.overlay.get(k) { return ov.as_ref(); }
        }
        if let Some(m) = &self.mapped {
            return Some(m.entry(m.row(*k)?));
        }
        let row = *self.index.get(k.0 as usize)?;
        if row == u32::MAX { return None; }
        self.owned[row as usize].1.as_ref()
    }
    /// (decodes nothing)
    #[inline]
    pub fn contains_key(&self, k: &crate::program::DefId) -> bool {
        if !self.overlay.is_empty() {
            if let Some(ov) = self.overlay.get(k) { return ov.is_some(); }
        }
        if let Some(m) = &self.mapped { return m.row(*k).is_some(); }
        self.index.get(k.0 as usize).is_some_and(|&row| row != u32::MAX && self.owned[row as usize].1.is_some())
    }
    pub fn len(&self) -> usize { self.live }
    pub fn is_empty(&self) -> bool { self.live == 0 }
    pub fn capacity(&self) -> usize { self.owned.capacity() + self.overlay.capacity() + self.mapped.as_ref().map_or(0, |m| m.rows) }
    /// Whether every entry is still read from the image (no mutation since the restore).
    pub fn is_mapped(&self) -> bool { self.mapped.as_ref().is_some_and(|m| m.rows == m.keys.len()) && self.overlay.is_empty() }
    /// Whether a mapped row's key is shadowed by the overlay.
    fn shadowed(&self, k: &crate::program::DefId) -> bool { !self.overlay.is_empty() && self.overlay.contains_key(k) }
    /// Entries: the heap rows in insertion order, or the image's rows in key order and then the
    /// overlay's in hash order; neither is semantic.
    pub fn iter(&self) -> Box<dyn Iterator<Item = (&crate::program::DefId, &V)> + '_> {
        match &self.mapped {
            None => Box::new(self.owned.iter().filter_map(|(k, v)| v.as_ref().map(|v| (k, v)))),
            Some(m) => Box::new((0..m.rows).filter(move |&i| !self.shadowed(&m.keys[i])).map(move |i| (&m.keys[i], m.entry(i)))
                .chain(self.overlay.iter().filter_map(|(k, v)| v.as_ref().map(|v| (k, v))))),
        }
    }
    /// The keys (decodes nothing), in `iter`'s order.
    pub fn keys(&self) -> Box<dyn Iterator<Item = &crate::program::DefId> + '_> {
        match &self.mapped {
            None => Box::new(self.owned.iter().filter(|(_, v)| v.is_some()).map(|(k, _)| k)),
            Some(m) => Box::new(m.keys[..m.rows].iter().filter(move |k| !self.shadowed(k))
                .chain(self.overlay.iter().filter(|(_, v)| v.is_some()).map(|(k, _)| k))),
        }
    }
    pub fn values(&self) -> impl Iterator<Item = &V> + '_ { self.iter().map(|(_, v)| v) }
    /// The keys from definition `lo` on (decodes nothing).
    pub fn keys_from(&self, lo: u128) -> Vec<&crate::program::DefId> {
        match &self.mapped {
            None => self.owned.iter().filter(|(k, v)| v.is_some() && k.0 as u128 >= lo).map(|(k, _)| k).collect(),
            Some(m) => {
                let first = m.keys[..m.rows].partition_point(|k| (k.0 as u128) < lo);
                let mut out: Vec<_> = m.keys[first..m.rows].iter().filter(|k| !self.shadowed(k)).collect();
                out.extend(self.overlay.iter().filter(|(k, v)| v.is_some() && k.0 as u128 >= lo).map(|(k, _)| k));
                out
            }
        }
    }
    /// Removes every entry from definition `lo` on, decoding none of the image's other rows.
    pub fn remove_from(&mut self, lo: u128) {
        let cut = usize::try_from(lo).unwrap_or(usize::MAX);
        let live = self.live;
        if let Some(m) = &mut self.mapped {
            let first = m.keys[..m.rows].partition_point(|k| (k.0 as u128) < lo);
            for i in first..m.rows {
                if !self.overlay.contains_key(&m.keys[i]) { self.live -= 1; }
                drop(m.slots.take(i));
            }
            m.rows = first;
            m.index = &m.index[..cut.min(m.index.len())];
            let mut dropped = 0;
            self.overlay.retain(|k, v| (k.0 as u128) < lo || { dropped += v.is_some() as usize; false });
            self.live -= dropped;
        } else if cut < self.index.len() {
            self.owned.retain(|(k, v)| v.is_some() && (k.0 as u128) < lo);
            self.reindex(cut);
        }
        if self.live != live { *self.snap.get_mut() = false; }
    }
    /// The heap index again over `owned` (its empty rows dropped), `len` slots.
    fn reindex(&mut self, len: usize) {
        self.owned.retain(|(_, v)| v.is_some());
        self.index.clear();
        self.index.resize(len, u32::MAX);
        for (row, (k, _)) in self.owned.iter().enumerate() {
            let i = k.0 as usize;
            if self.index.len() <= i { self.index.resize(i + 1, u32::MAX); }
            self.index[i] = row as u32;
        }
        self.live = self.owned.len();
    }
    pub fn insert(&mut self, k: crate::program::DefId, v: V) -> Option<V> {
        *self.snap.get_mut() = false;
        if let Some(m) = &mut self.mapped {
            if let Some(slot) = self.overlay.get_mut(&k) {
                let prev = slot.replace(v);
                if prev.is_none() { self.live += 1; }
                return prev;
            }
            // (the image's row is gone: the key is in one of the two at most)
            let prev = m.row(k).map(|i| m.take(i));
            if prev.is_none() { self.live += 1; }
            self.overlay.insert(k, Some(v));
            return prev;
        }
        let i = k.0 as usize;
        if self.index.len() <= i { self.index.resize(i + 1, u32::MAX); }
        match self.index[i] {
            u32::MAX => {
                self.index[i] = u32::try_from(self.owned.len()).expect("dense table size");
                self.owned.push((k, Some(v)));
                self.live += 1;
                None
            }
            row => {
                let prev = self.owned[row as usize].1.replace(v);
                if prev.is_none() { self.live += 1; }
                prev
            }
        }
    }
    pub fn remove(&mut self, k: &crate::program::DefId) -> Option<V> {
        // (an absent key changes nothing: the table stays as it is)
        if !self.contains_key(k) { return None; }
        *self.snap.get_mut() = false;
        self.live -= 1;
        if let Some(m) = &mut self.mapped {
            if let Some(slot) = self.overlay.get_mut(k) { return slot.take(); }
            let i = m.row(*k).expect("a live key");
            let prev = m.take(i);
            self.overlay.insert(*k, None);
            return Some(prev);
        }
        self.owned[self.index[k.0 as usize] as usize].1.take()
    }
    pub fn get_mut(&mut self, k: &crate::program::DefId) -> Option<&mut V> {
        if !self.contains_key(k) { return None; }
        *self.snap.get_mut() = false;
        if let Some(m) = &mut self.mapped {
            if !self.overlay.contains_key(k) {
                let v = m.take(m.row(*k).expect("a live key"));
                self.overlay.insert(*k, Some(v));
            }
            return self.overlay.get_mut(k).and_then(Option::as_mut);
        }
        self.owned[self.index[k.0 as usize] as usize].1.as_mut()
    }
    pub fn clear(&mut self) { *self = Self::default(); }
    /// decoded_values_mut, read only
    pub fn decoded_values(&self) -> Box<dyn Iterator<Item = &V> + '_> {
        let owned = self.owned.iter().filter_map(|(_, v)| v.as_ref()).chain(self.overlay.values().filter_map(Option::as_ref));
        match &self.mapped {
            None => Box::new(owned),
            // (a shadowed or dropped row's slot is empty)
            Some(m) => Box::new(owned.chain(m.slots.decoded())),
        }
    }
    /// The values a reader can have changed through a lazy cell: every heap value, only the
    /// decoded rows of the image (the others are as the image holds them).
    pub fn decoded_values_mut(&mut self) -> Box<dyn Iterator<Item = &mut V> + '_> {
        let owned = self.owned.iter_mut().filter_map(|(_, v)| v.as_mut()).chain(self.overlay.values_mut().filter_map(Option::as_mut));
        match &mut self.mapped {
            None => Box::new(owned),
            Some(m) => Box::new(owned.chain(m.slots.decoded_mut())),
        }
    }
    /// Sections of a collected image: the `DefId -> row` index, the row keys (ascending), offsets
    /// (or a fixed-stride header) and the value-only entries. Asks `stop` every 1024 rows (None:
    /// it said yes, nothing was added).
    pub fn write_image_with(&self, image: &mut crate::image::Writer<'_>, id: &mut u32, stop: &dyn Fn() -> bool) -> Option<()> {
        self.snap.store(true, std::sync::atomic::Ordering::Relaxed);
        let mut rows: Vec<(crate::program::DefId, Option<(usize, usize)>, Option<&V>)> = match &self.mapped {
            None => self.owned.iter().filter_map(|(k, v)| v.as_ref().map(|v| (*k, None, Some(v)))).collect(),
            // An entry nobody decoded is unchanged; a decoded one may have filled a lazy cell.
            Some(m) => (0..m.rows).filter(|&i| !self.shadowed(&m.keys[i])).map(|i| match m.slots.get(i) {
                Some(v) => (m.keys[i], None, Some(v)),
                None => (m.keys[i], Some(m.offsets.range(i)), None),
            }).chain(self.overlay.iter().filter_map(|(k, v)| v.as_ref().map(|v| (*k, None, Some(v))))).collect(),
        };
        if stop() { return None; }
        rows.sort_unstable_by_key(|r| r.0);
        let mut index = vec![u32::MAX; rows.last().map_or(0, |r| r.0.0 as usize + 1)];
        let mut keys = Vec::with_capacity(rows.len());
        let mut offsets = Vec::with_capacity(rows.len() + 1);
        let mut entries = ImageEntries::default();
        let mut fixed_stride: Option<usize> = None;
        let mut is_fixed = true;
        for (i, (key, raw, v)) in rows.into_iter().enumerate() {
            if i % 1024 == 1023 && stop() { return None; }
            index[key.0 as usize] = i as u32;
            keys.push(key);
            let start = entries.len();
            offsets.push(u32::try_from(start).expect("collected table size"));
            match (raw, v) {
                (Some((s, e)), _) => entries.raw(self.mapped.as_ref().unwrap().entries, s, e),
                (None, Some(v)) => v.put(&mut entries.generated),
                (None, None) => unreachable!(),
            }
            let len = entries.len() - start;
            match fixed_stride {
                None => fixed_stride = Some(len),
                Some(s) if s != len => is_fixed = false,
                _ => {}
            }
        }
        offsets.push(u32::try_from(entries.len()).expect("collected table size"));
        if stop() { return None; }
        image.add_owned(*id, &index);
        image.add_owned(*id + 1, &keys);
        if keys.is_empty() {
            image.add_owned::<u32>(*id + 2, &[]);
        } else if is_fixed {
            let stride = u32::try_from(fixed_stride.unwrap()).expect("collected table stride");
            image.add_owned::<u32>(*id + 2, &[u32::MAX, stride]);
        } else {
            image.add_owned(*id + 2, &offsets);
        }
        image.add_chunks(*id + 3, entries.finish());
        *id += 4;
        Some(())
    }
    pub fn read_image(image: &crate::image::Reader, k: &mut usize, id: &mut u32) -> Option<Self> {
        let index: &'static [u32] = image.slice(*k, *id)?;
        let keys: &'static [crate::program::DefId] = image.slice(*k + 1, *id + 1)?;
        let raw_offsets: &'static [u32] = image.slice(*k + 2, *id + 2)?;
        let entries = image.bytes(*k + 3, *id + 3)?;
        let n = keys.len();
        if keys.last().is_some_and(|d| d.0 as usize >= index.len()) { return None; }
        let offsets = if n == 0 {
            if !raw_offsets.is_empty() || !entries.is_empty() || !index.is_empty() { return None; }
            MappedOffsets::Fixed(0)
        } else if raw_offsets.len() == 2 && raw_offsets[0] == u32::MAX {
            let stride = raw_offsets[1] as usize;
            if n.checked_mul(stride) != Some(entries.len()) { return None; }
            MappedOffsets::Fixed(stride)
        } else {
            if raw_offsets.len() != n + 1 || raw_offsets[0] != 0 || *raw_offsets.last()? as usize != entries.len() { return None; }
            MappedOffsets::Var(raw_offsets)
        };
        *k += 4; *id += 4;
        Some(Self { mapped: Some(DenseMapped { index, keys, rows: n, offsets, entries, slots: LazySlots::new(n) }), live: n, ..Self::default() })
    }
    /// As ImageMap::adopt.
    pub fn adopt(&mut self, image: Self, retired: &mut Vec<Box<dyn Send>>) -> Adopt where V: Send + 'static {
        if self.is_mapped() { return Adopt::Mapped; }
        if self.is_empty() { return Adopt::Empty; }
        if !*self.snap.get_mut() { return Adopt::Dirty; }
        let Some(m) = image.mapped else { return Adopt::Mismatch };
        if m.keys.len() != self.live { return Adopt::Mismatch; }
        let n = m.keys.len();
        retired.push(Box::new(std::mem::take(&mut self.owned)));
        retired.push(Box::new(std::mem::take(&mut self.index)));
        retired.push(Box::new(std::mem::take(&mut self.overlay)));
        if let Some(old) = self.mapped.replace(m) { retired.push(Box::new(old)); }
        Adopt::Adopted(n)
    }
}
impl<V: Codec> FromIterator<(crate::program::DefId, V)> for DenseImageMap<V> {
    fn from_iter<I: IntoIterator<Item = (crate::program::DefId, V)>>(it: I) -> Self {
        let mut out = Self::default();
        for (k, v) in it { out.insert(k, v); }
        out
    }
}
impl<V: Codec> std::ops::Index<&crate::program::DefId> for DenseImageMap<V> {
    type Output = V;
    #[track_caller]
    fn index(&self, k: &crate::program::DefId) -> &V { self.get(k).expect("key in collected table") }
}
impl<'a, V: Codec> IntoIterator for &'a DenseImageMap<V> {
    type Item = (&'a crate::program::DefId, &'a V);
    type IntoIter = Box<dyn Iterator<Item = (&'a crate::program::DefId, &'a V)> + 'a>;
    fn into_iter(self) -> Self::IntoIter { self.iter() }
}
/// Same encoding as an ImageMap<DefId, V>.
impl<V: Codec> Codec for DenseImageMap<V> {
    fn put(&self, w: &mut Vec<u8>) {
        let mut v: Vec<_> = self.iter().collect();
        v.sort_by_key(|(k, _)| **k);
        v.len().put(w);
        for (k, v) in v { k.put(w); v.put(w); }
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> {
        Some(Vec::<(crate::program::DefId, V)>::get(r)?.into_iter().collect())
    }
}

#[cfg(test)]
mod image_table_tests {
    use super::*;
    use crate::program::{DefId, Interner};

    // the store hands out 8-byte aligned payloads: leak an aligned copy
    fn mapped(bytes: Vec<u8>) -> &'static [u8] {
        let words: &'static mut [u64] = Box::leak(vec![0u64; bytes.len().div_ceil(8)].into_boxed_slice());
        let b: &'static mut [u8] = unsafe { std::slice::from_raw_parts_mut(words.as_mut_ptr() as *mut u8, bytes.len()) };
        b.copy_from_slice(&bytes);
        b
    }
    fn image<'a>(write: impl FnOnce(&mut crate::image::Writer<'a>)) -> crate::image::Reader {
        let mut w = crate::image::Writer::default();
        write(&mut w);
        crate::image::Reader::new(mapped(w.finish())).unwrap()
    }

    #[test]
    fn deferred_components_republish_without_inflating() {
        for (text, tag) in [(String::new(), 0), ("repeating".repeat(100), 1)] {
            let mut item = Deferred::<String>::default();
            *item = text.clone();
            let bytes = item.image();
            assert_eq!(bytes[0], tag);
            let restored = Deferred::<String>::mapped(Box::leak(bytes.clone().into_boxed_slice()));
            assert_eq!(restored.image(), bytes);
            assert!(restored.value.get().is_none());
            assert_eq!(*restored, text);
            assert!(Deferred::<String>::decode(&bytes[..bytes.len()-1]).is_none());
        }
    }

    /// A cell that another thread fills while its image is written (the collected program
    /// captured under a front read while lazy compiles fill signatures) is written whole:
    /// empty, or its full value. Never the empty flag followed by the value's bytes, which
    /// misaligns every later field of the image.
    #[test]
    fn a_cell_filled_while_its_image_is_written_is_written_whole() {
        use std::sync::atomic::{AtomicBool, Ordering};
        const CELLS: usize = 2048;
        // (a value whose first byte is no bool: a torn cell fails the decode)
        const VALUE: u64 = 0xA5A5_A5A5_A5A5_A5A5;
        let mut images = 0u32;
        for round in 0..200 {
            let cells: Vec<OnceLock<u64>> = (0..CELLS).map(|_| OnceLock::new()).collect();
            let (go, filled) = (AtomicBool::new(false), AtomicBool::new(false));
            std::thread::scope(|s| {
                s.spawn(|| {
                    while !go.load(Ordering::Acquire) { std::hint::spin_loop(); }
                    // from the end: each image, written from the start, meets the filler once
                    for c in cells.iter().rev() { let _ = c.set(VALUE); }
                    filled.store(true, Ordering::Release);
                });
                go.store(true, Ordering::Release);
                loop {
                    let last = filled.load(Ordering::Acquire);
                    let bytes = crate::crate_image::encode(&cells);
                    let back = crate::crate_image::decode::<Vec<OnceLock<u64>>>(&bytes);
                    assert!(back.is_some_and(|b| b.len() == CELLS && b.iter().all(|c| c.get().is_none_or(|v| *v == VALUE))),
                        "round {round}, image {images}: a cell filled while it was written broke the image");
                    images += 1;
                    if last { break; }
                }
            });
        }
    }

    #[test]
    fn image_map_reads_in_place_and_owns_on_first_mutation() {
        let mut owned: ImageMap<(u32, DefId), Vec<String>> = Default::default();
        for i in 0..500u32 { owned.insert((i % 7, DefId(i)), vec![format!("v{i}"); (i % 3) as usize]); }
        let r = image(|w| owned.write_image(w, &mut 0));
        let (mut k, mut id) = (0, 0);
        let mut m: ImageMap<(u32, DefId), Vec<String>> = ImageMap::read_image(&r, &mut k, &mut id).unwrap();
        assert_eq!((k, id), (4, 4));
        assert!(m.is_mapped());
        assert_eq!(m.len(), 500);
        assert_eq!(m.get(&(3, DefId(10))), Some(&vec!["v10".to_string()]));
        assert_eq!(m.get(&(4, DefId(10))), None);
        assert!(m.contains_key(&(2, DefId(499))) && !m.contains_key(&(3, DefId(500))));
        assert_eq!(m.decoded_values().count(), 1, "a lookup decodes only its entry");
        assert_eq!(crate::crate_image::encode(&m), crate::crate_image::encode(&owned));
        // re-recording copies undecoded entries and re-encodes decoded ones: same bytes
        let again = image(|w| m.write_image(w, &mut 0));
        let a: &[u64] = again.slice(0, 0).unwrap();
        let b: &[u64] = r.slice(0, 0).unwrap();
        assert_eq!(a, b);
        assert_eq!(again.bytes(2, 2), r.bytes(2, 2));
        m.get_mut(&(3, DefId(10))).unwrap().push("edited".into());
        assert!(!m.is_mapped());
        assert_eq!(m.len(), 500);
        assert_eq!(m.get(&(3, DefId(10))).unwrap().len(), 2);
        assert_eq!(m.get(&(1, DefId(1))), owned.get(&(1, DefId(1))));
    }

    #[test]
    fn image_map_moves_single_entries_out_of_the_image() {
        let mut owned: ImageMap<DefId, String> = Default::default();
        for i in 0..400u32 { owned.insert(DefId(i), format!("v{i}")); }
        let r = image(|w| owned.write_image(w, &mut 0));
        let mut m: ImageMap<DefId, String> = ImageMap::read_image(&r, &mut 0, &mut 0).unwrap();
        // the definitions from 300 on: only their rows decode
        assert_eq!(m.keys_from(300).len(), 100);
        assert_eq!(m.decoded_values().count(), 100);
        m.remove_from(300);
        assert_eq!((m.len(), m.get(&DefId(300)), m.contains_key(&DefId(299))), (300, None, true));
        assert_eq!(m.decoded_values().count(), 0, "a removed row's value is dropped, the others stay undecoded");
        // an insert, a replacement, a removal and a change move one entry each
        assert_eq!(m.insert(DefId(450), "new".into()), None);
        assert_eq!(m.insert(DefId(7), "seven".into()), Some("v7".into()));
        assert_eq!(m.remove(&DefId(8)), Some("v8".into()));
        assert_eq!(m.remove(&DefId(8)), None);
        m.get_mut(&DefId(9)).unwrap().push('!');
        *m.entry(DefId(10)).or_default() += "?";
        assert!(!m.is_mapped());
        assert_eq!(m.len(), 300);
        assert_eq!((m.get(&DefId(7)).unwrap().as_str(), m.get(&DefId(9)).unwrap().as_str(), m.get(&DefId(10)).unwrap().as_str()), ("seven", "v9!", "v10?"));
        assert_eq!(m.iter().count(), 300);
        assert!(m.keys_from(300).iter().map(|d| d.0).eq([450]));
        // the same table as one built in the heap: entries, encoding and its image
        let mut want: ImageMap<DefId, String> = Default::default();
        for i in 0..300u32 { if i != 8 { want.insert(DefId(i), format!("v{i}")); } }
        want.insert(DefId(450), "new".into()); want.insert(DefId(7), "seven".into());
        want.insert(DefId(9), "v9!".into()); want.insert(DefId(10), "v10?".into());
        assert_eq!(crate::crate_image::encode(&m), crate::crate_image::encode(&want));
        let again = image(|w| m.write_image(w, &mut 0));
        let back: ImageMap<DefId, String> = ImageMap::read_image(&again, &mut 0, &mut 0).unwrap();
        assert_eq!(crate::crate_image::encode(&back), crate::crate_image::encode(&want));
        // an operation over every entry makes the rest owned
        m.retain(|d, _| d.0 % 2 == 0);
        assert_eq!(m.len(), want.iter().filter(|(d, _)| d.0 % 2 == 0).count());
    }

    #[test]
    fn heap_tables_adopt_their_own_image_unless_changed() {
        let mut retired: Vec<Box<dyn Send>> = Vec::new();
        // a map: written, read back, adopted: same entries, now in place, the heap table retired
        let mut owned: ImageMap<(u32, DefId), Vec<String>> = Default::default();
        for i in 0..500u32 { owned.insert((i % 7, DefId(i)), vec![format!("v{i}"); (i % 3) as usize]); }
        let want = crate::crate_image::encode(&owned);
        // never written: not adoptable
        let r0 = image(|w| owned.clone().write_image(w, &mut 0));
        assert_eq!(owned.adopt(ImageMap::read_image(&r0, &mut 0, &mut 0).unwrap(), &mut retired), Adopt::Dirty);
        let r = image(|w| owned.write_image(w, &mut 0));
        assert_eq!(owned.adopt(ImageMap::read_image(&r, &mut 0, &mut 0).unwrap(), &mut retired), Adopt::Adopted(500));
        assert_eq!(retired.len(), 1);
        assert!(owned.is_mapped() && owned.len() == 500);
        assert_eq!(crate::crate_image::encode(&owned), want);
        assert_eq!(owned.adopt(ImageMap::read_image(&r, &mut 0, &mut 0).unwrap(), &mut retired), Adopt::Mapped);
        // a mutation after the write keeps the heap table
        let mut edited: ImageMap<(u32, DefId), Vec<String>> = (0..50u32).map(|i| ((0, DefId(i)), vec![format!("e{i}")])).collect();
        let r = image(|w| edited.write_image(w, &mut 0));
        edited.insert((0, DefId(99)), vec![]);
        assert_eq!(edited.adopt(ImageMap::read_image(&r, &mut 0, &mut 0).unwrap(), &mut retired), Adopt::Dirty);
        assert!(!edited.is_mapped() && edited.len() == 51);
        // an image of another table is refused by its entry count
        let other: ImageMap<(u32, DefId), Vec<String>> = (0..10u32).map(|i| ((0, DefId(i)), vec![])).collect();
        let ro = image(|w| other.write_image(w, &mut 0));
        let mut same: ImageMap<(u32, DefId), Vec<String>> = (0..50u32).map(|i| ((0, DefId(i)), vec![])).collect();
        same.write_image(&mut crate::image::Writer::default(), &mut 0);
        assert_eq!(same.adopt(ImageMap::read_image(&ro, &mut 0, &mut 0).unwrap(), &mut retired), Adopt::Mismatch);
        // a list and a set
        let mut list: ImageVec<(u32, String)> = (0..300u32).map(|i| (i, format!("m{i}"))).collect::<Vec<_>>().into();
        let want = crate::crate_image::encode(&list);
        let r = image(|w| list.write_image(w, &mut 0));
        assert_eq!(list.adopt(ImageVec::read_image(&r, &mut 0, &mut 0).unwrap(), &mut retired), Adopt::Adopted(300));
        assert_eq!(crate::crate_image::encode(&list), want);
        let mut set: ImageSet<DefId> = Default::default();
        for i in 0..40u32 { set.insert(DefId(i)); }
        let r = image(|w| set.write_image(w, &mut 0));
        assert_eq!(set.adopt(ImageSet::read_image(&r, &mut 0, &mut 0).unwrap(), &mut retired), Adopt::Adopted(40));
        assert!(set.contains(&DefId(39)) && !set.contains(&DefId(40)));
        // the first mutation of an adopted table owns it again, as after a restore
        set.insert(DefId(77));
        assert!(set.contains(&DefId(77)) && set.contains(&DefId(0)) && set.len() == 41);
    }

    #[test]
    fn image_vec_reads_in_place_and_owns_on_first_mutation() {
        let owned: ImageVec<(u32, String)> = (0..300u32).map(|i| (i, format!("m{i}"))).collect::<Vec<_>>().into();
        let r = image(|w| owned.write_image(w, &mut 0));
        let mut v: ImageVec<(u32, String)> = ImageVec::read_image(&r, &mut 0, &mut 0).unwrap();
        assert_eq!(v.len(), 300);
        assert_eq!(v[299], (299, "m299".to_string()));
        assert!(v.get(300).is_none());
        assert_eq!(v.iter().map(|x| x.0).sum::<u32>(), (0..300).sum());
        assert_eq!(crate::crate_image::encode(&v), crate::crate_image::encode(&owned));
        v[5].1.push('!');
        v.push((300, "new".into()));
        assert_eq!((v.len(), v[5].1.as_str(), v[300].1.as_str()), (301, "m5!", "new"));
    }

    #[test]
    fn interner_image_keeps_ids_and_appends_after_them() {
        let mut syms = Interner::default();
        let names: Vec<String> = (0..1000).map(|i| format!("name{i}")).chain(["".to_string(), "self".to_string()]).collect();
        for n in &names { syms.intern(n); }
        let r = image(|w| syms.write_image(w, 0));
        let mut restored = Interner::from_image(&r, 0, 0).unwrap();
        assert!(restored.names().eq(syms.names()));
        for (i, n) in names.iter().enumerate() { assert_eq!(restored.get(n), Some(i as u32)); assert_eq!(restored.str(i as u32), n); }
        assert_eq!(restored.get("missing"), None);
        assert_eq!(restored.intern("name7"), 7);
        let fresh = restored.intern("fresh");
        assert_eq!(fresh, names.len() as u32);
        assert_eq!((restored.str(fresh), restored.get("fresh"), restored.len()), ("fresh", Some(fresh), names.len() + 1));
        let late = restored.intern_late("late one");
        assert_eq!((restored.str(late), restored.get("late one")), ("late one", Some(late)));
        // Small interners (including 0, 1, 2, 3) always keep an empty slot for termination.
        for count in [0usize, 1, 2, 3, 4, 17] {
            let mut small = Interner::default();
            for i in 0..count { small.intern(&format!("k{i}")); }
            let r = image(|w| small.write_image(w, 0));
            let back = Interner::from_image(&r, 0, 0).unwrap();
            assert_eq!(back.len(), count);
            for i in 0..count { assert_eq!(back.get(&format!("k{i}")), Some(i as u32)); }
            assert_eq!(back.get("absent"), None);
        }
    }

    #[test]
    fn image_map_compact_keys_fixed_stride_and_non_reconstructible() {
        // 1. u32 keys + fixed-stride value-only entries (DefId -> DefId)
        let mut fixed: ImageMap<DefId, DefId> = Default::default();
        for i in 0..200u32 { fixed.insert(DefId(i * 3), DefId(i + 10)); }
        let r = image(|w| fixed.write_image(w, &mut 0));
        let keys_u32: &[u32] = r.slice(0, 0).expect("u32 keys");
        let offs: &[u32] = r.slice(1, 1).expect("fixed stride offsets header");
        let entries = r.bytes(2, 2).expect("value-only entries");
        let idx: &[u32] = r.slice(3, 3).expect("empty index");
        assert_eq!(keys_u32.len(), 200);
        assert_eq!(offs, &[u32::MAX, 4], "fixed 4-byte stride");
        assert_eq!(entries.len(), 200 * 4, "no duplicated keys in entries");
        assert!(idx.is_empty(), "binary search needs no hash index");
        let back: ImageMap<DefId, DefId> = ImageMap::read_image(&r, &mut 0, &mut 0).unwrap();
        assert_eq!(crate::crate_image::encode(&back), crate::crate_image::encode(&fixed));
        for i in 0..200u32 { assert_eq!(back.get(&DefId(i * 3)), Some(&DefId(i + 10))); }
        assert_eq!(back.get(&DefId(1)), None);

        // 2. Empty and single-element maps
        let empty: ImageMap<DefId, u32> = Default::default();
        let re = image(|w| empty.write_image(w, &mut 0));
        let be: ImageMap<DefId, u32> = ImageMap::read_image(&re, &mut 0, &mut 0).unwrap();
        assert!(be.is_empty() && be.get(&DefId(0)).is_none());

        let mut single: ImageMap<DefId, u32> = Default::default();
        single.insert(DefId(42), 99);
        let rs = image(|w| single.write_image(w, &mut 0));
        let bs: ImageMap<DefId, u32> = ImageMap::read_image(&rs, &mut 0, &mut 0).unwrap();
        assert_eq!(bs.len(), 1);
        assert_eq!(bs.get(&DefId(42)), Some(&99));

        // 3. 128-bit KeyRow keys + non-reconstructible ImageKey (as TyKey in relax-types)
        #[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
        struct OpaqueKey(u64, u64);
        impl Codec for OpaqueKey {
            fn put(&self, w: &mut Vec<u8>) { self.0.put(w); self.1.put(w); }
            fn get(r: &mut Decode<'_>) -> Option<Self> { Some(Self(u64::get(r)?, u64::get(r)?)) }
        }
        impl ImageKey for OpaqueKey {
            fn image_key(&self) -> u128 { ((self.0 as u128) << 64) | self.1 as u128 }
        }
        let mut wide: ImageMap<OpaqueKey, String> = Default::default();
        for i in 1..60u64 { wide.insert(OpaqueKey(i, i * 17), format!("s{i}")); }
        let rw = image(|w| wide.write_image(w, &mut 0));
        assert!(rw.slice::<KeyRow>(0, 0).is_some(), "keys > u64::MAX use KeyRow");
        let mut bw: ImageMap<OpaqueKey, String> = ImageMap::read_image(&rw, &mut 0, &mut 0).unwrap();
        assert_eq!(crate::crate_image::encode(&bw), crate::crate_image::encode(&wide));
        bw.remove_in(10u128 << 64, 20u128 << 64, |k, _| k.0 % 2 == 0);
        assert_eq!(bw.len(), 59 - 5);
        assert!(bw.get(&OpaqueKey(12, 12 * 17)).is_none());
        assert_eq!(bw.get(&OpaqueKey(13, 13 * 17)).map(String::as_str), Some("s13"));

        // 4. Large uniform table uses Buckets index; skewed table uses compact Hash index.
        let mut uniform: ImageMap<DefId, u32> = Default::default();
        for i in 0..2000u32 { uniform.insert(DefId(i * 2), i + 5); }
        let ru = image(|w| uniform.write_image(w, &mut 0));
        assert_eq!(ru.slice::<u32>(3, 3).unwrap()[0], IDX_BUCKETS, "uniform large map uses bucket directory");
        let bu: ImageMap<DefId, u32> = ImageMap::read_image(&ru, &mut 0, &mut 0).unwrap();
        for i in 0..2000u32 {
            assert_eq!(bu.get(&DefId(i * 2)), Some(&(i + 5)));
            assert_eq!(bu.get(&DefId(i * 2 + 1)), None);
        }
        assert_eq!(bu.get(&DefId(u32::MAX)), None);

        let mut skewed: ImageMap<(u32, DefId), u32> = Default::default();
        for i in 0..500u32 { skewed.insert((1, DefId(i)), i * 3); }
        skewed.insert((1000, DefId(1)), 999);
        let rsk = image(|w| skewed.write_image(w, &mut 0));
        assert_eq!(rsk.slice::<u32>(3, 3).unwrap()[0], IDX_HASH, "skewed large map uses compact hash index");
        let bsk: ImageMap<(u32, DefId), u32> = ImageMap::read_image(&rsk, &mut 0, &mut 0).unwrap();
        for i in 0..500u32 { assert_eq!(bsk.get(&(1, DefId(i))), Some(&(i * 3))); }
        assert_eq!(bsk.get(&(1000, DefId(1))), Some(&999));
        assert_eq!(bsk.get(&(2, DefId(0))), None);
    }

    #[test]
    fn image_set_dense_sparse_and_word_boundary_removals() {
        // 1. Dense bitset mode (contiguous DefIds)
        let mut dense: ImageSet<DefId> = Default::default();
        for i in 0..500u32 { if i % 3 != 0 { dense.insert(DefId(i)); } }
        let want = crate::crate_image::encode(&dense);
        let r = image(|w| dense.write_image(w, &mut 0));
        let meta: &[u32] = r.slice(0, 0).unwrap();
        assert_eq!(meta[0], SET_DENSE, "dense DefId set uses bitset");
        let mut s: ImageSet<DefId> = ImageSet::read_image(&r, &mut 0, &mut 0).unwrap();
        assert_eq!(s.len(), dense.len());
        assert_eq!(crate::crate_image::encode(&s), want);
        // Remove across 64-bit word boundaries (0, 63, 64, 65, 127, 128) and re-insert one.
        assert!(s.remove(&DefId(64)));
        assert!(!s.remove(&DefId(64)));
        assert!(!s.contains(&DefId(64)));
        assert!(s.insert(DefId(64)));
        assert!(s.contains(&DefId(64)));
        // Populate iter cache before remove_from, then verify iter reflects removals.
        assert_eq!(s.iter().count(), dense.len());
        s.remove_from(127);
        assert_eq!(s.iter().count(), s.len());
        for i in 0..500u32 {
            assert_eq!(s.contains(&DefId(i)), i < 127 && i % 3 != 0, "id {i}");
        }
        // Round-trip mutated set.
        let r2 = image(|w| s.write_image(w, &mut 0));
        let s2: ImageSet<DefId> = ImageSet::read_image(&r2, &mut 0, &mut 0).unwrap();
        assert_eq!(crate::crate_image::encode(&s2), crate::crate_image::encode(&s));

        // 2. Sparse sorted-key mode (high keys, low count)
        let mut sparse: ImageSet<DefId> = Default::default();
        for i in 0..20u32 { sparse.insert(DefId(100_000 + i * 5000)); }
        let rs = image(|w| sparse.write_image(w, &mut 0));
        assert_eq!(rs.slice::<u32>(0, 0).unwrap()[0], SET_SPARSE);
        let mut ss: ImageSet<DefId> = ImageSet::read_image(&rs, &mut 0, &mut 0).unwrap();
        assert_eq!(ss.len(), 20);
        ss.remove_from(150_000);
        assert_eq!(ss.len(), 10);
        assert!(ss.contains(&DefId(145_000)) && !ss.contains(&DefId(150_000)));
        ss.retain(|d| d.0 < 120_000);
        assert_eq!(ss.len(), 4);

        // 3. Empty set
        let empty: ImageSet<DefId> = Default::default();
        let re = image(|w| empty.write_image(w, &mut 0));
        let se: ImageSet<DefId> = ImageSet::read_image(&re, &mut 0, &mut 0).unwrap();
        assert!(se.is_empty() && !se.contains(&DefId(0)));
    }

    #[test]
    fn dense_pod_map_and_dense_image_map_roundtrip_adopt_and_overlay() {
        let mut retired: Vec<Box<dyn Send>> = Vec::new();
        // a dense plain table: one array load per lookup, the image is the array itself
        let mut pods: DensePodMap<DefId> = Default::default();
        let mut pods_want: ImageMap<DefId, DefId> = Default::default();
        for i in (0..300u32).step_by(3) { pods.insert(DefId(i), DefId(i + 10)); pods_want.insert(DefId(i), DefId(i + 10)); }
        assert_eq!((pods.len(), pods.get(&DefId(3)), pods.get(&DefId(4)), pods.get(&DefId(9999))), (100, Some(&DefId(13)), None, None));
        assert_eq!(crate::crate_image::encode(&pods), crate::crate_image::encode(&pods_want), "the same encoding as an ImageMap");
        let r = image(|w| { pods.write_image_with(w, &mut 0, &|| false); });
        let mut back: DensePodMap<DefId> = DensePodMap::read_image(&r, &mut 0, &mut 0).unwrap();
        assert!(back.is_mapped() && back.len() == 100 && back.heap_bytes() == 0);
        assert_eq!(crate::crate_image::encode(&back), crate::crate_image::encode(&pods_want));
        back.remove_from(150);
        assert!(back.is_mapped(), "cutting a suffix keeps the image's array");
        assert_eq!((back.len(), back.get(&DefId(147)), back.get(&DefId(150))), (50, Some(&DefId(157)), None));
        assert_eq!(back.insert(DefId(151), DefId(1)), None);
        assert!(!back.is_mapped() && back.len() == 51 && back.get(&DefId(151)) == Some(&DefId(1)));
        assert_eq!((back.remove(&DefId(0)), back.remove(&DefId(0)), back.len()), (Some(DefId(10)), None, 50));
        assert_eq!(pods.adopt(DensePodMap::read_image(&r, &mut 0, &mut 0).unwrap(), &mut retired), Adopt::Adopted(100));
        assert!(pods.is_mapped() && pods.heap_bytes() == 0 && retired.len() == 1, "the heap array is retired");
        assert_eq!(crate::crate_image::encode(&pods), crate::crate_image::encode(&pods_want));
        assert_eq!(pods.adopt(DensePodMap::read_image(&r, &mut 0, &mut 0).unwrap(), &mut retired), Adopt::Mapped);
        let mut edited: DensePodMap<DefId> = (0..5u32).fold(Default::default(), |mut m, i| { m.insert(DefId(i), DefId(i)); m });
        let re = image(|w| { edited.write_image_with(w, &mut 0, &|| false); });
        edited.insert(DefId(9), DefId(9));
        assert_eq!(edited.adopt(DensePodMap::read_image(&re, &mut 0, &mut 0).unwrap(), &mut retired), Adopt::Dirty);

        // a dense table of encoded records: an index row per definition, rows decoded on demand
        let mut heap: DenseImageMap<String> = Default::default();
        let mut want: ImageMap<DefId, String> = Default::default();
        for i in (0..800u32).step_by(2) { heap.insert(DefId(i), format!("v{i}")); want.insert(DefId(i), format!("v{i}")); }
        assert_eq!(crate::crate_image::encode(&heap), crate::crate_image::encode(&want), "the same encoding as an ImageMap");
        let r = image(|w| { heap.write_image_with(w, &mut 0, &|| false); });
        let mut m: DenseImageMap<String> = DenseImageMap::read_image(&r, &mut 0, &mut 0).unwrap();
        assert!(m.is_mapped() && m.len() == 400);
        assert!(m.contains_key(&DefId(798)) && !m.contains_key(&DefId(799)) && !m.contains_key(&DefId(5000)));
        assert_eq!(m.decoded_values().count(), 0, "a key test decodes nothing");
        assert_eq!((m.get(&DefId(10)).map(String::as_str), m.get(&DefId(11))), (Some("v10"), None));
        assert_eq!(m.decoded_values().count(), 1, "a lookup decodes only its row");
        assert_eq!(m.keys_from(600).len(), 100);
        assert_eq!(m.decoded_values().count(), 1, "keys decode nothing");
        m.remove_from(600);
        assert_eq!((m.len(), m.get(&DefId(600)), m.contains_key(&DefId(598))), (300, None, true));
        assert_eq!(m.decoded_values().count(), 1, "the retained rows stay undecoded");
        // single entries move to the overlay: an insert, a replacement, two removals and a change
        assert_eq!(m.insert(DefId(1001), "new".into()), None);
        assert_eq!(m.insert(DefId(10), "ten".into()), Some("v10".into()));
        assert_eq!(m.remove(&DefId(12)), Some("v12".into()));
        assert_eq!(m.remove(&DefId(12)), None);
        m.get_mut(&DefId(14)).unwrap().push('!');
        assert!(!m.is_mapped());
        assert_eq!(m.len(), 300);
        assert_eq!((m.get(&DefId(10)).unwrap().as_str(), m.get(&DefId(14)).unwrap().as_str(), m.get(&DefId(1001)).unwrap().as_str(), m.get(&DefId(12))), ("ten", "v14!", "new", None));
        assert_eq!(m.decoded_values().count(), 3, "only the overlay's values: the image's rows stay undecoded");
        assert_eq!(m.keys().count(), 300);
        assert!(m.keys_from(600).iter().map(|d| d.0).eq([1001]));
        let mut want: ImageMap<DefId, String> = Default::default();
        for i in (0..600u32).step_by(2) { if i != 12 { want.insert(DefId(i), format!("v{i}")); } }
        want.insert(DefId(1001), "new".into()); want.insert(DefId(10), "ten".into()); want.insert(DefId(14), "v14!".into());
        assert_eq!(crate::crate_image::encode(&m), crate::crate_image::encode(&want));
        let again = image(|w| { m.write_image_with(w, &mut 0, &|| false); });
        let back: DenseImageMap<String> = DenseImageMap::read_image(&again, &mut 0, &mut 0).unwrap();
        assert_eq!(crate::crate_image::encode(&back), crate::crate_image::encode(&want), "the overlay folds into the next image");
        // the table just written adopts that image: its overlay and image rows retire
        assert_eq!(m.adopt(DenseImageMap::read_image(&again, &mut 0, &mut 0).unwrap(), &mut retired), Adopt::Adopted(300));
        assert!(m.is_mapped() && m.decoded_values().count() == 0);
        assert_eq!(crate::crate_image::encode(&m), crate::crate_image::encode(&want));
        // a heap table adopts its image; a changed one does not
        let n = retired.len();
        assert_eq!(heap.adopt(DenseImageMap::read_image(&r, &mut 0, &mut 0).unwrap(), &mut retired), Adopt::Adopted(400));
        assert!(heap.is_mapped() && retired.len() > n);
        assert_eq!(heap.adopt(DenseImageMap::read_image(&r, &mut 0, &mut 0).unwrap(), &mut retired), Adopt::Mapped);
        heap.remove(&DefId(0));
        assert_eq!(heap.adopt(DenseImageMap::read_image(&r, &mut 0, &mut 0).unwrap(), &mut retired), Adopt::Dirty);
        // the heap table cuts a suffix and reuses a removed key's row
        let mut owned: DenseImageMap<String> = (0..50u32).map(|i| (DefId(i), format!("o{i}"))).collect();
        assert_eq!(owned.remove(&DefId(3)), Some("o3".into()));
        assert_eq!((owned.insert(DefId(3), "again".into()), owned.len()), (None, 50));
        owned.remove_from(40);
        assert_eq!((owned.len(), owned.get(&DefId(39)).map(String::as_str), owned.get(&DefId(40))), (40, Some("o39"), None));
        assert_eq!(owned.insert(DefId(45), "late".into()), None);
        assert_eq!((owned.len(), owned[&DefId(45)].as_str(), owned[&DefId(3)].as_str()), (41, "late", "again"));
        let empty: DenseImageMap<String> = Default::default();
        let re = image(|w| { empty.write_image_with(w, &mut 0, &|| false); });
        let be: DenseImageMap<String> = DenseImageMap::read_image(&re, &mut 0, &mut 0).unwrap();
        assert!(be.is_empty() && be.get(&DefId(0)).is_none());
    }
}

impl<K: Codec + ImageKey + Clone + std::hash::Hash + Eq, V: Codec + Clone> Clone for ImageMap<K, V> {
    fn clone(&self) -> Self { self.iter().map(|(k, v)| (k.clone(), v.clone())).collect() }
}

const SET_EMPTY: u32 = 0;
const SET_DENSE: u32 = 1;
const SET_SPARSE: u32 = 2;
const SET_FALLBACK: u32 = 3;
const SET_MAX_DENSE_KEY: u128 = 16_000_000;

enum MappedSetData {
    Empty,
    Dense(&'static [u64]),
    Sparse(MappedKeys),
    Fallback(&'static [u8]),
}

struct MappedSet<K> {
    data: MappedSetData,
    initial: usize,
    live: usize,
    /// For Dense: keys >= limit are dropped; for Sparse/Fallback: rows >= limit are dropped.
    limit: usize,
    /// Removed items (bit = key for Dense, bit = row for Sparse/Fallback); empty until first removal.
    gone: Vec<u64>,
    /// Materialized keys for `iter()` / `Fallback` lookups only (never populated on warm check/launch).
    cached: OnceLock<Box<[K]>>,
}

impl<K: Codec + ImageKey> MappedSet<K> {
    #[inline]
    fn is_gone(&self, i: usize) -> bool {
        self.gone.get(i / 64).is_some_and(|w| (w >> (i % 64)) & 1 == 1)
    }
    fn mark_gone(&mut self, i: usize, cap: usize) {
        if self.gone.is_empty() {
            self.gone = vec![0; cap.div_ceil(64)];
        }
        self.gone[i / 64] |= 1u64 << (i % 64);
        self.live -= 1;
    }
    fn cached_keys(&self) -> &[K] {
        self.cached.get_or_init(|| match self.data {
            MappedSetData::Empty => Vec::new().into_boxed_slice(),
            MappedSetData::Dense(bits) => {
                let mut out = Vec::with_capacity(self.initial);
                for (w, &word) in bits.iter().enumerate() {
                    let mut x = word;
                    while x != 0 {
                        let b = x.trailing_zeros() as usize;
                        let key = (w * 64 + b) as u128;
                        out.push(K::from_image_key(key).expect("checksummed collected set key"));
                        x &= x - 1;
                    }
                }
                out.into_boxed_slice()
            }
            MappedSetData::Sparse(keys) => (0..keys.len())
                .map(|i| K::from_image_key(keys.get(i)).expect("checksummed collected set key"))
                .collect::<Vec<_>>()
                .into_boxed_slice(),
            MappedSetData::Fallback(bytes) => crate::crate_image::decode::<Vec<K>>(bytes)
                .expect("checksummed collected set")
                .into_boxed_slice(),
        })
    }
    fn contains(&self, key: u128) -> bool {
        match self.data {
            MappedSetData::Empty => false,
            MappedSetData::Dense(bits) => {
                let Ok(idx) = usize::try_from(key) else { return false };
                idx < self.limit && ((bits[idx / 64] >> (idx % 64)) & 1 != 0) && !self.is_gone(idx)
            }
            MappedSetData::Sparse(keys) => {
                keys.binary_search(key).is_some_and(|i| i < self.limit && !self.is_gone(i))
            }
            MappedSetData::Fallback(_) => self
                .cached_keys()
                .binary_search_by_key(&key, |k| k.image_key())
                .ok()
                .is_some_and(|i| i < self.limit && !self.is_gone(i)),
        }
    }
    fn remove(&mut self, key: u128) -> bool {
        match self.data {
            MappedSetData::Empty => false,
            MappedSetData::Dense(bits) => {
                let Ok(idx) = usize::try_from(key) else { return false };
                if idx < self.limit && ((bits[idx / 64] >> (idx % 64)) & 1 != 0) && !self.is_gone(idx) {
                    self.mark_gone(idx, bits.len() * 64);
                    true
                } else {
                    false
                }
            }
            MappedSetData::Sparse(keys) => {
                if let Some(i) = keys.binary_search(key) {
                    if i < self.limit && !self.is_gone(i) {
                        self.mark_gone(i, keys.len());
                        return true;
                    }
                }
                false
            }
            MappedSetData::Fallback(_) => {
                let row = self.cached_keys().binary_search_by_key(&key, |k| k.image_key()).ok();
                if let Some(i) = row {
                    if i < self.limit && !self.is_gone(i) {
                        let cap = self.initial;
                        self.mark_gone(i, cap);
                        return true;
                    }
                }
                false
            }
        }
    }
    fn remove_from(&mut self, lo: u128) -> bool {
        match self.data {
            MappedSetData::Empty => false,
            MappedSetData::Dense(bits) => {
                let new_limit = usize::try_from(lo).unwrap_or(self.limit).min(self.limit);
                if new_limit >= self.limit { return false; }
                let mut dropped = 0usize;
                let first_w = new_limit / 64;
                let last_w = (self.limit - 1) / 64;
                for w in first_w..=last_w {
                    let mut word = bits[w];
                    if w == first_w && new_limit % 64 != 0 {
                        word &= !((1u64 << (new_limit % 64)) - 1);
                    }
                    if w == last_w && self.limit % 64 != 0 {
                        word &= (1u64 << (self.limit % 64)) - 1;
                    }
                    if let Some(&g) = self.gone.get(w) { word &= !g; }
                    dropped += word.count_ones() as usize;
                }
                self.limit = new_limit;
                self.live -= dropped;
                dropped > 0
            }
            MappedSetData::Sparse(keys) => {
                let new_limit = keys.partition_point_lt(lo).min(self.limit);
                if new_limit >= self.limit { return false; }
                let dropped = (new_limit..self.limit).filter(|&i| !self.is_gone(i)).count();
                self.limit = new_limit;
                self.live -= dropped;
                dropped > 0
            }
            MappedSetData::Fallback(_) => {
                let new_limit = self.cached_keys().partition_point(|k| k.image_key() < lo).min(self.limit);
                if new_limit >= self.limit { return false; }
                let dropped = (new_limit..self.limit).filter(|&i| !self.is_gone(i)).count();
                self.limit = new_limit;
                self.live -= dropped;
                dropped > 0
            }
        }
    }
    fn is_live_cached(&self, i: usize, k: &K) -> bool {
        match self.data {
            MappedSetData::Empty => false,
            MappedSetData::Dense(_) => {
                let idx = k.image_key() as usize;
                idx < self.limit && !self.is_gone(idx)
            }
            MappedSetData::Sparse(_) | MappedSetData::Fallback(_) => i < self.limit && !self.is_gone(i),
        }
    }
}

/// A declaration set stored in a collected image as a dense bitset (when key density warrants)
/// or compact sorted keys, with zero per-item heap slots on restore.
pub struct ImageSet<K> {
    owned: crate::fxhash::HashSet<K>,
    mapped: Option<MappedSet<K>>,
    snap: std::sync::atomic::AtomicBool,
}

impl<K: Codec + ImageKey + std::hash::Hash + Eq> ImageSet<K> {
    pub fn len(&self) -> usize { self.owned.len() + self.mapped.as_ref().map_or(0, |m| m.live) }
    pub fn is_empty(&self) -> bool { self.len() == 0 }
    pub fn insert(&mut self, key: K) -> bool {
        *self.snap.get_mut() = false;
        if self.mapped.as_ref().is_some_and(|m| m.contains(key.image_key())) { return false; }
        self.owned.insert(key)
    }
    pub fn remove(&mut self, key: &K) -> bool {
        if self.owned.remove(key) {
            *self.snap.get_mut() = false;
            return true;
        }
        if self.mapped.as_mut().is_some_and(|m| m.remove(key.image_key())) {
            *self.snap.get_mut() = false;
            return true;
        }
        false
    }
    pub fn contains(&self, key: &K) -> bool {
        self.owned.contains(key) || self.mapped.as_ref().is_some_and(|m| m.contains(key.image_key()))
    }
    fn owned(&mut self) -> &mut crate::fxhash::HashSet<K> {
        *self.snap.get_mut() = false;
        if let Some(m) = self.mapped.take() {
            self.owned.reserve(m.live);
            match m.data {
                MappedSetData::Empty => {}
                MappedSetData::Dense(bits) => {
                    for (w, &word) in bits.iter().enumerate() {
                        let base = w * 64;
                        if base >= m.limit { break; }
                        let mut x = word;
                        if let Some(&g) = m.gone.get(w) { x &= !g; }
                        while x != 0 {
                            let b = x.trailing_zeros() as usize;
                            let idx = base + b;
                            if idx >= m.limit { break; }
                            self.owned.insert(K::from_image_key(idx as u128).expect("checksummed collected set key"));
                            x &= x - 1;
                        }
                    }
                }
                MappedSetData::Sparse(keys) => {
                    for i in 0..m.limit {
                        if !m.is_gone(i) {
                            self.owned.insert(K::from_image_key(keys.get(i)).expect("checksummed collected set key"));
                        }
                    }
                }
                MappedSetData::Fallback(bytes) => {
                    let all: Vec<K> = crate::crate_image::decode(bytes).expect("checksummed collected set");
                    for (i, k) in all.into_iter().take(m.limit).enumerate() {
                        if !m.is_gone(i) { self.owned.insert(k); }
                    }
                }
            }
        }
        &mut self.owned
    }
    pub fn retain(&mut self, f: impl FnMut(&K) -> bool) { self.owned().retain(f); }
    /// ImageMap::remove_from
    pub fn remove_from(&mut self, lo: u128) {
        if self.owned.iter().any(|k| k.image_key() >= lo) {
            self.owned.retain(|k| k.image_key() < lo);
            *self.snap.get_mut() = false;
        }
        if let Some(m) = &mut self.mapped {
            if m.remove_from(lo) { *self.snap.get_mut() = false; }
        }
    }
    pub fn iter(&self) -> ImageSetIter<'_, K> {
        ImageSetIter {
            owned: self.owned.iter(),
            mapped: self.mapped.as_ref().map(|m| (m, m.cached_keys(), 0)),
        }
    }
    pub fn write_image(&self, image: &mut crate::image::Writer<'_>, id: &mut u32) {
        self.snap.store(true, std::sync::atomic::Ordering::Relaxed);
        let n = self.len();
        if n == 0 {
            image.add_owned::<u32>(*id, &[SET_EMPTY, 0]);
            image.add_owned::<u8>(*id + 1, &[]);
            *id += 2;
            return;
        }
        if K::RECONSTRUCT {
            let mut keys = Vec::with_capacity(n);
            if let Some(m) = &self.mapped {
                match m.data {
                    MappedSetData::Empty => {}
                    MappedSetData::Dense(bits) => {
                        for (w, &word) in bits.iter().enumerate() {
                            let base = w * 64;
                            if base >= m.limit { break; }
                            let mut x = word;
                            if let Some(&g) = m.gone.get(w) { x &= !g; }
                            while x != 0 {
                                let b = x.trailing_zeros() as usize;
                                let idx = base + b;
                                if idx >= m.limit { break; }
                                keys.push(idx as u128);
                                x &= x - 1;
                            }
                        }
                    }
                    MappedSetData::Sparse(k) => {
                        for i in 0..m.limit {
                            if !m.is_gone(i) { keys.push(k.get(i)); }
                        }
                    }
                    MappedSetData::Fallback(_) => {
                        for (i, k) in m.cached_keys().iter().enumerate() {
                            if m.is_live_cached(i, k) { keys.push(k.image_key()); }
                        }
                    }
                }
            }
            keys.extend(self.owned.iter().map(|k| k.image_key()));
            keys.sort_unstable();
            let count = u32::try_from(keys.len()).expect("collected set size");
            let max = *keys.last().unwrap();
            if max <= SET_MAX_DENSE_KEY && ((max as usize) / 64 + 1) * 8 < keys.len() * 4 {
                let mut words = vec![0u64; (max as usize) / 64 + 1];
                for &k in &keys {
                    let idx = k as usize;
                    words[idx / 64] |= 1u64 << (idx % 64);
                }
                image.add_owned::<u32>(*id, &[SET_DENSE, count]);
                image.add_owned(*id + 1, &words);
            } else {
                image.add_owned::<u32>(*id, &[SET_SPARSE, count]);
                MappedKeys::write(&keys, image, *id + 1);
            }
        } else {
            let mut items: Vec<(u128, &K)> = self.iter().map(|k| (k.image_key(), k)).collect();
            items.sort_unstable_by_key(|&(key, _)| key);
            let mut buf = Vec::new();
            items.len().put(&mut buf);
            for (_, k) in &items { k.put(&mut buf); }
            let count = u32::try_from(items.len()).expect("collected set size");
            image.add_owned::<u32>(*id, &[SET_FALLBACK, count]);
            image.add_bytes(*id + 1, buf);
        }
        *id += 2;
    }
    pub fn read_image(image: &crate::image::Reader, k: &mut usize, id: &mut u32) -> Option<Self> {
        let meta: &'static [u32] = image.slice(*k, *id)?;
        if meta.len() != 2 { return None; }
        let (mode, count) = (meta[0], meta[1] as usize);
        let mapped = match mode {
            SET_EMPTY => {
                if count != 0 || !image.bytes(*k + 1, *id + 1)?.is_empty() { return None; }
                MappedSet { data: MappedSetData::Empty, initial: 0, live: 0, limit: 0, gone: Vec::new(), cached: OnceLock::new() }
            }
            SET_DENSE => {
                if !K::RECONSTRUCT || count == 0 { return None; }
                let bits: &'static [u64] = image.slice(*k + 1, *id + 1)?;
                let ones: usize = bits.iter().map(|w| w.count_ones() as usize).sum();
                if ones != count { return None; }
                MappedSet { data: MappedSetData::Dense(bits), initial: count, live: count, limit: bits.len() * 64, gone: Vec::new(), cached: OnceLock::new() }
            }
            SET_SPARSE => {
                if !K::RECONSTRUCT || count == 0 { return None; }
                let keys = MappedKeys::read(image, *k + 1, *id + 1)?;
                if keys.len() != count { return None; }
                MappedSet { data: MappedSetData::Sparse(keys), initial: count, live: count, limit: count, gone: Vec::new(), cached: OnceLock::new() }
            }
            SET_FALLBACK => {
                let bytes = image.bytes(*k + 1, *id + 1)?;
                MappedSet { data: MappedSetData::Fallback(bytes), initial: count, live: count, limit: count, gone: Vec::new(), cached: OnceLock::new() }
            }
            _ => return None,
        };
        *k += 2; *id += 2;
        Some(Self { owned: Default::default(), mapped: Some(mapped), snap: Default::default() })
    }
    pub fn adopt(&mut self, image: Self, retired: &mut Vec<Box<dyn Send>>) -> Adopt where K: Send + 'static {
        if self.mapped.as_ref().is_some_and(|m| m.live == m.initial) && self.owned.is_empty() { return Adopt::Mapped; }
        if self.is_empty() { return Adopt::Empty; }
        if !*self.snap.get_mut() { return Adopt::Dirty; }
        let Some(m) = image.mapped else { return Adopt::Mismatch };
        if m.live != self.len() { return Adopt::Mismatch; }
        let n = m.live;
        retired.push(Box::new(std::mem::take(&mut self.owned)));
        if let Some(old) = self.mapped.replace(m) { retired.push(Box::new(old)); }
        Adopt::Adopted(n)
    }
}

pub struct ImageSetIter<'a, K> {
    owned: std::collections::hash_set::Iter<'a, K>,
    mapped: Option<(&'a MappedSet<K>, &'a [K], usize)>,
}

impl<'a, K: Codec + ImageKey> Iterator for ImageSetIter<'a, K> {
    type Item = &'a K;
    fn next(&mut self) -> Option<Self::Item> {
        if let Some(k) = self.owned.next() { return Some(k); }
        let (m, keys, i) = self.mapped.as_mut()?;
        while *i < keys.len() {
            let idx = *i;
            *i += 1;
            let k = &keys[idx];
            if m.is_live_cached(idx, k) { return Some(k); }
        }
        None
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        let (lo, hi) = self.owned.size_hint();
        let rest = self.mapped.as_ref().map_or(0, |(_, keys, i)| keys.len() - *i);
        (lo, hi.map(|h| h + rest))
    }
}

impl<'a, K: Codec + ImageKey + std::hash::Hash + Eq> IntoIterator for &'a ImageSet<K> {
    type Item = &'a K;
    type IntoIter = ImageSetIter<'a, K>;
    fn into_iter(self) -> Self::IntoIter { self.iter() }
}
impl<K: Codec + ImageKey + Ord + std::hash::Hash + Eq> Codec for ImageSet<K> {
    fn put(&self, w: &mut Vec<u8>) {
        let mut v: Vec<_> = self.iter().collect();
        v.sort();
        v.len().put(w);
        for k in v { k.put(w); }
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> {
        Some(Self { owned: Vec::<K>::get(r)?.into_iter().collect(), mapped: None, snap: Default::default() })
    }
}

impl<K> Default for ImageSet<K> {
    fn default() -> Self { Self { owned: Default::default(), mapped: None, snap: Default::default() } }
}
