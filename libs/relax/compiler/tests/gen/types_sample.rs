use std::mem::{align_of, offset_of, size_of};
use std::num::{NonZeroU16, NonZeroU32, NonZeroU64, NonZeroU8};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
static LOG: AtomicU64 = AtomicU64::new(0);
pub fn log(x: u64) { LOG.store(LOG.load(Relaxed).wrapping_mul(1_000_003).wrapping_add(x + 1), Relaxed); }
/// The drops `f` makes, in order, as one number.
pub fn drops(f: fn()) -> u64 { LOG.store(0, Relaxed); f(); LOG.load(Relaxed) }
/// A value whose drop shows.
pub struct D(pub u8);
impl Drop for D { fn drop(&mut self) { log(self.0 as u64) } }
/// No value has this type.
pub enum Never {}
pub fn nop() {}
/// How far into `whole` `part` lies.
pub fn at<A, B>(whole: &A, part: &B) -> u64 { (part as *const B as usize - whole as *const A as usize) as u64 }
#[inline(never)]
pub fn same<T>(x: T) -> T { x }
pub mod c0 {
  use super::*;
  #[repr(align(2))]
  pub struct T0 { pub f0: char }
  pub fn d0() { let v = same(T0 { f0: 'x' }); let mut v = v; v.f0 = 'x'; same(&v); }
  pub struct T1 { pub f0: T0, pub f1: &'static u8, pub f2: Option<Option<D>>, pub f3: (u8, T0, Option<NonZeroU64>), pub f4: D }
  pub fn d1() { let _v = same(T1 { f0: T0 { f0: 'x' }, f1: &5, f2: Some(Some(D(1))), f3: (7, T0 { f0: 'x' }, Some(NonZeroU64::MIN)), f4: D(2) });  }
}
pub mod c1 {
  use super::*;
  #[repr(align(8))]
  pub struct T0 {  }
  pub fn d0() { let _v = same(T0 {  });  }
  pub enum T1 { V0(NonZeroU32, D, Option<u128>) }
  pub fn m1(x: &T1) -> u64 { match x { T1::V0(a0, a1, a2) => (((0) * 1000 + at(x, a0)) * 1000 + at(x, a1)) * 1000 + at(x, a2) } }
  pub fn v1_0() -> u64 { let v = same(Some(same(T1::V0(NonZeroU32::MAX, D(1), Some(11))))); v.as_ref().map_or(999, m1) }
  pub fn d1_0() { let _ = same(Some(same(T1::V0(NonZeroU32::MAX, D(1), Some(11))))); }
  #[repr(C)]
  pub struct T2 {  }
  pub fn d2() { let _v = same(T2 {  });  }
}
pub mod c2 {
  use super::*;
  pub enum T0 { V0(D), V1 }
  pub fn m0(x: &T0) -> u64 { match x { T0::V0(a0) => (0) * 1000 + at(x, a0), T0::V1 => 1 } }
  pub fn v0_0() -> u64 { let v = same(Some(same(T0::V0(D(1))))); v.as_ref().map_or(999, m0) }
  pub fn d0_0() { let _ = same(Some(same(T0::V0(D(1))))); }
  pub fn v0_1() -> u64 { let v = same(Some(same(T0::V1))); v.as_ref().map_or(999, m0) }
  pub fn d0_1() { let _ = same(Some(same(T0::V1))); }
  #[repr(C)]
  pub enum T1 { V0(T0), V1([i16; 0]), V2(Box<T0>), V3(NonZeroU64), V4(NonZeroU16) }
  pub fn m1(x: &T1) -> u64 { match x { T1::V0(a0) => (0) * 1000 + at(x, a0), T1::V1(a0) => (1) * 1000 + at(x, a0), T1::V2(a0) => (2) * 1000 + at(x, a0), T1::V3(a0) => (3) * 1000 + at(x, a0), T1::V4(a0) => (4) * 1000 + at(x, a0) } }
  pub fn v1_0() -> u64 { let v = same(Some(same(T1::V0(T0::V1)))); v.as_ref().map_or(999, m1) }
  pub fn d1_0() { let _ = same(Some(same(T1::V0(T0::V1)))); }
  pub fn v1_1() -> u64 { let v = same(Some(same(T1::V1([])))); v.as_ref().map_or(999, m1) }
  pub fn d1_1() { let _ = same(Some(same(T1::V1([])))); }
  pub fn v1_2() -> u64 { let v = same(Some(same(T1::V2(Box::new(T0::V0(D(2))))))); v.as_ref().map_or(999, m1) }
  pub fn d1_2() { let _ = same(Some(same(T1::V2(Box::new(T0::V0(D(2))))))); }
  pub fn v1_3() -> u64 { let v = same(Some(same(T1::V3(NonZeroU64::MIN)))); v.as_ref().map_or(999, m1) }
  pub fn d1_3() { let _ = same(Some(same(T1::V3(NonZeroU64::MIN)))); }
  pub fn v1_4() -> u64 { let v = same(Some(same(T1::V4(NonZeroU16::MIN)))); v.as_ref().map_or(999, m1) }
  pub fn d1_4() { let _ = same(Some(same(T1::V4(NonZeroU16::MIN)))); }
  #[repr(C)]
  pub struct T2 { pub f0: &'static u8, pub f1: D }
  impl Drop for T2 { fn drop(&mut self) { log(1002) } }
  pub fn d2() { let v = same(T2 { f0: &5, f1: D(3) }); drop(v); log(77); }
  pub enum T3 { V0(()), V1, V2((T1, i16, u8, bool)) }
  impl Drop for T3 { fn drop(&mut self) { log(1003) } }
  pub fn m3(x: &T3) -> u64 { match x { T3::V0(a0) => (0) * 1000 + at(x, a0), T3::V1 => 1, T3::V2(a0) => (2) * 1000 + at(x, a0) } }
  pub fn v3_0() -> u64 { let v = same(Some(same(T3::V0(())))); v.as_ref().map_or(999, m3) }
  pub fn d3_0() { let _ = same(Some(same(T3::V0(())))); }
  pub fn v3_1() -> u64 { let v = same(Some(same(T3::V1))); v.as_ref().map_or(999, m3) }
  pub fn d3_1() { let _ = same(Some(same(T3::V1))); }
  pub fn v3_2() -> u64 { let v = same(Some(same(T3::V2((T1::V3(NonZeroU64::MIN), -2, 7, true))))); v.as_ref().map_or(999, m3) }
  pub fn d3_2() { let _ = same(Some(same(T3::V2((T1::V3(NonZeroU64::MIN), -2, 7, true))))); }
  #[repr(i16)]
  pub enum T4 { V0 = -1, V1 = 0, V2 = 2, V3 = 4 }
  pub fn m4(x: &T4) -> u64 { match x { T4::V0 => 0, T4::V1 => 1, T4::V2 => 2, T4::V3 => 3 } }
  pub fn v4_0() -> u64 { let v = same(Some(same(T4::V0))); v.as_ref().map_or(999, m4) }
  pub fn d4_0() { let _ = same(Some(same(T4::V0))); }
  pub fn v4_1() -> u64 { let v = same(Some(same(T4::V1))); v.as_ref().map_or(999, m4) }
  pub fn d4_1() { let _ = same(Some(same(T4::V1))); }
  pub fn v4_2() -> u64 { let v = same(Some(same(T4::V2))); v.as_ref().map_or(999, m4) }
  pub fn d4_2() { let _ = same(Some(same(T4::V2))); }
  pub fn v4_3() -> u64 { let v = same(Some(same(T4::V3))); v.as_ref().map_or(999, m4) }
  pub fn d4_3() { let _ = same(Some(same(T4::V3))); }
}
pub mod c3 {
  use super::*;
  pub struct T0 { pub f0: ((D, fn(), D), Option<u8>, NonZeroU8, u128), pub f1: i16, pub f2: u128, pub f3: &'static u8 }
  pub fn d0() { let v = same(T0 { f0: ((D(1), nop as fn(), D(2)), Some(7), NonZeroU8::MIN, 11), f1: -2, f2: 11, f3: &5 }); drop(v); log(77); }
}
pub mod c4 {
  use super::*;
  pub struct T0 { pub f0: ((), (D, i8), i16, bool), pub f1: fn(), pub f2: fn(), pub f3: (), pub f4: NonZeroU64 }
  pub fn d0() { let v = same(T0 { f0: ((), (D(1), -1), -2, true), f1: nop as fn(), f2: nop as fn(), f3: (), f4: NonZeroU64::MIN }); let _moved = v.f3; }
  pub enum T1 { V0, V1(Never), V2(T0, T0, [(); 4]), V3(Option<T0>, NonZeroU16), V4(i8, bool), V5 }
  pub fn m1(x: &T1) -> u64 { match x { T1::V0 => 0, T1::V1(a0) => (1) * 1000 + at(x, a0), T1::V2(a0, a1, a2) => (((2) * 1000 + at(x, a0)) * 1000 + at(x, a1)) * 1000 + at(x, a2), T1::V3(a0, a1) => ((3) * 1000 + at(x, a0)) * 1000 + at(x, a1), T1::V4(a0, a1) => ((4) * 1000 + at(x, a0)) * 1000 + at(x, a1), T1::V5 => 5 } }
  pub fn v1_0() -> u64 { let v = same(Some(same(T1::V0))); v.as_ref().map_or(999, m1) }
  pub fn d1_0() { let _ = same(Some(same(T1::V0))); }
  pub fn v1_2() -> u64 { let v = same(Some(same(T1::V2(T0 { f0: ((), (D(2), -1), -2, true), f1: nop as fn(), f2: nop as fn(), f3: (), f4: NonZeroU64::MIN }, T0 { f0: ((), (D(3), -1), -2, true), f1: nop as fn(), f2: nop as fn(), f3: (), f4: NonZeroU64::MIN }, [(), (), (), ()])))); v.as_ref().map_or(999, m1) }
  pub fn d1_2() { let _ = same(Some(same(T1::V2(T0 { f0: ((), (D(2), -1), -2, true), f1: nop as fn(), f2: nop as fn(), f3: (), f4: NonZeroU64::MIN }, T0 { f0: ((), (D(3), -1), -2, true), f1: nop as fn(), f2: nop as fn(), f3: (), f4: NonZeroU64::MIN }, [(), (), (), ()])))); }
  pub fn v1_3() -> u64 { let v = same(Some(same(T1::V3(Some(T0 { f0: ((), (D(4), -1), -2, true), f1: nop as fn(), f2: nop as fn(), f3: (), f4: NonZeroU64::MIN }), NonZeroU16::MIN)))); v.as_ref().map_or(999, m1) }
  pub fn d1_3() { let _ = same(Some(same(T1::V3(Some(T0 { f0: ((), (D(4), -1), -2, true), f1: nop as fn(), f2: nop as fn(), f3: (), f4: NonZeroU64::MIN }), NonZeroU16::MIN)))); }
  pub fn v1_4() -> u64 { let v = same(Some(same(T1::V4(-1, true)))); v.as_ref().map_or(999, m1) }
  pub fn d1_4() { let _ = same(Some(same(T1::V4(-1, true)))); }
  pub fn v1_5() -> u64 { let v = same(Some(same(T1::V5))); v.as_ref().map_or(999, m1) }
  pub fn d1_5() { let _ = same(Some(same(T1::V5))); }
  #[repr(C, packed(8))]
  pub struct T2 { pub f0: (), pub f1: [T0; 4], pub f2: Option<D>, pub f3: Option<[i8; 0]>, pub f4: Box<NonZeroU8> }
  pub fn d2() { let v = same(T2 { f0: (), f1: [T0 { f0: ((), (D(5), -1), -2, true), f1: nop as fn(), f2: nop as fn(), f3: (), f4: NonZeroU64::MIN }, T0 { f0: ((), (D(6), -1), -2, true), f1: nop as fn(), f2: nop as fn(), f3: (), f4: NonZeroU64::MIN }, T0 { f0: ((), (D(7), -1), -2, true), f1: nop as fn(), f2: nop as fn(), f3: (), f4: NonZeroU64::MIN }, T0 { f0: ((), (D(8), -1), -2, true), f1: nop as fn(), f2: nop as fn(), f3: (), f4: NonZeroU64::MIN }], f2: None, f3: None, f4: Box::new(NonZeroU8::MIN) }); drop(v); log(77); }
  #[repr(packed(8))]
  pub struct T3 {  }
  impl Drop for T3 { fn drop(&mut self) { log(1003) } }
  pub fn d3() { let _v = same(T3 {  });  }
}
pub mod c5 {
  use super::*;
  #[repr(i64)]
  pub enum T0 { V0 = 0, V1 = 21, V2 = 22 }
  pub fn m0(x: &T0) -> u64 { match x { T0::V0 => 0, T0::V1 => 1, T0::V2 => 2 } }
  pub fn v0_0() -> u64 { let v = same(Some(same(T0::V0))); v.as_ref().map_or(999, m0) }
  pub fn d0_0() { let _ = same(Some(same(T0::V0))); }
  pub fn v0_1() -> u64 { let v = same(Some(same(T0::V1))); v.as_ref().map_or(999, m0) }
  pub fn d0_1() { let _ = same(Some(same(T0::V1))); }
  pub fn v0_2() -> u64 { let v = same(Some(same(T0::V2))); v.as_ref().map_or(999, m0) }
  pub fn d0_2() { let _ = same(Some(same(T0::V2))); }
  #[repr(C, packed(8))]
  pub struct T1 { pub f0: T0, pub f1: [u8; 3] }
  pub fn d1() { let v = same(T1 { f0: T0::V0, f1: [7, 7, 7] }); let mut v = v; v.f1 = [7, 7, 7]; same(&v); }
  pub struct T2 { pub f0: T1, pub f1: u16, pub f2: Option<T1>, pub f3: (Box<char>, D) }
  impl Drop for T2 { fn drop(&mut self) { log(1002) } }
  pub fn d2() { let v = same(T2 { f0: T1 { f0: T0::V0, f1: [7, 7, 7] }, f1: 10, f2: None, f3: (Box::new('x'), D(1)) }); drop(v); log(77); }
  #[repr(C)]
  pub struct T3 { pub f0: T0, pub f1: NonZeroU16 }
  impl Drop for T3 { fn drop(&mut self) { log(1003) } }
  pub fn d3() { let _v = same(T3 { f0: T0::V2, f1: NonZeroU16::MIN });  }
  pub enum T4 { V0(Never), V1(D, T3, NonZeroU64), V2(Box<T0>, i16) }
  pub fn m4(x: &T4) -> u64 { match x { T4::V0(a0) => (0) * 1000 + at(x, a0), T4::V1(a0, a1, a2) => (((1) * 1000 + at(x, a0)) * 1000 + at(x, a1)) * 1000 + at(x, a2), T4::V2(a0, a1) => ((2) * 1000 + at(x, a0)) * 1000 + at(x, a1) } }
  pub fn v4_1() -> u64 { let v = same(Some(same(T4::V1(D(2), T3 { f0: T0::V2, f1: NonZeroU16::MIN }, NonZeroU64::MIN)))); v.as_ref().map_or(999, m4) }
  pub fn d4_1() { let _ = same(Some(same(T4::V1(D(2), T3 { f0: T0::V2, f1: NonZeroU16::MIN }, NonZeroU64::MIN)))); }
  pub fn v4_2() -> u64 { let v = same(Some(same(T4::V2(Box::new(T0::V0), -2)))); v.as_ref().map_or(999, m4) }
  pub fn d4_2() { let _ = same(Some(same(T4::V2(Box::new(T0::V0), -2)))); }
}
pub mod c6 {
  use super::*;
  pub enum T0 { V0 = 0, V1 = 1, V2 = 22, V3 = 43, V4 = 44 }
  pub fn m0(x: &T0) -> u64 { match x { T0::V0 => 0, T0::V1 => 1, T0::V2 => 2, T0::V3 => 3, T0::V4 => 4 } }
  pub fn v0_0() -> u64 { let v = same(Some(same(T0::V0))); v.as_ref().map_or(999, m0) }
  pub fn d0_0() { let _ = same(Some(same(T0::V0))); }
  pub fn v0_1() -> u64 { let v = same(Some(same(T0::V1))); v.as_ref().map_or(999, m0) }
  pub fn d0_1() { let _ = same(Some(same(T0::V1))); }
  pub fn v0_2() -> u64 { let v = same(Some(same(T0::V2))); v.as_ref().map_or(999, m0) }
  pub fn d0_2() { let _ = same(Some(same(T0::V2))); }
  pub fn v0_3() -> u64 { let v = same(Some(same(T0::V3))); v.as_ref().map_or(999, m0) }
  pub fn d0_3() { let _ = same(Some(same(T0::V3))); }
  pub fn v0_4() -> u64 { let v = same(Some(same(T0::V4))); v.as_ref().map_or(999, m0) }
  pub fn d0_4() { let _ = same(Some(same(T0::V4))); }
}
pub mod c7 {
  use super::*;
  #[repr(C)]
  pub struct T0 { pub f0: (Box<D>, fn(), D, NonZeroU64), pub f1: u32, pub f2: u16 }
  pub fn d0() { let v = same(T0 { f0: (Box::new(D(1)), nop as fn(), D(2), NonZeroU64::MIN), f1: 8, f2: 10 }); let mut v = v; v.f1 = 8; same(&v); }
  pub struct T1 { pub f0: Option<&'static str>, pub f1: i16 }
  impl Drop for T1 { fn drop(&mut self) { log(1001) } }
  pub fn d1() { let v = same(T1 { f0: None, f1: -2 }); drop(v); log(77); }
  #[repr(C)]
  pub struct T2 {  }
  pub fn d2() { let _v = same(T2 {  });  }
}
pub mod c8 {
  use super::*;
  pub enum T0 { V0 = -1, V1 = 1, V2 = 2 }
  pub fn m0(x: &T0) -> u64 { match x { T0::V0 => 0, T0::V1 => 1, T0::V2 => 2 } }
  pub fn v0_0() -> u64 { let v = same(Some(same(T0::V0))); v.as_ref().map_or(999, m0) }
  pub fn d0_0() { let _ = same(Some(same(T0::V0))); }
  pub fn v0_1() -> u64 { let v = same(Some(same(T0::V1))); v.as_ref().map_or(999, m0) }
  pub fn d0_1() { let _ = same(Some(same(T0::V1))); }
  pub fn v0_2() -> u64 { let v = same(Some(same(T0::V2))); v.as_ref().map_or(999, m0) }
  pub fn d0_2() { let _ = same(Some(same(T0::V2))); }
}
pub mod c9 {
  use super::*;
  #[repr(C)]
  pub struct T0 { pub f0: D, pub f1: (Option<D>, [D; 2], D), pub f2: [Option<D>; 3] }
  impl Drop for T0 { fn drop(&mut self) { log(1000) } }
  pub fn d0() { let _v = same(T0 { f0: D(1), f1: (Some(D(2)), [D(3), D(4)], D(5)), f2: [Some(D(6)), Some(D(7)), Some(D(8))] });  }
  #[repr(i16)]
  pub enum T1 { V0([i16; 3]), V1, V2(T0), V3 }
  pub fn m1(x: &T1) -> u64 { match x { T1::V0(a0) => (0) * 1000 + at(x, a0), T1::V1 => 1, T1::V2(a0) => (2) * 1000 + at(x, a0), T1::V3 => 3 } }
  pub fn v1_0() -> u64 { let v = same(Some(same(T1::V0([-2, -2, -2])))); v.as_ref().map_or(999, m1) }
  pub fn d1_0() { let _ = same(Some(same(T1::V0([-2, -2, -2])))); }
  pub fn v1_1() -> u64 { let v = same(Some(same(T1::V1))); v.as_ref().map_or(999, m1) }
  pub fn d1_1() { let _ = same(Some(same(T1::V1))); }
  pub fn v1_2() -> u64 { let v = same(Some(same(T1::V2(T0 { f0: D(9), f1: (Some(D(10)), [D(11), D(12)], D(13)), f2: [None, Some(D(14)), Some(D(15))] })))); v.as_ref().map_or(999, m1) }
  pub fn d1_2() { let _ = same(Some(same(T1::V2(T0 { f0: D(9), f1: (Some(D(10)), [D(11), D(12)], D(13)), f2: [None, Some(D(14)), Some(D(15))] })))); }
  pub fn v1_3() -> u64 { let v = same(Some(same(T1::V3))); v.as_ref().map_or(999, m1) }
  pub fn d1_3() { let _ = same(Some(same(T1::V3))); }
  pub struct T2 {  }
  pub fn d2() { let _v = same(T2 {  });  }
  #[repr(C)]
  pub enum T3 { V0([bool; 4], u128), V1(NonZeroU32, bool, Option<()>), V2(fn()), V3(T0) }
  pub fn m3(x: &T3) -> u64 { match x { T3::V0(a0, a1) => ((0) * 1000 + at(x, a0)) * 1000 + at(x, a1), T3::V1(a0, a1, a2) => (((1) * 1000 + at(x, a0)) * 1000 + at(x, a1)) * 1000 + at(x, a2), T3::V2(a0) => (2) * 1000 + at(x, a0), T3::V3(a0) => (3) * 1000 + at(x, a0) } }
  pub fn v3_0() -> u64 { let v = same(Some(same(T3::V0([true, true, true, true], 11)))); v.as_ref().map_or(999, m3) }
  pub fn d3_0() { let _ = same(Some(same(T3::V0([true, true, true, true], 11)))); }
  pub fn v3_1() -> u64 { let v = same(Some(same(T3::V1(NonZeroU32::MAX, true, Some(()))))); v.as_ref().map_or(999, m3) }
  pub fn d3_1() { let _ = same(Some(same(T3::V1(NonZeroU32::MAX, true, Some(()))))); }
  pub fn v3_2() -> u64 { let v = same(Some(same(T3::V2(nop as fn())))); v.as_ref().map_or(999, m3) }
  pub fn d3_2() { let _ = same(Some(same(T3::V2(nop as fn())))); }
  pub fn v3_3() -> u64 { let v = same(Some(same(T3::V3(T0 { f0: D(16), f1: (None, [D(17), D(18)], D(19)), f2: [Some(D(20)), None, Some(D(21))] })))); v.as_ref().map_or(999, m3) }
  pub fn d3_3() { let _ = same(Some(same(T3::V3(T0 { f0: D(16), f1: (None, [D(17), D(18)], D(19)), f2: [Some(D(20)), None, Some(D(21))] })))); }
  pub struct T4 {  }
  pub fn d4() { let _v = same(T4 {  });  }
}
pub mod c10 {
  use super::*;
  #[repr(C, packed(8))]
  pub struct T0 { pub f0: NonZeroU64, pub f1: (Option<&'static u8>, u64), pub f2: u8, pub f3: char }
  pub fn d0() { let _v = same(T0 { f0: NonZeroU64::MIN, f1: (Some(&5), 9), f2: 7, f3: 'x' });  }
}
pub mod c11 {
  use super::*;
  pub struct T0 { pub f0: fn(), pub f1: [[u16; 0]; 0], pub f2: Option<D> }
  pub fn d0() { let v = same(T0 { f0: nop as fn(), f1: [], f2: Some(D(1)) }); let mut v = v; v.f0 = nop as fn(); same(&v); }
}
pub const FACTS: usize = 380;
pub fn entry(out: &mut [u64; FACTS]) {
  out[0] = size_of::<c0::T0>() as u64;
  out[1] = align_of::<c0::T0>() as u64;
  out[2] = size_of::<Option<c0::T0>>() as u64;
  out[3] = size_of::<Option<Option<c0::T0>>>() as u64;
  out[4] = offset_of!(c0::T0, f0) as u64;
  out[5] = size_of::<char>() as u64;
  out[6] = align_of::<char>() as u64;
  out[7] = drops(c0::d0);
  out[8] = size_of::<c0::T1>() as u64;
  out[9] = align_of::<c0::T1>() as u64;
  out[10] = size_of::<Option<c0::T1>>() as u64;
  out[11] = size_of::<Option<Option<c0::T1>>>() as u64;
  out[12] = offset_of!(c0::T1, f0) as u64;
  out[13] = size_of::<c0::T0>() as u64;
  out[14] = align_of::<c0::T0>() as u64;
  out[15] = offset_of!(c0::T1, f1) as u64;
  out[16] = size_of::<&'static u8>() as u64;
  out[17] = align_of::<&'static u8>() as u64;
  out[18] = offset_of!(c0::T1, f2) as u64;
  out[19] = size_of::<Option<Option<D>>>() as u64;
  out[20] = align_of::<Option<Option<D>>>() as u64;
  out[21] = offset_of!(c0::T1, f3) as u64;
  out[22] = size_of::<(u8, c0::T0, Option<NonZeroU64>)>() as u64;
  out[23] = align_of::<(u8, c0::T0, Option<NonZeroU64>)>() as u64;
  out[24] = offset_of!(c0::T1, f4) as u64;
  out[25] = size_of::<D>() as u64;
  out[26] = align_of::<D>() as u64;
  out[27] = drops(c0::d1);
  out[28] = size_of::<c1::T0>() as u64;
  out[29] = align_of::<c1::T0>() as u64;
  out[30] = size_of::<Option<c1::T0>>() as u64;
  out[31] = size_of::<Option<Option<c1::T0>>>() as u64;
  out[32] = drops(c1::d0);
  out[33] = size_of::<c1::T1>() as u64;
  out[34] = align_of::<c1::T1>() as u64;
  out[35] = size_of::<Option<c1::T1>>() as u64;
  out[36] = size_of::<Option<Option<c1::T1>>>() as u64;
  out[37] = c1::v1_0();
  out[38] = drops(c1::d1_0);
  out[39] = size_of::<c1::T2>() as u64;
  out[40] = align_of::<c1::T2>() as u64;
  out[41] = size_of::<Option<c1::T2>>() as u64;
  out[42] = size_of::<Option<Option<c1::T2>>>() as u64;
  out[43] = drops(c1::d2);
  out[44] = size_of::<c2::T0>() as u64;
  out[45] = align_of::<c2::T0>() as u64;
  out[46] = size_of::<Option<c2::T0>>() as u64;
  out[47] = size_of::<Option<Option<c2::T0>>>() as u64;
  out[48] = c2::v0_0();
  out[49] = drops(c2::d0_0);
  out[50] = c2::v0_1();
  out[51] = drops(c2::d0_1);
  out[52] = size_of::<c2::T1>() as u64;
  out[53] = align_of::<c2::T1>() as u64;
  out[54] = size_of::<Option<c2::T1>>() as u64;
  out[55] = size_of::<Option<Option<c2::T1>>>() as u64;
  out[56] = c2::v1_0();
  out[57] = drops(c2::d1_0);
  out[58] = c2::v1_1();
  out[59] = drops(c2::d1_1);
  out[60] = c2::v1_2();
  out[61] = drops(c2::d1_2);
  out[62] = c2::v1_3();
  out[63] = drops(c2::d1_3);
  out[64] = c2::v1_4();
  out[65] = drops(c2::d1_4);
  out[66] = size_of::<c2::T2>() as u64;
  out[67] = align_of::<c2::T2>() as u64;
  out[68] = size_of::<Option<c2::T2>>() as u64;
  out[69] = size_of::<Option<Option<c2::T2>>>() as u64;
  out[70] = offset_of!(c2::T2, f0) as u64;
  out[71] = size_of::<&'static u8>() as u64;
  out[72] = align_of::<&'static u8>() as u64;
  out[73] = offset_of!(c2::T2, f1) as u64;
  out[74] = size_of::<D>() as u64;
  out[75] = align_of::<D>() as u64;
  out[76] = drops(c2::d2);
  out[77] = size_of::<c2::T3>() as u64;
  out[78] = align_of::<c2::T3>() as u64;
  out[79] = size_of::<Option<c2::T3>>() as u64;
  out[80] = size_of::<Option<Option<c2::T3>>>() as u64;
  out[81] = c2::v3_0();
  out[82] = drops(c2::d3_0);
  out[83] = c2::v3_1();
  out[84] = drops(c2::d3_1);
  out[85] = c2::v3_2();
  out[86] = drops(c2::d3_2);
  out[87] = size_of::<c2::T4>() as u64;
  out[88] = align_of::<c2::T4>() as u64;
  out[89] = size_of::<Option<c2::T4>>() as u64;
  out[90] = size_of::<Option<Option<c2::T4>>>() as u64;
  out[91] = c2::v4_0();
  out[92] = drops(c2::d4_0);
  out[93] = c2::T4::V0 as i64 as u64;
  out[94] = c2::v4_1();
  out[95] = drops(c2::d4_1);
  out[96] = c2::T4::V1 as i64 as u64;
  out[97] = c2::v4_2();
  out[98] = drops(c2::d4_2);
  out[99] = c2::T4::V2 as i64 as u64;
  out[100] = c2::v4_3();
  out[101] = drops(c2::d4_3);
  out[102] = c2::T4::V3 as i64 as u64;
  out[103] = size_of::<c3::T0>() as u64;
  out[104] = align_of::<c3::T0>() as u64;
  out[105] = size_of::<Option<c3::T0>>() as u64;
  out[106] = size_of::<Option<Option<c3::T0>>>() as u64;
  out[107] = offset_of!(c3::T0, f0) as u64;
  out[108] = size_of::<((D, fn(), D), Option<u8>, NonZeroU8, u128)>() as u64;
  out[109] = align_of::<((D, fn(), D), Option<u8>, NonZeroU8, u128)>() as u64;
  out[110] = offset_of!(c3::T0, f1) as u64;
  out[111] = size_of::<i16>() as u64;
  out[112] = align_of::<i16>() as u64;
  out[113] = offset_of!(c3::T0, f2) as u64;
  out[114] = size_of::<u128>() as u64;
  out[115] = align_of::<u128>() as u64;
  out[116] = offset_of!(c3::T0, f3) as u64;
  out[117] = size_of::<&'static u8>() as u64;
  out[118] = align_of::<&'static u8>() as u64;
  out[119] = drops(c3::d0);
  out[120] = size_of::<c4::T0>() as u64;
  out[121] = align_of::<c4::T0>() as u64;
  out[122] = size_of::<Option<c4::T0>>() as u64;
  out[123] = size_of::<Option<Option<c4::T0>>>() as u64;
  out[124] = offset_of!(c4::T0, f0) as u64;
  out[125] = size_of::<((), (D, i8), i16, bool)>() as u64;
  out[126] = align_of::<((), (D, i8), i16, bool)>() as u64;
  out[127] = offset_of!(c4::T0, f1) as u64;
  out[128] = size_of::<fn()>() as u64;
  out[129] = align_of::<fn()>() as u64;
  out[130] = offset_of!(c4::T0, f2) as u64;
  out[131] = size_of::<fn()>() as u64;
  out[132] = align_of::<fn()>() as u64;
  out[133] = offset_of!(c4::T0, f3) as u64;
  out[134] = size_of::<()>() as u64;
  out[135] = align_of::<()>() as u64;
  out[136] = offset_of!(c4::T0, f4) as u64;
  out[137] = size_of::<NonZeroU64>() as u64;
  out[138] = align_of::<NonZeroU64>() as u64;
  out[139] = drops(c4::d0);
  out[140] = size_of::<c4::T1>() as u64;
  out[141] = align_of::<c4::T1>() as u64;
  out[142] = size_of::<Option<c4::T1>>() as u64;
  out[143] = size_of::<Option<Option<c4::T1>>>() as u64;
  out[144] = c4::v1_0();
  out[145] = drops(c4::d1_0);
  out[146] = c4::v1_2();
  out[147] = drops(c4::d1_2);
  out[148] = c4::v1_3();
  out[149] = drops(c4::d1_3);
  out[150] = c4::v1_4();
  out[151] = drops(c4::d1_4);
  out[152] = c4::v1_5();
  out[153] = drops(c4::d1_5);
  out[154] = size_of::<c4::T2>() as u64;
  out[155] = align_of::<c4::T2>() as u64;
  out[156] = size_of::<Option<c4::T2>>() as u64;
  out[157] = size_of::<Option<Option<c4::T2>>>() as u64;
  out[158] = offset_of!(c4::T2, f0) as u64;
  out[159] = size_of::<()>() as u64;
  out[160] = align_of::<()>() as u64;
  out[161] = offset_of!(c4::T2, f1) as u64;
  out[162] = size_of::<[c4::T0; 4]>() as u64;
  out[163] = align_of::<[c4::T0; 4]>() as u64;
  out[164] = offset_of!(c4::T2, f2) as u64;
  out[165] = size_of::<Option<D>>() as u64;
  out[166] = align_of::<Option<D>>() as u64;
  out[167] = offset_of!(c4::T2, f3) as u64;
  out[168] = size_of::<Option<[i8; 0]>>() as u64;
  out[169] = align_of::<Option<[i8; 0]>>() as u64;
  out[170] = offset_of!(c4::T2, f4) as u64;
  out[171] = size_of::<Box<NonZeroU8>>() as u64;
  out[172] = align_of::<Box<NonZeroU8>>() as u64;
  out[173] = drops(c4::d2);
  out[174] = size_of::<c4::T3>() as u64;
  out[175] = align_of::<c4::T3>() as u64;
  out[176] = size_of::<Option<c4::T3>>() as u64;
  out[177] = size_of::<Option<Option<c4::T3>>>() as u64;
  out[178] = drops(c4::d3);
  out[179] = size_of::<c5::T0>() as u64;
  out[180] = align_of::<c5::T0>() as u64;
  out[181] = size_of::<Option<c5::T0>>() as u64;
  out[182] = size_of::<Option<Option<c5::T0>>>() as u64;
  out[183] = c5::v0_0();
  out[184] = drops(c5::d0_0);
  out[185] = c5::T0::V0 as i64 as u64;
  out[186] = c5::v0_1();
  out[187] = drops(c5::d0_1);
  out[188] = c5::T0::V1 as i64 as u64;
  out[189] = c5::v0_2();
  out[190] = drops(c5::d0_2);
  out[191] = c5::T0::V2 as i64 as u64;
  out[192] = size_of::<c5::T1>() as u64;
  out[193] = align_of::<c5::T1>() as u64;
  out[194] = size_of::<Option<c5::T1>>() as u64;
  out[195] = size_of::<Option<Option<c5::T1>>>() as u64;
  out[196] = offset_of!(c5::T1, f0) as u64;
  out[197] = size_of::<c5::T0>() as u64;
  out[198] = align_of::<c5::T0>() as u64;
  out[199] = offset_of!(c5::T1, f1) as u64;
  out[200] = size_of::<[u8; 3]>() as u64;
  out[201] = align_of::<[u8; 3]>() as u64;
  out[202] = drops(c5::d1);
  out[203] = size_of::<c5::T2>() as u64;
  out[204] = align_of::<c5::T2>() as u64;
  out[205] = size_of::<Option<c5::T2>>() as u64;
  out[206] = size_of::<Option<Option<c5::T2>>>() as u64;
  out[207] = offset_of!(c5::T2, f0) as u64;
  out[208] = size_of::<c5::T1>() as u64;
  out[209] = align_of::<c5::T1>() as u64;
  out[210] = offset_of!(c5::T2, f1) as u64;
  out[211] = size_of::<u16>() as u64;
  out[212] = align_of::<u16>() as u64;
  out[213] = offset_of!(c5::T2, f2) as u64;
  out[214] = size_of::<Option<c5::T1>>() as u64;
  out[215] = align_of::<Option<c5::T1>>() as u64;
  out[216] = offset_of!(c5::T2, f3) as u64;
  out[217] = size_of::<(Box<char>, D)>() as u64;
  out[218] = align_of::<(Box<char>, D)>() as u64;
  out[219] = drops(c5::d2);
  out[220] = size_of::<c5::T3>() as u64;
  out[221] = align_of::<c5::T3>() as u64;
  out[222] = size_of::<Option<c5::T3>>() as u64;
  out[223] = size_of::<Option<Option<c5::T3>>>() as u64;
  out[224] = offset_of!(c5::T3, f0) as u64;
  out[225] = size_of::<c5::T0>() as u64;
  out[226] = align_of::<c5::T0>() as u64;
  out[227] = offset_of!(c5::T3, f1) as u64;
  out[228] = size_of::<NonZeroU16>() as u64;
  out[229] = align_of::<NonZeroU16>() as u64;
  out[230] = drops(c5::d3);
  out[231] = size_of::<c5::T4>() as u64;
  out[232] = align_of::<c5::T4>() as u64;
  out[233] = size_of::<Option<c5::T4>>() as u64;
  out[234] = size_of::<Option<Option<c5::T4>>>() as u64;
  out[235] = c5::v4_1();
  out[236] = drops(c5::d4_1);
  out[237] = c5::v4_2();
  out[238] = drops(c5::d4_2);
  out[239] = size_of::<c6::T0>() as u64;
  out[240] = align_of::<c6::T0>() as u64;
  out[241] = size_of::<Option<c6::T0>>() as u64;
  out[242] = size_of::<Option<Option<c6::T0>>>() as u64;
  out[243] = c6::v0_0();
  out[244] = drops(c6::d0_0);
  out[245] = c6::T0::V0 as i64 as u64;
  out[246] = c6::v0_1();
  out[247] = drops(c6::d0_1);
  out[248] = c6::T0::V1 as i64 as u64;
  out[249] = c6::v0_2();
  out[250] = drops(c6::d0_2);
  out[251] = c6::T0::V2 as i64 as u64;
  out[252] = c6::v0_3();
  out[253] = drops(c6::d0_3);
  out[254] = c6::T0::V3 as i64 as u64;
  out[255] = c6::v0_4();
  out[256] = drops(c6::d0_4);
  out[257] = c6::T0::V4 as i64 as u64;
  out[258] = size_of::<c7::T0>() as u64;
  out[259] = align_of::<c7::T0>() as u64;
  out[260] = size_of::<Option<c7::T0>>() as u64;
  out[261] = size_of::<Option<Option<c7::T0>>>() as u64;
  out[262] = offset_of!(c7::T0, f0) as u64;
  out[263] = size_of::<(Box<D>, fn(), D, NonZeroU64)>() as u64;
  out[264] = align_of::<(Box<D>, fn(), D, NonZeroU64)>() as u64;
  out[265] = offset_of!(c7::T0, f1) as u64;
  out[266] = size_of::<u32>() as u64;
  out[267] = align_of::<u32>() as u64;
  out[268] = offset_of!(c7::T0, f2) as u64;
  out[269] = size_of::<u16>() as u64;
  out[270] = align_of::<u16>() as u64;
  out[271] = drops(c7::d0);
  out[272] = size_of::<c7::T1>() as u64;
  out[273] = align_of::<c7::T1>() as u64;
  out[274] = size_of::<Option<c7::T1>>() as u64;
  out[275] = size_of::<Option<Option<c7::T1>>>() as u64;
  out[276] = offset_of!(c7::T1, f0) as u64;
  out[277] = size_of::<Option<&'static str>>() as u64;
  out[278] = align_of::<Option<&'static str>>() as u64;
  out[279] = offset_of!(c7::T1, f1) as u64;
  out[280] = size_of::<i16>() as u64;
  out[281] = align_of::<i16>() as u64;
  out[282] = drops(c7::d1);
  out[283] = size_of::<c7::T2>() as u64;
  out[284] = align_of::<c7::T2>() as u64;
  out[285] = size_of::<Option<c7::T2>>() as u64;
  out[286] = size_of::<Option<Option<c7::T2>>>() as u64;
  out[287] = drops(c7::d2);
  out[288] = size_of::<c8::T0>() as u64;
  out[289] = align_of::<c8::T0>() as u64;
  out[290] = size_of::<Option<c8::T0>>() as u64;
  out[291] = size_of::<Option<Option<c8::T0>>>() as u64;
  out[292] = c8::v0_0();
  out[293] = drops(c8::d0_0);
  out[294] = c8::T0::V0 as i64 as u64;
  out[295] = c8::v0_1();
  out[296] = drops(c8::d0_1);
  out[297] = c8::T0::V1 as i64 as u64;
  out[298] = c8::v0_2();
  out[299] = drops(c8::d0_2);
  out[300] = c8::T0::V2 as i64 as u64;
  out[301] = size_of::<c9::T0>() as u64;
  out[302] = align_of::<c9::T0>() as u64;
  out[303] = size_of::<Option<c9::T0>>() as u64;
  out[304] = size_of::<Option<Option<c9::T0>>>() as u64;
  out[305] = offset_of!(c9::T0, f0) as u64;
  out[306] = size_of::<D>() as u64;
  out[307] = align_of::<D>() as u64;
  out[308] = offset_of!(c9::T0, f1) as u64;
  out[309] = size_of::<(Option<D>, [D; 2], D)>() as u64;
  out[310] = align_of::<(Option<D>, [D; 2], D)>() as u64;
  out[311] = offset_of!(c9::T0, f2) as u64;
  out[312] = size_of::<[Option<D>; 3]>() as u64;
  out[313] = align_of::<[Option<D>; 3]>() as u64;
  out[314] = drops(c9::d0);
  out[315] = size_of::<c9::T1>() as u64;
  out[316] = align_of::<c9::T1>() as u64;
  out[317] = size_of::<Option<c9::T1>>() as u64;
  out[318] = size_of::<Option<Option<c9::T1>>>() as u64;
  out[319] = c9::v1_0();
  out[320] = drops(c9::d1_0);
  out[321] = c9::v1_1();
  out[322] = drops(c9::d1_1);
  out[323] = c9::v1_2();
  out[324] = drops(c9::d1_2);
  out[325] = c9::v1_3();
  out[326] = drops(c9::d1_3);
  out[327] = size_of::<c9::T2>() as u64;
  out[328] = align_of::<c9::T2>() as u64;
  out[329] = size_of::<Option<c9::T2>>() as u64;
  out[330] = size_of::<Option<Option<c9::T2>>>() as u64;
  out[331] = drops(c9::d2);
  out[332] = size_of::<c9::T3>() as u64;
  out[333] = align_of::<c9::T3>() as u64;
  out[334] = size_of::<Option<c9::T3>>() as u64;
  out[335] = size_of::<Option<Option<c9::T3>>>() as u64;
  out[336] = c9::v3_0();
  out[337] = drops(c9::d3_0);
  out[338] = c9::v3_1();
  out[339] = drops(c9::d3_1);
  out[340] = c9::v3_2();
  out[341] = drops(c9::d3_2);
  out[342] = c9::v3_3();
  out[343] = drops(c9::d3_3);
  out[344] = size_of::<c9::T4>() as u64;
  out[345] = align_of::<c9::T4>() as u64;
  out[346] = size_of::<Option<c9::T4>>() as u64;
  out[347] = size_of::<Option<Option<c9::T4>>>() as u64;
  out[348] = drops(c9::d4);
  out[349] = size_of::<c10::T0>() as u64;
  out[350] = align_of::<c10::T0>() as u64;
  out[351] = size_of::<Option<c10::T0>>() as u64;
  out[352] = size_of::<Option<Option<c10::T0>>>() as u64;
  out[353] = offset_of!(c10::T0, f0) as u64;
  out[354] = size_of::<NonZeroU64>() as u64;
  out[355] = align_of::<NonZeroU64>() as u64;
  out[356] = offset_of!(c10::T0, f1) as u64;
  out[357] = size_of::<(Option<&'static u8>, u64)>() as u64;
  out[358] = align_of::<(Option<&'static u8>, u64)>() as u64;
  out[359] = offset_of!(c10::T0, f2) as u64;
  out[360] = size_of::<u8>() as u64;
  out[361] = align_of::<u8>() as u64;
  out[362] = offset_of!(c10::T0, f3) as u64;
  out[363] = size_of::<char>() as u64;
  out[364] = align_of::<char>() as u64;
  out[365] = drops(c10::d0);
  out[366] = size_of::<c11::T0>() as u64;
  out[367] = align_of::<c11::T0>() as u64;
  out[368] = size_of::<Option<c11::T0>>() as u64;
  out[369] = size_of::<Option<Option<c11::T0>>>() as u64;
  out[370] = offset_of!(c11::T0, f0) as u64;
  out[371] = size_of::<fn()>() as u64;
  out[372] = align_of::<fn()>() as u64;
  out[373] = offset_of!(c11::T0, f1) as u64;
  out[374] = size_of::<[[u16; 0]; 0]>() as u64;
  out[375] = align_of::<[[u16; 0]; 0]>() as u64;
  out[376] = offset_of!(c11::T0, f2) as u64;
  out[377] = size_of::<Option<D>>() as u64;
  out[378] = align_of::<Option<D>>() as u64;
  out[379] = drops(c11::d0);
}
