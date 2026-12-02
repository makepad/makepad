//! The hint attributes leave their items as written, wherever rustc takes an attribute macro,
//! and `assume` of a true condition does nothing. What the arguments accept and refuse is
//! relax-base's `hints` tests (the attributes call the same parser).

use relax_api as relax;
use std::sync::atomic::{AtomicU32, Ordering};

#[relax_api::runtime_const]
static SCALE: AtomicU32 = AtomicU32::new(3);

trait Area {
    #[relax::devirt]
    fn area(&self) -> u32;
    #[relax::cold_stub]
    fn doubled(&self) -> u32 {
        self.area() * 2
    }
}

struct Square(u32);

impl Area for Square {
    #[relax::pure]
    #[relax::no_alias]
    fn area(&self) -> u32 {
        self.0 * self.0
    }
}

#[relax_api::relax_api]
impl Square {
    // a hint inside a marked impl is no op mark: taken for one, this generic fn would be refused,
    // and the attribute stripped before it could check its arguments
    #[relax_api::devirt]
    pub fn map<T>(&self, f: impl Fn(u32) -> T) -> T {
        f(self.0)
    }
}

#[relax_api::devirt]
fn total(shapes: &[Box<dyn Area>]) -> u32 {
    shapes.iter().map(|s| s.area()).sum()
}

#[relax::simd(fast)]
fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(a, b)| a * b).sum()
}

#[relax_api::simd_fast]
#[relax_api::hot_loop]
fn sum(a: &[f32]) -> f32 {
    a.iter().sum()
}

#[relax_api::pure]
const fn square(x: u32) -> u32 {
    x * x
}

#[relax::specialize(0, 1)]
fn scaled<const N: u32>(x: u32, y: u32) -> u32 {
    (x + y) * N
}

#[relax_api::hint::escape_free]
fn joined(words: &[&str]) -> usize {
    words.concat().len()
}

#[relax_api::cold_stub]
fn refused(x: u32) -> String {
    format!("refused {x}")
}

#[relax::relax_hint(devirt, simd(fast), pure, specialize(0), cold_stub, no_alias, escape_free, hot_loop)]
pub(crate) unsafe fn read<'a, T: Copy>(x: &'a T) -> T
where
    T: 'a,
{
    *x
}

#[test]
fn hinted_items_and_assume_behave_as_written() {
    const NINE: u32 = square(3);
    assert_eq!((NINE, square(4)), (9, 16), "pure on a const fn");
    let shapes: Vec<Box<dyn Area>> = vec![Box::new(Square(2)), Box::new(Square(3))];
    assert_eq!(total(&shapes), 13, "devirt");
    assert_eq!(Square(3).doubled(), 18, "hints on trait and impl methods");
    assert_eq!(Square(3).map(|x| x + 1), 4, "hint in a marked impl");
    assert_eq!(dot(&[1.0, 2.0], &[3.0, 4.0]), 11.0, "simd(fast)");
    assert_eq!(sum(&[1.0, 2.0, 3.0]), 6.0, "simd_fast, hot_loop");
    assert_eq!(scaled::<2>(1, 2), 6, "specialize");
    assert_eq!(joined(&["ab", "c"]), 3, "escape_free");
    assert_eq!(refused(7), "refused 7", "cold_stub");
    assert_eq!(unsafe { read(&5u8) }, 5, "relax_hint list");
    assert_eq!(SCALE.load(Ordering::Relaxed), 3, "runtime_const");
    const ASSUMED: () = relax_api::assume(true);
    let () = ASSUMED;
    relax::assume(total(&shapes) > 0);
    relax::hint::assume(true);
}
