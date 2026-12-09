//! Fidelity tests for `softvm.accel`. Pinned outputs were recorded with the real
//! tools (GNU grep 3.12, GNU findutils 4.11, ripgrep 15) on the same trees,
//! with directory entries in byte order as the guest's VFS lists them.

mod bounds;
mod common;

use common::{check, drive, falls_back, gnu_tree, ignore_tree, late, rg_tree, run, Ctx, MockVfs};
use makepad_os_arm64_softvm_accel::glob::{compile_glob, glob_match, parse_ignore_file, GlobOpts, IgnoreMatch, IgnoreScope, IgnoreStack};
use makepad_os_arm64_softvm_accel::regex_nfa::{CaseMode, Dialect, MatchCache, Regex, RegexConfig, RegexSyntax};
use makepad_os_arm64_softvm_accel::{AccelRunner, AccelStep, AccelTool, MAX_IGNORE_RULES};

fn regex(pattern: &str, dialect: Dialect, case: CaseMode) -> Result<Regex, &'static str> {
    let cfg = RegexConfig { syntax: RegexSyntax::Extended, dialect, case, word: false, line: false };
    Regex::new(&[pattern.to_string()], &cfg).map_err(|fb| fb.reason)
}

fn rust(pattern: &str) -> Regex {
    regex(pattern, Dialect::Rust, CaseMode::Sensitive).unwrap_or_else(|r| panic!("`{pattern}`: {r}"))
}

fn find(re: &Regex, hay: &str) -> Option<(usize, usize)> {
    re.find_at(hay.as_bytes(), 0, &mut MatchCache::new())
}

#[test]
fn regex_nfa_linear_time_caps_and_unicode_word_boundaries() {
    // Catastrophic-backtracking shapes run in linear NFA steps.
    for pattern in ["(a+)+b", "(a|aa)+b", "(a+){10}b"] {
        let re = rust(pattern);
        let mut steps = [0u64; 2];
        for (i, n) in [200usize, 400].into_iter().enumerate() {
            let hay = format!("{}cb", "a".repeat(n));
            let mut cache = MatchCache::new();
            assert!(!re.is_match(hay.as_bytes(), &mut cache), "`{pattern}` must not match");
            steps[i] = cache.steps;
            let bound = 4 * (n as u64 + 3) * re.inst_count() as u64;
            assert!(cache.steps <= bound, "`{pattern}` took {} steps on {n} bytes (bound {bound})", cache.steps);
        }
        assert!(steps[1] <= steps[0] * 5 / 2 + 64, "`{pattern}` grows superlinearly: {steps:?}");
    }

    // Caps, all before byte #1.
    assert_eq!(regex(&"a".repeat(16_385), Dialect::Rust, CaseMode::Sensitive).err(), Some("pattern exceeds MAX_PATTERN_BYTES"));
    let nested = |depth: usize| format!("{}a{}", "(".repeat(depth), ")".repeat(depth));
    assert!(regex(&nested(64), Dialect::Rust, CaseMode::Sensitive).is_ok(), "nesting 64 is allowed");
    assert!(regex(&nested(65), Dialect::Rust, CaseMode::Sensitive).is_err(), "nesting 65 is refused");
    assert!(regex("a{1000,1000}", Dialect::Rust, CaseMode::Sensitive).is_ok(), "1000 expanded insts fit");
    for pattern in ["(?:abcde){1000,1000}", "(a{100}){50}"] {
        assert_eq!(regex(pattern, Dialect::Rust, CaseMode::Sensitive).err(), Some("compiled regex exceeds MAX_NFA_INSTS"), "`{pattern}`");
    }
    for pattern in ["(a)\\1", "(?=a)", "(?<!a)b", "\\p{L}", "\\pL", "\\P{L}", "(", "[z-a]", "a{5,2}", "(?x)a"] {
        assert!(regex(pattern, Dialect::Rust, CaseMode::Sensitive).is_err(), "`{pattern}` must fall back");
    }
    assert!(regex("\\(a\\)\\1", Dialect::GnuUtf8, CaseMode::Sensitive).is_err(), "GNU backreference");
    assert!(regex("é", Dialect::Rust, CaseMode::Insensitive).is_err(), "non-ASCII -i");
    assert!(regex("é", Dialect::Rust, CaseMode::Smart).is_err(), "non-ASCII smart case that turns insensitive");
    assert!(regex("É", Dialect::Rust, CaseMode::Smart).is_ok(), "uppercase makes smart case sensitive");
    assert!(regex("(?i)é", Dialect::Rust, CaseMode::Sensitive).is_err(), "non-ASCII (?i)");

    // Unicode classes and word boundaries on UTF-8 text.
    assert_eq!(find(&rust("\\w+"), "café!"), Some((0, 5)), "\\w spans é");
    for word in ["ж", "λ", "ß", "ٹ"] {
        assert_eq!(find(&rust("^\\w$"), word), Some((0, word.len())), "\\w matches {word}");
    }
    assert_eq!(find(&rust("\\d+"), "x٠١٢٣y"), Some((1, 9)), "\\d matches Arabic-Indic digits");
    assert_eq!(find(&rust("\\s"), "a\u{a0}b"), Some((1, 3)), "\\s matches U+00A0");
    assert_eq!(find(&rust("\\s"), "a\u{3000}b"), Some((1, 4)), "\\s matches U+3000");
    assert_eq!(find(&rust("\\bfoo\\b"), "a foo b"), Some((2, 5)));
    assert_eq!(find(&rust("\\bfoo\\b"), "foobar"), None);
    assert_eq!(find(&rust("\\bfoo"), "éfoo"), None, "é is a word char, so no boundary before foo");
    assert_eq!(find(&rust("fn \\w+"), "pub fn café()"), Some((4, 12)));
    assert_eq!(find(&rust("f\\b"), "café"), None, "no \\b between f and é");
    assert_eq!(find(&rust("f\\B"), "café"), Some((2, 3)), "\\B between f and é");
    assert_eq!(find(&rust("\\D+"), "١x"), Some((2, 3)), "\\D skips a Unicode digit");
    let gnu = |dialect| regex("\\w", dialect, CaseMode::Sensitive).expect("GNU \\w");
    assert_eq!(find(&gnu(Dialect::GnuUtf8), "é"), Some((0, 2)), "UTF-8 locale: é is a word char");
    assert_eq!(find(&gnu(Dialect::GnuC), "é"), None, "C locale: bytes, ASCII classes");
    assert_eq!(find(&rust("(?i)k"), "\u{212a}"), Some((0, 3)), "Rust folds k to the Kelvin sign");
}

#[test]
fn glob_dp_non_recursive_and_gitignore_precedence() {
    let long = "a".repeat(500);
    assert_eq!(glob_match("a*a*a*a*a*a*a*a*b", &long, true, false), Ok(false));
    assert_eq!(glob_match("a*a*a*a*a*a*a*a*", &long, false, false), Ok(true));

    // `find -path` (`*` crosses `/`) versus gitignore and `rg -g` globs.
    assert_eq!(glob_match("src/*.rs", "src/a/b.rs", false, false), Ok(true));
    assert_eq!(glob_match("src/*.rs", "src/a/b.rs", true, false), Ok(false));
    assert_eq!(glob_match("src/*.rs", "src/b.rs", true, false), Ok(true));
    for (pattern, text, want) in [
        ("**/foo", "foo", true),
        ("**/foo", "a/b/foo", true),
        ("foo/**", "foo/a/b", true),
        ("foo/**", "foo", false),
        ("a/**/b", "a/b", true),
        ("a/**/b", "a/x/y/b", true),
        ("a/**/b", "a/xb", false),
        ("{x,y}.rs", "y.rs", true),
        ("[!a]b", "cb", true),
        ("[]a]b", "]b", true),
        ("[a-]b", "-b", true),
        ("\\*b", "*b", true),
        ("\\*b", "xb", false),
        ("?.rs", "é.rs", false),
        ("??.rs", "é.rs", true),
    ] {
        assert_eq!(glob_match(pattern, text, true, false), Ok(want), "`{pattern}` on `{text}`");
    }
    assert_eq!(glob_match("{x,y}.rs", "y.rs", false, false), Ok(false), "fnmatch has no braces");
    assert_eq!(glob_match("CTX*", "ctx.txt", false, true), Ok(true), "-iname folds ASCII");
    assert!(glob_match("É*", "É", false, true).is_err(), "-iname with a non-ASCII pattern falls back");
    assert!(compile_glob("é", GlobOpts { path_sep_aware: false, ascii_ci: false, utf8: false }).is_err(), "C locale non-ASCII glob");

    // ripgrep's precedence: .rgignore > .ignore > .gitignore, deepest first.
    let rules = |text: &str| parse_ignore_file(text.as_bytes()).expect("ignore file");
    let mut stack = IgnoreStack::new();
    let mut fuel = u64::MAX;
    let root = IgnoreScope { base_len: 0, has_git: true, rgignore: vec![], ignore: vec![], gitignore: rules("# c\n\n*.log\n!keep.log\n/root.txt\nbuild/\n\\#hash\n") };
    stack.push_dir_scope(root).expect("root scope");
    assert_eq!(stack.matched("app.log", false, &mut fuel), IgnoreMatch::Ignore);
    assert_eq!(stack.matched("keep.log", false, &mut fuel), IgnoreMatch::Whitelist);
    assert_eq!(stack.matched("root.txt", false, &mut fuel), IgnoreMatch::Ignore, "anchored /root.txt");
    assert_eq!(stack.matched("src/root.txt", false, &mut fuel), IgnoreMatch::None, "anchored rule stays at its root");
    assert_eq!(stack.matched("src/x.log", false, &mut fuel), IgnoreMatch::Ignore, "unanchored *.log at any depth");
    assert_eq!(stack.matched("build", true, &mut fuel), IgnoreMatch::Ignore, "build/ matches the directory");
    assert_eq!(stack.matched("docs/build", false, &mut fuel), IgnoreMatch::None, "build/ skips files");
    assert_eq!(stack.matched("#hash", false, &mut fuel), IgnoreMatch::Ignore, "\\# escapes a comment");
    let prec = IgnoreScope { base_len: "prec/".len(), has_git: false, rgignore: rules("!y.txt\n"), ignore: rules("x.txt\ny.txt\n"), gitignore: rules("!x.txt\n!important.rs\n") };
    stack.push_dir_scope(prec).expect("prec scope");
    assert_eq!(stack.matched("prec/x.txt", false, &mut fuel), IgnoreMatch::Ignore, ".ignore beats .gitignore");
    assert_eq!(stack.matched("prec/y.txt", false, &mut fuel), IgnoreMatch::Whitelist, ".rgignore beats .ignore");
    assert_eq!(stack.matched("prec/important.rs", false, &mut fuel), IgnoreMatch::Whitelist, "!important.rs");
    assert_eq!(stack.matched("prec/a.log", false, &mut fuel), IgnoreMatch::Ignore, "parent .gitignore still applies");
    stack.pop_dir_scope();
    assert_eq!(stack.depth(), 1);

    // The cap counts simultaneously active rules; popping frees the quota.
    let many = |n: usize| (0..n).map(|i| format!("r{i}\n")).collect::<String>();
    let big = || IgnoreScope { base_len: 0, has_git: false, rgignore: vec![], ignore: rules(&many(3_000)), gitignore: vec![] };
    let mut stack = IgnoreStack::new();
    stack.push_dir_scope(big()).expect("3000 rules");
    let extra = IgnoreScope { base_len: 2, has_git: false, rgignore: rules(&many(1_097)), ignore: vec![], gitignore: vec![] };
    assert!(stack.push_dir_scope(extra).is_err(), "4097 active rules exceed MAX_IGNORE_RULES");
    let fits = IgnoreScope { base_len: 2, has_git: false, rgignore: rules(&many(MAX_IGNORE_RULES - 3_000)), ignore: vec![], gitignore: vec![] };
    stack.push_dir_scope(fits).expect("exactly MAX_IGNORE_RULES");
    assert_eq!(stack.active_rules(), MAX_IGNORE_RULES);
    stack.pop_dir_scope();
    stack.pop_dir_scope();
    assert_eq!(stack.active_rules(), 0);
    stack.push_dir_scope(big()).expect("a sibling scope after popping");
    assert!(parse_ignore_file(many(MAX_IGNORE_RULES + 1).as_bytes()).is_err(), "one file over the cap");
}

#[test]
fn accel_rg_grep_find_pinned_fidelity_fixtures() {
    let warn70 = "WARNING: stopped searching binary file after match (found \"\\0\" byte around offset 70010)\n";

    // ripgrep on the tree with hidden entries and binary files.
    let (mut v, cwd) = rg_tree();
    let ctx = Ctx::new(cwd);
    let rg = |v: &mut MockVfs, line: &str, stdout: &[u8], code: i32| check(v, &ctx, line, stdout, b"", code);
    rg(&mut v, "rg -0 foo @ ctx.txt one.txt", b"ctx.txt\0foo1\nctx.txt\0foo2\nctx.txt\0foo3\nctx.txt\0foo4\n", 0);
    rg(&mut v, "rg -0 -n foo @ ctx.txt src", b"ctx.txt\x001:foo1\nctx.txt\x003:foo2\nctx.txt\x006:foo3\nctx.txt\x0011:foo4\nsrc/a.rs\x001:foo rs\n", 0);
    rg(&mut v, "rg -0 -c foo @ ctx.txt src", b"ctx.txt\x004\nsrc/a.rs\x001\n", 0);
    rg(&mut v, "rg -0 -l foo @ ctx.txt src", b"ctx.txt\0src/a.rs\0", 0);
    rg(&mut v, "rg -0 -A1 foo @ ctx.txt", b"foo1\nbar\nfoo2\nbaz\n--\nfoo3\nx\n--\nfoo4\n", 0);
    rg(&mut v, "rg -o x* @ one.txt", b"\n\n\n\n", 0);
    rg(&mut v, "rg -o -n b* @ one.txt", b"1:\n1:b\n1:\n", 0);
    rg(&mut v, "rg -o -v foo @ ctx.txt", b"bar\nbaz\nqux\nx\ny\nz\nw\n", 0);
    rg(&mut v, "rg -c -o o @ ctx.txt", b"8\n", 0);
    rg(&mut v, "rg -m1 -A2 foo @ ctx.txt", b"foo1\nbar\nfoo2\n", 0);
    rg(&mut v, "rg -m2 -A3 foo @ ctx.txt", b"foo1\nbar\nfoo2\nbaz\nqux\nfoo3\n", 0);
    rg(&mut v, "rg -n -B1 -A1 foo @ ctx.txt", b"1:foo1\n2-bar\n3:foo2\n4-baz\n5-qux\n6:foo3\n7-x\n--\n10-w\n11:foo4\n", 0);
    rg(&mut v, "rg -C1 foo @ ctx.txt one.txt", b"ctx.txt:foo1\nctx.txt-bar\nctx.txt:foo2\nctx.txt-baz\nctx.txt-qux\nctx.txt:foo3\nctx.txt-x\n--\nctx.txt-w\nctx.txt:foo4\n", 0);
    rg(&mut v, "rg -A1 abc @ one.txt ctx.txt", b"one.txt:abc\n", 0);
    rg(&mut v, "rg -g *.rs foo", b"src/.h.rs:foo hidden\nsrc/a.rs:foo rs\n", 0);
    let txt = format!("ctx.txt:foo1\nctx.txt:foo2\nctx.txt:foo3\nctx.txt:foo4\nlate70.txt:foo early\nlate70.txt: {warn70}");
    rg(&mut v, "rg -g *.txt foo", txt.as_bytes(), 0);
    rg(&mut v, "rg -g !*.txt -l foo", b"src/a.rs\n", 0);
    rg(&mut v, "rg --files", b"anc.txt\nbin.dat\nctx.txt\nlate.txt\nlate70.txt\none.txt\nsrc/a.rs\n", 0);
    let dot = format!("./ctx.txt:foo1\n./ctx.txt:foo2\n./ctx.txt:foo3\n./ctx.txt:foo4\n./late70.txt:foo early\n./late70.txt: {warn70}./src/a.rs:foo rs\n");
    rg(&mut v, "rg foo @ .", dot.as_bytes(), 0);
    rg(&mut v, "rg -l foo", b"ctx.txt\nlate70.txt\nsrc/a.rs\n", 0);
    rg(&mut v, "rg \\Aab @ anc.txt", b"ab\nab\n", 0);
    rg(&mut v, "rg ab\\z @ anc.txt", b"ab\nab\n", 0);
    rg(&mut v, "rg -c ^ @ one.txt ctx.txt", b"one.txt:1\nctx.txt:11\n", 0);
    rg(&mut v, "rg --files -g nomatch", b"", 1);
    rg(&mut v, "rg -w foo! @ ctx.txt", b"", 1);
    rg(&mut v, "rg -v -c foo @ ctx.txt", b"7\n", 0);
    rg(&mut v, "rg foo @ src/a.rs", b"foo rs\n", 0);
    rg(&mut v, "rg -H foo @ src/a.rs", b"src/a.rs:foo rs\n", 0);
    rg(&mut v, "rg -I -N foo @ src ctx.txt", b"foo rs\nfoo1\nfoo2\nfoo3\nfoo4\n", 0);
    rg(&mut v, "rg foo @ src/ ./src", b"src/a.rs:foo rs\n./src/a.rs:foo rs\n", 0);
    rg(&mut v, "rg -e foo -e bar -o @ ctx.txt", b"foo\nbar\nfoo\nfoo\nfoo\n", 0);
    rg(&mut v, "rg -i K @ one.txt", b"", 1);
    rg(&mut v, "rg -i ABC @ one.txt", b"abc\n", 0);
    rg(&mut v, "rg -o a|ab @ anc.txt", b"a\na\n", 0);
    rg(&mut v, "rg -m0 foo @ ctx.txt", b"", 1);
    rg(&mut v, "rg -lv foo @ ctx.txt one.txt", b"ctx.txt\none.txt\n", 0);
    rg(&mut v, "rg --color=never --no-heading -F foo1 @ ctx.txt", b"foo1\n", 0);
    rg(&mut v, "rg --hidden -l hid", b".hid/x.txt\nsrc/.h.rs\n", 0);
    rg(&mut v, "rg --no-ignore -l hid", b"", 1);
    rg(&mut v, "rg -l foo @ .hid", b".hid/x.txt\n", 0);
    for explicit_binary in ["rg -l foo @ bin.dat", "rg foo @ late.txt", "rg foo @ late70.txt"] {
        assert_eq!(falls_back(&mut v, &ctx, explicit_binary), "rg binary file named explicitly");
    }

    // ripgrep on the tree with nested ignore files.
    let (mut v, cwd) = ignore_tree();
    let ctx = Ctx::new(cwd);
    let rg = |v: &mut MockVfs, line: &str, stdout: &[u8], code: i32| check(v, &ctx, line, stdout, b"", code);
    rg(&mut v, "rg -n -m1 -A2 foo @ ctx.txt", b"1:foo1\n2-bar\n3:foo2\n", 0);
    rg(&mut v, "rg -n -m1 -A2 -B1 foo @ ctx.txt", b"1:foo1\n2-bar\n3:foo2\n", 0);
    rg(&mut v, "rg -A1 -e foo1 -e abc @ ctx.txt one.txt", b"ctx.txt:foo1\nctx.txt-bar\n--\none.txt:abc\n", 0);
    rg(&mut v, "rg -o -m1 o @ ctx.txt", b"o\no\n", 0);
    rg(&mut v, "rg -c -m2 foo @ ctx.txt", b"2\n", 0);
    rg(&mut v, "rg -v . @ empty.txt one.txt", b"", 1);
    rg(&mut v, "rg -l -v x @ empty.txt one.txt", b"one.txt\n", 0);
    rg(&mut v, "rg --files", b"ctx.txt\ndocs/build\nempty.txt\ngen/important.rs\nkeep.log\none.txt\nprec/y.txt\nsrc/nested/root.txt\nwords.txt\n", 0);
    let no_ignore = b"app.log\nbuild/gen.rs\nctx.txt\ndocs/build\nempty.txt\ngen/a.rs\ngen/important.rs\nkeep.log\none.txt\nprec/x.txt\nprec/y.txt\nroot.txt\nsrc/nested/root.txt\ntarget/debug/out.rs\nwords.txt\n";
    rg(&mut v, "rg --files --no-ignore", no_ignore, 0);
    let hidden = ".gitignore\nctx.txt\ndocs/build\nempty.txt\ngen/.gitignore\ngen/important.rs\nkeep.log\none.txt\nprec/.gitignore\nprec/.ignore\nprec/.rgignore\nprec/y.txt\nsrc/nested/root.txt\nwords.txt\n";
    rg(&mut v, "rg --files --hidden", format!(".git/config\n.git/info/exclude\n{hidden}").as_bytes(), 0);
    rg(&mut v, "rg --files --hidden -g !.git", hidden.as_bytes(), 0);
    rg(&mut v, "rg --max-depth 1 --files", b"ctx.txt\nempty.txt\nkeep.log\none.txt\nwords.txt\n", 0);
    rg(&mut v, "rg --max-depth 0 --files", b"", 1);
    rg(&mut v, "rg -l foo @ prec gen", b"prec/y.txt\ngen/important.rs\n", 0);
    rg(&mut v, "rg -g gen/*.rs --files", b"gen/a.rs\ngen/important.rs\n", 0);
    rg(&mut v, "rg -g /gen --files", b"", 1);
    rg(&mut v, "rg -g *.rs -g !important.rs --files", b"gen/a.rs\n", 0);
    rg(&mut v, "rg -g !important.rs -g *.rs --files", b"gen/a.rs\ngen/important.rs\n", 0);
    rg(&mut v, "rg -t rust --files", b"gen/important.rs\n", 0);
    rg(&mut v, "rg -T rust --files", b"ctx.txt\ndocs/build\nempty.txt\nkeep.log\none.txt\nprec/y.txt\nsrc/nested/root.txt\nwords.txt\n", 0);
    rg(&mut v, "rg -t rust -T rust --files", b"", 1);
    rg(&mut v, "rg -w foo @ words.txt", b"foo_bar foo-bar foo\n", 0);
    rg(&mut v, "rg -o -w foo @ words.txt", b"foo\nfoo\n", 0);
    rg(&mut v, "rg -S FOO @ words.txt", b"", 1);
    rg(&mut v, "rg -S \\W+ -o @ words.txt", b" \n-\n \n", 0);
    rg(&mut v, "rg -S -o \\w+ @ one.txt", b"abc\n", 0);
    rg(&mut v, "rg -x abc|zzz @ one.txt", b"abc\n", 0);
    rg(&mut v, "rg -F a.c @ one.txt", b"", 1);
    rg(&mut v, "rg --files @ target", b"target/debug/out.rs\n", 0);
    rg(&mut v, "rg foo @ root.txt", b"foo root\n", 0);
    rg(&mut v, "rg -c foo @ empty.txt", b"", 1);
    rg(&mut v, "rg -c -v foo @ empty.txt", b"", 1);
    rg(&mut v, "rg --files -0", b"ctx.txt\0docs/build\0empty.txt\0gen/important.rs\0keep.log\0one.txt\0prec/y.txt\0src/nested/root.txt\0words.txt\0", 0);
    rg(&mut v, "rg [[:upper:]] @ one.txt", b"", 1);
    rg(&mut v, "rg -c \\bfoo\\b @ words.txt", b"1\n", 0);
    rg(&mut v, "rg (?i)ABC @ one.txt", b"abc\n", 0);
    rg(&mut v, "rg -l foo @ gen/a.rs", b"gen/a.rs\n", 0);
    assert_eq!(falls_back(&mut v, &ctx, "rg -l foo @ link.rs"), "symlink operand", "the shim passes stat()ed operands");
    let mut bang = MockVfs::new();
    let bang_cwd = bang.mkdir("w");
    bang.file("w/bang.txt", b"say foo! now\nfoo!x\n");
    check(&mut bang, &Ctx::new(bang_cwd), "rg -w foo! @ bang.txt", b"say foo! now\n", b"", 0);
    check(&mut bang, &Ctx::new(bang_cwd), "rg -o -w foo! @ bang.txt", b"foo!\n", b"", 0);

    // GNU grep -r, never following walked symlinks.
    check(&mut v, &ctx, "grep -rl foo", b".git/config\napp.log\nbuild/gen.rs\nctx.txt\ndocs/build\ngen/a.rs\ngen/important.rs\nkeep.log\nprec/x.txt\nprec/y.txt\nroot.txt\nsrc/nested/root.txt\ntarget/debug/out.rs\nwords.txt\n", b"", 0);
    check(&mut v, &ctx, "find . @ -type l", b"./link.rs\n", b"", 0);
    check(&mut v, &ctx, "find . @ -maxdepth 1 -type l -o -name *.log -print", b"./app.log\n./keep.log\n", b"", 0);

    let (mut v, cwd) = gnu_tree();
    let mut ctx = Ctx::new(cwd);
    let bin = |files: &[&str]| files.iter().map(|f| format!("grep: {f}: binary file matches\n")).collect::<String>();
    let all = b"ctx.txt:foo1\nctx.txt:foo2\nctx.txt:foo3\nctx.txt:foo4\nsrc/a.rs:foo rs\nutf.txt:caf\xc3\xa9 foo\nwords.txt:foo_bar foo-bar foo\n";
    check(&mut v, &ctx, "grep -r foo", all, bin(&["bin.dat", "late.txt", "latin1.txt"]).as_bytes(), 0);
    let dot = b"./ctx.txt:foo1\n./ctx.txt:foo2\n./ctx.txt:foo3\n./ctx.txt:foo4\n./src/a.rs:foo rs\n./utf.txt:caf\xc3\xa9 foo\n./words.txt:foo_bar foo-bar foo\n";
    check(&mut v, &ctx, "grep -r foo @ .", dot, bin(&["./bin.dat", "./late.txt", "./latin1.txt"]).as_bytes(), 0);
    let g = |v: &mut MockVfs, ctx: &Ctx, line: &str, stdout: &[u8], code: i32| check(v, ctx, line, stdout, b"", code);
    g(&mut v, &ctx, "grep -r foo @ src/", b"src/a.rs:foo rs\n", 0);
    g(&mut v, &ctx, "grep -rc foo", b"bin.dat:2\nctx.txt:4\nempty.txt:0\nlate.txt:2\nlatin1.txt:1\none.txt:0\nsrc/a.rs:1\nutf.txt:1\nwords.txt:1\n", 0);
    g(&mut v, &ctx, "grep -rl foo", b"bin.dat\nctx.txt\nlate.txt\nlatin1.txt\nsrc/a.rs\nutf.txt\nwords.txt\n", 0);
    g(&mut v, &ctx, "grep -rL foo", b"empty.txt\none.txt\n", 0);
    g(&mut v, &ctx, "grep -rI foo", b"ctx.txt:foo1\nctx.txt:foo2\nctx.txt:foo3\nctx.txt:foo4\nsrc/a.rs:foo rs\nutf.txt:caf\xc3\xa9 foo\nwords.txt:foo_bar foo-bar foo\n", 0);
    g(&mut v, &ctx, "grep -rIL foo", b"bin.dat\nempty.txt\nlate.txt\none.txt\n", 0);
    g(&mut v, &ctx, "grep -r -m1 -A2 foo @ ctx.txt", b"foo1\nbar\nfoo2\n", 0);
    g(&mut v, &ctx, "grep -rn -m1 -A2 foo @ ctx.txt", b"1:foo1\n2-bar\n3-foo2\n", 0);
    g(&mut v, &ctx, "grep -rn -B1 -A1 foo @ ctx.txt", b"1:foo1\n2-bar\n3:foo2\n4-baz\n5-qux\n6:foo3\n7-x\n--\n10-w\n11:foo4\n", 0);
    g(&mut v, &ctx, "grep -r -A1 -e foo1 -e abc @ ctx.txt one.txt", b"ctx.txt:foo1\nctx.txt-bar\n--\none.txt:abc\n", 0);
    g(&mut v, &ctx, "grep -ro x* @ one.txt", b"", 0);
    g(&mut v, &ctx, "grep -ro b* @ one.txt", b"b\n", 0);
    g(&mut v, &ctx, "grep -rov foo @ ctx.txt", b"", 0);
    g(&mut v, &ctx, "grep -rco o @ ctx.txt", b"4\n", 0);
    g(&mut v, &ctx, "grep -rc -m2 foo @ ctx.txt", b"2\n", 0);
    g(&mut v, &ctx, "grep -rv . @ empty.txt one.txt", b"", 1);
    g(&mut v, &ctx, "grep -rh foo @ src ctx.txt", b"foo rs\nfoo1\nfoo2\nfoo3\nfoo4\n", 0);
    g(&mut v, &ctx, "grep -rH foo @ ctx.txt", b"ctx.txt:foo1\nctx.txt:foo2\nctx.txt:foo3\nctx.txt:foo4\n", 0);
    g(&mut v, &ctx, "grep -rw foo @ words.txt", b"foo_bar foo-bar foo\n", 0);
    g(&mut v, &ctx, "grep -row foo @ words.txt", b"foo\nfoo\n", 0);
    g(&mut v, &ctx, "grep -rx abc @ one.txt", b"abc\n", 0);
    g(&mut v, &ctx, "grep -rxi ABC @ one.txt", b"abc\n", 0);
    g(&mut v, &ctx, "grep -rE -o a|ab @ one.txt", b"ab\n", 0);
    g(&mut v, &ctx, "grep -r -o a\\|ab @ one.txt", b"ab\n", 0);
    g(&mut v, &ctx, "grep -rF a.c @ one.txt", b"", 1);
    g(&mut v, &ctx, "grep -r a\\{1,2\\}b @ one.txt", b"abc\n", 0);
    g(&mut v, &ctx, "grep -rE a{1,2}b @ one.txt", b"abc\n", 0);
    g(&mut v, &ctx, "grep -rE a{,2}b @ one.txt", b"abc\n", 0);
    g(&mut v, &ctx, "grep -r a+b @ one.txt", b"", 1);
    g(&mut v, &ctx, "grep -r \\w\\+ @ utf.txt", "café foo\nnaïve\n".as_bytes(), 0);
    g(&mut v, &ctx, "grep -ro \\w\\+ @ utf.txt latin1.txt", "utf.txt:café\nutf.txt:foo\nutf.txt:naïve\nlatin1.txt:caf\nlatin1.txt:foo\n".as_bytes(), 0);
    g(&mut v, &ctx, "grep -rq foo", b"", 0);
    g(&mut v, &ctx, "grep -rq nothing", b"", 1);
    g(&mut v, &ctx, "grep -r -m0 foo @ ctx.txt", b"", 1);
    g(&mut v, &ctx, "grep -r --include=*.rs foo", b"src/a.rs:foo rs\n", 0);
    check(&mut v, &ctx, "grep -r --exclude=*.txt foo", b"src/a.rs:foo rs\n", bin(&["bin.dat"]).as_bytes(), 0);
    let no_src = b"ctx.txt:foo1\nctx.txt:foo2\nctx.txt:foo3\nctx.txt:foo4\nutf.txt:caf\xc3\xa9 foo\nwords.txt:foo_bar foo-bar foo\n";
    check(&mut v, &ctx, "grep -r --exclude-dir=src foo", no_src, bin(&["bin.dat", "late.txt", "latin1.txt"]).as_bytes(), 0);
    let mixed = b"utf.txt:caf\xc3\xa9 foo\nwords.txt:foo_bar foo-bar foo\n";
    check(&mut v, &ctx, "grep -r --include=*.txt --exclude=c* foo", mixed, bin(&["late.txt", "latin1.txt"]).as_bytes(), 0);
    check(&mut v, &ctx, "grep -r foo @ bin.dat late.txt", b"", bin(&["bin.dat", "late.txt"]).as_bytes(), 0);
    g(&mut v, &ctx, "grep -rc foo @ bin.dat late.txt", b"bin.dat:2\nlate.txt:2\n", 0);
    g(&mut v, &ctx, "grep -rI foo @ bin.dat late.txt", b"", 1);
    g(&mut v, &ctx, "grep -r -C1 foo @ ctx.txt one.txt", b"ctx.txt:foo1\nctx.txt-bar\nctx.txt:foo2\nctx.txt-baz\nctx.txt-qux\nctx.txt:foo3\nctx.txt-x\n--\nctx.txt-w\nctx.txt:foo4\n", 0);
    assert_eq!(falls_back(&mut v, &ctx, "grep -r \\d @ one.txt"), "unsupported GNU escape", "GNU warns about a stray \\");
    ctx.locale = "C";
    g(&mut v, &ctx, "grep -r foo @ latin1.txt utf.txt", b"latin1.txt:caf\xe9 foo\nutf.txt:caf\xc3\xa9 foo\n", 0);
    g(&mut v, &ctx, "grep -ro \\w\\+ @ utf.txt", b"caf\nfoo\nna\nve\n", 0);
    g(&mut v, &ctx, "grep -ro . @ utf.txt", b"c\na\nf\n\xc3\n\xa9\n \nf\no\no\nn\na\n\xc3\n\xaf\nv\ne\n", 0);

    // GNU find -P.
    ctx.locale = "C.UTF-8";
    let f = |v: &mut MockVfs, line: &str, stdout: &str| check(v, &ctx, line, stdout.as_bytes(), b"", 0);
    let top = "./.git\n./bin.dat\n./ctx.txt\n./empty.txt\n./empty_dir\n./late.txt\n./latin1.txt\n./one.txt\n./src\n";
    f(&mut v, "find", &format!(".\n{top}./src/a.rs\n./src/sub\n./utf.txt\n./words.txt\n"));
    f(&mut v, "find . @ -maxdepth 1", &format!(".\n{top}./utf.txt\n./words.txt\n"));
    f(&mut v, "find src/", "src/\nsrc/a.rs\nsrc/sub\n");
    f(&mut v, "find . @ -name *.txt -o -name *.rs", "./ctx.txt\n./empty.txt\n./late.txt\n./latin1.txt\n./one.txt\n./src/a.rs\n./utf.txt\n./words.txt\n");
    f(&mut v, "find . @ -type d", ".\n./.git\n./empty_dir\n./src\n./src/sub\n");
    f(&mut v, "find . @ -empty", "./.git\n./empty.txt\n./empty_dir\n./src/sub\n");
    f(&mut v, "find . @ -size -1k", "./.git\n./empty.txt\n./empty_dir\n./src/sub\n");
    f(&mut v, "find . @ -size 1k", ".\n./bin.dat\n./ctx.txt\n./latin1.txt\n./one.txt\n./src\n./src/a.rs\n./utf.txt\n./words.txt\n");
    f(&mut v, "find . @ -size +0c -size -10c", "./latin1.txt\n./one.txt\n./src/a.rs\n");
    f(&mut v, "find . @ -name .git -prune -o -name *.rs -print", "./src/a.rs\n");
    f(&mut v, "find . @ -name .git -prune -o -type f", "./.git\n./bin.dat\n./ctx.txt\n./empty.txt\n./late.txt\n./latin1.txt\n./one.txt\n./src/a.rs\n./utf.txt\n./words.txt\n");
    f(&mut v, "find . @ -path *sub*", "./src/sub\n");
    f(&mut v, "find . @ -mindepth 2", "./src/a.rs\n./src/sub\n");
    f(&mut v, "find . @ -name foo -maxdepth 1", "");
    f(&mut v, "find -P . @ -iname CTX*", "./ctx.txt\n");
    f(&mut v, "find . @ -name a/b", "");
    f(&mut v, "find . @ -maxdepth 1 ! -name *.txt -type f", "./bin.dat\n");
    f(&mut v, "find . @ -maxdepth 1 -not ( -name c* -o -name o* ) -a -type f -name *.txt", "./empty.txt\n./late.txt\n./latin1.txt\n./utf.txt\n./words.txt\n");
    f(&mut v, "find src @ -print0", "src\0src/a.rs\0src/sub\0");
    f(&mut v, "find src @ -name src", "src\n");
    f(&mut v, "find src/ @ -name src -prune", "src/\n");
    f(&mut v, "find . @ -maxdepth 1 ( -name c* -o -name o* ) -a -type f", "./ctx.txt\n./one.txt\n");
    f(&mut v, "find one.txt src/a.rs @ -size -1k -o -size 1k", "one.txt\nsrc/a.rs\n");
}

#[test]
fn accel_pre_first_byte_fallback_and_credit_backpressure() {
    let (mut v, cwd) = gnu_tree();
    let mut ctx = Ctx::new(cwd);
    for line in [
        "rg --frobnicate foo",
        "rg --version",
        "rg -V",
        "rg --help",
        "rg -h",
        "grep -r --help",
        "rg ( @ one.txt",
        "rg [z-a] @ one.txt",
        "rg a{5,2} @ one.txt",
        "grep -r [[.a.]] @ one.txt",
        "grep -r [[=a=]] @ one.txt",
        "grep foo @ one.txt",
        "rg --color=always foo @ one.txt",
        "rg --heading foo @ one.txt",
        "rg -L foo",
        "rg --follow foo",
        "grep -R foo",
        "grep --dereference-recursive foo",
        "rg -P foo",
        "rg -U foo",
        "rg -z foo",
        "grep -rP foo",
        "grep -r \\(a\\)\\1 @ one.txt",
        "grep -rE (a)\\1 @ one.txt",
        "rg (?=a) @ one.txt",
        "rg (?<!a)b @ one.txt",
        "rg \\p{L} @ one.txt",
        "rg \\pL @ one.txt",
        "rg -i é @ one.txt",
        "rg -S é @ one.txt",
        "grep -ri é @ one.txt",
        "rg (?i)é @ one.txt",
        "find . @ -iname é*",
        "rg -B 1001 foo @ one.txt",
        "rg (?:abcde){1000,1000} @ one.txt",
        "find . @ -exec echo {} ;",
        "find . @ -delete",
        "find . @ -printf %p",
        "find . @ -mtime 1",
        "find . @ ( -name a",
        "find . @ ( )",
        "find . @ -name",
        "find . @ -size 1x",
        "find -L .",
        "find -H .",
    ] {
        falls_back(&mut v, &ctx, line);
    }
    falls_back(&mut v, &ctx, &format!("rg {} @ one.txt", "a".repeat(16 * 1024 + 1)));
    falls_back(&mut v, &ctx, &format!("rg {}a{} @ one.txt", "(".repeat(65), ")".repeat(65)));
    falls_back(&mut v, &ctx, &format!("find . @ {}-true{}", "( ".repeat(65), " )".repeat(65)));
    check(&mut v, &ctx, "rg -B 1000 -m1 abc @ one.txt", b"abc\n", b"", 0);
    check(&mut v, &ctx, "rg -S É @ one.txt", b"", b"", 1);

    // Target/arg cross-check.
    let mut req = ctx.request(&v, "rg foo @ one.txt");
    req.targets.clear();
    assert_eq!(drive(&mut v, req, 1 << 30, 1 << 16).err().map(|f| f.reason), Some("target/arg mismatch"));
    let mut req = ctx.request(&v, "rg foo @ one.txt");
    req.targets[0].display = "./one.txt".to_string();
    assert_eq!(drive(&mut v, req, 1 << 30, 1 << 16).err().map(|f| f.reason), Some("target/arg mismatch"));
    let mut req = ctx.request(&v, "find");
    req.targets.push(makepad_os_arm64_softvm_accel::AccelTarget { ino: cwd, display: ".".to_string() });
    assert_eq!(drive(&mut v, req, 1 << 30, 1 << 16).err().map(|f| f.reason), Some("target/arg mismatch"));

    // stdin: rg would read a pipe or file; `rg --files` and `grep -r` do not.
    ctx.stdin_is_pipe_or_file = true;
    falls_back(&mut v, &ctx, "rg foo");
    check(&mut v, &ctx, "rg --files -g *.rs", b"src/a.rs\n", b"", 0);
    check(&mut v, &ctx, "grep -rl foo @ src", b"src/a.rs\n", b"", 0);
    check(&mut v, &ctx, "rg -l foo @ src", b"src/a.rs\n", b"", 0);
    ctx.stdin_is_pipe_or_file = false;

    // Terminals: colors and headings fall back; plain modes do not.
    ctx.stdout_is_tty = true;
    falls_back(&mut v, &ctx, "rg foo @ one.txt");
    falls_back(&mut v, &ctx, "rg --color=never abc @ one.txt");
    falls_back(&mut v, &ctx, "grep -r --color=auto abc @ one.txt");
    check(&mut v, &ctx, "rg --color=never --no-heading abc @ one.txt", b"1:abc\n", b"", 0);
    check(&mut v, &ctx, "rg --color=never -l abc @ one.txt", b"one.txt\n", b"", 0);
    check(&mut v, &ctx, "grep -r abc @ one.txt", b"abc\n", b"", 0);
    ctx.stdout_is_tty = false;

    // Locales, and ripgrep's external config.
    for locale in ["", "C", "POSIX", "C.UTF-8", "en_US.UTF-8"] {
        ctx.locale = locale;
        check(&mut v, &ctx, "grep -r abc @ one.txt", b"abc\n", b"", 0);
    }
    ctx.locale = "de_DE.UTF-8";
    for line in ["rg abc @ one.txt", "grep -r abc @ one.txt", "find src"] {
        falls_back(&mut v, &ctx, line);
    }
    ctx.locale = "C.UTF-8";
    ctx.has_external_ignore_cfg = true;
    falls_back(&mut v, &ctx, "rg abc @ one.txt");
    falls_back(&mut v, &ctx, "rg --no-ignore abc @ one.txt");
    check(&mut v, &ctx, "grep -r abc @ one.txt", b"abc\n", b"", 0);
    check(&mut v, &ctx, "find src", b"src\nsrc/a.rs\nsrc/sub\n", b"", 0);

    // Mid-walk MAX_IGNORE_RULES overflow: a fallback before byte #1, stderr + 2 after.
    let rules = |n: usize| (0..n).map(|i| format!("r{i}\n")).collect::<String>();
    let mut deep = MockVfs::new();
    let deep_cwd = deep.mkdir("w");
    deep.file("w/a/.ignore", rules(3_000).as_bytes());
    deep.file("w/a/1.txt", b"foo\n");
    deep.file("w/a/b/.ignore", rules(2_000).as_bytes());
    deep.file("w/a/b/2.txt", b"foo\n");
    deep.file("w/c/.ignore", rules(3_000).as_bytes());
    let dctx = Ctx::new(deep_cwd);
    assert_eq!(falls_back(&mut deep, &dctx, "rg foo"), "ignore rules exceed MAX_IGNORE_RULES", "b/.ignore stops while it parses");
    let req = dctx.request(&deep, "rg foo");
    let late = drive(&mut deep, req, 1 << 30, 1).expect("starts");
    assert_eq!((late.stdout.as_slice(), late.code, late.fallback), (&b"a/1.txt:foo\n"[..], Some(2), None), "after byte #1");
    assert!(!late.stderr.is_empty(), "the cap is reported on stderr");
    check(&mut deep, &dctx, "rg -l foo @ a/1.txt", b"a/1.txt\n", b"", 0);
    check(&mut deep, &dctx, "rg --files @ c", b"", b"", 1);

    // Credit backpressure: a stalled stream does no VFS work; cancel stops it (`| head`).
    let mut big = MockVfs::new();
    let big_cwd = big.mkdir("w");
    let text: String = (0..2_000).map(|i| format!("foo line {i}\n")).collect();
    big.file("w/big.txt", text.as_bytes());
    big.file("w/small.txt", b"foo small\n");
    let bctx = Ctx::new(big_cwd);
    let mut runner = AccelRunner::new();
    runner.open(7, bctx.request(&big, "rg foo @ big.txt"), 32).expect("open");
    assert!(runner.open(7, bctx.request(&big, "rg foo @ big.txt"), 32).is_err(), "duplicate stream id");
    let mut got = Vec::new();
    loop {
        let mut fuel = 1 << 20;
        match runner.step(&mut big, &mut fuel) {
            Some((7, AccelStep::Stdout(b))) => {
                assert!(b.len() <= 32, "chunk exceeds credit");
                got.extend_from_slice(&b);
            }
            Some((7, AccelStep::WaitingForCredit)) => break,
            Some((_, AccelStep::NeedMoreFuel)) => {}
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(got, &text.as_bytes()[..32], "exactly the credit was emitted");
    let ops = big.ops;
    for _ in 0..5 {
        let mut fuel = 1 << 20;
        assert_eq!(runner.step(&mut big, &mut fuel), Some((7, AccelStep::WaitingForCredit)));
    }
    assert_eq!(big.ops, ops, "no VFS reads while waiting for credit");
    runner.add_credit(7, 10);
    let mut fuel = 1 << 20;
    assert_eq!(runner.step(&mut big, &mut fuel), Some((7, AccelStep::Stdout(text.as_bytes()[32..42].to_vec()))));
    assert!(runner.cancel(7));
    assert!(!runner.cancel(7));
    runner.add_credit(7, 10);
    assert!(runner.is_empty() && runner.active_count() == 0);
    let mut fuel = 1 << 20;
    assert_eq!(runner.step(&mut big, &mut fuel), None);

    // Round-robin: a stream stalled at zero credit never starves another one.
    runner.open(1, bctx.request(&big, "rg foo @ big.txt"), 0).expect("open 1");
    runner.open(2, bctx.request(&big, "rg -c foo @ small.txt big.txt"), 1 << 16).expect("open 2");
    let mut out2 = Vec::new();
    let mut done2 = None;
    for _ in 0..1_000_000 {
        let mut fuel = 64;
        match runner.step(&mut big, &mut fuel) {
            Some((2, AccelStep::Stdout(b))) => out2.extend_from_slice(&b),
            Some((2, AccelStep::Done(code))) => {
                done2 = Some(code);
                break;
            }
            Some((1, AccelStep::Stdout(_))) | Some((1, AccelStep::Done(_))) => panic!("stream 1 has no credit"),
            Some(_) => {}
            None => panic!("runner emptied early"),
        }
    }
    assert_eq!((done2, out2.as_slice()), (Some(0), &b"small.txt:1\nbig.txt:2000\n"[..]));
    assert_eq!(runner.active_count(), 1, "stream 1 is still waiting");
    let mut fuel = 64;
    assert_eq!(runner.step(&mut big, &mut fuel), Some((1, AccelStep::WaitingForCredit)));

    // Tiny fuel (7 per step) gives byte-identical output to unbounded fuel.
    let mut trees = [(v, cwd), rg_tree(), ignore_tree()];
    for (tree, line) in [
        (1, "rg -n -C1 foo"),
        (0, "grep -rn -B1 foo"),
        (0, "find @ -size -1k -o -name *.rs"),
        (2, "rg --files --hidden"),
        (2, "rg -c -o o"),
        (0, "grep -ro \\w\\+ @ utf.txt latin1.txt"),
    ] {
        let (vfs, cwd) = &mut trees[tree];
        let c = Ctx::new(*cwd);
        let full = run(vfs, &c, line);
        let tiny = drive(vfs, c.request(vfs, line), 7, 1 << 16).expect("starts");
        assert!(tiny.need_fuel > 0, "`{line}` never ran out of fuel");
        assert_eq!((&tiny.stdout, &tiny.stderr, tiny.code), (&full.stdout, &full.stderr, full.code), "fuel 7 vs unbounded: `{line}`");
        let starved = drive(vfs, c.request(vfs, line), 1, 3).expect("starts");
        assert_eq!((&starved.stdout, starved.code), (&full.stdout, full.code), "fuel 1, credit 3: `{line}`");
    }
    assert_eq!(AccelTool::from_u8(3), Some(AccelTool::Find));
    assert_eq!(AccelTool::from_u8(0), None);
    assert_eq!(makepad_os_arm64_softvm_accel::AccelFallback::new("x").to_string(), "softvm.accel fallback: x");
}

#[test]
fn accel_fidelity_regressions_vs_ripgrep_15_2_and_gnu_grep_3_12() {
    // ripgrep: a `-t` match whitelists, so it also searches hidden files.
    let (mut v, cwd) = rg_tree();
    v.file("proj/w.txt", b"<foo>\nfoo\nxfoo\n");
    v.file("proj/latin1.txt", b"caf\xe9 foo\n");
    v.file("proj/bom8.txt", b"\xef\xbb\xbffoo bom\nfoo two\n");
    v.file("proj/bom16.txt", b"\xff\xfeA\x01");
    v.file("proj/inv.txt", b"foo\xff\nfoo bar\n-\xff\n");
    v.file("proj/case.txt", b"xA\nxa\n");
    v.file("proj/fold.txt", "\u{17f}\n\u{212a}\nq\n".as_bytes());
    let mut ctx = Ctx::new(cwd);
    let rg = |v: &mut MockVfs, ctx: &Ctx, line: &str, stdout: &[u8], code: i32| check(v, ctx, line, stdout, b"", code);
    rg(&mut v, &ctx, "rg -t rust foo", b"src/.h.rs:foo hidden\nsrc/a.rs:foo rs\n", 0);
    rg(&mut v, &ctx, "rg -n \\<foo\\> @ w.txt", b"1:<foo>\n2:foo\n", 0);
    rg(&mut v, &ctx, "rg -o \\<foo @ w.txt", b"foo\nfoo\n", 0);
    rg(&mut v, &ctx, "rg foo @ latin1.txt", b"caf\xe9 foo\n", 0);
    rg(&mut v, &ctx, "rg -w foo @ inv.txt", b"foo bar\n", 0);
    rg(&mut v, &ctx, "rg -c -e -\\B @ inv.txt", b"", 1);
    rg(&mut v, &ctx, "rg -S -o x[[:upper:]] @ case.txt", b"xA\nxa\n", 0);
    rg(&mut v, &ctx, "rg -S -o [[:upper:]] @ case.txt", b"A\n", 0);
    rg(&mut v, &ctx, "rg -i -c [[:upper:]] @ fold.txt", b"3\n", 0);
    rg(&mut v, &ctx, "rg -i -c [^[:alpha:]] @ fold.txt", b"", 1);
    rg(&mut v, &ctx, "rg -C0 foo @ ctx.txt", b"foo1\nfoo2\nfoo3\nfoo4\n", 0);
    rg(&mut v, &ctx, "rg --color=never abc @ one.txt", b"abc\n", 0);
    // A UTF-8 BOM is stripped; UTF-16 is transcoded by ripgrep, so it falls back.
    for max_read in [0, 1] {
        v.max_read = max_read;
        rg(&mut v, &ctx, "rg -n ^foo @ bom8.txt", b"1:foo bom\n2:foo two\n", 0);
        assert_eq!(falls_back(&mut v, &ctx, "rg foo @ bom16.txt"), "rg UTF-16 BOM file");
        assert_eq!(falls_back(&mut v, &ctx, "rg -g bom16.txt foo"), "rg UTF-16 BOM file");
    }
    v.max_read = 0;
    for (line, reason) in [
        ("rg [\\<] @ w.txt", "unsupported escape in class"),
        ("rg --colour=never abc @ one.txt", "unexpected flag value"),
        ("rg (?:){5000,4999} @ one.txt", "invalid repetition range"),
        ("rg (?<a>.)(?<a>.) @ one.txt", "duplicate capture group name"),
        ("rg -e (?<a>x) -e (?<a>y) @ one.txt", "named groups in several patterns"),
        ("rg (?ii)a @ one.txt", "duplicate inline flag"),
        ("rg (?i-)a @ one.txt", "dangling flag negation"),
        ("grep -r -E -F foo", "conflicting matchers"),
        ("grep -r -F -G foo", "conflicting matchers"),
    ] {
        assert_eq!(falls_back(&mut v, &ctx, line), reason, "`{line}`");
    }
    // ripgrep 15.2's type list.
    let mut t = MockVfs::new();
    let tcwd = t.mkdir("t");
    for name in [".env", "Makefile.linux", "WORKSPACE.bzlmod", "a.rmd", "x.rake", "x.svelte.ts", "z.txt"] {
        t.file(&format!("t/{name}"), b"x\n");
    }
    let types = b".env\nMakefile.linux\nWORKSPACE.bzlmod\na.rmd\nx.rake\nx.svelte.ts\n";
    check(&mut t, &Ctx::new(tcwd), "rg -t ruby -t make -t svelte -t sh -t bazel -t r -t ruby --files", types, b"", 0);

    // Locale "" is C for grep and find; ripgrep stays Unicode.
    ctx.locale = "";
    rg(&mut v, &ctx, "rg -o \\w+ @ latin1.txt", b"caf\nfoo\n", 0);
    rg(&mut v, &ctx, "grep -ro . @ one.txt", b"a\nb\nc\n", 0);
    assert_eq!(falls_back(&mut v, &ctx, "find . @ -name \u{e9}*"), "non-ASCII glob with ASCII-only matching");
    let (mut g, gcwd) = gnu_tree();
    let mut gctx = Ctx::new(gcwd);
    gctx.locale = "";
    rg(&mut g, &gctx, "grep -ro . @ utf.txt", b"c\na\nf\n\xc3\n\xa9\n \nf\no\no\nn\na\n\xc3\n\xaf\nv\ne\n", 0);
    rg(&mut g, &gctx, "rg -o \\w+ @ utf.txt", "café\nfoo\nnaïve\n".as_bytes(), 0);
    gctx.locale = "C.UTF-8";

    // GNU grep 3.12 skips an undecodable line on its own and reports the file.
    g.file("proj/enc.txt", b"hit \xff\nhit ok\n");
    g.file("proj/enc2.txt", b"hit ok\n\xff bad\nhit two\n");
    let matches = |f: &str| format!("grep: {f}: binary file matches\n");
    check(&mut g, &gctx, "grep -r hit @ enc.txt", b"hit ok\n", matches("enc.txt").as_bytes(), 0);
    check(&mut g, &gctx, "grep -rI hit @ enc.txt", b"hit ok\n", b"", 0);
    check(&mut g, &gctx, "grep -rc hit @ enc.txt", b"2\n", b"", 0);
    check(&mut g, &gctx, "grep -rn -A1 hit @ enc2.txt", b"1:hit ok\n--\n3:hit two\n", matches("enc2.txt").as_bytes(), 0);
    rg(&mut g, &gctx, "grep -rL zzz @ one.txt", b"one.txt\n", 1);
    rg(&mut g, &gctx, "grep -r -C0 foo @ ctx.txt", b"foo1\n--\nfoo2\n--\nfoo3\n--\nfoo4\n", 0);
    rg(&mut g, &gctx, "grep -r -A0 foo @ ctx.txt", b"foo1\n--\nfoo2\n--\nfoo3\n--\nfoo4\n", 0);
    rg(&mut g, &gctx, "grep -r -F -F abc @ one.txt", b"abc\n", 0);

    // A NUL past GNU grep's first 96 KiB buffer, as the real tool handles it:
    // earlier lines stay printed; `-I` then drops the file's count.
    let mut late_i = b"foo early\n".to_vec();
    late_i.extend_from_slice(&b"x".repeat(99).iter().chain(b"\n").copied().cycle().take(100_000).collect::<Vec<u8>>());
    late_i.extend_from_slice(b"\0\nbar\n");
    g.file("proj/lateI.txt", &late_i);
    g.file("proj/lateM.txt", &late(1_000));
    for max_read in [0, 16] {
        g.max_read = max_read;
        rg(&mut g, &gctx, "grep -r foo @ lateI.txt", b"foo early\n", 0);
        rg(&mut g, &gctx, "grep -rI foo @ lateI.txt", b"foo early\n", 1);
        rg(&mut g, &gctx, "grep -rIc foo @ lateI.txt", b"0\n", 1);
        rg(&mut g, &gctx, "grep -rIl foo @ lateI.txt", b"lateI.txt\n", 0);
        check(&mut g, &gctx, "grep -r foo @ lateM.txt", b"foo early\n", matches("lateM.txt").as_bytes(), 0);
        rg(&mut g, &gctx, "grep -rI foo @ lateM.txt", b"foo early\n", 1);
    }
    g.max_read = 0;

    // find: `-empty` and `-size` are read only when evaluation reaches them;
    // `-print` to a terminal (where findutils quotes names) falls back.
    g.readdirs = 0;
    rg(&mut g, &gctx, "find src @ -maxdepth 0 -true -o -empty", b"src\n", 0);
    assert_eq!(g.readdirs, 0, "short-circuited -empty reads no directory");
    gctx.stdout_is_tty = true;
    assert_eq!(falls_back(&mut g, &gctx, "find src"), "find -print on tty");
    assert_eq!(falls_back(&mut g, &gctx, "find src @ -name a.rs -print"), "find -print on tty");
    rg(&mut g, &gctx, "find src @ -print0", b"src\0src/a.rs\0src/sub\0", 0);

    // ripgrep 15.2: `-w` and `-x` override each other, the last one wins; GNU
    // grep ignores `-w` under `-x` in either order.
    let mut wx = MockVfs::new();
    let wxd = wx.mkdir("w");
    wx.file("w/f.txt", b"foo word\nfoo\nfoobar\n");
    let wctx = Ctx::new(wxd);
    check(&mut wx, &wctx, "rg -x -w foo @ f.txt", b"foo word\nfoo\n", b"", 0);
    check(&mut wx, &wctx, "rg --line-regexp --word-regexp foo @ f.txt", b"foo word\nfoo\n", b"", 0);
    check(&mut wx, &wctx, "rg -w -x foo @ f.txt", b"foo\n", b"", 0);
    check(&mut wx, &wctx, "grep -r -x -w foo @ f.txt", b"foo\n", b"", 0);
    check(&mut wx, &wctx, "grep -r -w -x foo @ f.txt", b"foo\n", b"", 0);
}
