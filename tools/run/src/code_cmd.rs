//! The host registers native macros and provided crates before a local check.
use relax_runner::{HelpLine::*, HostCommand};
use relax_compiler::{code_view, json::Json};

pub const COMMAND: HostCommand = HostCommand {
    name: "code",
    row: ("code <query> <package> ...", "explore checked Rust and Splash code"),
    title: "Query a package in the resident check server or load it once",
    page: &[
        Usage("code <query> <package> [target] [destination] [--json] [--budget N]"),
        Row("tree [scope] --depth N | outline <scope>", "browse modules, files and signatures"),
        Row("item | slice | invariants | splash", "read source, related signatures and design notes"),
        Row("callers | callees [--depth N] | path <from> <to> [--max-depth N]", "follow resolved calls"),
        Row("uses [--kind read|write|call|type|impl|construct|match]", "find references"),
        Row("writers | readers | constructors | matchers | impls", "find typed sites"),
        Row("locks | unsafe-surface | hot-check | impact | tests", "audit a scope or symbol"),
        Row("file <path.rs|symbol> [--lines START:END] [--outline] [--raw]", "read a whole source file"),
        Row("effects [target]", "effect contracts, witness chains, audits and violations"),
        Row("affected [path...]", "tests that reach the items of changed files"),
        Row("ir | asm <fn> [--tier o1|o3] [--arch host]", "one function's Relax RIR or disassembly, with counts"),
        Row("asm <fn> --live <pid|socket>", "the code a running app holds (--pid is the same)"),
        Row("patch <target> --file <replacement> [--apply]", "replace one item's bytes"),
        Row("rename <target> <new_name> [--apply]", "rename every verified site"),
        Text("Use --tests to include cfg(test) in a one-shot check. Targets accept paths, suffixes or item keys."),
        Text("Budgets charge one token per UTF-8 byte, a conservative upper bound for byte-pair tokenizers."),
    ],
    main: run,
};

fn parse(args: &[String]) -> Result<(String, Json), String> {
    let mut args = args.iter().map(String::as_str);
    let op = args.next().ok_or("expected a query")?;
    if !code_view::COMMANDS.contains(&op) { return Err(format!("unknown query '{op}'")); }
    let mut params = Vec::new();
    let mut positional = Vec::new();
    let mut flags = Vec::new();
    let mut json = false;
    let mut replacement = None;
    while let Some(arg) = args.next() {
        let mut next = || args.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg {
            "--json" => json = true,
            "--apply" if matches!(op, "patch" | "rename") => params.push(("apply".into(), Json::Bool(true))),
            "--outline" | "--raw" if op == "file" => params.push((arg[2..].into(), Json::Bool(true))),
            "--lines" if op == "file" => params.push(("lines".into(), Json::Str(next()?.into()))),
            "--file" if op == "patch" => replacement = Some(next()?.to_owned()),
            "--budget" | "--depth" | "--max-depth" => {
                let n = next()?.parse::<usize>().map_err(|_|format!("{arg} expects a nonnegative integer"))?;
                params.push((arg[2..].replace('-', "_"), Json::Num(n as f64)));
            }
            "--tier" | "--arch" if matches!(op, "ir" | "asm") => params.push((arg[2..].into(), Json::Str(next()?.into()))),
            "--live" | "--pid" if matches!(op, "ir" | "asm") => params.push(("live".into(), Json::Str(next()?.into()))),
            "--kind" => params.push(("kind".into(), Json::Str(next()?.into()))),
            "--lib" | "--tests" => flags.push(Json::Str(arg.into())),
            "--bin" | "--test" => flags.extend([Json::Str(arg.into()), Json::Str(next()?.into())]),
            a if a.starts_with('-') => return Err(format!("unknown option '{a}'")),
            _ => positional.push(arg),
        }
    }
    if let Some(path) = replacement {
        let text = std::fs::read_to_string(&path).map_err(|e| format!("{path}: {e}"))?;
        params.push(("text".into(), Json::Str(text)));
    }
    // `affected` takes changed files where the other queries take a target.
    if op == "affected" && positional.len() > 1 {
        let paths = positional.split_off(1).into_iter().map(|p| Json::Str(p.into())).collect();
        params.push(("paths".into(), Json::Arr(paths)));
    }
    if positional.is_empty() || positional.len() > if matches!(op, "path" | "rename") { 3 } else { 2 } {
        return Err("expected <package> [target] [destination]".into());
    }
    for (name, value) in ["pkg", "target", "to"].iter().zip(positional) {
        params.push((name.to_string(), Json::Str(value.into())));
    }
    params.push(("json".into(), Json::Bool(json)));
    params.push(("flags".into(), Json::Arr(flags)));
    Ok((format!("code.{op}"), Json::Obj(params)))
}

/// The `inspect` words that answer a `--live` query from the running app's own code.
fn live_words(method: &str, params: &Json) -> Result<Option<Vec<String>>, String> {
    let word = |key| params.get(key).map(Json::str);
    let Some(app) = word("live") else { return Ok(None) };
    if method != "code.asm" { return Err("a running app answers `code asm` only; drop --live for the RIR".into()); }
    if params.get("tier").is_some() || params.get("arch").is_some() {
        return Err("--live shows the code that runs: it takes no --tier or --arch".into());
    }
    let symbol = word("target").ok_or("asm needs a target")?;
    let mut words = vec!["inspect".to_string(), app.into(), "asm".into(), symbol.into()];
    if matches!(params.get("json"), Some(Json::Bool(true))) { words.push("as=json".into()); }
    Ok(Some(words))
}

fn run(args: &[String]) -> i32 {
    let result = parse(args).and_then(|(method, params)| {
        if let Some(words) = live_words(&method, &params)? {
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let status = std::process::Command::new(exe).args(words).status().map_err(|e| e.to_string())?;
            return if status.success() { Ok(String::new()) } else { Err("the live query failed".into()) };
        }
        (crate::HOST.run_host)();
        (crate::HOST.provide)();
        let sess = relax_compiler::session_from_env(&["makepad".into(), "code".into()])?;
        code_view::request(&sess, &method, params)
    });
    match result {
        Ok(s) => { print!("{s}"); 0 }
        Err(e) => { eprintln!("makepad code: {e} (see makepad help code)"); 2 }
    }
}

#[test]
fn code_paths_and_flags() {
    let parse_words = |s: &str| parse(&s.split_whitespace().map(String::from).collect::<Vec<_>>());
    let (method, p) = parse_words("path p a b --max-depth 3 --json").unwrap();
    assert_eq!(method, "code.path");
    assert_eq!(p.get("to").unwrap().str(), "b");
    assert_eq!(p.get("max_depth").unwrap().num(), 3.0);
    assert!(parse_words("tree p --budget -1").is_err());
    assert!(parse_words("item p a b").is_err());
    let (_, p) = parse_words("rename p old new --apply").unwrap();
    assert_eq!((p.get("target").unwrap().str(), p.get("to").unwrap().str()), ("old", "new"));
    let (_, p) = parse_words("affected p src/a.rs src/b.rs").unwrap();
    assert_eq!(p.get("paths").unwrap().arr().len(), 2);
    assert!(parse_words("item p a --apply").is_err());
    let (method, p) = parse_words("asm p f --tier o1 --arch host --budget 900 --json").unwrap();
    assert_eq!(method, "code.asm");
    assert_eq!((p.get("tier").unwrap().str(), p.get("arch").unwrap().str()), ("o1", "host"));
    assert_eq!(p.get("budget").unwrap().num(), 900.0);
    assert!(live_words(&method, &p).unwrap().is_none());
    let (method, p) = parse_words("asm p f --live 42 --json").unwrap();
    assert_eq!(live_words(&method, &p).unwrap().unwrap(), ["inspect", "42", "asm", "f", "as=json"]);
    let (method, p) = parse_words("ir p f --pid 42").unwrap();
    assert_eq!(method, "code.ir");
    assert!(live_words(&method, &p).is_err());
    let (method, p) = parse_words("asm p f --live 42 --tier o3").unwrap();
    assert!(live_words(&method, &p).is_err());
    assert!(parse_words("item p a --tier o1").is_err());
}
