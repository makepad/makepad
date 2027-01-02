use std::marker::PhantomData;
use std::mem::{align_of, offset_of, size_of};
use std::num::NonZeroU32;
#[repr(transparent)]
pub struct Lead { pub f0: (), pub f1: u64 }
#[repr(transparent)]
pub struct Trail { pub f0: u64, pub f1: () }
#[repr(transparent)]
pub struct Both { pub f0: (), pub f1: u64, pub f2: () }
#[repr(transparent)]
pub struct Mixed { pub f0: PhantomData<u64>, pub f1: [u8; 0], pub f2: u32, pub f3: () }
#[repr(transparent)]
pub struct Niche { pub f0: (), pub f1: NonZeroU32, pub f2: () }
#[repr(transparent)]
pub struct Byte { pub f0: (), pub f1: u8, pub f2: () }
#[repr(transparent)]
pub struct Bool { pub f0: (), pub f1: bool }
#[repr(transparent)]
pub struct Array { pub f0: (), pub f1: [u16; 3] }
#[repr(transparent)]
pub struct Pair { pub f0: (), pub f1: (u8, u32) }
#[repr(transparent)]
pub struct Wide { pub f0: (), pub f1: &'static str }
#[repr(transparent)]
pub struct Units { pub f0: (), pub f1: () }
#[repr(transparent)]
pub struct Tail<T: ?Sized> { pub f0: (), pub f1: T }
#[repr(transparent)]
pub enum One { V((), u32) }
#[repr(transparent)]
pub enum OneNiche { V(NonZeroU32, ()) }
/// The first field's offset less the second's.
pub fn apart(x: &One) -> u64 { let One::V(a, b) = x; (a as *const () as usize).wrapping_sub(b as *const u32 as usize) as u64 }
pub const FACTS: usize = 72;
pub fn entry(out: &mut [u64; FACTS]) {
  out[0] = offset_of!(Lead, f0) as u64;
  out[1] = offset_of!(Lead, f1) as u64;
  out[2] = size_of::<Lead>() as u64;
  out[3] = align_of::<Lead>() as u64;
  out[4] = size_of::<Option<Lead>>() as u64;
  out[5] = offset_of!(Trail, f0) as u64;
  out[6] = offset_of!(Trail, f1) as u64;
  out[7] = size_of::<Trail>() as u64;
  out[8] = align_of::<Trail>() as u64;
  out[9] = size_of::<Option<Trail>>() as u64;
  out[10] = offset_of!(Both, f0) as u64;
  out[11] = offset_of!(Both, f1) as u64;
  out[12] = offset_of!(Both, f2) as u64;
  out[13] = size_of::<Both>() as u64;
  out[14] = align_of::<Both>() as u64;
  out[15] = size_of::<Option<Both>>() as u64;
  out[16] = offset_of!(Mixed, f0) as u64;
  out[17] = offset_of!(Mixed, f1) as u64;
  out[18] = offset_of!(Mixed, f2) as u64;
  out[19] = offset_of!(Mixed, f3) as u64;
  out[20] = size_of::<Mixed>() as u64;
  out[21] = align_of::<Mixed>() as u64;
  out[22] = size_of::<Option<Mixed>>() as u64;
  out[23] = offset_of!(Niche, f0) as u64;
  out[24] = offset_of!(Niche, f1) as u64;
  out[25] = offset_of!(Niche, f2) as u64;
  out[26] = size_of::<Niche>() as u64;
  out[27] = align_of::<Niche>() as u64;
  out[28] = size_of::<Option<Niche>>() as u64;
  out[29] = offset_of!(Byte, f0) as u64;
  out[30] = offset_of!(Byte, f1) as u64;
  out[31] = offset_of!(Byte, f2) as u64;
  out[32] = size_of::<Byte>() as u64;
  out[33] = align_of::<Byte>() as u64;
  out[34] = size_of::<Option<Byte>>() as u64;
  out[35] = offset_of!(Bool, f0) as u64;
  out[36] = offset_of!(Bool, f1) as u64;
  out[37] = size_of::<Bool>() as u64;
  out[38] = align_of::<Bool>() as u64;
  out[39] = size_of::<Option<Bool>>() as u64;
  out[40] = offset_of!(Array, f0) as u64;
  out[41] = offset_of!(Array, f1) as u64;
  out[42] = size_of::<Array>() as u64;
  out[43] = align_of::<Array>() as u64;
  out[44] = size_of::<Option<Array>>() as u64;
  out[45] = offset_of!(Pair, f0) as u64;
  out[46] = offset_of!(Pair, f1) as u64;
  out[47] = size_of::<Pair>() as u64;
  out[48] = align_of::<Pair>() as u64;
  out[49] = size_of::<Option<Pair>>() as u64;
  out[50] = offset_of!(Wide, f0) as u64;
  out[51] = offset_of!(Wide, f1) as u64;
  out[52] = size_of::<Wide>() as u64;
  out[53] = align_of::<Wide>() as u64;
  out[54] = size_of::<Option<Wide>>() as u64;
  out[55] = offset_of!(Units, f0) as u64;
  out[56] = offset_of!(Units, f1) as u64;
  out[57] = size_of::<Units>() as u64;
  out[58] = align_of::<Units>() as u64;
  out[59] = size_of::<Option<Units>>() as u64;
  out[60] = offset_of!(Tail<u64>, f0) as u64;
  out[61] = offset_of!(Tail<u64>, f1) as u64;
  out[62] = size_of::<Tail<u64>>() as u64;
  out[63] = align_of::<Tail<u64>>() as u64;
  out[64] = size_of::<Option<Tail<u64>>>() as u64;
  out[65] = size_of::<One>() as u64;
  out[66] = align_of::<One>() as u64;
  out[67] = size_of::<Option<One>>() as u64;
  out[68] = size_of::<OneNiche>() as u64;
  out[69] = align_of::<OneNiche>() as u64;
  out[70] = size_of::<Option<OneNiche>>() as u64;
  out[71] = apart(&One::V((), 1));
}
