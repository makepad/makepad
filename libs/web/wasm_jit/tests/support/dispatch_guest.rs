//! Build for wasm32-unknown-unknown as a cdylib with -O -Cpanic=abort.
#![no_std]

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! { core::arch::wasm32::unreachable() }

#[link(wasm_import_module = "env")]
extern "C" {
    fn seed(out: &mut u32);
}

static MIX: [fn(u32, u32) -> u32; 2] = [
    |x, i| x.rotate_left(5) ^ i,
    |x, i| x.wrapping_mul(33).wrapping_add(i),
];

#[no_mangle]
pub extern "C" fn run(mut n: u32) -> u32 {
    let mut x = 0;
    // SAFETY: The benchmark host writes one u32 and retains no pointer.
    unsafe { seed(&mut x); }
    while n != 0 {
        // Preserve the guest's function-pointer dispatch under devirtualization.
        let op = core::hint::black_box(MIX[((x ^ n) & 1) as usize]);
        x = op(x, n);
        n -= 1;
    }
    x
}
