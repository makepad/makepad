//! Fuzz targets for Splash: the parser, evaluation under the untrusted policy, deep nesting, the
//! shader compiler, and the natives a script reaches (regex, JSON, HTML, base64). A script from
//! another computer (a board card, a shared app) runs this way. A panic out of `eval` is a finding
//! of medium weight (the product contains it per isolate); a stack overflow or an abort is high,
//! because nothing contains it.

use makepad_fuzz::gen::{self, Rule, Sym::N, Sym::T};
use makepad_fuzz::{Rng, Target};
use makepad_script::*;

/// The app thread's stack, which a script from another computer runs on.
const STACK: usize = 8 << 20;

/// The log handler for this test binary: the shader compiler reports a hostile body's errors through
/// the log, hundreds per run. The engine judges panics, crashes and the oracles, not log lines.
fn quiet(_: &str, _: u32, _: u32, _: u32, _: u32, _: String, _: makepad_error_log::LogLevel) {}

/// Runs `body` on a fresh VM under the untrusted policy.
fn with_untrusted_vm<R>(body: impl FnOnce(&mut ScriptVm) -> R) -> R {
    makepad_error_log::set_log_handler(quiet);
    let mut host = ScriptVmHost::new((), ());
    let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
    vm.bx.captured_errors = Some(Vec::new());
    let mut policy = ScriptVmPolicy::untrusted();
    policy.contain_panics = false; // A panic must reach the fuzz harness as a finding.
    vm.bx.set_policy(policy).expect("install the untrusted policy");
    body(&mut vm)
}

fn eval(vm: &mut ScriptVm, name: &str, code: &str) -> ScriptValue {
    vm.eval(ScriptMod::new("", "", name, 0, 0, code, &[]))
}

/// Evaluates `code`, then checks the VM still evaluates `1 + 1` (unless the policy poisoned it,
/// which is its designed end state) and collects its garbage.
fn eval_then_check(code: &str) {
    with_untrusted_vm(|vm| {
        eval(vm, "fuzz.splash", code);
        let _ = vm.take_errors();
        vm.bx.captured_errors = Some(Vec::new());
        if !vm.bx.is_poisoned() {
            let two = eval(vm, "fuzz_after.splash", "1 + 1");
            assert_eq!(two.as_number(), Some(2.0), "the VM answers 1 + 1 after the input");
        }
        vm.gc();
    });
}

fn source(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn run_parse(bytes: &[u8]) {
    use makepad_script::{parser::ScriptParser, tokenizer::{ScriptToken, ScriptTokenizer}};

    let source = source(bytes);
    let _ = makepad_script::parser::parse_warnings(&source);
    let mut split = bytes.first().copied().unwrap_or(0) as usize % (source.len() + 1);
    while !source.is_char_boundary(split) { split -= 1; }

    // A literal's heap index is local to the VM. A provisional string can
    // allocate a slot before the final literal, so compare its actual text.
    let literal = |heap: &ScriptHeap, value: ScriptValue| {
        match value.as_string() {
            Some(ptr) => (ScriptValue::EMPTY_STRING, Some(heap.string(ptr).to_owned())),
            None => (value, None),
        }
    };
    let run = |in_pieces| with_untrusted_vm(|vm| {
        let file = "fuzz_split.splash";
        let body = vm.add_script_mod(ScriptMod::new("", "", file, 0, 0, "", &[]));
        let mut parser = ScriptParser::default();
        parser.set_emit_errors(false);
        let mut tokenizer = ScriptTokenizer::default();
        let mut parse_heap = ScriptHeap::default();
        let mut append = |parser: &mut ScriptParser, text: &str| {
            if !text.is_empty() { tokenizer.tokenize(text, &mut parse_heap); }
            let unfinished = tokenizer.intern_unfinished_string(&mut parse_heap);
            let provisional = tokenizer.push_pending_token(&mut parse_heap);
            parser.parse_streaming(&tokenizer, file, (0, 0), &[], unfinished, provisional)
        };
        if in_pieces {
            let cp = append(&mut parser, &source[..split]);
            parser.restore_checkpoint(cp);
            append(&mut parser, &source[split..]);
        } else {
            append(&mut parser, &source);
        }
        let code: Vec<_> = parser.opcodes.iter().map(|v| literal(&parse_heap, *v)).collect();
        // Install only the finished stream's literals in the execution VM.
        // Interning a partial string in the lexer must not spend its heap budget.
        let mut install_string = |v: &mut ScriptValue| {
            if let Some(ptr) = v.as_string() {
                *v = vm.heap_mut().new_string_from_str(parse_heap.string(ptr));
            }
        };
        for token in &mut tokenizer.tokens {
            if let ScriptToken::String(v) = &mut token.token { install_string(v); }
        }
        for op in &mut parser.opcodes { install_string(op); }
        let frames = parser.slot_frames().to_vec();
        let had_error = parser.had_error;
        {
            let mut bodies = vm.bx.code.bodies.borrow_mut();
            bodies[body as usize].tokenizer = tokenizer;
            bodies[body as usize].parser = parser;
        }
        let result = vm.run_root(body);
        // Cross-VM references have different heap tags. Compare their kind and
        // slot in these fresh heaps, plus the value read from each owning heap.
        let observed = if let Some(ptr) = result.as_regex() {
            let regex = vm.heap().regex(ptr).expect("returned regex is live");
            (NIL, Some(format!("{result:?} {:?} {:?}", regex.pattern, regex.flags)))
        } else if result.is_object() || result.is_array() || result.is_handle() || result.is_pod() || result.is_pod_type() {
            let mut text = format!("{result:?} ");
            vm.heap().to_debug_string(result, &mut Vec::new(), &mut text, false, 0);
            (NIL, Some(text))
        } else { literal(vm.heap(), result) };
        let errors = vm.take_errors();
        let bodies = vm.bx.code.bodies.borrow();
        let parser = &bodies[body as usize].parser;
        let diagnostics = (
            parser.parse_errors.clone(), parser.diagnostics.clone(), parser.diagnostics_truncated,
            parser.parse_warnings.clone(), parser.warnings.clone(),
        );
        (code, frames, had_error, diagnostics, result.value_type().index(), observed, errors)
    });
    assert_eq!(run(true), run(false), "{source:?} split at byte {split}");
    closed_text_gives_the_same_code(&source, literal);
}

/// The oracle the streamed-against-whole check lacks: for a text whose final parse has no error, the same
/// text with its missing closers appended gives the same code, and has no error either. The closers come
/// from the tokens alone (push on `(`, `[`, `{`, pop on `)`, `]`, `}`), so it does not trust the parser's own
/// state stack: a close the parser drops fails it, and so does one it invents. It runs the final parse
/// (`finish`, then `parse`), which the streamed check never does.
///
/// Compared: the opcodes, with a string literal as its text, and the slot frames. Not the source map: the
/// closed text has tokens the open one lacks.
///
/// Blind spots, not fixed:
/// - A text that ends inside a `//` or `/* */` comment swallows the closers appended to it, so both parses
///   are the same parse and the row proves nothing. The closers are not put on a new line to dodge it: a
///   newline before `)` or `]` can end a statement, and the oracle would then be wrong, not blind.
/// - An unfinished string has an error in a final text, and is skipped.
/// - The states under an owed one (an argument list with no body, `let a =`, an `if` with no body) have an
///   error in the final text and are skipped; the `eof_endings` rows cover them.
fn closed_text_gives_the_same_code(source: &str, literal: impl Fn(&ScriptHeap, ScriptValue) -> (ScriptValue, Option<String>)) {
    use makepad_script::{parser::ScriptParser, tokenizer::{ScriptToken, ScriptTokenizer}};

    // One final parse: its tokens, code (literals as text), slot frames and whether it had an error.
    let final_parse = |text: &str| {
        let mut heap = ScriptHeap::default();
        let mut tokenizer = ScriptTokenizer::default();
        tokenizer.tokenize(text, &mut heap);
        tokenizer.finish(&mut heap);
        let mut parser = ScriptParser::default();
        parser.set_emit_errors(false);
        parser.parse(&tokenizer, "fuzz_closed.splash", (0, 0), &[]);
        let code: Vec<_> = parser.opcodes.iter().map(|v| literal(&heap, *v)).collect();
        let tokens: Vec<ScriptToken> = tokenizer.tokens.iter().map(|t| t.token).collect();
        (tokens, code, parser.slot_frames().to_vec(), parser.had_error, parser.diagnostics().to_vec())
    };
    let (tokens, code, frames, had_error, _) = final_parse(source);
    if had_error { return; }
    let mut open = Vec::new();
    for token in &tokens {
        match token {
            ScriptToken::OpenRound => open.push(')'),
            ScriptToken::OpenSquare => open.push(']'),
            ScriptToken::OpenCurly => open.push('}'),
            ScriptToken::CloseRound | ScriptToken::CloseSquare | ScriptToken::CloseCurly => { open.pop(); }
            _ => {}
        }
    }
    if open.is_empty() { return; }
    let closers: String = open.iter().rev().collect();
    let closed = format!("{source}{closers}\n");
    let (_, closed_code, closed_frames, closed_error, closed_diagnostics) = final_parse(&closed);
    assert!(!closed_error, "{source:?} closed with {closers:?} has an error: {closed_diagnostics:?}");
    assert_eq!(code, closed_code, "{source:?} against its closed text {closed:?}: opcodes");
    assert_eq!(frames, closed_frames, "{source:?} against its closed text {closed:?}: slot frames");
}

fn run_eval(bytes: &[u8]) {
    eval_then_check(&source(bytes));
}

// ---------------------------------------------------------------------------------------------
// The Splash grammar, for the generator.

const SPLASH: &[Rule] = &[
    // 0: a program
    Rule { alts: &[&[N(1)], &[N(1), T(b"\n"), N(0)], &[N(1), T(b"\n"), N(1), T(b"\n"), N(0)]] },
    // 1: a statement
    Rule {
        alts: &[
            &[T(b"let "), N(7), T(b" = "), N(2)],
            &[T(b"var "), N(7), T(b" = "), N(2)],
            &[N(2)],
            &[N(7), T(b" = "), N(2)],
            &[N(7), T(b" += "), N(2)],
            &[T(b"if "), N(2), T(b" { "), N(0), T(b" } else { "), N(0), T(b" }")],
            &[T(b"for "), N(7), T(b" in "), N(3), T(b".."), N(3), T(b" { "), N(0), T(b" }")],
            &[T(b"for "), N(7), T(b" in "), N(2), T(b" { "), N(0), T(b" }")],
            &[T(b"while "), N(2), T(b" { "), N(0), T(b" }")],
            &[T(b"loop { "), N(0), T(b" break }")],
            &[T(b"try { "), N(0), T(b" } catch "), N(2)],
            &[T(b"use mod."), N(7), T(b".*")],
            &[N(7), T(b" := "), N(8), T(b"{"), N(6), T(b"}")],
            &[N(7), T(b" +: {"), N(6), T(b"}")],
            &[T(b"return "), N(2)],
        ],
    },
    // 2: an expression
    Rule {
        alts: &[
            &[N(3)],
            &[N(4)],
            &[N(7)],
            &[N(2), N(5), N(2)],
            &[T(b"-"), N(2)],
            &[T(b"!"), N(2)],
            &[T(b"("), N(2), T(b")")],
            &[T(b"["), N(2), T(b", "), N(2), T(b"]")],
            &[T(b"[]")],
            &[T(b"{"), N(6), T(b"}")],
            &[N(2), T(b"("), N(2), T(b")")],
            &[N(2), T(b"()")],
            &[T(b"fn("), N(7), T(b") { "), N(0), T(b" }")],
            &[N(2), T(b"."), N(7)],
            &[N(2), T(b"["), N(2), T(b"]")],
            &[N(2), T(b" ?? "), N(2)],
            &[T(b"#f0a")],
            &[T(b"#x1e1e2e")],
            &[T(b"#ff00ff80")],
            &[N(2), T(b".to_json()")],
            &[N(2), T(b".len()")],
            &[N(2), T(b".push("), N(2), T(b")")],
        ],
    },
    // 3: a number
    Rule { alts: &[&[T(b"0")], &[T(b"1")], &[T(b"2.5")], &[T(b"-3")], &[T(b"1e9")], &[T(b"0.5e-3")], &[T(b"1e308")], &[T(b"4294967296")], &[T(b".5")], &[T(b"7f")], &[T(b"3u")]] },
    // 4: a string
    Rule { alts: &[&[T(b"\"a\"")], &[T(b"\"\"")], &[T(b"\"\\n\\t\\\\\\\"\"")], &[T(b"\"x${"), N(2), T(b"}y\"")], &[T(b"\"\\u{1F600}\"")]] },
    // 5: a binary operator
    Rule { alts: &[&[T(b" + ")], &[T(b" - ")], &[T(b" * ")], &[T(b" / ")], &[T(b" % ")], &[T(b" == ")], &[T(b" != ")], &[T(b" < ")], &[T(b" >= ")], &[T(b" && ")], &[T(b" || ")], &[T(b" & ")], &[T(b" << ")]] },
    // 6: object fields
    Rule { alts: &[&[], &[N(7), T(b": "), N(2)], &[N(7), T(b": "), N(2), T(b" "), N(6)], &[N(7), T(b" +: {"), N(6), T(b"}")], &[N(7), T(b" := "), N(8), T(b"{"), N(6), T(b"}")]] },
    // 7: a name
    Rule { alts: &[&[T(b"a")], &[T(b"b")], &[T(b"x")], &[T(b"self")], &[T(b"mod")], &[T(b"std")], &[T(b"mod.std")], &[T(b"len")]] },
    // 8: a type
    Rule { alts: &[&[T(b"View")], &[T(b"a")], &[T(b"std")]] },
];

fn splash_generate(rng: &mut Rng, out: &mut Vec<u8>) {
    let budget = 40 + rng.below(400);
    gen::grammar(rng, SPLASH, budget, out);
}

fn splash_seeds(out: &mut Vec<Vec<u8>>) {
    for seed in [
        "1 + 2 * 3",
        "let a = [1, 2, 3]\nvar n = 0\nfor x in a { n += x }\nn",
        "var n = 0\nfor i in 0..5000 { n = n + 1 }\nn",
        "var n = 0\ntry { loop { n = n + 1 } } catch 99",
        "let o = {a: 1 b: {c: \"x\"}}\no.b.c + \"y${o.a}\"",
        "let f = fn(x) { if x < 2 { return x } return f(x - 1) + f(x - 2) }\nf(12)",
        "let o = \"{\\\"lat\\\":37.7,\\\"lon\\\":-122.4,\\\"n\\\":-5}\".parse_json()\n(\"\" + o.to_json())",
        "let s = \"<a href='x'>1</a><a>2</a>\".parse_html().query(\"a\")\ns",
        "\"aGVsbG8=\".decode_base64().to_string()",
        "use mod.std.regex\nlet r = regex(\"a(b+)c\", \"g\")\nr.exec(\"xxabbbcabc\")",
        "let c = #f0a\nlet d = #x1e1e2e\n[c, d]",
        "let View = {b: 0 c: {e: 1}}\na := View{b: 1 c +: {d: 2}}",
        "use mod.std.*\nlet o = {}\no.a = 1\no ?? 5",
        "let a = []\nfor i in 0..100 { a.push(i * 2) }\na.len()",
    ] {
        out.push(seed.as_bytes().to_vec());
    }
}

const SPLASH_DICT: &[&[u8]] = &[
    b"let ", b"var ", b"fn(", b"return ", b"if ", b"else ", b"for ", b" in ", b"while ", b"loop ", b"break", b"continue", b"try ", b"catch ", b"use mod.", b" := ", b" +: ", b"..",
    b"${", b"\\u{", b"#x", b"self", b"std", b"mod", b"parse_json()", b"parse_html()", b"decode_base64()", b"regex(", b"to_json()", b".push(", b"1e308", b"-0", b"NaN", b"/*", b"*/", b"//",
];

// ---------------------------------------------------------------------------------------------
// Deep nesting.

/// Openers and their closers: brackets, calls, blocks, prefix operators and member chains.
const DEEP: &[(&[u8], &[u8])] = &[
    (b"(", b")"),
    (b"[", b"]"),
    (b"{a:", b"}"),
    (b"f(", b")"),
    (b"fn(){", b"}"),
    (b"if x {", b"}"),
    (b"-", b""),
    (b"!", b""),
    (b"a.", b""),
    (b"1+", b""),
    (b"\"${", b"}\""),
    (b"/*", b"*/"),
];

fn deep(index: usize, depth: usize, out: &mut Vec<u8>) {
    let (open, close) = DEEP[index % DEEP.len()];
    gen::nest(open, close, b"1", depth, out);
}

fn deep_seeds(out: &mut Vec<Vec<u8>>) {
    for index in 0..DEEP.len() {
        for depth in [1, 64, 4096] {
            let mut seed = Vec::new();
            deep(index, depth, &mut seed);
            out.push(seed);
        }
    }
    let mut empty_functions = Vec::new();
    gen::nest(b"fn(){", b"}", b"", 8192, &mut empty_functions);
    out.push(empty_functions);
}

/// A nest of one opener, of a depth spread evenly over its order of magnitude up to 200 000.
fn deep_generate(rng: &mut Rng, out: &mut Vec<u8>) {
    let depth = (1usize << rng.below(18)).min(200_000) + rng.below(64);
    deep(rng.below(DEEP.len()), depth, out);
}

// ---------------------------------------------------------------------------------------------
// The shader compiler.

const BACKENDS: [&str; 4] = ["metal", "hlsl", "glsl", "wgsl"];

/// The hostile test's draw shader around `fragment_body`, compiled for `backend`.
fn compile_shader(backend: &str, fragment_body: &str) -> String {
    let code = format!(
        "use mod.pod.*\nuse mod.math.*\nuse mod.shader\nlet sh = {{\n\
         vertex_pos: shader.vertex_position(vec4f)\n\
         pixel: shader.fragment_output(0, vec4f)\n\
         u_n: shader.uniform(0.0)\n\
         inner: fn() {{ var s = 0f\n for j in 0..64 {{ s += 1f }}\n return s }}\n\
         vertex: fn() {{ self.vertex_pos = vec4(0.0, 0.0, 0.0, 1.0) }}\n\
         fragment: fn() {{\n{fragment_body}\n}}\n\
         }}\nshader.test_compile_draw_source(sh, \"{backend}\", false)"
    );
    with_untrusted_vm(|vm| {
        let value = eval(vm, "fuzz_shader.splash", &code);
        vm.bx.heap.string_with(value, |_, text| text.to_string()).unwrap_or_else(|| String::from("ERRORS: not a string"))
    })
}

fn run_shader(bytes: &[u8]) {
    let (backend, body) = match bytes.split_first() {
        Some((&first, rest)) => (BACKENDS[first as usize % BACKENDS.len()], rest),
        None => (BACKENDS[0], bytes),
    };
    let emitted = compile_shader(backend, &source(body));
    assert!(emitted.len() <= 1 << 20, "{backend}: an emitted shader is at most 1 MiB, this one {} bytes", emitted.len());
}

const SHADER: &[Rule] = &[
    // 0: statements
    Rule { alts: &[&[N(1)], &[N(1), T(b"\n"), N(0)]] },
    // 1: a statement
    Rule {
        alts: &[
            &[T(b"var s = "), N(3)],
            &[T(b"let v = "), N(2)],
            &[T(b"var arr = array(1f, 2f, 3f, 4f)")],
            &[T(b"var i = int(self.u_n) + "), N(4)],
            &[T(b"arr[i] "), N(5), T(b" "), N(3)],
            &[T(b"s "), N(5), T(b" "), N(3)],
            &[T(b"self.pixel = "), N(2)],
            &[T(b"for i in 0.."), N(4), T(b" { "), N(0), T(b" }")],
            &[T(b"for i in 0..uint(self.u_n) { "), N(0), T(b" }")],
            &[T(b"loop { "), N(0), T(b"\n if s > 1e30 { break } }")],
            &[T(b"if "), N(3), T(b" > 0.5 { "), N(0), T(b" } else { "), N(0), T(b" }")],
        ],
    },
    // 2: a vector
    Rule {
        alts: &[
            &[T(b"vec4("), N(3), T(b")")],
            &[T(b"vec4("), N(3), T(b", "), N(3), T(b", "), N(3), T(b", 1.0)")],
            &[N(2), T(b" * "), N(2)],
            &[N(2), T(b".zyxw")],
            &[T(b"mix("), N(2), T(b", "), N(2), T(b", "), N(3), T(b")")],
            &[T(b"mat4x4f(1.0)["), N(4), T(b"]")],
        ],
    },
    // 3: a float
    Rule {
        alts: &[
            &[T(b"1.0")],
            &[T(b"0f")],
            &[T(b"self.u_n")],
            &[T(b"s")],
            &[T(b"arr[i]")],
            &[T(b"self.inner()")],
            &[N(3), T(b" + "), N(3)],
            &[N(3), T(b" / "), N(3)],
            &[T(b"sin("), N(3), T(b")")],
            &[T(b"float(i)")],
            &[N(2), T(b".x")],
        ],
    },
    // 4: a count or index
    Rule { alts: &[&[T(b"0")], &[T(b"4")], &[T(b"64")], &[T(b"1000000")], &[T(b"4294967295")], &[T(b"uint(self.u_n) + 7u")]] },
    // 5: an assignment operator
    Rule { alts: &[&[T(b"=")], &[T(b"+=")], &[T(b"*=")], &[T(b"-=")]] },
];

fn shader_generate(rng: &mut Rng, out: &mut Vec<u8>) {
    out.push(rng.byte());
    if rng.one_in(4) {
        let (open, close) = [(&b"if s > 0.5 { "[..], &b" }"[..]), (b"for i in 0..4 { ", b" }"), (b"s = (", b")")][rng.below(3)];
        gen::nest(open, close, b"s += 1f", 1 << rng.below(10), out);
    } else {
        let budget = 20 + rng.below(200);
        gen::grammar(rng, SHADER, budget, out);
    }
}

fn shader_seeds(out: &mut Vec<Vec<u8>>) {
    for (backend, body) in [
        (0u8, "var s = 0f\nfor i in 0..uint(self.u_n) { s += 1f }\nself.pixel = vec4(s)"),
        (1, "var s = 0f\nfor i in 0..uint(self.u_n) { for j in 0..1000 { s += 1f } }\nself.pixel = vec4(s)"),
        (2, "var arr = array(1f, 2f, 3f, 4f)\nvar i = int(self.u_n) + 1000000\nlet a = arr[i]\narr[i] = 5f\narr[i] += 1f\narr[i] *= 2f\nself.pixel = vec4(a, arr[0], 0.0, 1.0)"),
        (3, "var v = vec3(1f, 2f, 3f)\nvar m = mat4x4f(1.0)\nlet k = uint(self.u_n) + 7u\nv[k] = 9f\nv[k] -= 1f\nlet col = m[k]\nself.pixel = vec4(v[k], col.x, 0.0, 1.0)"),
        (0, "var s = 0f\nfor i in 0..uint(self.u_n) { s += self.inner() }\nself.pixel = vec4(s)"),
        (3, "var s = 0f\nfor i in 0..uint(self.u_n) { loop { s += 1f\n if s > 1e30 { break } } }\nself.pixel = vec4(s)"),
    ] {
        let mut seed = vec![backend];
        seed.extend_from_slice(body.as_bytes());
        out.push(seed);
    }
}

const SHADER_DICT: &[&[u8]] = &[b"vec4(", b"vec3(", b"mat4x4f(", b"array(", b"self.u_n", b"self.pixel", b"uint(", b"int(", b"float(", b"for i in 0..", b"loop {", b"break", b"+=", b".xyzw", b"[i]", b"1e30", b"4294967295u", b"self.inner()"];

// ---------------------------------------------------------------------------------------------
// The natives a script reaches with bytes of its own.

/// Standard base64, so any bytes reach the script inside a plain string literal.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let word = (chunk[0] as u32) << 16 | (*chunk.get(1).unwrap_or(&0) as u32) << 8 | *chunk.get(2).unwrap_or(&0) as u32;
        for index in 0..4 {
            out.push(if index <= chunk.len() { ALPHABET[(word >> (18 - 6 * index)) as usize & 63] as char } else { '=' });
        }
    }
    out
}

/// The first byte picks the native: regex (pattern and subject split at the first 0 byte), JSON,
/// HTML, or base64 decoding of the rest mapped onto base64's alphabet and padding.
fn run_natives(bytes: &[u8]) {
    let Some((&which, data)) = bytes.split_first() else { return };
    let code = match which % 4 {
        0 => {
            let (pattern, subject) = data.split_at(data.iter().position(|&byte| byte == 0).unwrap_or(data.len()));
            let flags = ["", "g", "i", "gim"][(which as usize / 4) % 4];
            format!("use mod.std.regex\nlet p = \"{}\".decode_base64().to_string()\nlet s = \"{}\".decode_base64().to_string()\nregex(p, \"{flags}\").exec(s)", base64(pattern), base64(subject))
        }
        1 => format!("\"{}\".decode_base64().parse_json()", base64(data)),
        2 => format!("\"{}\".decode_base64().to_string().parse_html()", base64(data)),
        _ => {
            const B64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/=-_ ";
            let text: String = data.iter().map(|&byte| B64[byte as usize % B64.len()] as char).collect();
            format!("\"{text}\".decode_base64()")
        }
    };
    eval_then_check(&code);
}

fn natives_seeds(out: &mut Vec<Vec<u8>>) {
    let mut push = |which: u8, data: &[u8]| {
        let mut seed = vec![which];
        seed.extend_from_slice(data);
        out.push(seed);
    };
    push(0, b"a(b+)c\0xxabbbcabc");
    push(4, b"^([a-z]+)@(\\w+)\\.com$\0me@mail.com");
    push(8, b"(a|b)*?c{2,5}[^x-z]\\d\0ababcc9");
    push(1, br#"{"a": [1, 2.5e3, -0, true, null, "x\u00e9\n"], "b": {"c": {}}}"#);
    push(1, b"[[[[[[[[1]]]]]]]]");
    push(2, b"<div class='a'><p>x<br/>y</p><a href=\"h\">l</a><!-- c --></div>");
    push(2, b"<table><tr><td>1<td>2</table><script>a<b</script>");
    push(3, b"aGVsbG8gd29ybGQ=");
}

/// Groups for regexes, arrays for JSON, tags for HTML, nested 1 to 2^12 deep.
fn natives_generate(rng: &mut Rng, out: &mut Vec<u8>) {
    let (which, open, close, leaf): (u8, &[u8], &[u8], &[u8]) = [(0, &b"("[..], &b")"[..], &b"a\0aaaa"[..]), (0, b"(?:", b")*", b"a\0aaaa"), (1, b"[", b"]", b"1"), (1, b"{\"a\":", b"}", b"1"), (2, b"<div>", b"</div>", b"x"), (2, b"<b><i>", b"", b"x")][rng.below(6)];
    out.push(which + 4 * rng.below(4) as u8);
    let depth = 1 << rng.below(13);
    // A regex's subject follows the 0 byte in the leaf; the nest goes around the pattern part.
    match leaf.iter().position(|&byte| byte == 0) {
        Some(split) => {
            gen::nest(open, close, &leaf[..split], depth, out);
            out.extend_from_slice(&leaf[split..]);
        }
        None => gen::nest(open, close, leaf, depth, out),
    }
}

const NATIVES_DICT: &[&[u8]] = &[b"(?:", b"(?=", b"(?!", b"\\b", b"\\d", b"\\w", b"[^", b"{2,}", b"*?", b"+?", b"|", b"\\u00", b"\"a\":", b"[]", b"{}", b"1e999", b"<div>", b"</div>", b"<!--", b"<script>", b"&amp;", b"&#x"];

// ---------------------------------------------------------------------------------------------
// Targets.

static PARSE: Target = Target { name: "splash_parse", run: run_parse, seeds: splash_seeds, dict: SPLASH_DICT, generate: Some(splash_generate), max_len: 64 << 10, stack_bytes: STACK, smoke_execs: 1500, ..Target::BASE };
static EVAL: Target = Target { name: "splash_eval", run: run_eval, seeds: splash_seeds, dict: SPLASH_DICT, generate: Some(splash_generate), max_len: 64 << 10, stack_bytes: STACK, smoke_execs: 250, ..Target::BASE };
static DEEP_TARGET: Target = Target { name: "splash_deep", run: run_eval, seeds: deep_seeds, dict: SPLASH_DICT, generate: Some(deep_generate), max_len: 4 << 20, stack_bytes: STACK, smoke_execs: 40, ..Target::BASE };
static SHADER_TARGET: Target = Target { name: "shader", run: run_shader, seeds: shader_seeds, dict: SHADER_DICT, generate: Some(shader_generate), max_len: 64 << 10, stack_bytes: STACK, smoke_execs: 150, ..Target::BASE };
static NATIVES: Target = Target { name: "script_natives", run: run_natives, seeds: natives_seeds, dict: NATIVES_DICT, generate: Some(natives_generate), max_len: 64 << 10, stack_bytes: STACK, smoke_execs: 400, ..Target::BASE };

#[test]
fn fuzz_splash_parse() {
    const REGRESS: &[(&str, &[u8])] = &[
        ("A provisional binding named if grows into iffy.", b"let iffy=7; iffy"),
        ("An indexed default moved a function's frame position.", b"fn{let{d=\"\"[fn()0]"),
        ("An array default left a slot read at its old call argument.", b"fn(){let\0std=0let[e=0(std}"),
        ("A binding in a default left its slot rewrite at the cut.", b"fn{let[e=[]=let\0l=]]"),
        ("An assignment in a default kept its old opcode position.", b"fn{let\0std=0let[e=std=)"),
        ("An object default displaced a nested function's placeholder.", b"fn{let{e={\"\"fn()0{}}}let\0a=}"),
        ("r4-1 unfinished raw string", b"r\"\xe4\xee"),
        ("A let inside an expression, closed by the end of the text, left its statement no value.", b"(0=let\x00l"),
        ("An unmatched paren in a for's names parsed clean.", b"for\x00n(in\x000{"),
    ];
    makepad_fuzz::run(&PARSE, REGRESS);
}

#[test]
fn fuzz_splash_eval() {
    const REGRESS: &[(&str, &[u8])] = &[
        ("Cutting a default stranded an unfinished function's frame.", b"fn{let[b=fn()}"),
        ("A negated class put a range end on a surrogate.", b"use\x00mod.std.regex\x00regex(\"()[^\x00-\xff]\")"),
        ("A shift by a count that is no number overflowed the shift.", b"0<<#"),
        ("A control character's JSON escape ran past the declared bound.", b"\"\x00\".to_json()"),
    ];
    makepad_fuzz::run(&EVAL, REGRESS);
}

#[test]
fn fuzz_splash_deep() {
    makepad_fuzz::run(&DEEP_TARGET, &[]);
}

#[test]
fn fuzz_shader() {
    const REGRESS: &[(&str, &[u8])] = &[
        ("A shader default displaced the slot read of a local variable.", b"\0var\0s=0let[i=0(s"),
        ("A shader object default left a variable's binding at its old position.", b"\0let{t=var\0a="),
        ("An array of a type with no size divided its stride by zero.", b"\x00array(f)"),
        ("A branch with no value reached the outer if's result.", b"\x00{if\x000{(0)}else{{{{{0(){{{{{([(0)]((((0))))){{{(((0())))}(){(0){{(0)}}}}}}if\x000{b}}}}}}}}}}}"),
        ("A shift by a count that is no number in shader source overflowed the shift.", b"\x00}0>>#"),
        ("An assignment to self in an else branch left a statement with no place for the if's phi.", b"\x00if\x000\x000{}else{{self{}=0{}}}"),
    ];
    makepad_fuzz::run(&SHADER_TARGET, REGRESS);
}

/// The regex native's pattern of 4096 nested groups: one 0 byte picks the regex, then 4096 `(`
/// and 4096 `)`.
const DEEP_GROUPS: [u8; 8193] = {
    let mut bytes = [b')'; 8193];
    bytes[0] = 0;
    let mut at = 1;
    while at <= 4096 {
        bytes[at] = b'(';
        at += 1;
    }
    bytes
};

/// Inputs that once broke the target, each run first in smoke.
const NATIVES_REGRESS: &[(&str, &[u8])] = &[
    ("r4-2 counted repetition hang", b"|ii|||||\x7f\xf8\xff||{2^2|{/I}\xbf|$$\xdf\xff\xff\xff|b{9999992,}\0\0a\x7f1e999"),
    ("r4-3 counted repetition allocation", b"\x000{90000000}"),
    ("4096 nested groups sized the regex capture table by the pattern, about 1 GB per thread list", &DEEP_GROUPS),
    ("A negated reversed range put a class bound on a surrogate", b"\x00()[^\x80-0]"),
    ("The reverse pass on a prefix slice lost the word boundary after the match", b"\x00\\b\x000"),
];

#[test]
fn fuzz_script_natives() {
    makepad_fuzz::run(&NATIVES, NATIVES_REGRESS);
}

#[test]
fn compiled_regexes_spend_the_entry_budget_and_the_retained_cap() {
    with_untrusted_vm(|vm| {
        // Including the whole-match capture, this expands to DEFAULT_MAX_SIZE nodes.
        let copies = makepad_regex::DEFAULT_MAX_SIZE / 2;
        let code = format!("use mod.std.regex\nregex(\"a{{{copies}}}\")");
        let result = eval(vm, "regex_budget.splash", &code);
        assert!(result.is_err(), "a regex at the default size bound is refused");
        assert_eq!(vm.bx.poisoned(), Some(&Poison::Limit(Limit::Allocation)),
            "the reduced size bound takes the card's allocation-refusal path");
    });

    with_untrusted_vm(|vm| {
        let compile = |vm: &mut ScriptVm, pattern: &str| {
            vm.host_entry(|vm| vm.heap_mut().new_regex(pattern, "").unwrap())
        };
        let remaining = |vm: &ScriptVm| vm.heap().max_heap_bytes().unwrap() - vm.heap().accounted_heap_bytes();
        let before = remaining(vm);
        let small = compile(vm, "[a-z]");
        let small_bytes = vm.heap().regex(small.as_regex().unwrap()).unwrap().inner.heap_bytes();
        assert_eq!(vm.bx.policy().last_entry().bytes, small_bytes, "the small regex spends exactly its compiled size");
        assert_eq!(remaining(vm), before - small_bytes, "the retained cap takes the same insertion charge");
        assert_eq!(compile(vm, "[a-z]"), small, "the interned regex is reused");
        assert_eq!(vm.bx.policy().last_entry().bytes, 0, "reusing the regex spends no allocation budget");

        vm.gc();
        let before = remaining(vm);
        let pattern = "a{4096}";
        let large = compile(vm, pattern);
        let bytes = vm.heap().regex(large.as_regex().unwrap()).unwrap().inner.heap_bytes();
        assert!(bytes > small_bytes, "the larger programs and caches contribute to the charge");
        assert_eq!(remaining(vm), before - bytes, "insertion charges just the compiled regex");
        vm.heap_mut().reconcile_heap_bytes();
        // This swept slot needs no table growth. The estimate also counts 14 bytes:
        // the seven-byte pattern in ScriptRegexData and the copy in its intern key.
        assert_eq!(remaining(vm), before - bytes - 2 * pattern.len(), "the full compiled charge survives reconciliation");
        vm.gc();
        assert_eq!(remaining(vm), before, "sweep and reconciliation restore the retained headroom exactly");

        let limit = vm.heap().accounted_heap_bytes() + small_bytes - 1;
        vm.heap_mut().set_max_heap_bytes(Some(limit));
        let count = vm.heap().gc_live_counts().regexes;
        assert!(compile(vm, "[a-z]").is_err(), "the final byte charge can refuse a compiled regex");
        assert_eq!(vm.bx.poisoned(), Some(&Poison::Limit(Limit::RetainedHeap)), "the tighter retained cap owns the refusal");
        assert_eq!(vm.heap().gc_live_counts().regexes, count, "a refused regex occupies no slot");
    });
}

/// The seeds are what they claim: Splash that evaluates, shaders that compile, natives that read.
#[test]
fn the_seeds_are_valid() {
    let mut seeds = Vec::new();
    splash_seeds(&mut seeds);
    let mut failed = Vec::new();
    for (index, seed) in seeds.iter().enumerate() {
        let errors = with_untrusted_vm(|vm| {
            eval(vm, "fuzz_seed.splash", &source(seed));
            let mut errors: Vec<String> = vm.bx.captured_errors.take().unwrap_or_default().into_iter().map(|e| format!("{e:?}")).collect();
            errors.extend(vm.take_errors());
            errors
        });
        // The `loop` seed ends at the fuel limit by design, as in tests/execution_limits.rs.
        let errors: Vec<_> = errors.into_iter().filter(|error| !error.contains("instruction limit exceeded")).collect();
        if !errors.is_empty() {
            failed.push((index, errors));
        }
    }
    assert!(failed.is_empty(), "every splash seed evaluates without errors: {failed:?}");
    // The natives' regex case reaches a regex: its script finds the regex module.
    let regex = with_untrusted_vm(|vm| {
        let code = format!("use mod.std.regex\nregex(\"{}\".decode_base64().to_string(), \"\").exec(\"abc\") != nil", base64(b"b"));
        eval(vm, "fuzz_regex.splash", &code).as_bool()
    });
    assert_eq!(regex, Some(true), "the natives' regex path runs a regex");
    // And its JSON and HTML cases reach their parsers.
    for (which, data, check) in [(1u8, &br#"{"a": 1}"#[..], ".a == 1"), (2, b"<a>x</a>", ".query(\"a\") != nil")] {
        let reached = with_untrusted_vm(|vm| {
            let read = if which == 1 { "parse_json()" } else { "to_string().parse_html()" };
            let code = format!("(\"{}\".decode_base64().{read}){check}", base64(data));
            eval(vm, "fuzz_parsers.splash", &code).as_bool()
        });
        assert_eq!(reached, Some(true), "the natives' case {which} reaches its parser");
    }
    let mut seeds = Vec::new();
    shader_seeds(&mut seeds);
    for (index, seed) in seeds.iter().enumerate() {
        let emitted = compile_shader(BACKENDS[seed[0] as usize % BACKENDS.len()], &source(&seed[1..]));
        assert!(!emitted.starts_with("ERRORS"), "shader seed {index} compiles: {emitted}");
    }
    assert_eq!(base64(b"hello"), "aGVsbG8=", "the harness's base64");
}
