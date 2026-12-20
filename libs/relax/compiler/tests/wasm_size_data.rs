// Export fixture for data layout. Identical statics have separate storage.
#[repr(align(8192))]
struct Aligned(u8);

static FIRST: Aligned = Aligned(7);
static SECOND: Aligned = Aligned(7);
static POINTERS: [&Aligned; 2] = [&FIRST, &SECOND];

fn main() {
    let ptrs = std::hint::black_box(&POINTERS);
    let a = std::hint::black_box(ptrs[0] as *const Aligned as usize);
    let b = std::hint::black_box(ptrs[1] as *const Aligned as usize);
    assert_eq!((a | b) & 8191, 0);
    assert_ne!(a, b);
    assert_eq!(ptrs[0].0 + ptrs[1].0, 14);
}
