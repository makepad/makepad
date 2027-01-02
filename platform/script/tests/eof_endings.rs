//! Regression tests: a source that ends without a trailing newline.
//!
//! A number, identifier, operator or color is only emitted by the character
//! after it, so a source ending in one lost its last token: `x * 100` at
//! EOF parsed as `x *` and failed with "pop_stack_resolved on empty stack".
//! Common in AI-written sources. Full evals now flush the tokenizer at the
//! end (ScriptTokenizer::finish); streamed evals parse the pending token
//! provisionally and re-lex it when more source arrives (pending_token).
//!
//! Also a block that ends on a `use` statement (the source before a `;` or a
//! host's `\n;` terminator, a fn body, an if arm): a `use` leaves no value,
//! but the block's end took one from the empty stack and failed the same
//! way. Source written as appended chunks often ends a chunk on a `use`.

use makepad_script::{opcode::Opcode, parser::{ScriptParser, ScriptParserDiagnostic}, tokenizer::ScriptTokenizer, *};

fn test_vm() -> ScriptVm<'static> {
    let host = Box::leak(Box::new(ScriptVmHost::new(0i32, ())));
    ScriptVm {
        host: host.host_context(),
        bx: Box::new(ScriptVmBase::new()),
    }
}

fn script_mod(file: &str, code: &str) -> ScriptMod {
    ScriptMod::new("", "", &file, 0, 0, &code, &[])
}

fn errors(vm: &mut ScriptVm) -> Vec<String> {
    let mut errs: Vec<String> = vm.bx.captured_errors.take().unwrap().into_iter().map(|e| format!("{e:?}")).collect();
    errs.extend(vm.take_errors().into_iter().map(|e| format!("{e:?}")));
    errs
}

/// Every ending, as `(name, source, expected number)`; nil is -1.
const ENDINGS: &[(&str, &str, f64)] = &[
    ("number", "let x = 2\nx * 100", 200.0),
    ("float", "let x = 2\nx * 1.5", 3.0),
    ("bare_number", "42", 42.0),
    ("string", "let s = \"abc\"\ns.len() + \"de\".len()", 5.0),
    ("string_last", "let n = 1\n\"xyz\"", -2.0),
    ("ident", "let answer = 7\nanswer", 7.0),
    ("call", "fn f(a) { return a * 3 }\nf(4)", 12.0),
    ("closing_brace", "fn f() { return 9 }\nlet v = f()\nif v == 9 { 1 } else { 0 }", 1.0),
    ("atom", "let a = @d3\nif a == @d3 { 1 } else { 0 }\n@d3", -3.0),
    ("line_comment", "let x = 5\nx * 2 // done", 10.0),
    ("block_comment", "let x = 5\nx * 3 /* done */", 15.0),
    ("unclosed_comment", "let x = 5\nx * 4 /* never closed", 20.0),
    ("color", "let c = #f00\nc", -4.0),
    ("negative", "let x = 3\nx - 10", -7.0),
    ("use_last", "let x = 2\nuse mod.math.*\n;", -1.0),
    ("use_mid_and_last", "use mod.math.*\nlet x = abs(-2)\nuse mod.math.*;", -1.0),
    ("use_ends_fn", "fn f() { use mod.math.* }\nlet v = f()\nif v == nil { 2 } else { 0 }", 2.0),
    ("use_ends_arm", "if true { use mod.math.* }\nlet v = if true { use mod.math.* }\nif v == nil { 3 } else { 0 }", 3.0),
];

fn check(name: &str, value: ScriptValue, want: f64, errs: Vec<String>) {
    assert!(errs.is_empty(), "{name}: eval errors: {errs:?}");
    match want {
        w if w == -1.0 => assert!(value.is_nil(), "{name}: {value:?}"),
        // A string, an atom and a color: just not nil.
        w if w == -2.0 || w == -3.0 || w == -4.0 => {
            assert!(!value.is_nil(), "{name}: the last value was lost: {value:?}")
        }
        _ => assert_eq!(value.as_number(), Some(want), "{name}: {value:?}"),
    }
}

#[test]
fn full_eval_keeps_the_last_token() {
    for &(name, code, want) in ENDINGS {
        let mut vm = test_vm();
        vm.bx.captured_errors = Some(Vec::new());
        let value = vm.with_instruction_limit(100_000, |vm| vm.eval(script_mod(&format!("eof_{name}"), code)));
        let errs = errors(&mut vm);
        check(name, value, want, errs);
    }
}

#[test]
fn streamed_eval_keeps_the_last_token() {
    for &(name, code, want) in ENDINGS {
        // The whole source in one append, then char by char: every prefix
        // runs, and the final one must equal the full eval.
        let mut vm = test_vm();
        vm.bx.captured_errors = Some(Vec::new());
        let value = vm.with_instruction_limit(100_000, |vm| {
            vm.eval_with_append_source(script_mod(&format!("eof_one_{name}"), ""), code, NIL.into())
        });
        let errs = errors(&mut vm);
        check(name, value, want, errs);

        let mut vm = test_vm();
        let mut value = NIL;
        for end in (1..=code.len()).filter(|end| code.is_char_boundary(*end)) {
            value = vm.with_instruction_limit(100_000, |vm| {
                vm.eval_with_append_source(script_mod(&format!("eof_chars_{name}"), ""), &code[..end], NIL.into())
            });
        }
        vm.bx.captured_errors = Some(Vec::new());
        check(&format!("{name} (char by char)"), value, want, errors(&mut vm));
    }
}

#[test]
fn a_streamed_source_runs_again_on_every_append() {
    let mut vm = test_vm();
    vm.eval(script_mod("setup", "mod.std.calls = 0"));
    let module = || script_mod("counter", "");
    vm.eval_with_append_source(module(), "mod.std.calls += 1; ", ScriptObject::ZERO);
    let calls = vm.eval_with_append_source(module(), "mod.std.calls += 1; mod.std.calls", ScriptObject::ZERO);
    assert_eq!(calls.as_number(), Some(2.0));
}

#[test]
fn a_streamed_number_is_re_lexed_when_it_grows() {
    let mut vm = test_vm();
    let mut value = NIL;
    for code in ["let x = 1", "let x = 12", "let x = 123\nx + 1", "let x = 123\nx + 10"] {
        value = vm.with_instruction_limit(100_000, |vm| {
            vm.eval_with_append_source(script_mod("eof_grow", ""), code, NIL.into())
        });
    }
    assert_eq!(value.as_number(), Some(133.0));
}

const OWED_ENDINGS: &[(&str, &str, u32)] = &[
    ("let iffy = 7; if", "if", 14),
    ("let a =", "=", 6),
    ("1 +", "+", 2),
    ("if c { 1 } else", "else", 11),
    ("let [a] =", "=", 8),
    ("let [a, b", "b", 8),
    ("1; let x =", "=", 9),
    ("use a", "a", 4),
];

fn parse_final(source: &str) -> ScriptParser {
    let mut heap = ScriptHeap::default();
    let mut tokenizer = ScriptTokenizer::default();
    tokenizer.tokenize(source, &mut heap);
    tokenizer.finish(&mut heap);
    let mut parser = ScriptParser::default();
    parser.set_emit_errors(false);
    parser.parse(&tokenizer, "ending.splash", (0, 0), &[]);
    parser
}

fn parse_streamed(parts: &[&str]) -> ScriptParser {
    let mut heap = ScriptHeap::default();
    let mut tokenizer = ScriptTokenizer::default();
    let mut parser = ScriptParser::default();
    parser.set_emit_errors(false);
    let mut checkpoint = None;
    for part in parts {
        if let Some(saved) = checkpoint.take() {
            parser.restore_checkpoint(saved);
        }
        tokenizer.tokenize(part, &mut heap);
        let unfinished = tokenizer.intern_unfinished_string(&mut heap);
        let provisional = tokenizer.push_pending_token(&mut heap);
        checkpoint = Some(parser.parse_streaming(&tokenizer, "ending.splash", (0, 0), &[], unfinished, provisional));
        assert!(!parser.had_error && parser.diagnostics().is_empty(), "after {part:?}: {:?}", parser.diagnostics());
    }
    parser
}

#[test]
fn a_final_text_reports_its_owed_ending_once() {
    let mut failures = Vec::new();
    for &(source, last, column) in OWED_ENDINGS {
        let parser = parse_final(source);
        let expected = ScriptParserDiagnostic { line: 0, column, message: format!("Unexpected end of input after `{last}`") };
        if !parser.had_error || parser.diagnostics() != [expected] {
            failures.push(format!("{source:?}: had_error={}, diagnostics={:?}", parser.had_error, parser.diagnostics()));
        }
    }
    let mut vm = test_vm();
    let module = ScriptMod::new("", "ending", "ending.splash", 0, 0, "let iffy = 7; if", &[]);
    vm.capture_errors();
    let value = vm.eval(module);
    let body = vm.body_by_module_path("ending").unwrap();
    if value != ScriptValue::script_err_unexpected(ScriptIp { body, index: 0 }) {
        failures.push(format!("the VM accepted the unfinished if: {value:?}"));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn open_endings_and_streamed_prefixes_keep_their_code() {
    for (source, closed) in [
        ("let a = 1", "let a = 1;"),
        ("use mod.std.*", "use mod.std.*;"),
        ("fn(){ 1", "fn(){ 1 }"),
        // The `;` before the closer marks the block's last statement as valueless: the fn returns nil.
        ("fn(){ 1;", "fn(){ 1; }"),
        ("a.b = 3", "a.b = 3;"),
    ] {
        let parser = parse_final(source);
        let control = parse_final(closed);
        for p in [&parser, &control] {
            assert!(!p.had_error && p.diagnostics().is_empty(), "{source:?}: {:?}", p.diagnostics());
        }
        assert_eq!(parser.opcodes, control.opcodes, "{source:?}: explicit close");
        assert_eq!(parser.slot_frames(), control.slot_frames(), "{source:?}: explicit close, slot frames");
    }
    let array = parse_final("[1, 2");
    assert!(!array.had_error && array.diagnostics().is_empty());
    // The end of the text closes the array as its `]` does.
    assert_eq!(array.opcodes, [
        Opcode::BEGIN_ARRAY.into(), ScriptValue::from_u40(1), Opcode::POP_TO_ME.into(),
        ScriptValue::from_u40(2), Opcode::POP_TO_ME.into(), Opcode::END_ARRAY.into(), Opcode::RETURN.into(),
    ]);
    assert_eq!(array.opcodes, parse_final("[1, 2]").opcodes);
    for &(source, _, _) in OWED_ENDINGS {
        assert_eq!(parse_streamed(&[source]).opcodes, parse_final(source).opcodes, "{source:?}");
    }
    // A line's leading `-` is read with what follows it, however the text arrives.
    for source in ["let a = 1\n-a", "let a = 1\n- a", "let a = 1\n-(a)", "let a = (1\n-a)"] {
        for at in "let a = 1".len()..source.len() {
            assert_eq!(parse_streamed(&[&source[..at], &source[at..]]).opcodes, parse_final(source).opcodes, "{source:?} split at {at}");
        }
    }
    let appended = parse_streamed(&["let iffy = 7; if", " true { 1 }"]);
    let whole = parse_final("let iffy = 7; if true { 1 }");
    assert!(!whole.had_error && whole.diagnostics().is_empty());
    assert_eq!(appended.opcodes, whole.opcodes, "the appended if must compile in full");

    let malformed = parse_final("} if");
    assert!(malformed.had_error);
    assert_eq!(malformed.diagnostics(), [ScriptParserDiagnostic {
        line: 0, column: 0, message: "Unexpected `}`".into(),
    }]);
}

#[test]
fn a_final_destructuring_let_closes_like_one_ended_by_a_semicolon() {
    #[derive(Clone, Debug, PartialEq)]
    enum EvalResult {
        Value(ScriptValue),
        Rejected,
    }

    #[derive(Clone, Debug, PartialEq)]
    struct Ending {
        code: Vec<ScriptValue>,
        value: EvalResult,
        errors: Vec<String>,
        stack: usize,
    }

    impl Ending {
        fn rejected_after(&self, token: &str) -> Self {
            Self {
                value: EvalResult::Rejected,
                errors: vec![format!("Unexpected end of input after `{token}`")],
                ..self.clone()
            }
        }
    }

    fn eval(source: &str, split: Option<usize>) -> Ending {
        let mut host = ScriptVmHost::new((), ());
        let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
        let module = |code: &str| ScriptMod::new("", "pattern", "pattern.splash", 0, 0, code, &[]);
        vm.capture_errors();
        let value = if let Some(at) = split {
            if at > 0 {
                vm.eval_with_append_source(module(""), &source[..at], ScriptObject::ZERO);
                vm.take_errors();
                vm.capture_errors();
            }
            vm.eval_with_append_source(module(""), source, ScriptObject::ZERO)
        } else {
            vm.eval(module(source))
        };
        let body = vm.body_by_module_path("pattern").unwrap();
        let code = vm.bx.code.bodies.borrow()[body as usize].parser.opcodes.clone();
        let value = if value == ScriptValue::script_err_unexpected(ScriptIp { body, index: 0 }) {
            EvalResult::Rejected
        } else {
            EvalResult::Value(value)
        };
        let errors = vm.take_error_records().into_iter().map(|e| e.message).collect();
        Ending { code, value, errors, stack: vm.bx.threads.cur_ref().new_bases().stack }
    }

    let mut failures = Vec::new();
    let mut compare = |source: &str, final_ending: &Ending, stream_ending: &Ending| {
        let ordinary = eval(source, None);
        if ordinary != *final_ending {
            failures.push(format!("{source:?}, ordinary: {ordinary:?}, expected {final_ending:?}"));
        }
        for at in (0..source.len()).rev() {
            let streamed = eval(source, Some(at));
            if streamed != *stream_ending {
                failures.push(format!("{source:?}, split at {at}: {streamed:?}, expected {stream_ending:?}"));
                break;
            }
        }
    };

    for pattern in ["let [a] = [7]", "let {a} = {a: 7}", "let [a = 1] = []", "let [[x]] = [[1]]"] {
        for newline in ["", "\n"] {
            let source = format!("{pattern}{newline}");
            let ended = eval(&format!("{source};"), None);
            assert!(ended.value == EvalResult::Value(NIL) && ended.errors.is_empty() && ended.stack == 0,
                "semicolon control {source:?}: {ended:?}");
            compare(&source, &ended, &ended);
        }
    }

    let empty = Ending { code: Vec::new(), value: EvalResult::Value(NIL), errors: Vec::new(), stack: 0 };
    for (source, token) in [
        ("let [a, b", "b"), ("let [a = 1", "1"), ("let [a]", "]"),
        ("let {a", "a"), ("let [{x", "x"), ("let [a = fn(){", "{"),
    ] {
        compare(source, &empty.rejected_after(token), &empty);
    }
    // The owed `=` gets its operand as nil: the text closes as `= nil` does.
    for source in ["let [a] =", "1; let [a] =", "let w = fn(){ 1; let [a] ="] {
        let twin = eval(&format!("{source} nil"), None);
        assert!(twin.errors.is_empty() && twin.stack == 0, "nil control {source:?}: {twin:?}");
        compare(source, &twin.rejected_after("="), &twin);
    }
    for (prefix, tails) in [
        ("1;", &[("let [a, b", "b"), ("let [a]", "]"), ("let {a", "a")][..]),
    ] {
        let before = eval(prefix, None);
        assert!(before.errors.is_empty() && before.stack == 0, "prefix control {prefix:?}: {before:?}");
        for &(tail, token) in tails {
            compare(&format!("{prefix} {tail}"), &before.rejected_after(token), &before);
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// An if still open when the streamed source stops (`if c { 1 } else`) left
/// a zero jump offset: the prefix looped until the instruction limit.
#[test]
fn no_streamed_prefix_loops_forever() {
    for &(name, code, _want) in ENDINGS {
        let mut vm = test_vm();
        for end in (1..=code.len()).filter(|end| code.is_char_boundary(*end)) {
            vm.bx.captured_errors = Some(Vec::new());
            vm.with_instruction_limit(100_000, |vm| {
                vm.eval_with_append_source(script_mod(&format!("zz_{name}"), ""), &code[..end], NIL.into())
            });
            let errs = errors(&mut vm);
            assert!(
                !errs.iter().any(|e| e.contains("instruction limit")),
                "{name}: prefix {:?} ran into the instruction limit",
                &code[..end]
            );
        }
    }
}

/// A field or index assignment as the source's last statement is stored
/// (it was dropped: the end of source closed the pending assignment
/// without emitting it).
#[test]
fn a_last_field_or_index_assignment_is_stored() {
    for (name, code) in [
        ("field", "let o = {a: 1}\no.b = 5\nnil\nlet p = o\np.c = 7"),
        ("index", "let o = {a: 1}\nlet arr = [0, 0]\no.arr = arr\narr[1] = 7"),
        ("field_newline", "let o = {a: 1}\no.c = 7\n"),
    ] {
        let mut vm = test_vm();
        vm.bx.captured_errors = Some(Vec::new());
        let code = format!("let keep = {{}}\nmod.std.keep = keep\n{}", code.replace("let o = {a: 1}", "let o = keep"));
        vm.eval(script_mod(name, &code));
        assert!(errors(&mut vm).is_empty(), "{name}");
        let std = vm.bx.heap.value(vm.bx.heap.modules, id!(std).into(), NoTrap).as_object().unwrap();
        let o = vm.bx.heap.value(std, id!(keep).into(), NoTrap).as_object().unwrap();
        let got = if name == "index" {
            let a = vm.bx.heap.value(o, id!(arr).into(), NoTrap).as_array().unwrap();
            vm.bx.heap.array_index(a, 1, NoTrap).as_number()
        } else {
            vm.bx.heap.value(o, id!(c).into(), NoTrap).as_number()
        };
        assert_eq!(got, Some(7.0), "{name}");
    }
}

/// The opcodes with every string literal read as its text: a literal's heap index is local to
/// the heap that interned it.
fn with_texts(heap: &ScriptHeap, code: &[ScriptValue]) -> Vec<(ScriptValue, Option<String>)> {
    code.iter().map(|&v| match v.as_string() {
        Some(ptr) => (ScriptValue::EMPTY_STRING, Some(heap.string(ptr).to_owned())),
        None => (v, None),
    }).collect()
}

fn final_texts(source: &str) -> (ScriptParser, Vec<(ScriptValue, Option<String>)>) {
    let mut heap = ScriptHeap::default();
    let mut tokenizer = ScriptTokenizer::default();
    tokenizer.tokenize(source, &mut heap);
    tokenizer.finish(&mut heap);
    let mut parser = ScriptParser::default();
    parser.set_emit_errors(false);
    parser.parse(&tokenizer, "ending.splash", (0, 0), &[]);
    let code = with_texts(&heap, &parser.opcodes);
    (parser, code)
}

fn streamed_texts(parts: &[&str]) -> (ScriptParser, Vec<(ScriptValue, Option<String>)>) {
    let mut heap = ScriptHeap::default();
    let mut tokenizer = ScriptTokenizer::default();
    let mut parser = ScriptParser::default();
    parser.set_emit_errors(false);
    let mut checkpoint = None;
    for part in parts {
        if let Some(saved) = checkpoint.take() {
            parser.restore_checkpoint(saved);
        }
        tokenizer.tokenize(part, &mut heap);
        let unfinished = tokenizer.intern_unfinished_string(&mut heap);
        let provisional = tokenizer.push_pending_token(&mut heap);
        checkpoint = Some(parser.parse_streaming(&tokenizer, "ending.splash", (0, 0), &[], unfinished, provisional));
    }
    let code = with_texts(&heap, &parser.opcodes);
    (parser, code)
}

#[test]
fn an_unfinished_string_is_an_error_in_a_final_text() {
    let message = "Unexpected end of input inside a string";
    let mut failures = Vec::new();
    for (source, column) in [
        ("let s = \"partial", 8), ("let s = \"a\nlet t = 2", 8), ("f(\"x", 2),
        // Raw strings, and a string with no character yet.
        ("let s = r\"partial", 8), ("let s = r#\"partial\"", 8),
        ("let s = \"", 8), ("let s = r\"", 8), ("let s = r#\"", 8),
    ] {
        let (whole, _) = final_texts(source);
        let expected = ScriptParserDiagnostic { line: 0, column, message: message.into() };
        if !whole.had_error || whole.diagnostics() != [expected] {
            failures.push(format!("{source:?} whole: had_error={}, diagnostics={:?}", whole.had_error, whole.diagnostics()));
        }
        let (streamed, _) = streamed_texts(&[source]);
        if streamed.had_error || !streamed.diagnostics().is_empty() {
            failures.push(format!("{source:?} streamed: {:?}", streamed.diagnostics()));
        }
    }

    let partial = |code: &[(ScriptValue, Option<String>)], text: &str| code.iter().any(|(_, t)| t.as_deref() == Some(text));
    let (closed, closed_code) = final_texts("let s = \"partial\"");
    assert!(!closed.had_error && closed.diagnostics().is_empty() && partial(&closed_code, "partial"), "{:?}", closed.diagnostics());
    let (streamed, streamed_code) = streamed_texts(&["let s = \"partial"]);
    if streamed.had_error || !partial(&streamed_code, "partial") {
        failures.push(format!("streamed `let s = \"partial` must bind `partial`: {streamed_code:?}"));
    }
    let (_, one_piece) = streamed_texts(&["let s = \"partial\""]);
    if one_piece != closed_code {
        failures.push(format!("streamed closed string: {one_piece:?}, whole {closed_code:?}"));
    }
    let (appended, appended_code) = streamed_texts(&["let s = \"partial", "\""]);
    if appended.had_error || !appended.diagnostics().is_empty() || appended_code != closed_code {
        failures.push(format!("appended quote: {:?}, {appended_code:?}, whole {closed_code:?}", appended.diagnostics()));
    }
    // A raw string, and a string continued over a line, that crosses an append lexes as it does whole:
    // the provisional token at an append must not add a newline to its text.
    for (parts, closed) in [
        (&["let s = r\"par", "tial\""][..], "let s = r\"partial\""),
        (&["let s = r#\"a\"", "#"][..], "let s = r#\"a\"#"),
        (&["let s = \"a\\", "\nb\""][..], "let s = \"a\\\nb\""),
    ] {
        let (whole, whole_code) = final_texts(closed);
        let (streamed, streamed_code) = streamed_texts(parts);
        if whole.had_error || streamed.had_error || !streamed.diagnostics().is_empty() || streamed_code != whole_code {
            failures.push(format!("{parts:?}: streamed {streamed_code:?} {:?}, closed {whole_code:?} {:?}",
                streamed.diagnostics(), whole.diagnostics()));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn parse_streamed_lenient(source: &str) -> ScriptParser {
    let mut heap = ScriptHeap::default();
    let mut tokenizer = ScriptTokenizer::default();
    let mut parser = ScriptParser::default();
    parser.set_emit_errors(false);
    tokenizer.tokenize(source, &mut heap);
    let unfinished = tokenizer.intern_unfinished_string(&mut heap);
    let provisional = tokenizer.push_pending_token(&mut heap);
    parser.parse_streaming(&tokenizer, "ending.splash", (0, 0), &[], unfinished, provisional);
    parser
}

/// A text that ends where an operand is required gets a nil for it at the end of input, as the
/// live closer leaves one (`Expected expression` pushes it): every parent then closes as it does
/// with an operand. The whole parse keeps its one owed error.
#[test]
fn an_owed_required_operand_closes_as_nil() {
    // Where `nil` is a valid operand: the code of the same text with `nil` written in.
    const TWINS: &[(&str, &str)] = &[
        ("let a =", "let a = nil"), ("1 +", "1 + nil"), ("x =", "x = nil"), ("-", "-nil"),
        ("let {a} =", "let {a} = nil"), ("let [a] =", "let [a] = nil"), ("1; let [a] =", "1; let [a] = nil"),
        ("let w = fn(){ 1; let [a] =", "let w = fn(){ 1; let [a] = nil"),
        ("a[", "a[nil"), ("var a =", "var a = nil"), ("var a:T =", "var a:T = nil"), ("f()do", "f()do nil"),
    ];
    // Where the parent has no close of its own yet, or `nil` is no operand: the nil is there and
    // whole and streamed code are equal. These parents do not close at the end of input yet; once
    // they do, they move to TWINS. (`fn(a=` and `fn(a:T=` have their own form below: their twins are
    // owed too.)
    const NIL_ONLY: &[&str] = &["a.", "a ?="];
    // Under an owed parent with no close of its own the streamed value is not yet defined, so it
    // is not asserted: equal code, one owed error, no streamed error at all, stack depth 0.
    const OWED_PARENTS: &[&str] = &["1; if", "1; for x in", "1; match"];

    fn run_streamed(source: &str) -> (Vec<String>, usize) {
        let mut vm = test_vm();
        vm.bx.captured_errors = Some(Vec::new());
        vm.with_instruction_limit(100_000, |vm| {
            vm.eval_with_append_source(script_mod("owed_operand", ""), source, NIL.into())
        });
        let errs = errors(&mut vm);
        (errs, vm.bx.threads.cur_ref().new_bases().stack)
    }

    let mut failures = Vec::new();
    let mut check = |source: &str, twin: Option<&str>, expect_nil: bool, strict: bool| {
        let whole = parse_final(source);
        let streamed = parse_streamed_lenient(source);
        if !whole.had_error || whole.diagnostics().len() != 1
            || !whole.diagnostics()[0].message.starts_with("Unexpected end of input after") {
            failures.push(format!("{source:?}: want exactly one owed error, got {:?}", whole.diagnostics()));
        }
        if streamed.had_error || !streamed.diagnostics().is_empty() {
            failures.push(format!("{source:?}: streamed error {:?}", streamed.diagnostics()));
        }
        if streamed.opcodes != whole.opcodes {
            failures.push(format!("{source:?}: streamed {:?}, whole {:?}", streamed.opcodes, whole.opcodes));
        }
        match twin {
            Some(twin) => {
                let control = parse_final(twin);
                if control.had_error {
                    failures.push(format!("{twin:?}: the control has an error {:?}", control.diagnostics()));
                }
                if whole.opcodes != control.opcodes || whole.slot_frames() != control.slot_frames() {
                    failures.push(format!("{source:?}: {:?} {:?}, with nil written in {:?} {:?}",
                        whole.opcodes, whole.slot_frames(), control.opcodes, control.slot_frames()));
                }
                if streamed.slot_frames() != control.slot_frames() {
                    failures.push(format!("{source:?}: streamed slot frames {:?}, with nil {:?}",
                        streamed.slot_frames(), control.slot_frames()));
                }
            }
            None => {
                if expect_nil && !whole.opcodes.contains(&NIL) {
                    failures.push(format!("{source:?}: no nil operand in {:?}", whole.opcodes));
                }
            }
        }
        let (errs, stack) = run_streamed(source);
        if errs.iter().any(|e| e.contains("on empty stack")) || stack != 0 || (strict && !errs.is_empty()) {
            failures.push(format!("{source:?}: streamed run: stack {stack}, errors {errs:?}"));
        }
    };
    for &(source, twin) in TWINS {
        check(source, Some(twin), true, false);
    }
    for &source in NIL_ONLY {
        check(source, None, true, false);
    }
    for &source in OWED_PARENTS {
        check(source, None, false, true);
    }
    // A function argument cut off after its default: the twin with `nil` written in is owed too.
    // Whole, both give one owed error and the same code; streamed, the source gives the code of its
    // twin closed, with no error.
    for (source, twin, closed) in [("fn(a=", "fn(a=nil", "fn(a=nil)"), ("fn(a:T=", "fn(a:T=nil", "fn(a:T=nil)")] {
        let (whole, control, closed_whole) = (parse_final(source), parse_final(twin), parse_final(closed));
        for (text, parser) in [(source, &whole), (twin, &control)] {
            if !parser.had_error || parser.diagnostics().len() != 1 {
                failures.push(format!("{text:?}: want exactly one owed error, got {:?}", parser.diagnostics()));
            }
        }
        if whole.opcodes != control.opcodes {
            failures.push(format!("{source:?}: {:?}, with nil written in {:?}", whole.opcodes, control.opcodes));
        }
        let streamed = parse_streamed_lenient(source);
        if streamed.had_error || !streamed.diagnostics().is_empty() || streamed.opcodes != closed_whole.opcodes {
            failures.push(format!("{source:?}: streamed {:?} {:?}, twin closed {:?}",
                streamed.opcodes, streamed.diagnostics(), closed_whole.opcodes));
        }
        // The run-ahead now runs the argument it closes: a list with no body behind it reads the stack
        // as its twin closed does (`fn(a=0)` too), so the messages are the twin's, at other columns.
        let messages = |text: &str| {
            let (errs, stack) = run_streamed(text);
            (errs.iter().map(|e| e.split_once(": ").map_or(e.clone(), |(_, m)| m.to_owned())).collect::<Vec<_>>(), stack)
        };
        let (got, want) = (messages(source), messages(closed));
        if got != want || got.1 != 0 {
            failures.push(format!("{source:?}: streamed run {got:?}, its twin closed {want:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A text that ends where a closer is missing gets the code its closer would give (the end of the text
/// runs what the live handler runs on its closer), whole and streamed in every split.
#[test]
fn a_dropped_close_gives_the_code_of_its_closer() {
    // (source, the same text with the closer that finishes it)
    const ROWS: &[(&str, &str)] = &[
        ("{", "{}"), ("{1", "{1}"), ("[", "[]"), ("[1, 2", "[1, 2]"), ("f(", "f()"), ("f(1, 2", "f(1, 2)"),
        ("a.f(1", "a.f(1)"), ("a[0", "a[0]"), ("f()do 0", "f()do 0;"), ("a.f()do 0", "a.f()do 0;"),
        ("..0", "..0;"), ("return", "return;"), ("return 1", "return 1;"), ("break", "break;"),
        ("continue", "continue;"), ("let a", "let a;"), ("let a:T", "let a:T;"), ("var a", "var a;"),
        ("var a:T", "var a:T;"), ("var a=0", "var a=0;"), ("var a:T=0", "var a:T=0;"),
        // Several open at once: the closes run innermost first, as their closers would.
        ("[[1, 2", "[[1, 2]]"), ("f(g(1", "f(g(1))"), ("fn(){ f(1", "fn(){ f(1) }"),
        ("let a = [1", "let a = [1];"), ("x = [1, 2", "x = [1, 2];"), ("return [1", "return [1];"),
        ("fn(){ return", "fn(){ return }"), ("fn(){ return 1", "fn(){ return 1 }"), ("a[f(1", "a[f(1)]"),
    ];
    // Under an owed function argument list: one owed error each, the same code, and streamed the
    // code of the source with its closer.
    const ARGS: &[(&str, &str)] = &[("|a", "|a|"), ("|a:T", "|a:T|"), ("fn(a=0", "fn(a=0)"), ("fn(a:T=0", "fn(a:T=0)")];

    let mut failures = Vec::new();
    for &(source, closed) in ROWS {
        let (whole, control) = (parse_final(source), parse_final(closed));
        if control.had_error || whole.had_error || !whole.diagnostics().is_empty() {
            failures.push(format!("{source:?}: errors {:?}, closed {:?}", whole.diagnostics(), control.diagnostics()));
        }
        if whole.opcodes != control.opcodes || whole.slot_frames() != control.slot_frames() {
            failures.push(format!("{source:?}: whole {:?} {:?}, closed {:?} {:?}",
                whole.opcodes, whole.slot_frames(), control.opcodes, control.slot_frames()));
        }
        for at in (0..=source.len()).filter(|at| source.is_char_boundary(*at)) {
            let parts: Vec<&str> = [&source[..at], &source[at..]].into_iter().filter(|p| !p.is_empty()).collect();
            let (streamed, _) = streamed_texts(&parts);
            if streamed.had_error || streamed.opcodes != control.opcodes || streamed.slot_frames() != control.slot_frames() {
                failures.push(format!("{source:?} split at {at}: streamed {:?} {:?}, closed {:?}",
                    streamed.opcodes, streamed.diagnostics(), control.opcodes));
                break;
            }
        }
    }
    for &(source, closed) in ARGS {
        let (whole, control) = (parse_final(source), parse_final(closed));
        for (text, parser) in [(source, &whole), (closed, &control)] {
            if !parser.had_error || parser.diagnostics().len() != 1 {
                failures.push(format!("{text:?}: want exactly one owed error, got {:?}", parser.diagnostics()));
            }
        }
        if whole.opcodes != control.opcodes {
            failures.push(format!("{source:?}: whole {:?}, closed {:?}", whole.opcodes, control.opcodes));
        }
        for at in (0..=source.len()).filter(|at| source.is_char_boundary(*at)) {
            let parts: Vec<&str> = [&source[..at], &source[at..]].into_iter().filter(|p| !p.is_empty()).collect();
            let (streamed, _) = streamed_texts(&parts);
            if streamed.had_error || streamed.opcodes != control.opcodes {
                failures.push(format!("{source:?} split at {at}: streamed {:?} {:?}, closed {:?}",
                    streamed.opcodes, streamed.diagnostics(), control.opcodes));
                break;
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The call that the end of the text closes reports its error inside the text.
#[test]
fn a_call_closed_by_the_end_reports_its_error_inside_the_text() {
    let source = "missing(1";
    let mut vm = test_vm();
    vm.capture_errors();
    vm.eval(script_mod("missing_call", source));
    let records = vm.take_error_records();
    let inside = |r: &makepad_script::ScriptErrorRecord| {
        r.loc.as_ref().is_some_and(|loc| loc.line == 0 && (loc.col as usize) < source.len())
    };
    assert!(!records.is_empty() && records.iter().all(inside), "{records:?}");
}

/// One row for every state `close_open_states` has an arm for: the shortest whole text that ends in
/// it, against the same text with the closer that finishes it. The end of the text must give the
/// code its closer gives (opcodes and slot frames, apart from the source map), and the same errors.
/// Step 1 of the dropped-closes work looked only where an arm was missing; this table is what checks
/// the arms that exist. Where a state has no closer of its own (`BeginExpr`), the twin has `nil`
/// written in.
#[test]
fn every_end_arm_closes_as_its_closer_does() {
    // (state, shortest text that ends in it, the same text with its closer)
    const ROWS: &[(&str, &str, &str)] = &[
        ("EndProto", "a{", "a{}"),
        ("EndProtoInherit", "a +: {", "a +: {}"),
        ("EndScopeInherit", "a += {", "a += {}"),
        ("EndFieldInherit", "a.b += {", "a.b += {}"),
        ("EndIndexInherit", "a[0] += {", "a[0] += {}"),
        ("EndStmt", "1", "1;"),
        ("EmitOp", "1 + 2", "1 + 2;"),
        ("EmitOp (assign)", "a = 1", "a = 1;"),
        ("EmitUnary", "-1", "-1;"),
        ("Use", "use mod.std.*", "use mod.std.*;"),
        ("EmitFieldAssign", "a.b = 3", "a.b = 3;"),
        ("EmitIndexAssign", "a[1] = 3", "a[1] = 3;"),
        ("CallMaybeDo", "f()", "f();"),
        ("BeginStmt (;, fn)", "fn(){ 1;", "fn(){ 1; }"),
        ("BeginStmt (;, if)", "if c { 1;", "if c { 1; }"),
        ("EndBare", "{1", "{1}"),
        ("EndBareSquare", "[1, 2", "[1, 2]"),
        ("EndCall", "f(1, 2", "f(1, 2)"),
        ("ArrayIndex", "a[0", "a[0]"),
        ("EmitCallFromDo", "f()do 0", "f()do 0;"),
        ("EmitSplat", "..0", "..0;"),
        ("EmitReturn", "return 1", "return 1;"),
        ("EmitBreak", "break", "break;"),
        ("EmitContinue", "continue", "continue;"),
        ("LetDynOrTyped", "let a", "let a;"),
        ("LetTypedAssign", "let a:T", "let a:T;"),
        ("VarDynOrTyped", "var a", "var a;"),
        ("VarTypedAssign", "var a:T", "var a:T;"),
        ("EmitVarDyn", "var a=0", "var a=0;"),
        ("EmitVarTyped", "var a:T=0", "var a:T=0;"),
        ("FnArgMaybeType", "|a", "|a|"),
        ("FnArgTypeAssign", "|a:T", "|a:T|"),
        ("EmitFnArgDyn", "fn(a=0", "fn(a=0)"),
        ("EmitFnArgTyped", "fn(a:T=0", "fn(a:T=0)"),
        ("ShortCircuitEnd", "a && b", "a && b;"),
        ("IfTrueExpr", "if c 1", "if c 1;"),
        ("IfTrueBlock (empty)", "if c {", "if c {}"),
        ("IfMaybeElse", "if c { 1 }", "if c { 1 };"),
        ("IfElseExpr", "if c { 1 } else 2", "if c { 1 } else 2;"),
        ("EndFnExpr", "|a| a", "|a| a;"),
        ("EndFnBlock", "fn(){ 1", "fn(){ 1 }"),
        ("EndForList", "x = for i in 0..3 { i }", "x = for i in 0..3 { i };"),
        ("EmitLetDyn", "let a = 1", "let a = 1;"),
        ("EmitLetTyped", "let a:T = 1", "let a:T = 1;"),
        ("EmitLetArrayDestruct", "let [a] = [7]", "let [a] = [7];"),
        ("EmitLetObjectDestruct", "let {a} = {a: 7}", "let {a} = {a: 7};"),
        ("LetArrayDestruct", "let [", "let []"),
        ("LetArrayDestructEl", "let [a", "let [a]"),
        ("LetArrayDestructDefault", "let [a = 1", "let [a = 1]"),
        ("LetArrayDestructRhs", "let [a = 1 + 2", "let [a = 1 + 2]"),
        ("LetArrayDestructNestedArray", "let [[", "let [[]]"),
        ("LetArrayDestructNestedArrayEl", "let [[x", "let [[x]]"),
        ("LetArrayDestructNestedObject", "let [{", "let [{}]"),
        ("LetArrayDestructNestedObjectEl", "let [{x", "let [{x}]"),
        ("LetObjectDestruct", "let {", "let {}"),
        ("LetObjectDestructEl", "let {a", "let {a}"),
        ("LetObjectDestructDefault", "let {a = 1", "let {a = 1}"),
        ("LetObjectDestructRhs", "let {a = 1 + 2", "let {a = 1 + 2}"),
        // The three `if` rows of the table that differed (Q43c), then group B: the control-flow closes
        // with a jump to patch.
        ("IfTrueBlock", "if c { 1", "if c { 1 }"),
        ("IfElseBlock", "if c { 1 } else { 2", "if c { 1 } else { 2 }"),
        ("IfElseBlock (empty)", "if c { 1 } else {", "if c { 1 } else {}"),
        // The oracle's first finding: an `if` statement with an empty true block ends a fn body valueless.
        ("IfMaybeElse (in fn, empty block)", "let f = fn(x) { if x < 2 {", "let f = fn(x) { if x < 2 {}}"),
        ("IfMaybeElse (minimised)", "{if\u{0}0{", "{if\u{0}0{}}"),
        ("ForBlock", "for i in 0..3 {", "for i in 0..3 {}"),
        ("ForBlock (body)", "for i in 0..3 {i", "for i in 0..3 {i}"),
        ("ForBlock (break)", "for i in 0..3 {break", "for i in 0..3 {break}"),
        ("ForBlock (in fn)", "fn(){ for i in 0..3 { let k = i", "fn(){ for i in 0..3 { let k = i } }"),
        ("ForExpr", "for i in 0..3 i", "for i in 0..3 i;"),
        ("OkTestBlock", "ok {", "ok {}"),
        ("OkTestBlock (body)", "ok {1", "ok {1}"),
        ("OkTestBlock (;)", "ok {1;", "ok {1;}"),
        ("OkTestExpr", "ok 1", "ok 1;"),
        ("TryErrBlock", "try 1 catch {", "try 1 catch {}"),
        ("TryErrBlock (body)", "try 1 catch {2", "try 1 catch {2}"),
        ("TryErrBlock (;)", "try 1 catch {2;", "try 1 catch {2;}"),
        ("TryErrExpr", "try 1 catch 2", "try 1 catch 2;"),
        ("TryOkBlock", "try 1 catch 2 ok {", "try 1 catch 2 ok {}"),
        ("TryOkBlock (body)", "try 1 catch 2 ok {3", "try 1 catch 2 ok {3}"),
        ("TryOkBlock (;)", "try 1 catch 2 ok {3;", "try 1 catch 2 ok {3;}"),
        ("TryOkExpr", "try 1 catch 2 ok 3", "try 1 catch 2 ok 3;"),
        ("MatchArmPattern", "match 0{", "match 0{}"),
        ("MatchArmBlock", "match 0{1=>{", "match 0{1=>{}}"),
        ("MatchArmBlock (body)", "match 0{1=>{2", "match 0{1=>{2}}"),
        ("MatchArmBlock (;)", "match 0{1=>{2;", "match 0{1=>{2;}}"),
        ("MatchArmBlock (2nd arm)", "match 0{1=>2 3=>{", "match 0{1=>2 3=>{}}"),
        ("MatchWildcardBlock", "match 0{_=>{", "match 0{_=>{}}"),
        ("MatchWildcardBlock (;)", "match 0{_=>{2;", "match 0{_=>{2;}}"),
        ("MatchMaybeArm", "match 0{1=>2", "match 0{1=>2}"),
        ("MatchWildcardEnd", "match 0{1=>2 _=>3", "match 0{1=>2 _=>3}"),
        ("MatchWildcardEnd (1st)", "match 0{_=>3", "match 0{_=>3}"),
        ("ShortCircuitAssignEnd", "a ?= 1", "a ?= 1;"),
        // No closer of its own: the twin has the operand written in as nil (group N).
        ("BeginExpr (a ?=)", "a ?=", "a ?= nil"),
        ("BeginExpr", "let a =", "let a = nil"),
        ("BeginExpr (binary)", "1 +", "1 + nil"),
    ];
    // No row: `IfElse` (`if c { 1 } else`): what follows `else` is a required body, not a closer, so the
    // text has no closer to compare against; its arm only patches the jump, and `Final` reports the owed error.

    let diagnostics = |p: &ScriptParser| p.diagnostics().iter().map(|d| d.message.clone()).collect::<Vec<_>>();
    let mut failures = Vec::new();
    for &(state, source, closed) in ROWS {
        let (whole, control) = (parse_final(source), parse_final(closed));
        // The text with its nil written in has no error; the text that ends there has its one owed error.
        let same_errors = if state.starts_with("BeginExpr") {
            whole.had_error && diagnostics(&whole).len() == 1 && !control.had_error
        } else {
            whole.had_error == control.had_error && diagnostics(&whole).len() == diagnostics(&control).len()
        };
        if whole.opcodes != control.opcodes || whole.slot_frames() != control.slot_frames() || !same_errors {
            failures.push(format!(
                "{state}: {source:?} vs {closed:?}\n  whole  {:?} frames {:?} errors {:?}\n  closed {:?} frames {:?} errors {:?}",
                whole.opcodes, whole.slot_frames(), diagnostics(&whole),
                control.opcodes, control.slot_frames(), diagnostics(&control)));
        }
    }
    assert!(failures.is_empty(), "{} rows differ:\n{}", failures.len(), failures.join("\n"));
}
