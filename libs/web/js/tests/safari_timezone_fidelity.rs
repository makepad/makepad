#![forbid(unsafe_code)]

use makepad_js::JsRuntime;

fn eval(js: &mut JsRuntime, source: &str) -> String {
    let value = js.eval(source, "fidelity.js").expect("evaluate fixture");
    js.to_rust_string(value).unwrap()
}

#[test]
fn js_iana_timezone_cet_dst_and_intl_coherence() {
    let mut js = JsRuntime::new();
    assert!(js.set_timezone_iana("Europe/Amsterdam"));
    assert!(!js.set_timezone_iana("Invalid/City"));
    assert_eq!(eval(&mut js, r#"
        var winter = new Date("2026-01-15T12:00:00Z");
        var summer = new Date("2026-07-15T12:00:00Z");
        [Intl.DateTimeFormat().resolvedOptions().timeZone, winter.getTimezoneOffset(),
         summer.getTimezoneOffset(), winter.getHours(), summer.getHours(),
         winter.toString().includes("GMT+0100"), summer.toTimeString().includes("GMT+0200")].join("|")
    "#), "Europe/Amsterdam|-60|-120|13|14|true|true");
    assert_eq!(eval(&mut js, r#"
        [new Date(2026,6,15,14), new Date("2026-07-15T14:00:00"), new Date("2026-07-15")]
            .map(d => d.toISOString()).join("|")
    "#), "2026-07-15T12:00:00.000Z|2026-07-15T12:00:00.000Z|2026-07-15T00:00:00.000Z");
    assert_eq!(eval(&mut js, "winter.setMonth(6); winter.toISOString()"), "2026-07-15T11:00:00.000Z");
    js.set_timezone_offset(-90);
    assert_eq!(eval(&mut js, "summer.getTimezoneOffset()"), "90");
    assert!(js.set_timezone_iana("Etc/UTC"));
    assert_eq!(eval(&mut js, "summer.getTimezoneOffset()"), "0");
}

#[test]
fn js_default_runtime_stays_utc() {
    let mut js = JsRuntime::new();
    assert_eq!(eval(&mut js, "[new Date().getTimezoneOffset(), Intl.DateTimeFormat().resolvedOptions().timeZone].join('/')"), "0/UTC");
}

#[test]
fn safari_compat_error_stack_no_capture_stack_trace_and_native_tostring() {
    let mut js = JsRuntime::new();
    js.set_safari_compat(true);
    let stack = eval(&mut js, "function marker() { return new Error('test').stack; }\nmarker()");
    assert!(stack.lines().any(|frame| frame == "marker@fidelity.js:1:1"), "{stack}");
    assert!(stack.lines().all(|s| s.contains("@fidelity.js:") && s.ends_with(":1")), "{stack}");
    let message = eval(&mut js, "try { null.missing } catch (e) { e.name + ': ' + e.message }");
    assert!(message.starts_with("TypeError: ") && !message.contains("[fidelity.js"), "{message}");
    assert_eq!(eval(&mut js, "Array.prototype.push.toString()"), "function push() {\n    [native code]\n}");
}

#[test]
fn intl_default_locale_is_per_vm_and_only_used_as_fallback() {
    let mut js = JsRuntime::new();
    let mut other = JsRuntime::new();
    assert!(js.set_default_locale("TR-tr"));
    assert!(!js.set_default_locale("tr_TR"));
    assert!(!js.set_default_locale("zz-ZZ"));
    assert_eq!(eval(&mut js, r#"
        [Intl.NumberFormat().resolvedOptions().locale, Intl.DateTimeFormat("zz").resolvedOptions().locale,
         new Intl.Segmenter("fr-CA").resolvedOptions().locale, "I".toLocaleLowerCase()].join("|")
    "#), "tr-TR|tr-TR|fr-CA|ı");
    assert_eq!(eval(&mut other, "Intl.NumberFormat().resolvedOptions().locale"), "en-US");
    assert!(js.set_default_locale("sv-SE"));
    assert_eq!(eval(&mut js, "'ä'.localeCompare('z') > 0"), "true");
}
