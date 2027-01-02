//! Compiled kernels: the same bits from the interpreter and from machine code, accurate values, and no compilation when a
//! parameter or a number moves.

use makepad_maths_core::exec::{eval_batch_f64, eval_batch_f64_with, BackendKind, Buffer, Compiler, Interpreter, KernelRunner, Scratch};
use makepad_maths_core::{Expr, Result, Runtime, SymId};
use makepad_script_compute::boundary::{BorrowedBuffer, KernelRef};
use makepad_script_compute::kernel::{Mode, WorkCount};
use std::sync::Arc;

/// Machine code on this thread, as a host's scheduler runs it.
struct Native(Mode);

impl KernelRunner for Native {
    fn kind(&self) -> BackendKind {
        BackendKind::Native
    }

    fn run(&self, kernel: &KernelRef, ctx: &mut [u32], buffers: &mut [Buffer], n: usize) -> Result<()> {
        let (control, rest) = buffers.split_first_mut().expect("a control buffer");
        let cancel = control.words.as_mut_ptr();
        // SAFETY: `cancel` is an aligned word of `control`, which this function borrows until it returns. Nothing but the
        // run touches it, and only through atomics. Every other descriptor borrows its buffer mutably for the whole run,
        // each output holds two words for each of the `n` elements, and there is one thread.
        unsafe {
            let mut table = vec![BorrowedBuffer::control(cancel)];
            table.extend(rest.iter_mut().map(|b| BorrowedBuffer::output(&mut b.words)));
            assert!(kernel.run_range(ctx, &table, 0, n, self.0, cancel, &WorkCount::new(u64::MAX), 1));
        }
        Ok(())
    }
}

/// Two parameters, two variables; every operation a kernel has.
const FUNCTIONS: &[&str] = &[
    "a*x**3 - b*x + 1", "sin(a*x + y)", "cos(x)*exp(-b*x**2)", "tan(x/3)", "asin(x/4)", "acos(y/2)", "atan(a*x)", "atan(x, y)",
    "ln(x)", "ln(abs(x) + b)", "sqrt(x + a)", "x**a", "abs(x)**b", "x**(-3)", "2**x", "x**(1/3)", "cbrt(x*y)", "sinh(x)", "cosh(x/2)", "tanh(a*x)",
    "abs(x - y)", "sign(x)", "floor(a*x)", "ceil(a*x)", "round(x)", "modulo(x, a)", "min(x, y, b)", "max(x, y, b)",
    "piecewise([[x**2, x < 0], [sin(x)/x, x > 0]], 1)", "when(x > y && x < 2 || y == 0, x, y)", "when(x < -1, a, when(x < 1, b, x))", "(x**2 - a**2)/(x - a)",
    "exp(exp(x))", "1/x", "sinh(300*x)", "not(x < y)",
];

fn grid() -> (Vec<f64>, Vec<f64>) {
    let special = [0.0, -0.0, 1.5, 1.7, 0.5, -0.5, 2.5, 1e-9, -1e-300, 1e4, 1e300, f64::INFINITY, f64::NEG_INFINITY, f64::NAN, 4.0, -4.0];
    let xs: Vec<f64> = special.iter().copied().chain((0..48).map(|i| -4.0 + i as f64 * 0.1683)).collect();
    let ys = (0..xs.len()).map(|i| ((i * 37) % 41) as f64 * 0.1 - 2.0).collect();
    (xs, ys)
}

fn parse(sources: &[&str]) -> Vec<Expr> {
    let mut env = Runtime::new();
    sources.iter().map(|s| env.run(s).unwrap_or_else(|e| panic!("{s}: {e}")).expr).collect()
}

fn names(names: &[&str]) -> Vec<SymId> {
    names.iter().map(|n| SymId::new(n)).collect()
}

const PARAMS: [f64; 2] = [1.7, 0.6];

#[test]
fn every_backend_gives_the_same_bits() {
    let (xs, ys) = grid();
    let run = |compiler: &Compiler, e: &Expr| {
        let f = compiler.compile(std::slice::from_ref(e), &names(&["x", "y"]), &names(&["a", "b"])).unwrap();
        assert!(f.is_kernel() && f.backend() == compiler.backend(), "{e}");
        let mut out = vec![0.0; xs.len()];
        eval_batch_f64(&f, &[&xs, &ys], &PARAMS, &mut [&mut out]).unwrap();
        let module = f.wasm_module().unwrap_or_else(|| panic!("no wasm for {e}"));
        assert!(module.starts_with(b"\0asm\x01\0\0\0"));
        out
    };
    let interpreter = Compiler::new(Arc::new(Interpreter));
    let native = [Mode::Scalar, Mode::Vector].map(|mode| Compiler::new(Arc::new(Native(mode))));
    for (source, e) in FUNCTIONS.iter().zip(parse(FUNCTIONS)) {
        let expected = run(&interpreter, &e);
        for compiler in &native {
            for (i, (a, b)) in expected.iter().zip(run(compiler, &e)).enumerate() {
                assert_eq!(a.to_bits(), b.to_bits(), "{source} at x = {}, y = {}: {a} and {b}", xs[i], ys[i]);
            }
        }
    }
}

#[test]
fn kernels_agree_with_the_platforms_math() {
    let (xs, ys) = grid();
    let compiler = Compiler::default();
    for (source, e) in FUNCTIONS.iter().zip(parse(FUNCTIONS)) {
        let f = compiler.compile(&[e], &names(&["x", "y"]), &names(&["a", "b"])).unwrap();
        let mut out = vec![0.0; xs.len()];
        eval_batch_f64(&f, &[&xs, &ys], &PARAMS, &mut [&mut out]).unwrap();
        for (i, &got) in out.iter().enumerate() {
            // The kernels' angles are reduced with a hundred bits of pi or so: far out nothing of a sine is left.
            if xs[i].abs() == 1e300 && ["sin(", "cos(", "tan("].iter().any(|f| source.contains(f)) {
                continue;
            }
            let want: f64 = f.program().eval(&[xs[i], ys[i], PARAMS[0], PARAMS[1]]);
            let close = got == want || got.is_nan() && want.is_nan() || (got - want).abs() <= 1e-12 * want.abs().max(1e-3);
            assert!(close, "{source} at x = {}, y = {}: {got}, not {want}", xs[i], ys[i]);
        }
    }
}

#[test]
fn scrubbing_compiles_nothing() {
    let compiler = Compiler::default();
    let (xs, ys) = grid();
    let (mut a, mut b) = (vec![0.0; xs.len()], vec![0.0; xs.len()]);
    let mut scratch = Scratch::default();
    let e = parse(&["sin(k*x)*exp(-y**2)", "k*x + y"]);
    let f = compiler.compile(&e, &names(&["x", "y"]), &names(&["k"])).unwrap();
    assert_eq!(compiler.compile_count(), 1);
    for step in 0..200 {
        let k = 0.01 * step as f64;
        eval_batch_f64_with(&mut scratch, &f, &[&xs, &ys], &[k], &mut [&mut a, &mut b]).unwrap();
        assert_eq!(b[2], k * xs[2] + ys[2]);
    }
    assert_eq!(compiler.compile_count(), 1);
    // A number in the text and the name of a variable are not part of a kernel either.
    for step in 1..=200 {
        let source = format!("cos({}.25*t) + 0.5", step);
        let f = compiler.compile(&parse(&[&source]), &names(&["t"]), &[]).unwrap();
        eval_batch_f64(&f, &[&[1.0]], &[], &mut [&mut a[..1]]).unwrap();
        assert!((a[0] - ((step as f64 + 0.25).cos() + 0.5)).abs() < 1e-13);
    }
    assert_eq!(compiler.compile_count(), 2);
}

#[test]
fn calls_that_do_not_fit_are_errors() {
    let compiler = Compiler::default();
    let f = compiler.compile(&parse(&["x + a"]), &names(&["x"]), &names(&["a"])).unwrap();
    let mut out = [0.0; 2];
    assert!(eval_batch_f64(&f, &[&[1.0, 2.0]], &[], &mut [&mut out]).is_err());
    assert!(eval_batch_f64(&f, &[&[1.0]], &[1.0], &mut [&mut out]).is_err());
    assert!(eval_batch_f64(&f, &[], &[1.0], &mut [&mut out]).is_err());
    eval_batch_f64(&f, &[&[]], &[1.0], &mut [&mut []]).unwrap();
    assert!(compiler.compile(&parse(&["x + q"]), &names(&["x"]), &[]).is_err());
    // Complex on the way, real in the end.
    let e = parse(&["re((x + i)**2)"]);
    let f = compiler.compile(&e, &names(&["x"]), &[]).unwrap();
    assert!(!f.is_kernel());
    eval_batch_f64(&f, &[&[2.0, 3.0]], &[], &mut [&mut out]).unwrap();
    assert_eq!(out, [3.0, 8.0]);
}
