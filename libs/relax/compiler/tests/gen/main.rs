//! Generated Rust through Relax: whole programs (programs.rs) and type declarations (types.rs),
//! each a `libs/fuzz` target. An input decodes to a batch of cases compiled as one crate, run at
//! O0 and again at O3. In a campaign (`tools/fuzz/round.sh`) rustc builds and runs the same crate
//! too, and all three must agree.
//!
//! A failing input shrinks to one small case. To read it as Rust, run it once:
//! `MAKEPAD_FUZZ_ROLE=one MAKEPAD_FUZZ_INPUT=<file>` on the test prints the case that differs.

#[path = "../../../codegen/tests/fuzz_support/choices.rs"]
mod choices;
mod programs;
mod types;
mod unit;

use choices::{fill, Choices};
use makepad_fuzz::Target;
use std::process::Command;
use unit::Unit;

impl Choices<'_> {
    fn pick<T: Copy>(&mut self, of: &[T]) -> T {
        of[self.below(of.len())]
    }
}

/// The cases of one input at most: more share the cost of loading std.
const CASES: usize = 24;

const CRATE: &str = "#![allow(warnings, arithmetic_overflow, unconditional_panic)]\n";

/// A role other than smoke: external tools are allowed.
fn in_campaign() -> bool {
    std::env::var("MAKEPAD_FUZZ_ROLE").is_ok_and(|role| !role.is_empty() && role != "smoke")
}

/// What `entry` writes at O0 and then at O3.
fn relax(source: &str, name: &str, len: usize) -> [Vec<u64>; 2] {
    let mut unit = match Unit::load(&format!("{CRATE}{source}"), name) {
        Ok(unit) => unit,
        Err(errors) => panic!("Relax refused a well-formed crate:\n{errors}\n{source}"),
    };
    let mut first = vec![0u64; len];
    if let Err(message) = unit.call("entry", first.as_mut_ptr() as u64) {
        panic!("the crate's O0 code failed: {message}\n{source}");
    }
    let refused = unit.optimise();
    if !refused.is_empty() {
        panic!("no O3 code for {refused:?}\n{source}");
    }
    let mut second = vec![0u64; len];
    if let Err(message) = unit.call("entry", second.as_mut_ptr() as u64) {
        panic!("the crate's O3 code failed: {message}\n{source}");
    }
    [first, second]
}

/// What `entry` writes in rustc's build of the crate.
fn rustc(source: &str, name: &str, len: usize) -> Vec<u64> {
    let dir = std::env::temp_dir().join(format!("rustc-gen-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a scratch directory");
    let main = format!("{CRATE}{source}\nfn main() {{ let mut out = [0u64; {len}]; entry(&mut out); for x in out {{ println!(\"{{x}}\"); }} }}\n");
    std::fs::write(dir.join("main.rs"), main).expect("write the crate");
    let built = Command::new("rustc").current_dir(&dir).args(["--edition", "2021", "-Copt-level=1", "main.rs", "-o", "main.bin"]).output().expect("run rustc");
    let ran = Command::new(dir.join("main.bin")).output();
    let _ = std::fs::remove_dir_all(&dir);
    if !built.status.success() {
        panic!("rustc refused the generated crate:\n{}\n{source}", String::from_utf8_lossy(&built.stderr));
    }
    let ran = ran.expect("run rustc's build");
    assert!(ran.status.success(), "rustc's build failed: {}\n{source}", ran.status);
    String::from_utf8_lossy(&ran.stdout).lines().map(|x| x.parse().expect("a number")).collect()
}

/// The first place two runs differ.
fn differ(a: &[u64], b: &[u64]) -> Option<usize> {
    (0..a.len()).find(|&k| a[k] != b[k])
}

// ---- programs

fn run_programs(input: &[u8]) {
    let mut c = Choices::new(input);
    let mut cases = Vec::new();
    while c.more() && cases.len() < CASES {
        cases.push(programs::program(&mut c, cases.len()));
    }
    let n = cases.len();
    if n == 0 {
        return;
    }
    let calls: String = (0..n).map(|k| format!("  out[{k}] = case(c{k}::run);\n")).collect();
    let source = format!("{}{}pub fn entry(out: &mut [u64; {n}]) {{\n{calls}}}\n", programs::PRELUDE, cases.concat());
    let [o0, o3] = relax(&source, "programs", n);
    if let Some(k) = differ(&o0, &o3) {
        panic!("O0 gives {:#x}, O3 {:#x} for\n{}", o0[k], o3[k], cases[k]);
    }
    if in_campaign() {
        let real = rustc(&source, "programs", n);
        if let Some(k) = differ(&o0, &real) {
            panic!("Relax gives {:#x}, rustc {:#x} for\n{}", o0[k], real[k], cases[k]);
        }
    }
}

static PROGRAMS: Target = Target {
    name: "relax_programs",
    run: run_programs,
    fixup: Some(|input| fill(input, 2048)),
    max_len: 8192,
    stack_bytes: 64 << 20,
    smoke_execs: 1,
    ..Target::BASE
};

const PROGRAMS_REGRESS: &[(&str, &[u8])] = &[];

#[test]
fn fuzz_relax_programs() {
    makepad_fuzz::run(&PROGRAMS, PROGRAMS_REGRESS)
}

// ---- types

/// The module of the case a fact is about, and the fact.
fn about(source: &str, code: &str) -> String {
    let case = code.split("c").skip(1).find_map(|rest| rest.split_once("::").filter(|(k, _)| k.parse::<u32>().is_ok()));
    let module = case.and_then(|(k, _)| source.split_once(&format!("pub mod c{k} {{"))).and_then(|(_, text)| text.split_once("\n}\n"));
    format!("{code} in\n{}", module.map_or(source, |(text, _)| text))
}

fn run_types(input: &[u8]) {
    let batch = types::Batch::new(&mut Choices::new(input), CASES);
    let n = batch.facts.len();
    if n == 0 {
        return;
    }
    let source = &batch.source;
    let [o0, o3] = relax(source, "types", n);
    if let Some(k) = differ(&o0, &o3) {
        panic!("O0 gives {}, O3 {} for {}", o0[k], o3[k], about(source, &batch.facts[k].code));
    }
    for (fact, got) in batch.facts.iter().zip(&o0) {
        if let Some(want) = fact.want.filter(|want| want != got) {
            panic!("{got}, must be {want}: {}", about(source, &fact.code));
        }
    }
    if let Some(bad) = batch.invariants(&o0) {
        panic!("a layout no type can have: {}", about(source, &bad));
    }
    if in_campaign() {
        let real = rustc(source, "types", n);
        if let Some(k) = differ(&o0, &real) {
            panic!("Relax gives {}, rustc {} for {}", o0[k], real[k], about(source, &batch.facts[k].code));
        }
    }
}

static TYPES: Target = Target {
    name: "relax_types",
    run: run_types,
    fixup: Some(|input| fill(input, 1024)),
    max_len: 4096,
    stack_bytes: 64 << 20,
    smoke_execs: 1,
    ..Target::BASE
};

const TYPES_REGRESS: &[(&str, &[u8])] = &[];

#[test]
fn fuzz_relax_types() {
    makepad_fuzz::run(&TYPES, TYPES_REGRESS)
}

/// A batch types.rs made, which the compiler of this test builds too: the default representation
/// is rustc's choice, and Relax's must be the same.
#[allow(dead_code)]
mod sample {
    include!("types_sample.rs");
}

/// `repr(transparent)` with zero-sized fields before, between and after: rustc orders them as in
/// the default representation, and an enum has no tag.
#[allow(dead_code)]
mod transparent {
    include!("transparent_sample.rs");
}

#[test]
fn default_layouts_are_rustcs() {
    let mut native = [0u64; sample::FACTS];
    sample::entry(&mut native);
    same_as_rustc(&native, include_str!("types_sample.rs"), "sample");
}

#[test]
fn transparent_layouts_are_rustcs() {
    let mut native = [0u64; transparent::FACTS];
    transparent::entry(&mut native);
    same_as_rustc(&native, include_str!("transparent_sample.rs"), "transparent");
}

fn same_as_rustc(native: &[u64], source: &str, name: &str) {
    let [o0, o3] = relax(source, name, native.len());
    let code = |k: usize| {
        let line = format!("  out[{k}] = ");
        source.lines().find_map(|l| l.strip_prefix(line.as_str())).unwrap_or("")
    };
    for relax in [o0, o3] {
        if let Some(k) = differ(native, &relax) {
            panic!("rustc gives {}, Relax {} for {}", native[k], relax[k], about(source, code(k)));
        }
    }
}
