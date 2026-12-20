#[repr(align(64))]
struct Aligned(u64);

fn main() {
    let mut values = Vec::with_capacity(1);
    for i in 0..40 {
        values.push(Aligned(i));
        assert_eq!(values.as_ptr() as usize % 64, 0);
    }
    let mut sum = 0;
    for v in values {
        sum += v.0;
    }
    println!("{sum}");
}
