#![forbid(unsafe_code)]
//! The RegExp fast paths (ASCII runs, intrinsic `exec`/`replace`/`split`)
//! agree with the general paths on results, `lastIndex`, observable lookups
//! and step budgets.

use makepad_js::regexp::{compile, exec::exec};
use makepad_js::{BudgetLimit, JsBudget, JsException, JsRuntime};

/// `stress_gc` collects at every allocation: for paths that hold new strings.
fn check_gc(source: &str, expected: &str, stress_gc: bool) {
    let mut rt = JsRuntime::new();
    rt.set_stress_gc(stress_gc);
    let v = rt.eval(source, "regexp.js").unwrap_or_else(|e| panic!("{} while evaluating {source}", rt.describe_exception(&e)));
    assert_eq!(rt.to_rust_string(v).unwrap(), expected, "{source}");
}
fn check(source: &str, expected: &str) { check_gc(source, expected, true) }

/// Steps one match takes, or `None` when it runs out at `fuel`.
fn steps(pattern: &str, flags: &str, input: &str, fuel: u64) -> Option<(Option<Vec<Option<(usize, usize)>>>, u64)> {
    let re = compile(pattern, flags).unwrap();
    let mut left = fuel;
    let m = exec(&re, input, 0, &mut left).ok()?;
    Some((m.map(|m| m.captures), fuel - left))
}

#[test]
fn ascii_runs_match_and_charge_like_the_general_loop() {
    // Each case matches at 0. The last unit is ASCII in one input and not in
    // the other, which the pattern treats alike: one input takes the ASCII
    // path and the other the UTF-16 path.
    let cases: &[(&str, &str, &str)] = &[
        (r"^\s*(\S*(\s+\S+)*)\s*$", "", "  puvyq p1 svefg  "),
        (r"^(\w+)\s*=\s*([^;]*);", "", "key = some value;"),
        (r"^a+(?<=a{2,4})b+", "", "aaabbbb"),
        (r"(?<!x)[a-z]{2,}?\d", "i", "ABcd9"),
        (r"^.*e(.*)$", "s", "9.0  e115\nz"),
        (r"^[^\n]*", "", "line one\nline two"),
        (r"^(?:a|ab)*c", "", "abababac"),
        (r"^k+", "iu", "kKkK"),
    ];
    for &(pattern, flags, ascii) in cases {
        let wide = format!("{ascii}\u{2603}");
        let narrow = format!("{ascii}\u{7}");
        let (a, a_steps) = steps(pattern, flags, &narrow, u64::MAX).unwrap();
        let (w, w_steps) = steps(pattern, flags, &wide, u64::MAX).unwrap();
        assert_eq!(a, w, "/{pattern}/{flags}");
        assert!(a.is_some(), "/{pattern}/{flags} should match");
        assert_eq!(a_steps, w_steps, "/{pattern}/{flags} steps");
        // The same total is the exact budget on both paths.
        assert!(steps(pattern, flags, &narrow, a_steps).is_some(), "/{pattern}/{flags} at its budget");
        assert!(steps(pattern, flags, &narrow, a_steps - 1).is_none(), "/{pattern}/{flags} below its budget");
        assert!(steps(pattern, flags, &wide, w_steps - 1).is_none(), "/{pattern}/{flags} wide below its budget");
    }
}

#[test]
fn ascii_case_folding_and_dot_bitmaps() {
    // U+212A KELVIN SIGN folds to `k` only with `u`; `.` never takes \n or \r.
    assert!(steps("\u{212a}+", "iu", "kK", u64::MAX).unwrap().0.is_some());
    assert!(steps("\u{212a}+", "i", "kK", u64::MAX).unwrap().0.is_none());
    assert_eq!(steps("^.+", "", "ab\rcd", u64::MAX).unwrap().0, Some(vec![Some((0, 2))]));
    assert_eq!(steps("^.+", "s", "ab\rcd", u64::MAX).unwrap().0, Some(vec![Some((0, 5))]));
    assert_eq!(steps("^[^a-c]*", "i", "xyzBq", u64::MAX).unwrap().0, Some(vec![Some((0, 3))]));
}

#[test]
fn repeat_and_failure_paths_preserve_step_limits() {
    // The failed iteration saves a position and unwinds that save.
    for (text, cost) in [("",9), ("a",18), ("ab",17)] {
        let (m, used) = steps("(?:ab|a)*", "", text, cost).unwrap();
        assert_eq!(m.unwrap()[0],Some((0,text.len())));
        assert_eq!(used,cost);
        assert!(steps("(?:ab|a)*", "", text, cost-1).is_none());
    }
    assert!(steps("^.oo", "i", "text", 0).is_none());
}

#[test]
fn consuming_loops_agree_with_counted_repeats() {
    // The limit exceeds every input, so it only changes the bytecode.
    for (before,body,after,text) in [
        ("", "(?:a+...)", "!", "aYaXaB!z"),
        ("", "(ab|a)", "(b)", "ababab"),
        ("", "(a(b)?)", "c", "abac"),
        ("", r"(\1x|y)", r"(\1)?z", "yxxxz"),
        ("", r"((?=\1)a)", "b", "aaaab"),
        ("(?<=", "(ab|a)", ")x", "abaabx"),
        ("(?<=", r"(a\1)", ")x", "aaaax"),
        ("", r"(\s+\S+)", r"\s*$", " a bc 😀 "),
        ("", "(?:😀|q)", "(x)", "😀q😀x"),
    ] {
        for (min,quantifier) in [(0,"*"),(1,"+")] {
            for lazy in ["","?"] {
                let p = format!("{before}{body}{quantifier}{lazy}{after}");
                let q = format!("{before}{body}{{{min},16}}{lazy}{after}");
                for flags in ["","i","u"] {
                    let (fast,slow) = (compile(&p,flags).unwrap(),compile(&q,flags).unwrap());
                    for start in 0..=text.encode_utf16().count() {
                        let run = |re| exec(re,text,start,&mut 100_000).unwrap().map(|m| m.captures);
                        assert_eq!(run(&fast), run(&slow), "/{p}/{flags} on {text:?} at {start}");
                    }
                }
            }
        }
    }
    // A second visit to the leading run must not skip the start at 2.
    let m = steps("(?:a+...)+!", "", "aYaXaB!z", 500).unwrap().0.unwrap();
    assert_eq!(m[0], Some((2,7)));
    check(r#"
        [/(a(b)?)+/.exec("aba")[2] === undefined, /(\1x|y)+/.exec("yx")[1],
         /(?<=(a\1)+)x/.exec("aaax")[1], /(a?)*b/.exec("ab")[1]].join()
    "#,"true,x,a,a");
}

#[test]
fn ascii_run_budget_reports_regexp_steps() {
    let mut rt = JsRuntime::with_budget(JsBudget { max_regex_steps: 40, ..JsBudget::default() });
    assert_eq!(rt.eval("/^a*!/.test('a'.repeat(60) + '!')", "regexp.js"), Err(JsException::BudgetExceeded));
    assert_eq!(rt.last_budget_limit(), Some(BudgetLimit::RegExpSteps));
    let v = rt.eval("/^a*!/.test('a'.repeat(30) + '!')", "regexp.js").unwrap();
    assert_eq!(rt.to_rust_string(v).unwrap(), "true");
}

/// Runs each case on a plain RegExp, which takes the fast paths, and on a
/// copy with an own property, which takes the general ones.
const DIFFERENTIAL: &str = r#"
    function slowCopy(r) { const c = new RegExp(r.source, r.flags); c.extra = 1; c.lastIndex = r.lastIndex; return c; }
    function legacy() { return [RegExp.lastMatch, RegExp.leftContext, RegExp["$1"], RegExp.lastParen].join("/"); }
    function same(label, run, r) {
        r.lastIndex = 3;
        const c = slowCopy(r);
        let a, b;
        try { a = JSON.stringify(run(r)) + "@" + r.lastIndex + ":" + legacy(); } catch (e) { a = "throws " + e.name; }
        try { b = JSON.stringify(run(c)) + "@" + c.lastIndex + ":" + legacy(); } catch (e) { b = "throws " + e.name; }
        if (a !== b) bad.push(label + " " + r + ": " + a + " vs " + b);
    }
    const bad = [];
"#;

#[test]
fn split_match_and_replace_fast_paths_agree_with_general_paths() {
    check_gc(&format!(r#"{DIFFERENTIAL}
        const regexps = [/,/, /\s*;\s*/, /(x)?,/, /(?:)/u, /a?t/i, /~?(=)(x)?/g, /\b/, /$/m, /(\d)/, /x*/,
            /[+, ]/, /(?<a>b)|(?<a>c)/, /\uD83D/, /\uD83D/u, /./su, /^/gm, /(a)|(b)/y, /é/, /e?/giu];
        const strings = ["a,b,,c", "a ; b;c ;", "a,b", "\u{{1F600}}B", "oneATtwoTthree", "head~=xtail", "ab cd",
            "a\nb", "a1b2c", "axxb", "svz_zlfcnpr, svz+bar", "abcbx", "\u{{1F600}}\uD83D!", "", "aéEé", "abab"];
        for (const r of regexps) for (const s of strings) {{
            for (const lim of [undefined, 0, 2, -1, 2.5]) same("split " + lim, x => s.split(x, lim), r);
            same("match", x => s.match(x), r);
            same("search", x => s.search(x), r);
            same("test", x => x.test(s), r);
            same("replace captures", x => s.replace(x, "$2:$1:$&"), r);
            same("replace", x => s.replace(x, "<$&>"), r);
            same("replace literal", x => s.replace(x, "-"), r);
            same("delete", x => s.replace(x, ""), r);
            same("replace fn", x => s.replace(x, (...a) => a.length), r);
        }}
        bad.length ? bad.slice(0, 5).join("\n") : "ok"
    "#), "ok", false);
    // The fast paths hold every piece they cut across collections.
    check(&format!(r#"{DIFFERENTIAL}
        for (const r of [/(\d)(-)?/, /(?:)/, /(a)|(b)/g])
            for (const lim of [undefined, 4]) same("split", x => "a1-b2c3-dab".split(x, lim), r);
        same("match", x => "abcab".match(x), /(a)|(b)/g);
        bad.length ? bad.join("\n") : "ok"
    "#), "ok");
}

#[test]
fn fast_paths_still_see_script_hooks() {
    // Each hook defeats the fast path at the point the spec observes it.
    check(r#"
        const log = [];
        const proto = RegExp.prototype, flagsDesc = Object.getOwnPropertyDescriptor(proto, "flags");
        Object.defineProperty(proto, "flags", { configurable: true, get() { log.push("flags"); return flagsDesc.get.call(this); } });
        "a,b".split(/,/); "a,b".match(/,/g); "a,b".replace(/,/g, "-");
        Object.defineProperty(proto, "flags", flagsDesc);
        const globalDesc = Object.getOwnPropertyDescriptor(proto, "global");
        Object.defineProperty(proto, "global", { configurable: true, get() { log.push("global"); return globalDesc.get.call(this); } });
        "a,b".split(/,/);
        Object.defineProperty(proto, "global", globalDesc);
        const species = Object.getOwnPropertyDescriptor(RegExp, Symbol.species);
        Object.defineProperty(RegExp, Symbol.species, { configurable: true, get() { log.push("species"); return RegExp; } });
        "a,b".split(/,/);
        Object.defineProperty(RegExp, Symbol.species, species);
        const ctor = proto.constructor;
        proto.constructor = function (p, f) { log.push("ctor " + f); return new ctor(p, f); };
        proto.constructor[Symbol.species] = proto.constructor;
        "a,b".split(/,/);
        proto.constructor = ctor;
        const exec = proto.exec;
        proto.exec = function (s) { log.push("exec " + this.lastIndex); return exec.call(this, s); };
        "a,b".split(/,/); "a,a".match(/a/g);
        proto.exec = exec;
        "a,b".split(/,/, { valueOf() { log.push("limit"); return 5; } });
        log.join("|")
    "#, "flags|flags|flags|global|species|ctor y|exec 0|exec 1|exec 2|exec 0|exec 1|exec 3|limit");
}

#[test]
fn rebuilt_patterns_have_independent_state() {
    check(r#"
        const out = [];
        for (let i = 0; i < 3; i++) {
            const a = new RegExp("a(b)?", "g"), b = new RegExp("a(b)?", "gi"), c = new RegExp("a(b)?", "ig");
            a.lastIndex = i;
            out.push(a.exec("xaAba").index + "/" + a.lastIndex + "/" + b.exec("xAb")[0] + "/" + c.flags + "/" + c.lastIndex);
            out.push("aab".match("a").index + "," + "aab".search("b") + "," + "x".match("\u00e9"));
        }
        for (const [p, f] of [["a(", ""], ["a", "gg"], ["a", "x"]]) {
            try { new RegExp(p, f); out.push("no error"); } catch (e) { out.push(e.name); }
        }
        out.join(" ")
    "#, "1/2/Ab/gi/0 0,2,null 1/2/Ab/gi/0 0,2,null 4/5/Ab/gi/0 0,2,null SyntaxError SyntaxError SyntaxError");
}

#[test]
fn required_literals_skip_starts_on_any_input() {
    // A literal at a bounded distance positions the matcher next to it; an
    // unbounded one ends the search once it no longer occurs.
    for tail in ["x", "\u{e9}"] {
        let filler = "q".repeat(2000) + tail;
        let found = filler.clone() + "\"/Qn(42)";
        let (m, used) = steps(r#"(^|[^\\])"\/Qn\((-?[0-9]+)\)"#, "", &found, 1 << 20).unwrap();
        assert_eq!(m.unwrap()[0], Some((filler.len() - tail.len() + tail.chars().count() - 1, found.chars().count())), "{tail}");
        assert!(used < 40, "{tail}: {used} steps");
        let (m, used) = steps(r"(?:^|;)\s*sev=([^;]*)", "", &filler, 1 << 20).unwrap();
        assert!(m.is_none() && used == 0, "{tail}: {used} steps");
    }
}

#[test]
fn start_hints_cover_edges_and_wide_alternations() {
    use makepad_js::regexp::StartHint;
    let hint = |p: &str, f: &str| compile(p, f).unwrap().start_hint.clone();
    assert!(matches!(hint(r"^\s*|\s*$", "g"), StartHint::AsciiBitmapOrEdge { start: true, end: true, .. }));
    assert!(matches!(hint(r"(?:^|\s+)ba(?:\s+|$)", ""), StartHint::AsciiBitmapOrEdge { start: true, end: false, .. }));
    assert!(matches!(hint("a|$", "m"), StartHint::AsciiBitmapOrEdge { start: false, end: true, .. }));
    assert!(matches!(hint("qqqq|qqq|qq|q|ZZZZ|ZZZ|ZZ|Z|llll|ll|l|uu|u|UU|U", "g"), StartHint::AsciiBitmap(_)));
    assert!(matches!(hint("(?:a|)*b", ""), StartHint::None));
    assert!(matches!(hint("$|a", ""), StartHint::AsciiBitmapOrEdge { .. }));
    // A never-matching second alternative disables both prefilters and
    // restart skipping without renumbering captures or backreferences.
    let patterns = [
        r"^\s*|\s*$", r"(?:^|\s+)ba(?:\s+|$)", "a|$", "$|a", "(^|.)(b|c)", "x*$", "^|z", r"(?:\b|q)y",
        "qqqq|qqq|qq|q|ZZ|Z", "(?=a)|b$", r"\s*$", "[^a]*$", "(?:a{2,3}|$)", r"(?:^|;)\s*k=([^;]*)", "c?$",
        r#"(^|[^\\])"\/Qn\((-?[0-9]+)\)"#, "a.{1,3}bc", "x(?:ab)+cd", r"(\s)+e", ".?ok", r"\uDE00o",
        "(?:abc){2}x", "a(?=bcd)bc", r"(a)\1zz", "(?<=ab)cd", r"(?:[^]|^)=\d", r"\bk=\b",
        "AB(?:cd)EF", "a{1,2}b", "[a-z]+[0-9]", "a*?(b)c", r"\Babc", ".?Skip",
    ];
    let strings = [
        "", "a", " ba ", "ba", "x ba", "abcab ", " \t", "aaa", "q;k=v;", "zyqy", "line\nnext ", "b\r\n",
        "é ba", "x😀ok", "😀ok", "q\"/Qn(12)\"/Qn(", "é\"/Qn(-3)", "\"/Qn(7)", "aazz", "xababcd ok",
        "abcabcx", "a  bc a12bc", "é;k=1; k=2", " e  ée", "abcd =1 é=2", "cdABCDEF", "Kſkip", "😀ſKIP",
    ];
    for p in patterns {
        for flags in ["g","gm","gi","gy","gu","giu"] {
            let fast = compile(p,flags).unwrap();
            let slow = compile(&format!("(?:{p})|(?!)"),flags).unwrap();
            for text in strings {
                for start in 0..=text.encode_utf16().count()+1 {
                    let run = |re| exec(re,text,start,&mut 100_000).unwrap().map(|m| m.captures);
                    assert_eq!(run(&fast), run(&slow), "/{p}/{flags} on {text:?} at {start}");
                }
            }
        }
    }
}

#[test]
fn folded_literals_and_overlapping_retries() {
    for (p, flags, input, start) in [
        ("[0-9]AbCd", "i", "abca0ABCd", 4),
        ("[0-9]AbCd", "i", "é0ABcD", 1),
        (".SKip", "iu", "😀xſKIP", 2),
        ("(?i:kite)(?-i:Run)", "u", "kiteRUNKiteRun", 7),
        ("(?:a|😀)xyz", "u", "😀😀xyz", 2),
        ("(ab)+cat", "", "abcababc atababcat", 11),
        ("a+b", "", "aaaab", 0),
        (r"\bfoo", "i", "xfoo Foo", 5),
        ("a{1,2}b", "", "aaaab", 2),
        ("[a-z]+(?<=xy)[0-9]", "", "abcd xy2", 5),
    ] {
        let (m, _) = steps(p, flags, input, 1000).unwrap();
        assert_eq!(m.unwrap()[0].unwrap().0, start, "/{p}/{flags}");
    }
    for p in [r"\s+$", r"\s*[0-9]"] {
        let (m, _) = steps(p, "", &(" ".repeat(4096) + "!"), 20_000).unwrap();
        assert!(m.is_none());
    }
    let text = "é".repeat(4096) + "0ABCd";
    let (m, _) = steps("[0-9]abcd", "i", &text, 10).unwrap();
    assert_eq!(m.unwrap()[0], Some((4096,4101)));
}

#[test]
fn class_run_boundaries_skip_only_impossible_word_interiors() {
    check(r#"
        const s = "11abc 12_q Good93 ! bravo";
        const words = /\b[a-z_][a-z0-9_]*\b/gi, sticky = /\b[a-z_][a-z0-9_]*\b/iy;
        words.lastIndex = sticky.lastIndex = 1;
        [words.exec(s)[0], words.exec(s)[0], words.exec(s) === null,
         sticky.exec(s) === null, sticky.lastIndex, "a!!!b".match(/\b[!]+/)[0],
         "a1 ab2 cd".match(/\b[a-z]+\b/g)].join()
    "#,"Good93,bravo,true,true,0,!!!,cd");
}

#[test]
fn in_place_exec_rejects_only_side_effect_free_misses() {
    use makepad_js::JsValue;
    let mut rt = JsRuntime::new();
    let plain = rt.eval("const r = /^foo/i; r", "regexp.js").unwrap();
    let global = rt.eval("const g = /^foo/g; g", "regexp.js").unwrap();
    let fixed = rt.eval("const f = /^.oo/i; f", "regexp.js").unwrap();
    let variable = rt.eval("const v = /^.{0,3}oo/i; v", "regexp.js").unwrap();
    rt.with_context(None, |cx| {
        let exec = JsValue::from_obj(cx.vm.realm.regexp_exec);
        let miss = cx.vm.new_string("text");
        let hit = cx.vm.new_string("FOO");
        assert!(cx.vm.jit_is_in_place_callee(exec));
        assert_eq!(cx.vm.jit_call_in_place(exec, plain, &[miss]), Some(JsValue::NULL));
        assert_eq!(cx.vm.jit_call_in_place(exec, plain, &[hit]), None);
        // Even a mismatch after a fixed-width prefix can spend fuel.
        assert_eq!(cx.vm.jit_call_in_place(exec, fixed, &[miss]), None);
        assert_eq!(cx.vm.jit_call_in_place(exec, fixed, &[hit]), None);
        assert_eq!(cx.vm.jit_call_in_place(exec, variable, &[hit]), None);
        assert_eq!(cx.vm.jit_call_in_place(exec, global, &[miss]), None);
        assert_eq!(cx.vm.jit_call_in_place(exec, plain, &[global]), None);
        Ok(())
    }).unwrap();
    let value = rt.eval(r#"
        let log = "";
        r.lastIndex = { valueOf() { log += "index"; return 0; } };
        g.lastIndex = 42;
        const a = r.exec("text");
        const b = g.exec("text");
        r.exec = () => "custom";
        [a === null, b === null, g.lastIndex, log, r.exec("text")].join()
    "#,"regexp.js").unwrap();
    assert_eq!(rt.to_rust_string(value).unwrap(), "true,true,0,index,custom");
}

#[test]
fn warmed_intrinsics_observe_writes_and_last_index_coercion() {
    check_gc(r#"
        const r = /(a)/g, p = RegExp.prototype;
        const out = ["a".match(r).join(), "ab".replace(r, "[$1]")];
        const exec = p.exec;
        p.exec = function () { out.push("custom"); return null; };
        out.push(r.test("a"), "a".search(r), "a".replace(r, "$&$1"));
        p.exec = exec;
        const desc = Object.getOwnPropertyDescriptor(p, "global");
        Object.defineProperty(p, "global", { get() { out.push("flags"); return false; } });
        out.push("aa".replace(r, "<$&$1>"));
        Object.defineProperty(p, "global", desc);
        const old = { valueOf() { throw 1; } };
        r.lastIndex = old;
        out.push("za".search(r), old === r.lastIndex);
        r.lastIndex = -0;
        out.push("z".search(r), Object.is(r.lastIndex,-0));
        r.lastIndex = { valueOf() { r.compile("(z)", "g"); return 0; } };
        out.push(r.test("z"), RegExp.$1, r.lastIndex);
        Object.defineProperty(r, "lastIndex", {writable: false});
        try { r.test("z"); } catch (e) { out.push(e.name); }
        out.join("|")
    "#, "a|[a]b|custom|custom|custom|false|-1|a|flags|<aa>a|1|true|-1|true|true|z|1|TypeError", false);
}

#[test]
fn repeated_captures_preserve_bytes_and_fresh_arrays_across_gc() {
    check(r#"
        const key = /^([^:]+):(.+)$/, values = ["arm", "aim", "a" + "r".repeat(32) + "m", "a" + "i".repeat(32) + "m"];
        const kept = [];
        for (const text of values) {
            const subject = text + ":" + text;
            const a = key.exec(subject), b = key.exec(subject);
            kept.push(a[1]);
            a[1] = "changed";
            if (a === b || b[1] !== text || b[2] !== text || RegExp.$1 !== text) throw "capture";
            if (subject.split(/:/).some(piece => piece !== text)) throw "split";
        }
        kept.every((v,i) => v === values[i])
    "#,"true");
}

#[test]
fn span_substitutions_preserve_captures() {
    check(r#"
        let r = /(a)|(b)/g;
        const s = "ab".replace(r, "$$:$&:$1:$2:$01:$12:$99:$0");
        const first = [s, r.lastIndex, RegExp.$1, RegExp.$2].join("|");
        const t = "😀z".replace(/(.)(.)/gu, "$2$1$&");
        [first, t, "x".replace(/(?:)/g, "<$&>"), "abb".replace(/(b)/gy, "$1!")].join("|")
    "#, "$:a:a::a:a2:$99:$0$:b::b::2:$99:$0|0||b|z😀😀z|<>x<>|abb");
}

#[test]
fn deletion_keeps_contiguous_and_disjoint_ranges() {
    check(r#"
        const r = /abc/g;
        r.lastIndex = 5;
        ["  text  ".replace(/^\s*|\s*$/g, ""), "abc".replace(/(?:)/g, ""),
         "a,b,c,d".replace(/,/g, ""), "xyz".replace(/./g, ""),
         "a😀z".replace(/😀/gu, ""), "éKite!".replace(/kite/giu,""),
         "éabc".replace(r,""), "éabc".replace(/ABC/gi,""), "ézzz".replace(r,""),
         r.lastIndex, RegExp.lastMatch].join("|")
    "#, "text|abc|abcd||az|é!|é|é|ézzz|0|abc");
}

#[test]
fn direct_matchers_and_fused_ops_agree_with_unfused_patterns() {
    use makepad_js::regexp::RegExpFlags as F;
    let modes: Vec<_> = (0..=u8::MAX).map(F)
        .filter(|f| !(f.has(F::UNICODE) && f.has(F::UNICODE_SETS)))
        .map(F::to_canonical_string).collect();
    // Empty assertions inside repeats keep the general loop. Singleton
    // classes block literal fusion, and an empty backreference followed by
    // a disjunction with an impossible alternative disables start hints.
    for (p, general, input) in [
        ("^ba", "^[b][a]", "ba\nBA"),
        ("NQ_VQ", "[N][Q]_[V][Q]", "NNQ_vqNQ_VQ"),
        ("abc", "[a]b[c]", "aXcaxcabcaYcaZcabc"),
        ("(a*)(:b)?(c*)(#.*)?", "((?:a(?=))*)([:][b])?((?:c(?=))*)([#].*)?", "aaccc#aa:b"),
        ("d1", "[d]1", "ddd1ddddD1d1"),
        ("=", "[=]", "0123456789=="),
        (r"\bcat\b", r"\b[c]a[t]\b", "cat7.cat cat"),
        (r"\bkey_[ab]\b", r"\b[k]ey_[ab]\b", "key_key_b key_A!"),
        (r"\b\w+\b", r"\b(?:\w(?=))+\b", "ab_cd3 x9"),
        (r"[a-z]+\b", r"(?:[a-z](?=))+\b", "ab7bc!a23"),
        (r"\b[a-z_]\w*\b", r"\b[a-z_](?:\w(?=))*\b", "2abc!_a0"),
        (r"\s+", r"(?:\s(?=))+", " \t\n a  "),
        (r"^\s*|\s*$", r"^(?:\s(?=))*|(?:\s(?=))*$", " abc  "),
        (r"^\s+|\s+$", r"^(?:\s(?=))+|(?:\s(?=))+$", "abc \n  "),
        (r"([a-zA-Z]|\s)+", r"([a-zA-Z](?=)|\s(?=))+", "0abc \tD!"),
        (r"(.|\s)+", r"(.(?=)|\s(?=))+", "a\n😀"),
        (r"(\w)+cd", r"(\w(?=))+[c]d", "abccde"),
        ("(a)*ab", "(a(?=))*[a]b", "ab aab"),
        ("((a)?b){2}", "((a(?=))?b){2}", "abb abab"),
        ("(a)?ab", "(a(?=))?ab", "ab aab"),
        ("(?-s:(.|z))+", "(?-s:(.(?=)|z(?=)))+", "az\na"),
        ("(.){2,4}cd", "(.(?=)){2,4}[c]d", "x😀cd!"),
        (r"(\w+):([^#]*)(#(.*))?", r"((?:\w(?=))+):((?:[^#](?=))*)(#((?:.(?=))*))?", "x:y#z"),
        (r"TNQP=([^;]*)", r"[T][N][Q][P]=((?:[^;](?=))*)", "étNxTnqp=Y;"),
        ("(?<=abcd)ef", "(?<=[a]b[c]d)[e]f", "ABCDEFabcdef"),
        (r"%\w?$", r"%(?:\w(?=))?$", "%a\n😀%b"),
        ("(?m:^ab$)", "(?m:^[a]b$)", "x\nab\nc"),
        ("(?s:.+)(?-i:ba)", "(?s:(?:.(?=))+)(?-i:[b]a)", "x\nbaBA"),
        (r"(?i:\bskip\b)", r"(?i:\b[s]k[i]p\b)", "ſKIP skip"),
    ] {
        for flags in &modes {
            let fast = compile(p, flags).unwrap();
            let slow = compile(&format!(r"()\1(?:{general}|[^\s\S])"), flags).unwrap();
            for start in 0..=input.encode_utf16().count()+1 {
                let run = |re| exec(re,input,start,&mut 100_000).unwrap().map(|m| m.captures);
                let expected = run(&slow).map(|mut caps| { caps.remove(1); caps });
                assert_eq!(run(&fast), expected, "/{p}/{flags} on {input:?} at {start}");
            }
        }
    }
}

#[test]
fn warmed_string_dispatch_rechecks_each_prototype_slot() {
    // The callbacks are created before warming the caches. In-place writes
    // must be seen even without a collection or a change to the prototype.
    check_gc(r#"
        const p = RegExp.prototype, r = /a/g, s = "ab", out = [];
        function hook(text, arg) { return this === r && text === s ? "hook" + arguments.length : "bad"; }
        function C(pattern, flags) { out.push(flags); return new RegExp(pattern, flags); }
        C[Symbol.species] = C;
        for (const name of ["replace", "replaceAll", "match", "matchAll", "split", "search"]) {
            const key = name === "replaceAll" ? Symbol.replace : Symbol[name], orig = p[key];
            const arg = name === "split" ? 1 : "x";
            s[name](r, arg);
            p[key] = hook;
            out.push(s[name](r, arg));
            p[key] = orig;
        }
        s.split(r);
        p.constructor = C;
        s.split(r);
        s.matchAll(r);
        p.constructor = RegExp;
        const nonglobal = /a/;
        for (const name of ["replaceAll", "matchAll"]) {
            try { s[name](nonglobal, "x"); } catch (e) { out.push(e.name); }
        }
        p[Symbol.match] = false;
        out.push("aa".replaceAll(nonglobal,"x"), [..."aa".matchAll(nonglobal)].length);
        out.join("|")
    "#, "hook2|hook2|hook1|hook1|hook2|hook1|gy|g|TypeError|TypeError|xa|1", false);
}

#[test]
fn coercions_and_accessors_run_at_their_specified_points() {
    check(r#"
        const p = RegExp.prototype, r = /a/g, log = [];
        const replace = p[Symbol.replace];
        Object.defineProperty(p, Symbol.replace, {get() { log.push("method"); return replace; }});
        const subject = {toString() { log.push("subject"); return "aaa"; }};
        const replacement = {toString() {
            log.push("template");
            Object.defineProperty(p, "flags", {get() { log.push("flags"); return ""; }});
            return "x";
        }};
        log.push(String.prototype.replace.call(subject,r,replacement));
        Object.defineProperty(p, Symbol.match, {get() { log.push("match"); return true; }});
        log.push("a".split(r, {valueOf() {
            log.push("limit");
            p.exec = function() { log.push("exec"); return null; };
            return 2;
        }}));
        log.join("|")
    "#, "method|subject|template|flags|xaa|flags|match|limit|exec|a");
}

#[test]
fn species_hooks_and_iterator_state_survive_direct_dispatch() {
    check_gc(r#"
        const r = /a/g, s = "aba", log = [];
        r.lastIndex = 1;
        const it = s.matchAll(r);
        r.lastIndex = 0;
        log.push(it.next().value.index, it.next().done, r.lastIndex);
        s.split(r);
        Object.defineProperty(RegExp, Symbol.species, { get() { log.push("species"); return RegExp; } });
        log.push(s.split(r,1), [...s.matchAll(r)].length);
        r.lastIndex = { valueOf() { log.push("index"); r.compile("b","g"); return 1; } };
        log.push(s.matchAll(r).next().value.index);
        const y = /a/y;
        Object.defineProperty(y, "lastIndex", {writable: false});
        for (const f of [() => s.match(y), () => "b".replace(y,"")]) {
            try { f(); } catch (e) { log.push(e.name); }
        }
        log.join("|")
    "#, "2|true|0|species|species||2|species|index|2|TypeError|TypeError", false);
}

#[test]
fn subclass_and_foreign_intrinsics_keep_their_own_realm() {
    let mut rt = JsRuntime::new();
    let global = rt.with_context(None, |cx| Ok(cx.vm.create_realm_id().1)).unwrap();
    rt.set_global("other", makepad_js::JsValue::from_obj(global));
    rt.set_stress_gc(true);
    let result = rt.eval(r#"
        const log = [];
        class Sub extends RegExp {
            static get [Symbol.species]() { log.push("species"); return this; }
        }
        "aa".split(new Sub("a"));
        try { log.push(RegExp.$1); } catch (e) { log.push(e.name); }
        "a".match(/(a)/);
        const foreign = new other.RegExp("(b)", "g");
        log.push("ab".match(foreign) instanceof other.Array, RegExp.$1, other.RegExp.$1);
        RegExp.prototype[Symbol.match] = other.RegExp.prototype[Symbol.match];
        log.push("aa".match(/a/g) instanceof other.Array);
        log.join("|")
    "#, "realm.js").unwrap();
    assert_eq!(rt.to_rust_string(result).unwrap(), "species|TypeError|true|a|b|true");
}

#[test]
fn wide_folding_surrogates_and_sticky_progress() {
    check(r#"
        const s = "Kſ", text = "\ud800ab\udc00", sticky = /a/gy;
        const out = [s.replace(/\bks\b/giu,"!"), s.replace(/\b\w+\b/giv,"!"),
            s.replace(/ks/gi,"!"), "😀".search(/\ude00$/u), "😀".search(/\ude00$/v),
            text.replaceAll(/ab/gu,"").codePointAt(0), text.match(/(.)+ab/u)[1].charCodeAt(0),
            "aaba".match(sticky), sticky.lastIndex, "aaba".replaceAll(sticky,"x"), sticky.lastIndex,
            "aba".replace(sticky,""), "x".match(sticky) === null];
        out.join("|")
    "#, "!|!|Kſ|-1|-1|65536|55296|a,a|0|xxba|0|ba|true");
}

#[test]
fn backtracking_restores_indices_and_legacy_spans() {
    check(r#"
        const r = /(?<x>a)+b|(?<x>.)+cd/du, m = "😀cd".match(r);
        const out = [m.groups.x, m.indices[1] === undefined, m.indices.groups.x === m.indices[2],
            m.indices.groups.x, "aab😀cd".replaceAll(new RegExp(r,"gu"),"[$<x>]"),
            /(a)*ab/d.exec("ab").indices[1] === undefined, /([ab])+\1/.exec("abbc")[1]];
        "0abcdefghijk!".replace(/(a)(b)(c)(d)(e)(f)(g)(h)(i)(j)(k)/g, "");
        RegExp.input = "changed";
        out.push(RegExp.$1, RegExp.$9, RegExp.lastParen, RegExp.rightContext);
        "a".search(/a/);
        out.push(RegExp.$1, RegExp.$9, RegExp.lastParen, RegExp.input);
        out.join("|")
    "#, "😀|true|true|0,2|[a][😀]|true|b|a|i|k|!||||a");
}

#[test]
fn legacy_spans_and_middle_captures_survive_overflow_and_reuse() {
    check(r#"
        const out = [];
        for (const n of [10, 11, 12, 9, 0, 14]) {
            const text = "abcdefghijklmn".slice(0,n);
            const r = new RegExp("(.)".repeat(n), "d");
            const m = r.exec(text);
            out.push(m.slice(1).join("") === text, m.indices.every(([a,b],i) =>
                i ? a === i-1 && b === i : a === 0 && b === n),
                RegExp.lastParen === text.slice(-1), RegExp.$9 === text.slice(8,9));
        }
        out.every(Boolean)
    "#,"true");
}

#[test]
fn direct_and_fused_matchers_charge_steps_and_operations() {
    for (p, s) in [
        ("^ba","ba"), (r"\bword\b"," word"), (r"\b\w+\b","first"),
        (r"^\s*|\s*$","  tail"), (r"^\s+|\s+$","head  "),
        ("(abcd)","abcd"), ("([^;]*);","value;"), ("(.)+cd","abcd"),
    ] {
        let (m, used) = steps(p,"g",s,u64::MAX).unwrap();
        assert!(m.is_some() && used > 0, "/{p}/g on {s:?}");
        assert_eq!(steps(p,"g",s,used), Some((m,used)), "/{p}/g on {s:?}");
        assert!(steps(p,"g",s,used-1).is_none(), "/{p}/g on {s:?}");
    }
    let mut rt = JsRuntime::with_budget(JsBudget { ops_remaining: 128, ..JsBudget::default() });
    for src in ["'x'.repeat(256).split(/=/)", "'x'.repeat(256).replaceAll(/(x)/g, '')"] {
        assert_eq!(rt.eval(src, "regexp.js"), Err(JsException::BudgetExceeded), "{src}");
        assert_eq!(rt.last_budget_limit(), Some(BudgetLimit::Operations));
    }
    // Exercise the replacement output length check with a small heap.
    let mut rt = JsRuntime::with_budget(JsBudget { max_heap_bytes: 4 << 20, ..JsBudget::default() });
    let src = "'x'.repeat(2049).replaceAll(/x/g, 'y'.repeat(2048))";
    assert_eq!(rt.eval(src, "regexp.js"), Err(JsException::BudgetExceeded));
    assert_eq!(rt.last_budget_limit(), Some(BudgetLimit::Heap));
}

#[test]
fn direct_dispatch_respects_native_call_depth() {
    let mut rt = JsRuntime::new();
    let search = rt.eval("String.prototype.search", "regexp.js").unwrap();
    let pattern = rt.eval("const r = /a/; 'a'.search(r); r", "regexp.js").unwrap();
    // At depth 255 the String method can enter, but @@search cannot.
    let e = rt.with_context(None, |cx| {
        let s = cx.vm.new_string("a");
        cx.vm.native_depth = 255;
        let result = cx.call(search, s, &[pattern]);
        cx.vm.native_depth = 0;
        result
    }).unwrap_err();
    assert!(rt.describe_exception(&e).starts_with("RangeError:"));
}
