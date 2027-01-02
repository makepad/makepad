// Turbofish on enum variants, structs, and type aliases with defaulted type
// parameters must fill in omitted defaults instead of rejecting or leaving
// trailing parameters unsubstituted.

#[derive(Debug, PartialEq, Eq)]
enum Choice<T, E = &'static str> {
    Ok(T),
    Err(E),
}

#[derive(Debug, PartialEq, Eq)]
struct Tagged<T, Tag = u8> {
    value: T,
    tag: Tag,
}

#[derive(Debug, PartialEq, Eq)]
struct WithLifetime<'a, Tag = u8> {
    label: &'a str,
    tag: Tag,
}

type DefaultChoice<T, E = i32> = Choice<T, E>;

#[test]
fn turbofish_fills_defaulted_type_parameters() {
    let a = Choice::<u32>::Ok(7);
    let b = Choice::<u32>::Err("nope");
    let c = DefaultChoice::<&str>::Ok("hi");
    let d = DefaultChoice::<&str>::Err(-1);
    let s = Tagged::<u32> { value: 42, tag: 3u8 };
    // Without explicit type arguments (or with lifetime-only arguments), defaults are not forced.
    let inferred_enum: Choice<u32, i32> = Choice::Ok(9);
    let inferred_struct: WithLifetime<'_, u16> = WithLifetime::<'_> { label: "ok", tag: 5 };
    assert_eq!(a, Choice::Ok(7));
    assert_eq!(b, Choice::Err("nope"));
    assert_eq!(c, Choice::Ok("hi"));
    assert_eq!(d, Choice::Err(-1));
    assert_eq!(s, Tagged { value: 42, tag: 3 });
    assert_eq!(inferred_enum, Choice::Ok(9));
    assert_eq!(inferred_struct, WithLifetime { label: "ok", tag: 5u16 });
}
