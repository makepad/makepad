// std-core differential test (core_diff.sh): Box/Rc/Arc new_uninit(_slice)/new_zeroed(_slice)/assume_init
// (metal.rs: Arc::<[u8]>::new_uninit_slice + Arc::get_mut + assume_init).
use std::mem::MaybeUninit;
use std::rc::Rc;
use std::sync::Arc;

#[test]
fn a01_arc_slice() {
    let mut bgra = Arc::<[u8]>::new_uninit_slice(16);
    let pixels = Arc::get_mut(&mut bgra).unwrap().as_mut_ptr().cast::<u8>();
    for i in 0..16 {
        unsafe { *pixels.add(i) = (i * 3) as u8 };
    }
    let bgra: Arc<[u8]> = unsafe { bgra.assume_init() };
    let c = bgra.clone();
    println!("| arc {} {} {} {}", bgra.len(), bgra[5], c[15], Arc::strong_count(&bgra));
    let z = unsafe { Arc::<[u32]>::new_zeroed_slice(5).assume_init() };
    println!("| arc zeroed {:?}", z);
}

#[test]
fn a02_rc_and_box() {
    let mut r = Rc::<u64>::new_uninit();
    Rc::get_mut(&mut r).unwrap().write(77);
    let r = unsafe { r.assume_init() };
    println!("| rc {} {}", *r, Rc::strong_count(&r));
    let zs = unsafe { Rc::<[u16]>::new_zeroed_slice(3).assume_init() };
    println!("| rc zeroed {:?}", zs);
    let mut s = Rc::<[String]>::new_uninit_slice(2);
    let d = Rc::get_mut(&mut s).unwrap();
    d[0].write(String::from("a"));
    d[1].write(String::from("bc"));
    let s = unsafe { s.assume_init() };
    println!("| rc strings {:?}", s);
    let b = Box::<u32>::new_zeroed();
    println!("| box zeroed {}", unsafe { b.assume_init() });
    let mut bs = Box::<[u8]>::new_uninit_slice(3);
    for (i, x) in bs.iter_mut().enumerate() {
        x.write(i as u8 + 1);
    }
    println!("| box slice {:?}", unsafe { bs.assume_init() });
    println!("| box zeroed slice {:?}", unsafe { Box::<[i8]>::new_zeroed_slice(4).assume_init() });
    let bw = Box::write(Box::<MaybeUninit<f32>>::new(MaybeUninit::uninit()), 2.5);
    println!("| box write {}", bw);
    let a = unsafe { Arc::<u8>::new_zeroed().assume_init() };
    println!("| arc zeroed one {}", a);
}

#[test]
fn a03_wrappers_preserve_ownership_and_metadata() {
    use std::{cell::Cell, mem::ManuallyDrop, ptr::NonNull};
    struct Count<'a>(&'a Cell<u32>, u32);
    impl Drop for Count<'_> {
        fn drop(&mut self) { self.0.set(self.0.get() * 10 + self.1); }
    }

    let order = Cell::new(0);
    let slot = Cell::new(Count(&order, 1));
    slot.set(Count(&order, 2));
    let mut x = MaybeUninit::uninit();
    x.write(slot.into_inner());
    // SAFETY: the two values are initialized and dropped exactly once.
    unsafe {
        x.assume_init_drop();
        let mut y = ManuallyDrop::new(Count(&order, 3));
        drop(ManuallyDrop::take(&mut y));
    }
    assert_eq!(order.get(), 123);
    let mut a = [11u16, 22, 33, 44];
    let p = NonNull::from_mut(&mut a[..]);
    // SAFETY: round-trip within the allocation before using the slice.
    unsafe {
        let mut q = p.byte_add(2).byte_offset(-2);
        assert_eq!(q.as_ref().len(), 4);
        q.as_mut()[1] = 77;
    }
    assert_eq!(a, [11, 77, 33, 44]);
    let boxed = Box::new(a) as Box<[u16]>;
    let raw = Box::into_raw(boxed);
    // SAFETY: ownership of the same allocation is restored once, with its length.
    let again = unsafe { Box::from_raw(raw) };
    assert_eq!(&*again, &a[..]);
    let big = MaybeUninit::new([91u64; 32]);
    // SAFETY: new initialized every element of the array.
    assert_eq!(unsafe { big.assume_init() }[31], 91);
    println!("| wrappers {} {:?}", order.get(), again);
}
