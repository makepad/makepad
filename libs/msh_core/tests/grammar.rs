#![forbid(unsafe_code)]

use makepad_msh_core::*;

fn shell(src: &str) -> Submission { parse(src, None).unwrap() }

#[test]
fn round_trip_and_protected_words() {
    for s in [
        "ls -lat /src/os/*.rs", "cat .gitignore ./a-b 'x y' -- -draft", "rg 'a|b$' src",
        "http 'https://example.invalid/a?x=1&y=2'", "echo foo#v2 # note", "echo \"${name}.csv\" ''",
        "cat <a | head -n 2 >b 2>err", "rm '-rf'", "echo @@ '\\' a\\ b 'a'\\''b'",
        "let results = ls .gitignore\r\n$results | sort .size desc && echo $? || echo no",
        "cat $7.rows[0].path", "echo 2 >file", "echo x2>file", "echo 2>file",
        "echo '💡' | \n head -n1 &", "echo hi\\\nthere",
    ] {
        let parsed = shell(s);
        assert_eq!(&*parsed.source, s);
        let printed = parsed.pretty();
        assert_eq!(shell(&printed).pretty(), printed);
    }
    let ls = &shell("ls -lat /src/os/*.rs").pipelines[0].stages[0];
    assert_eq!(ls.flags, ["-l", "-a", "-t"]);
    assert!(ls.args[0].has_pattern());
    let rm = &shell("rm '-rf'").pipelines[0].stages[0];
    assert!(rm.flags.is_empty());
    assert_eq!(rm.args[0].literal().as_deref(), Some("-rf"));
    assert_eq!(shell("cat .gitignore ./a-b 'x y' -- -draft").pipelines[0].stages[0].args.len(), 4);
    assert_eq!(shell("echo foo#v2 # note").pipelines[0].stages[0].args[0].bare(), Some("foo#v2"));
}

#[test]
fn no_admission_of_broken_lists_or_conflicting_channels() {
    for s in [
        "cat a >b | wc", "echo x 2>&1", "echo hi 4>b", "cat a >>b >c", "cat <a | cat <b",
        "cat a >b 2>b", "echo hi >*", "echo $(pwd)", "let big = (ls /cache)", "mkdir work; ls | | head",
        "mkdir work; ls -z", "mkdir work; bogus", "mkdir a; from json", "cd here &", "echo hi && cd a &",
        "http https://example.invalid/a?x=1&y=2", "echo $0", "cat $3abc", "echo $1[01]", "echo $1[",
        "ls | cat", "cat f | grep a f", "echo '\0'", "echo 1\r2", "echo a;;echo b",
    ] { assert!(parse(s, None).is_err(), "{s}"); }
    for s in ["=", "ls |", "let x =", "echo \\", "echo 'é", "echo hi &&", "cat a >", "echo \""] {
        assert!(needs_continuation(s, None), "{s}");
    }
    for (i, _) in "echo 👋α\\ β".char_indices() {
        let _ = parse(&"echo 👋α\\ β"[..i], None);
    }
}

#[test]
fn very_long_line_and_cached_completions() {
    let line = format!("echo {}", "a".repeat(1_000_000));
    let parsed = shell(&line);
    assert_eq!(parsed.pipelines[0].stages[0].args[0].span, Span::new(5, line.len()));
    let c = Completer { fields: vec!["size".into()], blocks: vec![7], paths: vec!["a b".into()], ..Default::default() };
    assert_eq!(c.complete("ls --g"), ["--grid"]);
    assert_eq!(c.complete("trash r"), ["restore"]);
    assert_eq!(c.complete("cat a"), ["'a b'"]);
    assert_eq!(c.complete("ls | select .s"), [".size"]);
    assert_eq!(c.complete("$7"), ["$7"]);
}
