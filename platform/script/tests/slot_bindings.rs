//! `var` bindings and lets in while/loop bodies live in frame slots inside a
//! fn body; root code keeps every binding in scope objects. The same code
//! must give the same result both ways.

use makepad_script::*;

fn test_vm() -> ScriptVm<'static> {
    let host = Box::leak(Box::new(ScriptVmHost::new(0i32, ())));
    ScriptVm {
        host: host.host_context(),
        bx: Box::new(ScriptVmBase::new()),
    }
}

fn run(name: &str, code: &str) -> (ScriptValue, Vec<String>) {
    let mut vm = test_vm();
    vm.bx.captured_errors = Some(Vec::new());
    let value = vm.with_instruction_limit(1_000_000, |vm| {
        vm.eval(ScriptMod::new("", "", &format!("slot_bindings_{name}"), 0, 0, &code, &[]))
    });
    let mut errs: Vec<String> = vm.bx.captured_errors.take().unwrap().into_iter().map(|e| format!("{e:?}")).collect();
    errs.extend(vm.take_errors().into_iter().map(|e| format!("{e:?}")));
    (value, errs)
}

/// `body` ends in an expression: run it as root code (dynamic scopes) and
/// as a fn body (slots) and compare.
fn same_both_ways(name: &str, body: &str) -> f64 {
    let (root, root_errs) = run(name, body);
    let (fnv, fn_errs) = run(name, &format!("let f = fn() {{\n{body}\n}}\nf()"));
    assert!(root_errs.is_empty(), "{name}: root errors {root_errs:?}");
    assert!(fn_errs.is_empty(), "{name}: fn errors {fn_errs:?}");
    let (a, b) = (root.as_number(), fnv.as_number());
    assert_eq!(a, b, "{name}: root {root:?} fn {fnv:?}");
    a.unwrap_or_else(|| panic!("{name}: not a number: {root:?}"))
}

#[test]
fn var_bindings_read_and_assign_like_scope_bindings() {
    assert_eq!(same_both_ways("var", "var x = 2\nx = x * 3\nx += 1\nx -= 2\nx *= 4\nx /= 2\nx %= 7\nx"), 3.0);
    assert_eq!(same_both_ways("let_mut", "let mut x = 5\nx = x + 1\nx"), 6.0);
    assert_eq!(same_both_ways("var_in_for", "var s = 0\nfor i in 0..4 { var t = i * 2\nt += 1\ns = s + t }\ns"), 16.0);
    // a var shadowing an earlier binding of the same name stays dynamic
    assert_eq!(same_both_ways("var_shadow", "let x = 1\nvar x = x + 10\nx = x + 1\nx"), 12.0);
    // a var that is also a closure's free variable keeps the whole body dynamic
    assert_eq!(same_both_ways("var_closure", "var x = 1\nlet g = || x + 1\nx = 5\ng()"), 6.0);
    assert_eq!(same_both_ways("var_string", "var s = \"a\"\ns += \"b\"\ns = s + \"c\"\ns.len()"), 3.0);
}

#[test]
fn lets_in_while_bodies_see_the_previous_pass_like_the_loop_scope() {
    // a let read after its binding in the same pass
    assert_eq!(same_both_ways("while_let", "var s = 0\nvar i = 0\nwhile i < 5 { let k = i * 2\ns = s + k\ni = i + 1 }\ns"), 20.0);
    // read before its let: the previous pass's binding in the loop scope
    assert_eq!(same_both_ways("while_read_before", "var out = 0\nvar i = 0\nwhile i < 3 { if i > 0 { out = out + k }\nlet k = i * 10\ni = i + 1 }\nout"), 0.0);
    // assigned before its let
    assert_eq!(same_both_ways("while_assign_before", "var out = 0\nvar i = 0\nwhile i < 3 { if i > 0 { k = k + 1\nout = out + k }\nlet k = i * 10\ni = i + 1 }\nout"), 3.0);
    // read by the loop condition
    assert_eq!(same_both_ways("while_cond", "let k = 0\nvar n = 0\nwhile k < 3 { let k = 5\nn = n + 1\nif n > 4 { break } }\nn"), 1.0);
    // read in a nested for before the let
    assert_eq!(same_both_ways("while_nested_for", "var out = 0\nvar i = 0\nwhile i < 3 { for j in 0..2 { if i > 0 { out = out + k } }\nlet k = i + 1\ni = i + 1 }\nout"), 4.0);
    // `loop` and a var in the body
    assert_eq!(same_both_ways("loop_var", "var s = 0\nvar i = 0\nloop { var d = i * 3\nd += 1\ns = s + d\ni = i + 1\nif i >= 4 { break } }\ns"), 22.0);
    // a let inside the loop is not visible after it
    assert_eq!(same_both_ways("while_after", "let k = 7\nvar i = 0\nwhile i < 2 { let k = 1\ni = i + k }\nk"), 7.0);
}

#[test]
fn a_bare_name_in_an_object_literal_is_its_key_and_value() {
    // `{x}` keys the entry by the name: a slotted binding must not lose it
    assert_eq!(same_both_ways("let_key", "let x = 5\nlet o = {x}\no.x"), 5.0);
    assert_eq!(same_both_ways("var_key", "var x = 5\nx = x + 1\nlet o = {x}\no.x"), 6.0);
    assert_eq!(same_both_ways("let_key_loop", "var s = 0\nfor i in 0..3 { let x = i * 2\nlet o = {x}\ns = s + o.x }\ns"), 6.0);
    // in a call or an array inside the literal the name is a plain value
    assert_eq!(same_both_ways("let_value", "let id = |v| v\nlet x = 5\nlet o = {a: id(x), b: [x][0]}\no.a + o.b"), 10.0);
}

#[test]
fn destructuring_at_the_end_of_a_block_matches_a_plain_let() {
    for (tail, expected) in [("", NIL), ("\na + 1", 2.0.into())] {
        for binding in ["let a = 1", "let [a] = [1]", "let {a} = {a: 1}"] {
            let code = format!("let w = fn(){{ {binding}{tail} }}\nw()");
            let (value, errors) = run("block_result", &code);
            assert!(errors.is_empty(), "{code}: {errors:?}");
            assert_eq!(value, expected, "{code}");
        }
    }
}

#[test]
fn a_flat_body_of_many_destructuring_lets_parses() {
    let bindings = "let [x] = [s];\n".repeat(1_100);
    let code = format!("fn pick(s) {{ {bindings} x + 1 }}\npick(6)");
    let (value, errors) = run("flat_body", &code);
    assert!(errors.is_empty(), "flat function body: {errors:?}");
    assert_eq!(value.as_number(), Some(7.0), "the last binding is available in the tail expression");
}

#[test]
fn destructuring_keeps_its_slot_records() {
    let mut failures = Vec::new();
    for (body, pattern, plain, expected) in [
        ("let s = 7; BIND; a", "let [a] = [s]", "let a = s", 7.0),
        ("let s = 7; BIND; a", "let {a} = {a: s}", "let a = s", 7.0),
        ("let s = 1; BIND; a + b", "let [a, b] = [s, s + 1]", "let a = s; let b = s + 1", 3.0),
        ("let t = 0; BIND; t", "let [a] = [t = 5]", "let a = t = 5", 5.0),
        ("BIND; f()", "let [f] = [fn(){ let q = 2; q }]", "let f = fn(){ let q = 2; q }", 2.0),
        ("let s = 7; BIND; e", "let [e = s] = []", "let e = s", 7.0),
        ("BIND; d()", "let {d = fn(){ let q = 2; q }} = {}", "let d = fn(){ let q = 2; q }", 2.0),
        ("let c = false; let g = |f| f(); BIND; g(fn(){ e })",
         "let [e = if c {1} else {2}] = []", "let e = if c {1} else {2}", 2.0),
        ("let s = 1; if true { let x = 1 }; BIND; a", "let [a] = [s]", "let a = s", 1.0),
        ("let c = true; let g = |f| f(8); g(|a| { if c { for i in 0..1 {} }; BIND; b })",
         "let [b] = [a]", "let b = a", 8.0),
        ("let s = 1; for i in 0..2 { let t = i }; BIND; a", "let [a] = [s]", "let a = s", 1.0),
        ("if true { let x = 1 }; BIND; 3", "let [] = []", "[]", 3.0),
        ("BIND; 3", "let [[]] = [[1]]", "[[1]]", 3.0),
        ("BIND; a", "let [[], a] = [[1], 5]", "let a = 5", 5.0),
        ("let s = 2; BIND; a", "let [[], a] = [[1], s]", "let a = s", 2.0),
        ("BIND; 3", "let [{}] = [{x: 1}]", "[{x: 1}]", 3.0),
        ("BIND; a", "let [{}, a] = [{x: 1}, 5]", "let a = 5", 5.0),
        ("let s = 2; BIND; a", "let [{}, a] = [{x: 1}, s]", "let a = s", 2.0),
        ("BIND; x + y()", "let [[x], y] = [[1], fn(){ let [p] = [2]; p }]",
         "let x = 1; let y = fn(){ let p = 2; p }", 3.0),
        ("BIND; a + g()", "let [a = 1, g] = [nil, fn(){ let [p] = [2]; p }]",
         "let a = 1; let g = fn(){ let p = 2; p }", 3.0),
        ("BIND; a + g()", "let [a = 1, g] = [nil, fn(){ let {p} = {p: 2}; p }]",
         "let a = 1; let g = fn(){ let p = 2; p }", 3.0),
        ("BIND; x + f()", "let [[x], f = fn(){ let [q = 5] = []; q }] = [[1]]",
         "let x = 1; let f = fn(){ let q = 5; q }", 6.0),
        ("BIND; a + g()", "let {a = 1, g} = {g: fn(){ let [[p]] = [[2]]; p }}",
         "let a = 1; let g = fn(){ let p = 2; p }", 3.0),
        ("BIND; x + y", "let [[x]] = [[1]]; let [[y]] = [[2]]", "let x = 1; let y = 2", 3.0),
    ] {
        for binding in [pattern, plain] {
            let code = format!("let w = fn(){{ {} }}\nw()", body.replace("BIND", binding));
            let (value, errors) = run("destructuring", &code);
            if value.as_number() != Some(expected) || !errors.is_empty() {
                failures.push(format!("{code}: expected {expected}, got {value:?}, errors {errors:?}"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn many_destructurings_match_plain_bindings() {
    use std::fmt::Write;

    let mut results = Vec::new();
    for destructure in [false, true] {
        let mut code = String::from("fn sum_bindings(s, total) { let edge = s + 1;\n");
        code.push_str(&"s;\n".repeat(3_000));
        // 1,000 destructurings: the record lists grow past the 64 entries the parser's debug
        // cross-check covers, so here only the result checks the binary-search cuts.
        for _ in 0..10 {
            code.push_str("if true {\n");
            for pair in 0..50 {
                // Exercise a slotted read in the RHS and the default of each block.
                let source = if pair == 0 { "edge" } else { "s" };
                if destructure {
                    writeln!(code, "let [x] = [{source}]; let {{y = {source} + 1}} = {{}};").unwrap();
                } else {
                    writeln!(code, "let x = {source}; let y = {source} + 1;").unwrap();
                }
                code.push_str("total += x + y;\n");
            }
            code.push_str("};\n");
        }
        code.push_str("total }\nsum_bindings(2, 0)");
        let (value, errors) = run("many_bindings", &code);
        assert!(errors.is_empty(), "destructure={destructure}: {errors:?}");
        results.push(value.as_number());
    }
    assert_eq!(results[0], Some(2_520.0), "sum of every binding");
    assert_eq!(results[1], results[0], "destructuring and plain bindings");
}

#[test]
fn a_streamed_default_can_continue_after_a_provisional_binding() {
    use makepad_script::{parser::ScriptParser, tokenizer::ScriptTokenizer};

    let mut heap = ScriptHeap::default();
    let mut tokenizer = ScriptTokenizer::default();
    let mut parser = ScriptParser::default();
    parser.set_emit_errors(false);
    tokenizer.tokenize("fn(){ let s = true; let [x = (s and s and s and s and s and s) a", &mut heap);
    let provisional = tokenizer.push_pending_token(&mut heap);
    assert!(provisional, "the last identifier must be provisional");
    let cp = parser.parse_streaming(&tokenizer, "default.splash", (0, 0), &[], None, provisional);
    parser.restore_checkpoint(cp);
    tokenizer.tokenize("nd s] = []; x }", &mut heap);
    let provisional = tokenizer.push_pending_token(&mut heap);
    parser.parse_streaming(&tokenizer, "default.splash", (0, 0), &[], None, provisional);
}
