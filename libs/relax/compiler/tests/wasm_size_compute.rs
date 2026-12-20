// Exercise a six-word compute entry through a function pointer. Run as
// a wasm32 bin with RELAX_WASM_EXPORT, or as a normal Rust corpus program.
type Kernel = extern "C" fn(u32, u32, u32, u32, u32, u32) -> u32;

extern "C" fn kernel(mut x: u32, y: u32, z: u32, a: u32, b: u32, n: u32) -> u32 {
    for i in 0..n {
        x = x.wrapping_mul(a).wrapping_add(b) ^ (y + i).rotate_left(z);
    }
    x
}

static KERNEL: Kernel = kernel;

#[inline(never)]
fn dispatch(f: Kernel, seed: u32) -> u32 {
    f(seed, 7, 2, 17, 3, 5)
}

fn main() {
    assert_eq!(dispatch(std::hint::black_box(KERNEL), 1), 849572);
}
