// Mutually referencing associated constants broken by `fn() -> &'static Meta`
// closures (as in cyclic type descriptors like `Arc<T>` / `Weak<T>`): lowering
// must not eagerly evaluate constants referenced only inside nested closure
// bodies, or evaluation hits a false E0391 cycle.

struct Meta {
    name: &'static str,
    peer: fn() -> &'static Meta,
}

trait Described {
    const META: &'static Meta;
}

struct Strong<T>(core::marker::PhantomData<T>);
struct Weak<T>(core::marker::PhantomData<T>);

impl<T: Described> Described for Strong<T> {
    const META: &'static Meta = &Meta {
        name: "strong",
        peer: || <Weak<T> as Described>::META,
    };
}

impl<T: Described> Described for Weak<T> {
    const META: &'static Meta = &Meta {
        name: "weak",
        peer: || <Strong<T> as Described>::META,
    };
}

impl Described for u32 {
    const META: &'static Meta = &Meta {
        name: "u32",
        peer: || <u32 as Described>::META,
    };
}

static STRONG_META: &Meta = <Strong<u32> as Described>::META;

#[test]
fn mutually_referencing_const_closures_do_not_cycle() {
    assert_eq!(STRONG_META.name, "strong");
    let weak = (STRONG_META.peer)();
    assert_eq!(weak.name, "weak");
    let back = (weak.peer)();
    assert_eq!(back.name, "strong");
    assert!(core::ptr::eq(STRONG_META, back));
}
