#![forbid(unsafe_code)]

use makepad_js::JsRuntime;
use std::fmt::Write;

fn evaluate(src: &str) -> String {
    let mut rt = JsRuntime::new();
    let value = rt.eval(src, "chain.js").unwrap_or_else(|e| panic!("{}", rt.describe_exception(&e)));
    rt.to_rust_string(value).unwrap()
}

fn syntax_error(rt: &mut JsRuntime, src: &str, reason: &str) {
    let err = rt.eval(src, "nesting.js").expect_err("expected a syntax error");
    let message = rt.describe_exception(&err);
    assert!(message.starts_with("SyntaxError:") && message.contains(reason), "{message}");
}

fn ternary(n: usize) -> String {
    let mut src = String::new();
    for i in 0..n {
        write!(src, "k === {i} ? {i} : ").unwrap();
    }
    write!(src, "{n}").unwrap();
    src
}

fn else_if(n: usize) -> String {
    let mut src = String::new();
    for i in 0..n {
        write!(src, "if (k === {i}) r = {i}; else ").unwrap();
    }
    write!(src, "r = {n};").unwrap();
    src
}

#[test]
fn deep_chained_ternaries_expr_and_strict_tail_return() {
    for n in [500, 1000] {
        let chain = ternary(n);
        let middle = n / 2;
        let last = n - 1;
        let src = format!(
            "function expr(k) {{ let r = {chain}; return r; }}
             function tail(k) {{ 'use strict'; return {chain}; }}
             [0, {middle}, {last}, -1].map(k => expr(k) + ':' + tail(k)).join('|')"
        );
        assert_eq!(evaluate(&src), format!("0:0|{middle}:{middle}|{last}:{last}|{n}:{n}"));
    }
    assert_eq!(evaluate("let a, b; let v = false ? 1 : a = false ? 2 : b = 3; [v,a,b].join()"), "3,3,3");
}

#[test]
fn deep_chained_else_if_and_annex_b() {
    for n in [500, 1000] {
        let chain = else_if(n);
        let middle = n / 2;
        let last = n - 1;
        let src = format!(
            "function sloppy(k) {{ var r; {chain} return r; }}
             function strict(k) {{ 'use strict'; var r; {chain} return r; }}
             [0, {middle}, {last}, -1].map(k => sloppy(k) + ':' + strict(k)).join('|')"
        );
        assert_eq!(evaluate(&src), format!("0:0|{middle}:{middle}|{last}:{last}|{n}:{n}"));
    }

    let prefix = "if (false) 0; else ".repeat(499);
    let src = format!(
        "function f() {{ {prefix} if (true) {{ function reached() {{ return 499; }} }} return reached(); }}
         {prefix} if (true) f();"
    );
    assert_eq!(evaluate(&src), "499", "Annex B binding and script completion");
}

#[test]
fn deep_chained_logical_binary_pow_and_comma() {
    let or = format!("{}42", "false || ".repeat(999));
    assert_eq!(evaluate(&format!("function f() {{ 'use strict'; return {or}; }} [{or}, f()].join()")), "42,42");
    let and = format!("{}99", "true && ".repeat(999));
    assert_eq!(evaluate(&format!("let n = 0; false && {and} && n++; [{and}, n].join()")), "99,0");
    assert_eq!(evaluate(&format!("{}7", "null ?? undefined ?? ".repeat(500))), "7");
    assert_eq!(evaluate(&format!("{}13", "false && true || ".repeat(500))), "13");
    assert_eq!(evaluate(&format!("0{}", " + 1".repeat(1000))), "1000");
    assert_eq!(evaluate(&format!("{}2", "1 ** ".repeat(499))), "1");
    assert_eq!(evaluate("[2 ** 3 ** 2, 2 ** -3, 2 ** (-3) ** 2].join()"), "512,0.125,512");
    let mut rt = JsRuntime::new();
    for src in ["-2 ** 2", "2 ** -3 ** 2"] {
        syntax_error(&mut rt, src, "Unary expression on the left of exponentiation");
    }
    assert_eq!(evaluate(&format!("let x = 0; ({}x)", "x++, ".repeat(999))), "999");
}

#[test]
fn deep_chained_assignments_and_logical_assignments() {
    let vars: Vec<_> = (0..500).map(|i| format!("v{i}")).collect();
    let props: Vec<_> = vars.iter().map(|name| format!("o.{name}")).collect();
    let src = format!(
        "function locals() {{ let {}; {} = 42; return [v0,v250,v499].join(); }}
         let o = {{}}; {} = 7; let plain = [o.v0,o.v250,o.v499].join();
         function fill() {{ return {} ||= 5; }}
         o = {{}}; let result = fill(); let logical = [result,o.v0,o.v250,o.v499].join();
         o = {{v250: 8}}; let short = [fill(),o.v0,o.v250,'v251' in o].join();
         let a,b; a = b = function() {{}}; [locals(),plain,logical,short,a.name].join('|');",
        vars.join(","), vars.join(" = "), props.join(" = "), props.join(" ||= ")
    );
    assert_eq!(evaluate(&src), "42,42,42|7,7,7|5,5,5,5|8,8,8,false|b");
}

#[test]
fn deep_chained_member_index_and_fluent_calls() {
    let src = format!(
        "let o = {{v: 77}}, k = 'a'; o.a = o;
         let b = {{val: 0, inc() {{ this.val++; return this; }} }};
         let n = 0; function f() {{ n++; return f; }}
         [o{}.v, o{}.v, o{}.v, b{}.val, f{} === f, n].join()",
        ".a".repeat(1000), "['a']".repeat(1000), "[k]".repeat(1000), ".inc()".repeat(500), "()".repeat(500)
    );
    assert_eq!(evaluate(&src), "77,77,77,500,true,500");
}

#[test]
fn closure_style_deep_nesting_succeeds_and_pathological_nesting_errors_safely() {
    let parens = |n| format!("{}1{}", "(".repeat(n), ")".repeat(n));
    assert_eq!(evaluate(&parens(250)), "1");
    let src = format!(
        "{}(function(k) {{ let r; {} return r + ({}); }})(scope.k){}",
        "(function() { { const scope = {k: 17}; return ".repeat(30),
        else_if(300), ternary(300), "; } })()".repeat(30)
    );
    assert_eq!(evaluate(&src), "34");
    let mut rt = JsRuntime::new();
    for src in [
        parens(2000),
        format!("({}class {{}}{})", "class extends ".repeat(500), " {}".repeat(500)),
        format!("{}1{}", "true ? ".repeat(500), " : 0".repeat(500)),
    ] {
        syntax_error(&mut rt, &src, "nested too deeply");
    }
}

#[test]
fn deep_alternating_ternary_and_assignment_chains() {
    let mut rt = JsRuntime::new();

    // 500-step alternating Cond / Assign / LogicalAssign chain in expression position:
    // k === 0 ? 0 : o.v0 = k === 1 ? 1 : o.v1 ||= k === 2 ? 2 : ... : 500
    let mut chain = String::new();
    for i in 0..500 {
        if i % 2 == 0 {
            chain.push_str(&format!("k === {i} ? {i} : o.p{i} = "));
        } else {
            chain.push_str(&format!("k === {i} ? {i} : o.p{i} ||= "));
        }
    }
    chain.push_str("500");

    let src = format!(
        r#"
        "use strict";
        function run(k) {{
            let o = {{}};
            let res = {chain};
            return [res, o.p0, o.p1, o.p498, o.p499].join(":");
        }}
        function runTail(k) {{
            let o = {{}};
            return {chain};
        }}
        [run(0), run(250), run(499), run(999), runTail(0), runTail(250), runTail(999)].join("|");
        "#
    );
    let val = rt.eval(&src, "alt_cond_assign.js").expect("500-step alternating chain compiles and runs");
    assert_eq!(
        rt.to_rust_string(val).unwrap(),
        "0::::|250:250:250::|499:499:499:499:|500:500:500:500:500|0|250|500"
    );

    // NamedEvaluation across Cond / Assign / LogicalAssign transitions + sloppy Call LHS jump patching:
    let named = rt
        .eval(
            r#"
            let a, b, c = 0;
            let f1 = (a = false ? function() {} : function() {});
            let f2 = (false ? function() {} : b = function() {});
            let f3 = (c ||= false ? 1 : a = function() {});
            let f4 = (true ? 7 : (() => {})() = 9);
            [f1.name, f2.name, f3.name, f4].join(":");
            "#,
            "alt_named.js",
        )
        .expect("NamedEvaluation and sloppy invalid LHS in untaken branch");
    assert_eq!(rt.to_rust_string(named).unwrap(), ":b:a:7");
}

#[test]
fn deep_alternating_postfix_and_tagged_template_chains() {
    let mut rt = JsRuntime::new();
    let mut chain = String::from("o");
    for i in 0..500 {
        match i % 3 {
            0 => chain.push_str(".m`x`"),
            1 => chain.push_str("[k]`y`"),
            _ => chain.push_str(".m()"),
        }
    }
    let src = format!(
        r#"
        "use strict";
        let calls = 0, badThis = 0;
        const k = "m";
        const o = {{
            m() {{
                calls++;
                if (this !== o) badThis++;
                return o;
            }}
        }};
        const end = {chain};
        [end === o, calls, badThis].join(":");
        "#
    );
    let val = rt.eval(&src, "alt_postfix_tag.js").expect("500-step alternating postfix+template chain");
    assert_eq!(rt.to_rust_string(val).unwrap(), "true:500:0");
}
