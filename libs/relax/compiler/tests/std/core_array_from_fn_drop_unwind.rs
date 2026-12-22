// array::from_fn drops every element it made when its closure's own drop unwinds.
// corpus: relax-only rustc's array::from_fn leaks the elements there (its guard is gone by then)
use std::rc::Rc;
struct S(#[allow(dead_code)] Rc<()>);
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
