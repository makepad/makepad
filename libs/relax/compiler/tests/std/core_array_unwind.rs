// `[S; N]::clone()` / array::from_fn whose element constructor panics: the elements made so far
// are dropped (core's array Guard); tuples too (tests/ui traits/clone-unwind-rc-cleanup.rs)
use std::rc::Rc;
struct S(Rc<()>);
impl Clone for S {
    fn clone(&self) -> Self {
        if Rc::strong_count(&self.0) == 7 { panic!("oops"); }
        S(self.0.clone())
    }
}
#[test]
fn clone_unwind_drops_made_elements() {
    std::panic::set_hook(Box::new(|_| {}));
    let counter = Rc::new(());
    let c = counter.clone();
    let r = std::panic::catch_unwind(move || { let _ = (S(c.clone()), S(c.clone()), S(c.clone()), S(c)).clone(); });
    assert!(r.is_err());
    assert_eq!(Rc::strong_count(&counter), 1);
    let c = counter.clone();
    let r = std::panic::catch_unwind(move || { let _ = [S(c.clone()), S(c.clone()), S(c.clone()), S(c)].clone(); });
    assert!(r.is_err());
    assert_eq!(Rc::strong_count(&counter), 1);
    let c = counter.clone();
    let r = std::panic::catch_unwind(move || {
        let _: [S; 6] = std::array::from_fn(|i| {
            if i == 3 { panic!("partial array"); }
            S(c.clone())
        });
    });
    assert!(r.is_err());
    assert_eq!(Rc::strong_count(&counter), 1, "drop the initialized prefix during unwind");
    let _ = std::panic::take_hook();
    let made: [S; 3] = std::array::from_fn(|_| S(counter.clone()));
    assert_eq!(Rc::strong_count(&counter), 4, "the returned array owns every element");
    drop(made);
    assert_eq!(Rc::strong_count(&counter), 1);
    let a: [String; 3] = std::array::from_fn(|i| i.to_string());
    assert_eq!(a.concat(), "012");
}

#[test]
fn from_fn_drops_all_elements_if_the_initializer_drop_unwinds() {
    struct Initializer(usize);
    impl Initializer {
        fn next(&mut self, counter: &Rc<()>) -> S {
            self.0 += 1;
            S(counter.clone())
        }
    }
    impl Drop for Initializer {
        fn drop(&mut self) {
            std::panic::resume_unwind(Box::new(self.0));
        }
    }
    let counter = Rc::new(());
    let c = &counter;
    let r = std::panic::catch_unwind(move || {
        let mut init = Initializer(0);
        let _: [S; 3] = std::array::from_fn(move |_| init.next(c));
    });
    assert_eq!(*r.unwrap_err().downcast::<usize>().unwrap(), 3);
    assert_eq!(Rc::strong_count(&counter), 1, "drop every element when the closure unwinds on exit");
}

#[test]
fn from_fn_empty_and_no_drop_elements() {
    let empty: [S; 0] = std::array::from_fn(|_| panic!("empty array called its initializer"));
    assert!(empty.is_empty());
    let mut next = 0;
    let rows: [[usize; 4]; 32] = std::array::from_fn(|i| {
        assert_eq!(i, next);
        next += 1;
        [i; 4]
    });
    assert_eq!(next, rows.len());
    for (i, row) in rows.iter().enumerate() {
        assert_eq!(*row, [i; 4]);
    }
}
