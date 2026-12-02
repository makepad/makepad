//! A fn's return type holds a return-position `impl Trait` beside a type that needs
//! normalizing: a type alias whose const argument is an expression (`TmN<{ DEG + 1 }>`
//! is `TmN<11>`) or a projection (`<u8 as Tr>::A` is `u32`). The return place has the
//! declared output with those normalized and the opaque type kept, as rustc's liberated
//! signature after writeback. Found in the synced solidcore kernel's tests.
pub const DEG: usize = 10;

pub struct TmN<const N: usize> {
    c: [f64; N],
}

pub type Tm = TmN<{ DEG + 1 }>;

impl<const N: usize> TmN<N> {
    fn from_poly(p: &[f64]) -> Self {
        let mut c = [0.0; N];
        for (slot, x) in c.iter_mut().zip(p) {
            *slot = *x;
        }
        TmN { c }
    }
}

fn poly(p: &[f64]) -> (Tm, impl Fn(f64) -> f64 + '_) {
    let tm = Tm::from_poly(p);
    let f = move |t: f64| p.iter().rev().fold(0.0, |acc, &c| acc * t + c);
    (tm, f)
}

fn first(p: &[f64]) -> (TmN<{ DEG + 1 }>, usize) {
    (TmN::from_poly(p), p.len())
}

pub trait Tr {
    type A;
}

impl Tr for u8 {
    type A = u32;
}

/// A projection beside the `impl Trait` normalizes the same way.
fn projected(x: u32) -> (<u8 as Tr>::A, impl Fn() -> u32) {
    (x, move || x + 1)
}

#[test]
fn an_alias_with_a_const_expression_beside_an_impl_trait_return() {
    let p = [1.0, 2.0, 3.0];
    let (tm, f) = poly(&p);
    assert_eq!(tm.c.len(), DEG + 1, "the alias is TmN<11>");
    assert_eq!(&tm.c[..3], &p[..], "the model holds the coefficients");
    assert_eq!(f(2.0), 17.0, "the closure evaluates 1 + 2t + 3t^2 at 2");
    let (tm, n) = first(&p);
    assert_eq!((tm.c.len(), n), (11, 3), "the bare const expression in a tuple");
    let (a, g) = projected(3);
    assert_eq!((a, g()), (3, 4), "the projection is u32 and the closure adds one");
}
