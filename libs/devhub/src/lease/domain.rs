//! The commands a resident MakepadOS JIT runs as a domain, inside its own process. The scheduler
//! and the node read a command with this one parser, so no lease goes to a domain that its node
//! would then refuse.

#![forbid(unsafe_code)]

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verb { Check, Test, Run }

/// One test program: a target built with the test harness.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Harness { Lib, Bin(String), Integration(String) }

#[derive(Debug, PartialEq, Eq)]
pub struct Invocation {
    pub verb: Verb,
    pub packages: Vec<String>,
    pub cargo_flags: Vec<String>,
    pub args: Vec<String>,
    pub json: bool,
    pub live: bool,
    /// A test's selected programs, in order. Empty: every one its package enables.
    pub harnesses: Vec<Harness>,
}

fn verb(argv: &[String]) -> Result<Verb, String> {
    let refused = "expected makepad check, test or run (native and cargo commands require Lane B)";
    let [program, verb, args @ ..] = argv else { return Err(refused.into()) };
    if program != "makepad" || args.iter().take_while(|a| *a != "--").any(|a| {
        matches!(a.split('=').next(), Some("--native" | "--cargo" | "--release" | "--rustc"))
    }) {
        return Err(refused.into());
    }
    match verb.as_str() {
        "check" => Ok(Verb::Check),
        "test" => Ok(Verb::Test),
        "run" => Ok(Verb::Run),
        _ => Err(refused.into()),
    }
}

/// `argv` past any `env` prefix, in its bare form (`makepad <verb> ..`).
pub fn parse(argv: &[String]) -> Result<Invocation, String> {
    let verb = verb(argv)?;
    let mut parts = argv[2..].splitn(2, |a| a == "--");
    let mut flags = parts.next().unwrap_or_default().iter();
    let mut out = Invocation { verb, packages: Vec::new(), cargo_flags: Vec::new(), args: Vec::new(), json: false, live: false, harnesses: Vec::new() };
    let (mut positional, mut all_tests) = (false, false);
    while let Some(word) = flags.next() {
        let mut value = || flags.next().filter(|a| !a.is_empty() && !a.starts_with('-'))
            .cloned().ok_or_else(|| format!("{word} needs a value"));
        let named = word.split_once('=').filter(|(flag, _)| matches!(*flag, "--test" | "--bin"));
        match (verb, word.as_str()) {
            (_, "--unattended") => {}
            (Verb::Test, "--live") => out.live = true,
            (Verb::Test, "--profile" | "--profile=release-checks") => {
                if out.cargo_flags.iter().any(|a| a == "--profile") { return Err("duplicate --profile".into()); }
                if word == "--profile" && value()? != "release-checks" {
                    return Err("domain tests support --profile release-checks".into());
                }
                out.cargo_flags.extend(["--profile".to_string(), "release-checks".to_string()]);
            }
            (Verb::Test, "--lib") => out.harnesses.push(Harness::Lib),
            (Verb::Test, "--tests") => all_tests = true,
            (Verb::Test, "--test") => out.harnesses.push(Harness::Integration(value()?)),
            (Verb::Test, "--bin") => out.harnesses.push(Harness::Bin(value()?)),
            (Verb::Test | Verb::Check, _) if named.is_some() => {
                let (flag, name) = named.unwrap();
                if name.is_empty() { return Err(format!("{flag} needs a name")); }
                if verb == Verb::Check { out.cargo_flags.push(word.clone()); }
                else { out.harnesses.push(if flag == "--test" { Harness::Integration(name.into()) } else { Harness::Bin(name.into()) }); }
            }
            (Verb::Check, "--lib" | "--bins" | "--tests") => out.cargo_flags.push(word.clone()),
            (Verb::Run, "--remote") => out.args.push(word.clone()),
            (Verb::Check, "--json") => out.json = true,
            (_, "--no-default-features" | "--all-features") => out.cargo_flags.push(word.clone()),
            (_, "--features" | "-F") | (Verb::Run, "--bin" | "--example") | (Verb::Check, "--bin" | "--test") => {
                out.cargo_flags.push(word.clone());
                out.cargo_flags.push(value()?);
            }
            (_, s) if s.starts_with("--features=") && s != "--features=" => out.cargo_flags.push(word.clone()),
            (_, "-p" | "--package") if out.packages.is_empty() || verb == Verb::Check && !positional => {
                out.packages.push(value()?);
            }
            (_, s) if !s.is_empty() && !s.starts_with('-') && out.packages.is_empty() => {
                positional = true;
                out.packages.push(word.clone());
            }
            (Verb::Test, s) if !s.starts_with('-') => out.args.push(word.clone()),
            _ => return Err(format!("unsupported domain {} argument {word}", argv[1])),
        }
    }
    if out.packages.is_empty() { return Err(format!("makepad {} requires a package", argv[1])); }
    // cargo's `--tests` is the whole enabled set, whatever is named beside it
    if all_tests { out.harnesses.clear(); }
    let mut seen = Vec::new();
    out.harnesses.retain(|h| !seen.contains(h) && { seen.push(h.clone()); true });
    if out.live && (all_tests || out.harnesses.len() > 1) { return Err("a live test keeps one target warm: select one of --lib, --bin B or --test T".into()); }
    out.args.extend_from_slice(parts.next().unwrap_or_default());
    if verb == Verb::Check && !out.args.is_empty() {
        return Err("makepad check does not run a program or take arguments after --".into());
    }
    Ok(out)
}

/// Why a lease's command (its cargo form or bare, past any `env`) cannot run as a domain.
/// None: a domain runs it.
pub(super) fn refusal(argv: &[String]) -> Option<String> {
    let Some(args) = super::loaders::cargo_run_args(argv) else { return Some("no Relax command".into()) };
    parse(&std::iter::once("makepad".to_string()).chain(args.iter().cloned()).collect::<Vec<_>>()).err()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(s: &str) -> Vec<String> { s.split_whitespace().map(str::to_string).collect() }
    fn read(s: &str) -> Result<Invocation, String> { parse(&words(s)) }

    #[test]
    fn only_jit_commands_are_domain_runs() {
        for (s, want) in [
            ("makepad check -p sample", Verb::Check),
            ("makepad test sample --live", Verb::Test),
            ("makepad run sample -- --native", Verb::Run),
        ] { assert_eq!(read(s).unwrap().verb, want); }
        for s in ["", "cargo check", "cargo run --bin makepad -- test", "rustc sample", "makepad build", "makepad test --native sample", "makepad run --release sample"] {
            assert!(read(s).unwrap_err().contains("Lane B"), "{s}");
        }
    }

    #[test]
    fn domain_arguments_keep_libtest_filters_separate() {
        let check = read("makepad check --json -p sample --no-default-features --features x,y").unwrap();
        assert_eq!(check.verb, Verb::Check);
        assert!(check.json);
        assert_eq!(check.packages, ["sample"]);
        assert_eq!(check.cargo_flags, ["--no-default-features", "--features", "x,y"]);
        assert_eq!(read("makepad check sample --all-features").unwrap().cargo_flags, ["--all-features"]);
        let test = read("makepad test sample --lib --features=x -- --exact --nocapture case").unwrap();
        assert_eq!((test.verb, &test.harnesses[..]), (Verb::Test, &[Harness::Lib][..]));
        assert_eq!(test.cargo_flags, ["--features=x"]);
        assert_eq!(test.args, ["--exact", "--nocapture", "case"]);
        let run = read("makepad run --package sample --bin app -- --live").unwrap();
        assert_eq!(run.cargo_flags, ["--bin", "app"]);
        assert_eq!(run.args, ["--live"]);
    }

    /// `makepad test <pkg>` is every harness of the package, never its lib alone: a red bin or
    /// integration test read as a pass.
    #[test]
    fn a_whole_package_never_reads_as_its_lib() {
        let whole = read("makepad test -p sample").unwrap();
        assert!(whole.harnesses.is_empty());
        assert_ne!(whole, read("makepad test sample --lib").unwrap());
        for s in ["makepad test sample --tests", "makepad test sample --lib --tests"] { assert_eq!(read(s).unwrap(), whole, "{s}"); }
        assert_eq!(read("makepad test sample --test a --bin b --test=c --bin=b").unwrap().harnesses,
            [Harness::Integration("a".into()), Harness::Bin("b".into()), Harness::Integration("c".into())]);
        assert!(read("makepad test --live sample").unwrap().harnesses.is_empty());
        for s in ["makepad test --live sample --tests", "makepad test --live sample --lib --bin b"] {
            assert!(read(s).unwrap_err().contains("select one"), "{s}");
        }
    }

    #[test]
    fn checks_take_several_packages_and_cargo_target_flags() {
        assert_eq!(read("makepad check --package a").unwrap().packages, ["a"]);
        let check = read("makepad check -p a --lib -p b --features x --package c --json").unwrap();
        assert_eq!(check.packages, ["a", "b", "c"]);
        assert_eq!(check.cargo_flags, ["--lib", "--features", "x"]);
        let tests = read("makepad check -p a -p b --tests").unwrap();
        assert_eq!((tests.packages, tests.cargo_flags), (words("a b"), words("--tests")));
        assert_eq!(read("makepad check a --bins --test t --bin=b").unwrap().cargo_flags, ["--bins", "--test", "t", "--bin=b"]);
        for s in ["makepad test -p a -p b", "makepad run --package a -p b", "makepad check a --all-targets", "makepad check a --test=",
            "makepad check -p a --package", "makepad check -p a -p --lib", "makepad check -p a b"] {
            assert!(read(s).is_err(), "{s}");
        }
    }

    #[test]
    fn refuses_unsupported_test_arguments() {
        let test = read("makepad test --live sample --profile release-checks --test integration filter -- --nocapture").unwrap();
        assert!(test.live);
        assert_eq!(test.cargo_flags, ["--profile", "release-checks"]);
        assert_eq!(read("makepad test sample --profile=release-checks").unwrap().cargo_flags, test.cargo_flags);
        assert_eq!(test.harnesses, [Harness::Integration("integration".into())]);
        assert_eq!(test.args, ["filter", "--nocapture"]);
        for flag in ["--test", "--bin", "--example=demo", "--doc", "--profile", "--profile dev", "--profile=dev",
            "--profile release-checks --profile=release-checks"] {
            let err = read(&format!("makepad test sample {flag}")).unwrap_err();
            assert!(err.contains(flag.split([' ', '=']).next().unwrap()), "{err}");
        }
        for args in ["check", "test -p", "check -p --json", "test sample --features", "check sample -- arg", "check a -p b"] {
            assert!(read(&format!("makepad {args}")).is_err(), "{args}");
        }
    }

    #[test]
    fn a_lease_command_is_read_in_its_cargo_form_too() {
        let cargo = "cargo run --profile host -q -p makepad-run --bin makepad --";
        for s in ["check -p a --tests", "test a --profile release-checks", "test a --test t", "run a --remote"] {
            assert_eq!(refusal(&words(&format!("{cargo} {s}"))), None, "{s}");
            assert_eq!(refusal(&words(&format!("env K=V makepad {s}"))), None, "{s}");
        }
        for s in ["cargo test -p a", "sh -c x", "makepad test a --example e", "makepad test a --doc", "makepad bench a"] {
            assert!(refusal(&words(s)).is_some(), "{s}");
        }
    }
}
