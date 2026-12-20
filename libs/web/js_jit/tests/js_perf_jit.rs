#![forbid(unsafe_code)]
use makepad_js::{JsRuntime, JsValue};
use makepad_web_js_jit::RelaxJsJit;
use std::{sync::Arc, time::Instant};

#[test]
fn js_perf_jit() {
    let kernels = [
        ("fib(28)", "function f(n){ if(n<2) return n; return f(n-1)+f(n-2); }", 28, 317811.0),
        ("numeric", "function f(n){ let x=0; for(let i=0;i<n;++i)x=(x+i)|0; return x; }", 1_000_000, 1783293664.0),
        (
            "property IC",
            "function f(n){ let o={x:2}; let s=0; for(let i=0;i<n;++i){o.x=i&7; s+=o.x;}return s;}",
            100_000,
            350000.0,
        ),
        ("array sum", "function f(n){ let a=[1,2,3,4],s=0;for(let i=0;i<n;++i)s+=a[i&3];return s;}", 100_000, 250000.0),
        ("array update", "function f(n){let a=[1,2,3,4],b=[0,0,0,0],s=0;for(let i=0;i<n;++i){let j=i&3;b[j]=a[j]+1;s+=b[j];}return s;}", 100_000, 350000.0),
    ];
    let local = kernels.into_iter().map(|(name, source, n, checksum)| (name, source, "f", n, checksum));
    let cases = makepad_js::bench::cases::BENCH_CASES.iter()
        .filter(|case| matches!(case.name, "prop_ic_mono" | "prop_ic_poly4" | "typed_array_dsp"))
        .map(|case| (case.name, case.setup, "bench_run", 0, case.expected_checksum as f64));
    for (name, source, function, n, expected) in local.chain(cases) {
        let mut checksums = [0.0; 2];
        let mut times = [0; 2];
        for (i, enabled) in [false, true].into_iter().enumerate() {
            let mut rt = JsRuntime::new();
            rt.eval(source, "kernel.js").unwrap();
            let jit = Arc::new(RelaxJsJit::with_threshold(1));
            if enabled {
                rt.set_jit_backend(Some(jit.clone()));
            }
            let f = rt.get_global(function).as_obj().unwrap();
            rt.call_function(f, JsValue::UNDEFINED, &[JsValue::from_i32(4)], None).unwrap();
            let before = jit.stats().jit_calls;
            let start = Instant::now();
            let value = rt.call_function(f, JsValue::UNDEFINED, &[JsValue::from_i32(n)], None).unwrap();
            times[i] = start.elapsed().as_nanos();
            checksums[i] = value.as_number().unwrap();
            if enabled {
                assert!(jit.stats().jit_calls > before && jit.stats().compiled_funcs > 0, "{name}");
            }
        }
        assert_eq!(checksums, [expected; 2], "{name}");
        println!(
            "{name}: interpreter {} ns, native {} ns, {:.2}x, checksum {expected}",
            times[0],
            times[1],
            times[0] as f64 / times[1] as f64
        );
    }
}
