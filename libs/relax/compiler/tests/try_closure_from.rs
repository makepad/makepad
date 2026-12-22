// `?` in a closure without a declared return type: each `?` adds an `E: From<error>` obligation for the closure's
// error type E (rustc), the `?`s never equate their error types. makepad-motion-draw compile_inline:
// `eval(vm, &object)?.as_object().ok_or("..")?` (String, then &str) with E = String known only after the closure,
// from `match result { Err(error) => Some(error), .. }` -> Option<String>. "| " lines equal rustc's.
fn eval(ok: bool) -> Result<u32, String> {
    if ok { Ok(7) } else { Err("eval failed".to_string()) }
}

fn run(ok: bool, some: bool) -> Option<String> {
    let f = || {
        let v = eval(ok)?;
        let w = if some { Some(v + 1) } else { None }.ok_or("no value")?;
        let _ = w;
        Ok(())
    };
    let result = f();
    match result {
        Err(error) => Some(error),
        Ok(()) => None,
    }
}

fn first_str_then_string(k: u32) -> Result<u32, String> {
    let g = |k: u32| {
        let a = if k > 0 { Some(k) } else { None }.ok_or("zero")?;
        let b = if k < 10 { Ok(a * 2) } else { Err(format!("{} too big", k)) }?;
        Ok(b)
    };
    g(k)
}

#[test]
fn a01_closure_from() {
    println!("| {:?} {:?} {:?}", run(true, true), run(false, true), run(true, false));
    println!("| {:?} {:?} {:?}", first_str_then_string(3), first_str_then_string(0), first_str_then_string(12));
}

struct Small(u32);
#[derive(Debug, PartialEq)]
struct Larger(u64);

impl From<Small> for Larger {
    fn from(x: Small) -> Self { Larger(x.0 as u64 + 100) }
}

fn widen(first: Option<u32>, next: Result<u32, Small>) -> Result<u64, Larger> {
    let n = first.ok_or(Small(3))?;
    Ok(n as u64 + next? as u64)
}

#[test]
fn a02_different_success_and_error_types() {
    assert_eq!(widen(None, Ok(2)), Err(Larger(103)));
    assert_eq!(widen(Some(1), Err(Small(8))), Err(Larger(108)));
    assert_eq!(widen(Some(1), Ok(2)), Ok(3));
    let mut opt = Some(String::from("moved"));
    opt.as_mut().unwrap().push('!');
    let old = opt.take();
    assert!(opt.is_none());
    assert_eq!(old.as_ref().unwrap(), "moved!");
    let mut result: Result<usize, String> = Err(old.unwrap());
    result.as_mut().err().unwrap().push('?');
    assert_eq!(result.err().unwrap(), "moved!?");
}

#[test]
fn literal_returns_and_residuals_stay_in_the_closure() {
    fn run(n: Option<i32>, y: Option<i32>) -> Option<i32> {
        let addon = 7;
        let x = n.and_then(|v| {
            if v == 0 { return Some(addon); }
            Some(v + y?)
        });
        let result = x.map(|v| if v < 0 { return 1 } else { v * 3 });
        Some(result.unwrap_or_else(|| 12) + 1)
    }
    assert_eq!(run(Some(0), None), Some(22));
    assert_eq!(run(Some(1), None), Some(13));
    assert_eq!(run(Some(1), Some(-3)), Some(2));
    assert_eq!(run(Some(2), Some(3)), Some(16));
    let input: Result<u16, u8> = Err(6);
    let mut visits = 0;
    let r = input.map(|v| { visits += 100; v as u64 })
        .map_err(|e| { visits += 1; e as u32 + 3 });
    assert_eq!((r, visits), (Err(9), 1));
}

#[test]
fn predicates_stop_after_the_matching_item() {
    let v = [2, 4, 5, 6, 8, 9];
    let mut it = v.iter();
    let mut count = 0;
    assert!(!it.all(|&x| { count += 1; x % 2 == 0 }));
    assert_eq!(count, 3);
    assert_eq!(it.next(), Some(&6));
    assert!(it.any(|&x| x == 8));
    assert_eq!(it.next(), Some(&9));
    assert!(!it.any(|_| true));
    assert!(it.all(|_| false));
    let mut it = v.iter();
    assert_eq!(it.find(|&&x| x == 5), Some(&5));
    assert_eq!(it.position(|&x| x == 8), Some(1));
    assert_eq!(it.next(), Some(&9));
    let mut moved = 0;
    let total = v.iter().fold(10, move |n, &x| {
        moved += 1;
        n + moved + x
    });
    assert_eq!(total, 65);
    assert_eq!(moved, 0);
}

#[test]
fn closure_drop_scopes_and_unwind() {
    use std::cell::RefCell;
    use std::panic::{catch_unwind, AssertUnwindSafe};
    struct Log<'a>(&'a RefCell<Vec<u8>>, u8);
    impl Drop for Log<'_> {
        fn drop(&mut self) { self.0.borrow_mut().push(self.1); }
    }
    let log = RefCell::new(Vec::new());
    let panic = catch_unwind(AssertUnwindSafe(|| {
        let outer = Log(&log, 1);
        let x = Some(Log(&log, 2));
        let _ = x.map(|n| {
            let _inner = Log(&log, 3);
            assert!(n.1 < 2);
            1
        });
        drop(outer);
    }));
    assert!(panic.is_err());
    assert_eq!(log.take(), vec![3, 2, 1]);
    let x = None::<u8>;
    let owned = Log(&log, 4);
    let _ = x.map(move |_| drop(owned));
    assert_eq!(log.take(), vec![4]);
    let x = Some((Log(&log, 5), Log(&log, 6)));
    let out = x.map(|(first, _)| first);
    assert_eq!(log.take(), vec![6]);
    drop(out);
    assert_eq!(log.take(), vec![5]);
}

#[test]
fn user_combinators_keep_their_own_behavior() {
    struct Custom;
    impl Custom {
        fn map(self, f: impl FnOnce(u32) -> u32) -> u32 { f(8) + 1 }
    }
    impl Iterator for Custom {
        type Item = u32;
        fn next(&mut self) -> Option<u32> { None }
        fn any<F: FnMut(u32) -> bool>(&mut self, mut f: F) -> bool { f(7) }
    }
    assert_eq!(Custom.map(|x| x * 2), 17);
    assert!(Custom.any(|x| x == 7));
    let named = |x: u32| x + 1;
    assert_eq!(Some(3).map(named), Some(4));
}
