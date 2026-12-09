#![forbid(unsafe_code)]
#[path = "../../wasm/tests/support/kernels.rs"]
mod kernels;
use makepad_web_wasm_jit::RelaxWasmJit;
use std::{sync::Arc, time::Instant};

#[test]
fn wasm_perf_jit() {
    println!("{:<18} {:>15} {:>15} {:>9}", "kernel", "interpreter ns", "JIT ns", "speedup");
    for (which, name, repeats) in kernels::KERNELS {
        let mut median = [0; 2];
        for (i, time) in median.iter_mut().enumerate() {
            let jit = Arc::new(RelaxWasmJit::new());
            let (mut store, input, expected) = kernels::setup(which, (i == 1).then(|| jit.clone() as _));
            assert_eq!(kernels::run(&mut store, input), expected);
            let mut samples = [0; 5];
            for sample in &mut samples {
                let started = Instant::now();
                for _ in 0..repeats {
                    assert_eq!(kernels::run(&mut store, input), expected);
                }
                *sample = started.elapsed().as_nanos() / u128::from(repeats);
            }
            samples.sort_unstable();
            *time = samples[2];
            kernels::verify_memory(which, &store);
            if i == 1 {
                assert!(jit.stats().jit_calls > 0 && jit.stats().compiled_funcs > 0, "{name}");
            }
        }
        println!("{name:<18} {:>15} {:>15} {:>8.2}x", median[0], median[1], median[0] as f64 / median[1] as f64);
    }
}
