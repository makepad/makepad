#![forbid(unsafe_code)]
#[path = "support/kernels.rs"]
mod kernels;
use std::time::Instant;

#[test]
fn wasm_perf() {
    for (which, name, repeats) in kernels::KERNELS {
        let (mut store, input, expected) = kernels::setup(which, None);
        let mut run = || assert_eq!(kernels::run(&mut store, input), expected, "{name} result");
        run();
        let mut nanos = [0; 5];
        for sample in &mut nanos {
            let start = Instant::now();
            for _ in 0..repeats { run(); }
            *sample = start.elapsed().as_nanos() / u128::from(repeats);
        }
        nanos.sort_unstable();
        println!("{name}: {} ns/invocation (median of 5 x {repeats})", nanos[2]);
        kernels::verify_memory(which, &store);
    }
}
