// std::any::type_name as rustc prints it: items in a fn body under that fn, methods through
// their impl's self type, closures as `fn::{{closure}}` per nesting level, `dyn Fn(A) -> R`
// sugar, and type arguments that are their parameter's default left out as rustc's printer leaves
// them (std-internal module paths like alloc::vec are the std's own layout: not tested here)
use std::any::{type_name, type_name_of_val};
trait T {}
struct S<A>(A);
struct Bar<A>(A);
impl<A> Bar<A> {
    fn foo() -> &'static str {
        fn f() {}
        type_name_of_val(&f)
    }
}
fn ret_closure() -> impl Fn(u8) { |_x| {} }

#[test]
fn paths() {
    struct L;
    let c = || 1;
    let d = || { let e = || 2; e };
    let mut v = Vec::new();
    v.push(type_name::<L>().to_string());
    v.push(type_name_of_val(&c).to_string());
    v.push(type_name_of_val(&d()).to_string());
    v.push(type_name::<S<u8>>().to_string());
    v.push(type_name::<Option<fn(u8) -> u16>>().to_string());
    v.push(type_name_of_val(&ret_closure()).to_string());
    v.push(type_name_of_val(&paths).to_string());
    v.push(Bar::<u8>::foo().to_string());
    let base = module_path!();
    let want: Vec<String> = [
        "{m}::paths::L", "{m}::paths::{{closure}}", "{m}::paths::{{closure}}::{{closure}}", "{m}::S<u8>",
        "core::option::Option<fn(u8) -> u16>", "{m}::ret_closure::{{closure}}", "{m}::paths", "{m}::Bar<_>::foo::f",
    ].iter().map(|x| x.replace("{m}", base)).collect();
    assert_eq!(v, want);
    let fnty = type_name::<dyn FnMut() -> bool>();
    assert!(fnty.starts_with("dyn core::ops::") && fnty.ends_with("FnMut() -> bool"), "{}", fnty);
}

struct D<T, U = u8, V = (T, U)>(T, U, V);

#[test]
fn defaults_left_out() {
    let base = module_path!();
    // only trailing arguments equal to their default (given the ones before them) go
    assert_eq!(type_name::<D<u16>>(), format!("{base}::D<u16>"));
    assert_eq!(type_name::<D<u16, u32>>(), format!("{base}::D<u16, u32>"));
    assert_eq!(type_name::<D<u16, u8, (u16, u32)>>(), format!("{base}::D<u16, u8, (u16, u32)>"));
    assert_eq!(type_name::<D<u16, u32, (u16, u8)>>(), format!("{base}::D<u16, u32, (u16, u8)>"));
    let map = type_name::<std::collections::HashMap<u8, u16>>();
    assert!(map.ends_with("::HashMap<u8, u16>"), "{}", map);
}

struct G<A, B = u8>(A, B);
enum E<A> { V(A) }
trait Plain {
    fn m() {}
    fn own<V, const N: usize>() {}
    fn apit(_: impl Copy) {}
}
trait Gen<A, B = u8, C = Self> {
    fn m() {}
    fn own<V>() {}
}
trait Len<const N: usize = 3> { fn m() {} }
impl<T> Plain for G<T> {}
impl Plain for u32 {}
impl Plain for [u8] {}
impl Gen<u16> for u32 {}
impl Gen<u16, u16> for u32 {}
impl Gen<u16, u8, i8> for u32 {}
impl Len for u32 {}
impl Len<4> for u32 {}
impl<A, B> G<A, B> {
    fn assoc() {}
    fn own<V, const N: usize>() {}
}
mod away { impl super::G<u8> { pub fn far() {} } }
fn free<V, const N: usize>() {}
fn of_item<A: Copy>(_: A, f: impl Fn(A)) -> &'static str { type_name_of_val(&f) }

// `#[relax_api]` keys an op by its fn item's name: the loader's rustc and Relax must print one
#[test]
fn fn_items() {
    let base = module_path!();
    let is = |name: &str, want: &str| assert_eq!(name, want.replace("{m}", base));
    is(type_name_of_val(&<G<u16> as Plain>::m), "<{m}::G<u16> as {m}::Plain>::m");
    is(type_name_of_val(&<[u8] as Plain>::m), "<[u8] as {m}::Plain>::m");
    is(type_name_of_val(&<u32 as Plain>::own::<G<u8>, 7>), "<u32 as {m}::Plain>::own<{m}::G<u8>, 7>");
    is(of_item(1u8, <u32 as Plain>::apit), "<u32 as {m}::Plain>::apit<u8>");
    // the trait's trailing defaulted arguments go, the method's own stay
    is(type_name_of_val(&<u32 as Gen<u16>>::m), "<u32 as {m}::Gen<u16>>::m");
    is(type_name_of_val(&<u32 as Gen<u16>>::own::<u8>), "<u32 as {m}::Gen<u16>>::own<u8>");
    is(type_name_of_val(&<u32 as Gen<u16, u16>>::own::<u8>), "<u32 as {m}::Gen<u16, u16>>::own<u8>");
    is(type_name_of_val(&<u32 as Gen<u16, u8, i8>>::m), "<u32 as {m}::Gen<u16, u8, i8>>::m");
    is(type_name_of_val(&<u32 as Len>::m), "<u32 as {m}::Len>::m");
    is(type_name_of_val(&<u32 as Len<4>>::m), "<u32 as {m}::Len<4>>::m");
    is(type_name_of_val(&<u32 as Default>::default), "<u32 as core::default::Default>::default");
    is(type_name_of_val(&u32::default), "<u32 as core::default::Default>::default");
    is(type_name_of_val(&<u8 as PartialEq>::eq), "<u8 as core::cmp::PartialEq>::eq");
    is(type_name_of_val(&<u8 as Into<u16>>::into), "<u8 as core::convert::Into<u16>>::into");
    is(type_name_of_val(&G::<u16>::assoc), "{m}::G<u16>::assoc");
    is(type_name_of_val(&G::<u16, u32>::own::<i8, 2>), "{m}::G<u16, u32>::own<i8, 2>");
    is(type_name_of_val(&G::<u8>::far), "{m}::away::<impl {m}::G<u8>>::far");
    is(type_name_of_val(&free::<u8, 3>), "{m}::free<u8, 3>");
    is(type_name_of_val(&G::<u16, u8>), "{m}::G<u16>::{{constructor}}");
    is(type_name_of_val(&E::<u8>::V), "{m}::E<u8>::V::{{constructor}}");
}
