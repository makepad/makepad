use makepad_compact_str::CompactStr;
use makepad_live_id::LiveId;
use std::{collections::HashMap, hash::Hash, str};

#[allow(unused_imports)]
#[cfg(any(
    target_os = "android",
    target_os = "linux",
    target_os = "macos",
    target_os = "ios"
))]
use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
};

pub trait SerBin {
    fn serialize_bin(&self) -> Vec<u8> {
        let mut s = Vec::new();
        self.ser_bin(&mut s);
        s
    }

    fn ser_bin(&self, s: &mut Vec<u8>);
}

pub trait DeBin: Sized {
    fn deserialize_bin(d: &[u8]) -> Result<Self, DeBinErr> {
        DeBin::de_bin(&mut 0, d)
    }

    fn de_bin(o: &mut usize, d: &[u8]) -> Result<Self, DeBinErr>;
}

pub struct DeBinErr {
    pub msg: String,
    pub o: usize,
    pub l: usize,
    pub s: usize,
}

impl DeBinErr {
    /// A failed read of `l` bytes at offset `o` of a buffer of `s` bytes.
    /// Cold and out of line: every inlined read shares this one allocation.
    #[cold]
    #[inline(never)]
    pub fn new(msg: &str, o: usize, l: usize, s: usize) -> Self {
        Self { msg: msg.to_string(), o, l, s }
    }
}

impl std::fmt::Display for DeBinErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Error deserializing {} ", self.msg)?;
        if self.l != 0 {
            write!(f, "while trying to read {} bytes ", self.l)?
        }
        write!(f, " at offset {} in buffer of size {}", self.o, self.s)
    }
}

impl std::fmt::Debug for DeBinErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

macro_rules! impl_ser_de_bin_for {
    ($ty:ident) => {
        impl SerBin for $ty {
            fn ser_bin(&self, s: &mut Vec<u8>) {
                s.extend_from_slice(&self.to_le_bytes());
            }
        }

        impl DeBin for $ty {
            fn de_bin(o: &mut usize, d: &[u8]) -> Result<$ty, DeBinErr> {
                let l = std::mem::size_of::<$ty>();
                if *o + l > d.len() {
                    return Err(DeBinErr::new(stringify!($ty), *o, l, d.len()));
                }
                let ret = $ty::from_le_bytes(d[*o..*o + l].try_into().unwrap());
                *o += l;
                Ok(ret)
            }
        }
    };
}

impl_ser_de_bin_for!(f64);
impl_ser_de_bin_for!(f32);
impl_ser_de_bin_for!(u64);
impl_ser_de_bin_for!(i64);
impl_ser_de_bin_for!(u32);
impl_ser_de_bin_for!(i32);
impl_ser_de_bin_for!(u16);
impl_ser_de_bin_for!(i16);

impl SerBin for usize {
    fn ser_bin(&self, s: &mut Vec<u8>) {
        s.extend_from_slice(&(*self as u64).to_le_bytes());
    }
}

impl DeBin for usize {
    fn de_bin(o: &mut usize, d: &[u8]) -> Result<usize, DeBinErr> {
        let l = std::mem::size_of::<u64>();
        if *o + l > d.len() {
            return Err(DeBinErr::new("usize", *o, l, d.len()));
        }
        let ret = u64::from_le_bytes(d[*o..*o + l].try_into().unwrap()) as usize;
        *o += l;
        Ok(ret)
    }
}

impl SerBin for LiveId {
    fn ser_bin(&self, s: &mut Vec<u8>) {
        self.0.ser_bin(s);
    }
}

impl DeBin for LiveId {
    fn de_bin(o: &mut usize, d: &[u8]) -> Result<LiveId, DeBinErr> {
        Ok(LiveId(u64::de_bin(o, d)?))
    }
}

impl DeBin for u8 {
    fn de_bin(o: &mut usize, d: &[u8]) -> Result<u8, DeBinErr> {
        if *o + 1 > d.len() {
            return Err(DeBinErr::new("u8", *o, 1, d.len()));
        }
        let m = d[*o];
        *o += 1;
        Ok(m)
    }
}

impl SerBin for u8 {
    fn ser_bin(&self, s: &mut Vec<u8>) {
        s.push(*self);
    }
}

impl DeBin for i8 {
    fn de_bin(o: &mut usize, d: &[u8]) -> Result<i8, DeBinErr> {
        if *o + 1 > d.len() {
            return Err(DeBinErr::new("u8", *o, 1, d.len()));
        }
        let m = d[*o];
        *o += 1;
        Ok(m as i8)
    }
}

impl SerBin for i8 {
    fn ser_bin(&self, s: &mut Vec<u8>) {
        s.push(*self as u8);
    }
}

impl SerBin for bool {
    fn ser_bin(&self, s: &mut Vec<u8>) {
        s.push(if *self { 1 } else { 0 });
    }
}

impl DeBin for bool {
    fn de_bin(o: &mut usize, d: &[u8]) -> Result<bool, DeBinErr> {
        if *o + 1 > d.len() {
            return Err(DeBinErr::new("bool", *o, 1, d.len()));
        }
        let m = d[*o];
        *o += 1;
        if m == 0 {
            Ok(false)
        } else {
            Ok(true)
        }
    }
}

fn ser_bin_str(text: &str, s: &mut Vec<u8>) {
    text.len().ser_bin(s);
    s.extend_from_slice(text.as_bytes());
}

fn de_bin_str<'a>(o: &mut usize, d: &'a [u8]) -> Result<&'a str, DeBinErr> {
    let len: u64 = DeBin::de_bin(o, d)?;
    // Untrusted input: `len` is attacker-controlled, so the end offset is
    // computed with checked arithmetic (it wraps in release otherwise) and
    // invalid UTF-8 returns an error instead of panicking.
    let end = usize::try_from(len)
        .ok()
        .and_then(|len| o.checked_add(len))
        .filter(|end| *end <= d.len())
        .ok_or_else(|| DeBinErr::new("String", *o, 1, d.len()))?;
    let r = std::str::from_utf8(&d[*o..end])
        .map_err(|_| DeBinErr::new("String is not valid utf8", *o, end - *o, d.len()))?;
    *o = end;
    Ok(r)
}

impl SerBin for String {
    fn ser_bin(&self, s: &mut Vec<u8>) {
        ser_bin_str(self, s)
    }
}

/// The bytes of a `String`, both ways.
impl SerBin for CompactStr {
    fn ser_bin(&self, s: &mut Vec<u8>) {
        ser_bin_str(self, s)
    }
}

impl DeBin for CompactStr {
    fn de_bin(o: &mut usize, d: &[u8]) -> Result<CompactStr, DeBinErr> {
        Ok(de_bin_str(o, d)?.into())
    }
}

impl DeBin for String {
    fn de_bin(o: &mut usize, d: &[u8]) -> Result<String, DeBinErr> {
        Ok(de_bin_str(o, d)?.to_string())
    }
}

impl<T> SerBin for Vec<T>
where
    T: SerBin,
{
    fn ser_bin(&self, s: &mut Vec<u8>) {
        let len = self.len() as u64;
        len.ser_bin(s);
        for item in self {
            item.ser_bin(s);
        }
    }
}

/// Iteration ceiling for vectors whose elements serialize to nothing: their
/// count is unbounded by the buffer, so only an absolute cap terminates a
/// hostile length.
const DE_BIN_MAX_ZERO_SIZED_LEN: u64 = 1 << 20;

impl<T> DeBin for Vec<T>
where
    T: DeBin,
{
    fn de_bin(o: &mut usize, d: &[u8]) -> Result<Vec<T>, DeBinErr> {
        let len: u64 = DeBin::de_bin(o, d)?;
        if len == 0 {
            return Ok(Vec::new());
        }
        // Untrusted input: `len` is attacker-controlled, so never size the
        // allocation from it, and reject counts the buffer cannot back. Every
        // element that consumes at least one byte puts the true ceiling at the
        // remaining byte count; measure the first element to tell that case
        // apart from zero-sized ones.
        let mut out = Vec::with_capacity((len as usize).min(1024));
        let start = *o;
        out.push(DeBin::de_bin(o, d)?);
        let max_len = if *o == start {
            DE_BIN_MAX_ZERO_SIZED_LEN
        } else {
            (d.len() - start) as u64
        };
        if len > max_len {
            return Err(DeBinErr::new("Vec length exceeds buffer", start, 1, d.len()));
        }
        for _ in 1..len {
            out.push(DeBin::de_bin(o, d)?)
        }
        Ok(out)
    }
}

impl<T> SerBin for Option<T>
where
    T: SerBin,
{
    fn ser_bin(&self, s: &mut Vec<u8>) {
        match self {
            None => s.push(0),
            Some(v) => {
                s.push(1);
                v.ser_bin(s);
            }
        }
    }
}

impl<T> DeBin for Option<T>
where
    T: DeBin,
{
    fn de_bin(o: &mut usize, d: &[u8]) -> Result<Option<T>, DeBinErr> {
        if *o + 1 > d.len() {
            return Err(DeBinErr::new("Option<T>", *o, 1, d.len()));
        }
        let m = d[*o];
        *o += 1;
        Ok(match m {
            0 => None,
            1 => Some(DeBin::de_bin(o, d)?),
            _ => {
                return Err(DeBinErr::new("Option<T>", *o, 0, d.len()))
            }
        })
    }
}

impl<T, E> SerBin for Result<T, E>
where
    T: SerBin,
    E: SerBin,
{
    fn ser_bin(&self, s: &mut Vec<u8>) {
        match self {
            Ok(v) => {
                s.push(0);
                v.ser_bin(s);
            }
            Err(e) => {
                s.push(1);
                e.ser_bin(s);
            }
        }
    }
}

impl<T, E> DeBin for Result<T, E>
where
    T: DeBin,
    E: DeBin,
{
    fn de_bin(o: &mut usize, d: &[u8]) -> Result<Self, DeBinErr> {
        if *o + 1 > d.len() {
            return Err(DeBinErr::new("Result<T, E>", *o, 1, d.len()));
        }
        let m = d[*o];
        *o += 1;
        Ok(match m {
            0 => Ok(T::de_bin(o, d)?),
            1 => Err(E::de_bin(o, d)?),
            _ => {
                return Err(DeBinErr::new("Result<T, E>", *o, 0, d.len()))
            }
        })
    }
}

impl<T> SerBin for [T]
where
    T: SerBin,
{
    fn ser_bin(&self, s: &mut Vec<u8>) {
        for item in self {
            item.ser_bin(s);
        }
    }
}

impl<T, const N: usize> SerBin for [T; N]
where
    T: SerBin,
{
    fn ser_bin(&self, s: &mut Vec<u8>) {
        self.as_slice().ser_bin(s)
    }
}

unsafe fn de_bin_array_impl_inner<T>(
    top: *mut T,
    count: usize,
    o: &mut usize,
    d: &[u8],
) -> Result<(), DeBinErr>
where
    T: DeBin,
{
    for c in 0..count {
        top.add(c).write(DeBin::de_bin(o, d)?);
    }
    Ok(())
}

impl<T, const N: usize> DeBin for [T; N]
where
    T: DeBin,
{
    fn de_bin(o: &mut usize, d: &[u8]) -> Result<Self, DeBinErr> {
        unsafe {
            let mut to = std::mem::MaybeUninit::<[T; N]>::uninit();
            let top: *mut T = &mut to as *mut _ as *mut T;
            de_bin_array_impl_inner(top, N, o, d)?;
            Ok(to.assume_init())
        }
    }
}

impl<A, B> SerBin for (A, B)
where
    A: SerBin,
    B: SerBin,
{
    fn ser_bin(&self, s: &mut Vec<u8>) {
        self.0.ser_bin(s);
        self.1.ser_bin(s);
    }
}

impl<A, B> DeBin for (A, B)
where
    A: DeBin,
    B: DeBin,
{
    fn de_bin(o: &mut usize, d: &[u8]) -> Result<(A, B), DeBinErr> {
        Ok((DeBin::de_bin(o, d)?, DeBin::de_bin(o, d)?))
    }
}

impl<A, B, C> SerBin for (A, B, C)
where
    A: SerBin,
    B: SerBin,
    C: SerBin,
{
    fn ser_bin(&self, s: &mut Vec<u8>) {
        self.0.ser_bin(s);
        self.1.ser_bin(s);
        self.2.ser_bin(s);
    }
}

impl<A, B, C> DeBin for (A, B, C)
where
    A: DeBin,
    B: DeBin,
    C: DeBin,
{
    fn de_bin(o: &mut usize, d: &[u8]) -> Result<(A, B, C), DeBinErr> {
        Ok((
            DeBin::de_bin(o, d)?,
            DeBin::de_bin(o, d)?,
            DeBin::de_bin(o, d)?,
        ))
    }
}

impl<A, B, C, D> SerBin for (A, B, C, D)
where
    A: SerBin,
    B: SerBin,
    C: SerBin,
    D: SerBin,
{
    fn ser_bin(&self, s: &mut Vec<u8>) {
        self.0.ser_bin(s);
        self.1.ser_bin(s);
        self.2.ser_bin(s);
        self.3.ser_bin(s);
    }
}

impl<A, B, C, D> DeBin for (A, B, C, D)
where
    A: DeBin,
    B: DeBin,
    C: DeBin,
    D: DeBin,
{
    fn de_bin(o: &mut usize, d: &[u8]) -> Result<(A, B, C, D), DeBinErr> {
        Ok((
            DeBin::de_bin(o, d)?,
            DeBin::de_bin(o, d)?,
            DeBin::de_bin(o, d)?,
            DeBin::de_bin(o, d)?,
        ))
    }
}

impl<A, B, C, D, E> SerBin for (A, B, C, D, E)
where
    A: SerBin,
    B: SerBin,
    C: SerBin,
    D: SerBin,
    E: SerBin,
{
    fn ser_bin(&self, s: &mut Vec<u8>) {
        self.0.ser_bin(s);
        self.1.ser_bin(s);
        self.2.ser_bin(s);
        self.3.ser_bin(s);
        self.4.ser_bin(s);
    }
}

impl<A, B, C, D, E> DeBin for (A, B, C, D, E)
where
    A: DeBin,
    B: DeBin,
    C: DeBin,
    D: DeBin,
    E: DeBin,
{
    fn de_bin(o: &mut usize, d: &[u8]) -> Result<(A, B, C, D, E), DeBinErr> {
        Ok((
            DeBin::de_bin(o, d)?,
            DeBin::de_bin(o, d)?,
            DeBin::de_bin(o, d)?,
            DeBin::de_bin(o, d)?,
            DeBin::de_bin(o, d)?,
        ))
    }
}

impl<K, V> SerBin for HashMap<K, V>
where
    K: SerBin,
    V: SerBin,
{
    fn ser_bin(&self, s: &mut Vec<u8>) {
        let len = self.len() as u64;
        len.ser_bin(s);
        for (k, v) in self {
            k.ser_bin(s);
            v.ser_bin(s);
        }
    }
}

impl<K, V> DeBin for HashMap<K, V>
where
    K: DeBin + Eq + Hash,
    V: DeBin,
{
    fn de_bin(o: &mut usize, d: &[u8]) -> Result<Self, DeBinErr> {
        let len: u64 = DeBin::de_bin(o, d)?;
        let mut h = HashMap::new();
        for _ in 0..len {
            let k = DeBin::de_bin(o, d)?;
            let v = DeBin::de_bin(o, d)?;
            h.insert(k, v);
        }
        Ok(h)
    }
}

impl<T> SerBin for Box<T>
where
    T: SerBin,
{
    fn ser_bin(&self, s: &mut Vec<u8>) {
        (**self).ser_bin(s)
    }
}

impl<T> DeBin for Box<T>
where
    T: DeBin,
{
    fn de_bin(o: &mut usize, d: &[u8]) -> Result<Box<T>, DeBinErr> {
        Ok(Box::new(DeBin::de_bin(o, d)?))
    }
}

#[cfg(any(target_os = "android", target_os = "linux", target_os = "macos"))]
impl SerBin for PathBuf {
    fn ser_bin(&self, s: &mut Vec<u8>) {
        self.as_os_str().ser_bin(s)
    }
}

#[cfg(any(target_os = "android", target_os = "linux", target_os = "macos"))]
impl SerBin for Path {
    fn ser_bin(&self, s: &mut Vec<u8>) {
        self.as_os_str().ser_bin(s)
    }
}

#[cfg(any(target_os = "android", target_os = "linux", target_os = "macos"))]
impl SerBin for OsString {
    fn ser_bin(&self, s: &mut Vec<u8>) {
        self.as_os_str().ser_bin(s)
    }
}

#[cfg(any(target_os = "android", target_os = "linux", target_os = "macos"))]
impl SerBin for OsStr {
    fn ser_bin(&self, s: &mut Vec<u8>) {
        use std::os::unix::ffi::OsStrExt;

        self.as_bytes().ser_bin(s)
    }
}

impl SerBin for char {
    fn ser_bin(&self, s: &mut Vec<u8>) {
        let mut bytes = [0; 4];
        self.encode_utf8(&mut bytes).as_bytes().ser_bin(s);
    }
}
/*
#[cfg(unix)]
impl DeBin for PathBuf {
    fn de_bin(o: &mut usize, d: &[u8]) -> Result<Self, DeBinErr> {
        Ok(PathBuf::from(OsString::de_bin(o, d)?))
    }
}

#[cfg(unix)]
impl DeBin for OsString {
    fn de_bin(o: &mut usize, d: &[u8]) -> Result<Self, DeBinErr> {
        use std::os::unix::ffi::OsStringExt;

        Ok(OsString::from_vec(Vec::de_bin(o, d)?))
    }
}*/

impl DeBin for char {
    fn de_bin(o: &mut usize, d: &[u8]) -> Result<Self, DeBinErr> {
        let mut bytes = [0; 4];
        bytes[0] = u8::de_bin(o, d)?;
        let width = utf8_char_width(bytes[0]);
        for byte in &mut bytes[1..width] {
            *byte = u8::de_bin(o, d)?;
        }
        Ok(str::from_utf8(&bytes[..width])
            .unwrap()
            .chars()
            .next()
            .unwrap())
    }
}

// Given a first byte, determines how many bytes are in this UTF-8 character.
#[inline]
pub fn utf8_char_width(b: u8) -> usize {
    static UTF8_CHAR_WIDTH: [u8; 256] = [
        1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
        1, 1, // 0x1F
        1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
        1, 1, // 0x3F
        1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
        1, 1, // 0x5F
        1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
        1, 1, // 0x7F
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, // 0x9F
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, // 0xBF
        0, 0, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2,
        2, 2, // 0xDF
        3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, // 0xEF
        4, 4, 4, 4, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // 0xFF
    ];

    UTF8_CHAR_WIDTH[b as usize] as usize
}

#[cfg(test)]
mod hostile_input_tests {
    use crate::*;

    /// `d` is a length prefix of `len` with no payload behind it.
    fn only_len(len: u64) -> Vec<u8> {
        len.to_le_bytes().to_vec()
    }

    #[test]
    fn string_rejects_invalid_utf8_instead_of_panicking() {
        let mut d = only_len(2);
        d.extend_from_slice(&[0xff, 0xfe]);
        let mut o = 0;
        assert!(String::de_bin(&mut o, &d).is_err());
    }

    #[test]
    fn string_rejects_length_beyond_buffer_without_overflowing() {
        for len in [4u64, u64::MAX, u64::MAX - 8, 1 << 40] {
            let d = only_len(len);
            let mut o = 0;
            assert!(String::de_bin(&mut o, &d).is_err(), "len {len}");
        }
    }

    #[test]
    fn string_roundtrips_valid_utf8() {
        let mut s = Vec::new();
        "hällo".to_string().ser_bin(&mut s);
        let mut o = 0;
        assert_eq!(String::de_bin(&mut o, &s).unwrap(), "hällo");
        assert_eq!(o, s.len());
    }

    #[test]
    fn vec_rejects_length_beyond_buffer() {
        // One decodable u8 followed by a claim of billions more.
        let mut d = only_len(1 << 32);
        d.push(7);
        let mut o = 0;
        assert!(Vec::<u8>::de_bin(&mut o, &d).is_err());
    }

    #[test]
    fn vec_roundtrips_variable_size_elements() {
        // A long first element must not shrink the bound for later ones.
        let v: Vec<String> = std::iter::once("x".repeat(200))
            .chain((0..500).map(|_| "a".to_string()))
            .collect();
        let mut s = Vec::new();
        v.ser_bin(&mut s);
        let mut o = 0;
        assert_eq!(Vec::<String>::de_bin(&mut o, &s).unwrap(), v);
    }

    /// A unit type serializes to nothing, so its count is unbounded by the
    /// buffer — the case the absolute ceiling exists for.
    #[derive(Debug)]
    struct Unit;

    impl DeBin for Unit {
        fn de_bin(_o: &mut usize, _d: &[u8]) -> Result<Unit, DeBinErr> {
            Ok(Unit)
        }
    }

    #[test]
    fn vec_of_zero_sized_elements_is_capped() {
        let d = only_len(u64::MAX);
        let mut o = 0;
        assert!(Vec::<Unit>::de_bin(&mut o, &d).is_err());
    }

    #[derive(SerBin, DeBin, PartialEq, Debug)]
    enum Tag {
        A,
        B(u32),
    }

    /// A failed read names what it read, where, how much and from how much.
    #[test]
    fn errors_name_the_read_that_failed() {
        let e = u32::de_bin(&mut 1, &[0, 0, 0]).unwrap_err();
        assert_eq!((e.msg.as_str(), e.o, e.l, e.s), ("u32", 1, 4, 3));
        let e = bool::de_bin(&mut 0, &[]).unwrap_err();
        assert_eq!((e.msg.as_str(), e.o, e.l, e.s), ("bool", 0, 1, 0));
        let e = Tag::de_bin(&mut 0, &[9, 0]).unwrap_err();
        assert_eq!((e.msg.as_str(), e.o, e.l, e.s), ("Tag", 2, 1, 2));
        let mut s = Vec::new();
        Tag::B(5).ser_bin(&mut s);
        assert_eq!(Tag::de_bin(&mut 0, &s).unwrap(), Tag::B(5));
        assert_eq!(Tag::de_bin(&mut 0, &[0, 0]).unwrap(), Tag::A);
    }

    #[test]
    fn truncated_payloads_never_panic() {
        let mut full = Vec::new();
        vec!["alpha".to_string(), "beta".to_string()].ser_bin(&mut full);
        for cut in 0..full.len() {
            let mut o = 0;
            let _ = Vec::<String>::de_bin(&mut o, &full[..cut]);
        }
    }
}
