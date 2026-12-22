// rustc_ast_lowering/src/expr.rs:1774-1784,1826-1838: both iterator calls
// determine behavior, even when the head resembles a built-in loop.
#[test]
fn ranges_preserve_state() {
    let mut sum = 0u32;
    for n in 2..5 { sum += n; }
    assert_eq!(sum, 9);
    let mut last = 0;
    for n in 254u8..=255 { last = n; }
    assert_eq!(last, 255);
    let mut exhausted = 7u8..=7;
    assert_eq!(exhausted.next(), Some(7));
    for _ in exhausted { panic!("exhausted inclusive range yielded again"); }
    for _ in 4..2 { panic!("empty range yielded"); }
    let mut count = 0;
    for ch in '\u{d7ff}'..='\u{e000}' {
        assert!(ch == '\u{d7ff}' || ch == '\u{e000}');
        count += 1;
    }
    assert_eq!(count, 2);
    for n in 3u32.. {
        if n == 5 { break; }
        sum += n;
    }
    assert_eq!(sum, 16);
}

#[test]
fn arrays_and_slices() {
    let mut array = [1u32, 2, 3];
    for n in &mut array { *n += 1; }
    let mut sum = 0;
    for n in &array { sum += *n; }
    assert_eq!(sum, 9);
    let slice: &mut [u32] = &mut array;
    for n in slice { *n += 1; }
    let slice: &[u32] = &array;
    for n in slice { sum += *n; }
    for n in array { sum += n; }
    assert_eq!(sum, 33);
    let empty: [u8; 0] = [];
    for _ in empty { panic!("empty array yielded"); }
    let mut count = 0;
    for _ in &[(), (), ()] { count += 1; }
    assert_eq!(count, 3);
}

struct Range<T>(T);
impl IntoIterator for Range<u32> {
    type Item = u32;
    type IntoIter = std::ops::Range<u32>;
    fn into_iter(self) -> Self::IntoIter { 10..self.0 }
}

struct SliceHead([u32; 2]);
impl std::ops::Deref for SliceHead {
    type Target = [u32];
    fn deref(&self) -> &[u32] { &self.0 }
}
impl<'a> IntoIterator for &'a SliceHead {
    type Item = u32;
    type IntoIter = std::ops::Range<u32>;
    fn into_iter(self) -> Self::IntoIter { 20..22 }
}

#[test]
fn into_iterator_controls_the_head() {
    let mut sum = 0;
    for n in Range(13u32) { sum += n; }
    assert_eq!(sum, 33);
    for n in &SliceHead([100, 200]) { sum += n; }
    assert_eq!(sum, 74);
}

fn generic_sum<I: IntoIterator<Item = u32>>(iter: I) -> u32 {
    let mut sum = 0;
    for n in iter { sum += n; }
    sum
}

#[test]
fn generic_and_borrowed_iterators() {
    assert_eq!(generic_sum([2, 3, 4]), 9);
    let mut iter = 3..6;
    let mut sum = 0;
    for n in &mut iter {
        sum += n;
        break;
    }
    assert_eq!(sum, 3);
    assert_eq!(iter.next(), Some(4));
}

fn opaque_iter() -> impl Iterator<Item = u32> { 3..6 }

#[test]
fn opaque_dyn_and_collection_iterators() {
    assert_eq!(generic_sum(opaque_iter()), 12);
    let mut iter = 3u32..6;
    let dyn_iter: &mut dyn Iterator<Item = u32> = &mut iter;
    let mut sum = 0;
    for n in dyn_iter { sum += n; }
    assert_eq!(sum, 12);
    let mut values = vec![1u32, 2, 3];
    for n in &mut values { *n += 1; }
    for n in &values { sum += *n; }
    for n in values { sum += n; }
    assert_eq!(sum, 30);
}

struct DropItem<'a>(&'a std::cell::Cell<u32>);
impl<'a> Drop for DropItem<'a> {
    fn drop(&mut self) { self.0.set(self.0.get() + 1); }
}

#[test]
fn array_remaining_elements_drop_on_break() {
    let drops = std::cell::Cell::new(0);
    for _n in [DropItem(&drops), DropItem(&drops), DropItem(&drops)] { break; }
    assert_eq!(drops.get(), 3);
}

#[test]
fn adapter_state_and_zero_sized_items() {
    let v = [3u16, 5, 7, 11, 13];
    let mut it = v.iter().copied().enumerate();
    assert_eq!(it.next(), Some((0, 3)));
    assert_eq!(it.next_back(), Some((4, 13)));
    let mut sum = 0;
    for (i, n) in it {
        if i == 2 { continue; }
        sum += i * n as usize;
    }
    assert_eq!(sum, 38);

    let mut data = vec![0u8; 7];
    for (i, part) in data.chunks_exact_mut(2).enumerate() {
        for v in part { *v = i as u8 + 1; }
    }
    let mut parts = data.chunks_exact(2);
    assert_eq!(parts.next_back().unwrap(), &[3, 3]);
    assert_eq!(parts.remainder(), &[0]);
    let mut digits = 0;
    for part in parts {
        for n in part.iter().cloned() { digits = 10 * digits + n as u32; }
    }
    assert_eq!(digits, 1122);

    #[repr(align(32))]
    #[derive(Copy, Clone)]
    struct Z;
    let mut z = vec![Z; 7];
    let mut count = 0;
    for v in &mut z {
        assert_eq!((v as *mut Z as usize) % 32, 0);
        count += 1;
    }
    for p in z.chunks_exact(3) { count += p.len(); }
    assert_eq!(count, 13);
}

#[test]
fn chunk_width_survives_the_nonzero_check() {
    let mut data = [1u32; 17];
    for k in [1, 2, 3, 5, 17, 18, usize::MAX] {
        let expected = 17 / k;
        assert_eq!(data.chunks_exact(k).size_hint(), (expected, Some(expected)));
        assert_eq!(data.chunks_exact_mut(k).size_hint(), (expected, Some(expected)));
        let mut steps = 0;
        for chunk in data.chunks_exact(k) {
            assert_eq!(chunk.len(), k);
            steps += 1;
        }
        assert_eq!(steps, expected);
    }
}

#[test]
fn inclusive_ranges_at_the_limit() {
    macro_rules! last {
        ($t:ty) => {{
            let mut range = (<$t>::MAX - 2)..=<$t>::MAX;
            assert_eq!(range.next(), Some(<$t>::MAX - 2));
            let mut count = 0;
            for x in range {
                assert!(x >= <$t>::MAX - 1);
                count += 1;
            }
            assert_eq!(count, 2);
            let mut exhausted = <$t>::MAX..=<$t>::MAX;
            assert_eq!(exhausted.next(), Some(<$t>::MAX));
            for _ in exhausted { panic!("resumed an exhausted iterator"); }
        }};
    }
    last!(i8);
    last!(u8);
    last!(i64);
    last!(u64);
    last!(i128);
    last!(u128);
}

#[test]
fn cloned_respects_custom_clone() {
    #[derive(Copy)]
    struct Item(i32);
    impl Clone for Item {
        fn clone(&self) -> Self { Self(self.0 + 1) }
    }
    let mut sum = 0;
    let data = [Item(3), Item(4)];
    for n in data.iter().cloned() { sum += n.0; }
    for n in data.iter().copied() { sum += n.0; }
    assert_eq!(sum, 16);
}
