//! Regression: JSON negative numbers must survive `parse_json`.
//!
//! Empirically (host_launcher, 2026-08-14): the tokenizer emits a leading `-`
//! as its own Operator token, and the value positions had no case for it — so
//! the sign was swallowed AND, inside an object, the key it belonged to was
//! dropped entirely. `{"lat":37.7,"lon":-122.4}` parsed to `{"lat":37.7}`,
//! silently. A mini-app asking the host for a location got coordinates with
//! no longitude and quietly fell back to a default city; sub-zero
//! temperatures and negative UTC offsets had the same fate.

use makepad_script::*;

fn test_vm() -> ScriptVm<'static> {
    let host = Box::leak(Box::new(ScriptVmHost::new(0i32, ())));
    ScriptVm {
        host: host.host_context(),
        bx: Box::new(ScriptVmBase::new()),
    }
}

fn eval_str(vm: &mut ScriptVm, code: &str) -> String {
    let v = vm.with_instruction_limit(500_000, |vm| {
        vm.eval(ScriptMod::new("", "", "json_negative", 0, 0, &code, &[]))
    });
    let mut out = String::new();
    vm.string_with(v, |_vm, s| out = s.to_string());
    out
}

#[test]
fn object_keeps_negative_values_and_their_keys() {
    let mut vm = test_vm();
    let out = eval_str(
        &mut vm,
        "let o = \"{\\\"lat\\\":37.7,\\\"lon\\\":-122.4,\\\"n\\\":-5}\".parse_json()\n(\"\" + o.to_json())",
    );
    assert!(out.contains("\"lon\":-122.4"), "lon lost: {out}");
    assert!(out.contains("\"n\":-5"), "negative int lost: {out}");
    assert!(out.contains("\"lat\":37.7"), "positive lost: {out}");
}

#[test]
fn arrays_and_nested_values_keep_the_sign() {
    let mut vm = test_vm();
    let arr = eval_str(&mut vm, "let a = \"[-1, 2, -3.5]\".parse_json()\n(\"\" + a.to_json())");
    assert_eq!(arr, "[-1,2,-3.5]");
    // Nested, which is the shape real payloads arrive in (a forecast row, a
    // timezone offset). A bare scalar root like `"-42"` stays unsupported —
    // `"42"` never parsed either, so that is a separate, pre-existing gap.
    let nested = eval_str(
        &mut vm,
        "let o = \"{\\\"d\\\":{\\\"lo\\\":-7},\\\"z\\\":[-14400]}\".parse_json()\n(\"\" + o.to_json())",
    );
    assert!(nested.contains("\"lo\":-7"), "nested object negative lost: {nested}");
    assert!(nested.contains("[-14400]"), "nested array negative lost: {nested}");
    // Integers past the tokenizer's 40-bit inline range (millisecond
    // timestamps) arrive as a wider token kind; they must parse the same.
    let wide = eval_str(
        &mut vm,
        "let o = \"{\\\"t\\\":1700000000000,\\\"a\\\":[-1700000000000]}\".parse_json()\n(\"\" + o.to_json())",
    );
    assert!(wide.contains("\"t\":1700000000000"), "wide object integer lost: {wide}");
    assert!(wide.contains("[-1700000000000]"), "wide array integer lost: {wide}");
}

/// A control character is written as `\u00XX`: 6 bytes, where the declared bound counted 1 (or,
/// for a tab, 1 instead of 2), so a sandboxed VM's `to_json` wrote past its preflighted bound.
#[test]
fn control_characters_serialize_within_the_declared_bound() {
    let mut host = ScriptVmHost::new((), ());
    let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
    let mut policy = ScriptVmPolicy::untrusted();
    policy.contain_panics = false; // A failed bound must show as a panic here.
    vm.bx.set_policy(policy).expect("install the untrusted policy");
    let eval = |vm: &mut ScriptVm, code: &str| {
        let v = vm.eval(ScriptMod::new("", "", "json_escape", 0, 0, code, &[]));
        let mut out = String::new();
        vm.string_with(v, |_vm, s| out = s.to_string());
        out
    };
    assert_eq!(eval(&mut vm, "\"\\0\".to_json()"), "\"\\u0000\"", "NUL is six bytes");
    // Every byte 0..=0x1f, as a `\u{..}` escape in the source, is written as JSON requires.
    let all = (0u32..0x20).map(|c| format!("\\u{{{c:x}}}")).collect::<String>();
    let expected: String = (0u8..0x20)
        .map(|c| match c {
            8 => "\\b".to_string(),
            9 => "\\t".to_string(),
            10 => "\\n".to_string(),
            12 => "\\f".to_string(),
            13 => "\\r".to_string(),
            c => format!("\\u{c:04x}"),
        })
        .collect();
    assert_eq!(eval(&mut vm, &format!("\"{all}\".to_json()")), format!("\"{expected}\""), "0x00..=0x1f are escaped");
    assert!(vm.bx.poisoned().is_none(), "the VM is not poisoned: {:?}", vm.bx.poisoned());
}
