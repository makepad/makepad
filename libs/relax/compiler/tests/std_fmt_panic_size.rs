// Differential file for tests/std/core_diff.sh. Keep embedded newlines visible on one line.
use std::fmt::{self, Write};
use std::panic;

struct Nested;

impl fmt::Debug for Nested {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let key = fmt::from_fn(|w| w.write_str("a\nb"));
        let value = fmt::from_fn(|w| {
            w.write_char('λ')?;
            w.write_char('\n')?;
            w.debug_tuple("").field(&-1i8).finish()
        });
        let map = fmt::from_fn(|w| w.debug_map().key(&key).value(&value).entry(&2, &3).finish_non_exhaustive());
        let set = fmt::from_fn(|w| w.debug_set().entry(&map).entry(&4).finish_non_exhaustive());
        let list = fmt::from_fn(|w| w.debug_list().entry(&set).finish_non_exhaustive());
        let tuple = fmt::from_fn(|w| w.debug_tuple("T").field(&list).field(&5).finish_non_exhaustive());
        f.debug_struct("S").field("data", &tuple).field("empty", &()).finish_non_exhaustive()
    }
}

#[test]
fn a01_builders() {
    for text in [format!("{Nested:?}"), format!("{Nested:#?}"), format!("{Nested:#X?}")] {
        println!("| {text:?}");
    }
    let fail = fmt::from_fn(|_| Err(fmt::Error));
    let list = fmt::from_fn(|w| w.debug_list().entry(&1).entry(&fail).entry(&3).finish());
    let mut out = String::new();
    assert!(write!(out, "{list:#?} suffix").is_err());
    assert_eq!(out, "[\n    1,\n");
}

#[test]
fn a02_arguments() {
    let n = std::hint::black_box(1234u64);
    let plain = format_args!("n={n} {}", -1i8);
    let formatted = format_args!("{n:+#012x}|{n}|{0:🦀^1$.2}|{n:#b}", "é中!", 5);
    assert_eq!(format_args!("literal").as_str(), Some("literal"));
    assert_eq!(plain.as_str(), None);
    assert_eq!(formatted.as_str(), None);
    println!("| {plain} {formatted} {plain}");
    for n in [0, 1, 10u128.pow(19), 10u128.pow(38) + 1, u128::MAX] {
        println!("| {n} {n:+042} {n:#034X} {n:#o} {n:.45e}");
    }
}

#[test]
fn a03_slice_panics() {
    let old = panic::take_hook();
    panic::set_hook(Box::new(|info| {
        println!("| hook {:?}", info.payload_as_str());
    }));
    let values = [1u8, 2];
    let i = std::hint::black_box(3);
    for k in 0..4 {
        let err = panic::catch_unwind(|| match k {
            0 => &values[i..],
            1 => &values[..i],
            2 => &values[i..1],
            _ => panic!("custom {i:04}"),
        }).unwrap_err();
        println!("| payload {:?}", err.downcast_ref::<String>());
    }
    panic::set_hook(old);
}
