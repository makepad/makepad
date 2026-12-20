//! The threaded interpreter against the pass oracle (AArch64): every pass-oracle fixture runs
//! interpreted as built (O0) and after the O3 passes, and native at O3, on each input that
//! returns at O0: rir_eval(O0) == interp(O0) == interp(O3) == native(O3). This checks the O3
//! passes and the interpreter's own handlers against the independent evaluator.

use crate::interp;
use crate::pass_oracle_tests::{all_fixtures, baseline, native_code, optimise, random_fixture, run_entry, Fixture, PREFIX};
use relax_backend::rir::{Func, SlotsPtr};
use relax_backend::rir_eval::EvalOutcome;
use relax_session::Options;

/// The interpreter takes the functions `RELAX_INTERP` names, read once per process: unless the
/// runner chose a selection, it names the fixtures (by their prefix) before the first compile.
/// The other lib tests that reach `interp::maybe_compile` (`patched`) sort after these.
fn select_fixtures() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        if std::env::var_os("RELAX_INTERP").is_none() {
            std::env::set_var("RELAX_INTERP", PREFIX);
        }
    });
}

/// `f` as interpreter code (its entry thunk); None when the interpreter refuses an operation
/// (the function then stays machine code).
fn interp_entry(o: &Options, f: &Func) -> Option<*const u8> {
    let (blob, relocs) = interp::maybe_compile(o, f, SlotsPtr::NONE, 0, 0, 0, 0)?;
    assert!(relocs.is_empty(), "{}: interpreter code with relocations", f.name);
    let thunk = interp::install_linked(&blob, 0, 0, 0).unwrap();
    assert!(interp::is_entry(thunk), "{}: no interpreter entry", f.name);
    Some(thunk as *const u8)
}

fn cross_check(fx: &Fixture) {
    select_fixtures();
    let name = &fx.func.name;
    assert!(interp::selected(name), "{}: RELAX_INTERP / RELAX_INTERP_SKIP exclude the oracle fixtures (select `{}`)", name, PREFIX);
    let o = Options::default();
    let expected = baseline(fx);
    let (f3, fired) = optimise(&o, fx, &expected);
    let i0 = interp_entry(&o, &fx.func).unwrap_or_else(|| panic!("{}: the interpreter refused the O0 fixture\n{}", name, fx.func.dump()));
    // A lane-typed vector op the O3 passes made (vectorize_reductions) may be one the interpreter
    // leaves to machine code: that O3 form is then checked natively only.
    let i3 = interp_entry(&o, &f3);
    let code3 = native_code(&o, &f3);
    for (input, want) in fx.inputs.iter().zip(&expected) {
        if !matches!(want, EvalOutcome::Return(..)) {
            continue;
        }
        let got = run_entry(i0, &fx.func, input);
        assert_eq!(got, *want, "{}: interpreted O0 and rir_eval disagree on {:?}\n{}", name, input, fx.func.dump());
        if let Some(i3) = i3 {
            let got = run_entry(i3, &f3, input);
            assert_eq!(got, *want, "{}: interpreted O3 differs from O0 on {:?} (passes that changed it: {:?})\n{}", name, input, fired, f3.dump());
        }
        let got = run_entry(code3.code.ptr(), &f3, input);
        assert_eq!(got, *want, "{}: native O3 differs from O0 on {:?} (passes that changed it: {:?})\n{}", name, input, fired, f3.dump());
    }
}

#[test]
fn interp_oracle_fixture_families() {
    for fx in all_fixtures() {
        cross_check(&fx);
    }
}

#[test]
fn interp_oracle_random_cfgs_64_seeds() {
    for seed in 0..64 {
        cross_check(&random_fixture(seed));
    }
}
