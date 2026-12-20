//! Wave 5, language side: the Intl follow-ups of wave 4 (numeric collation,
//! list and locale budgets, the bound `format`), explicit resource management
//! (`using`, `await using`, the disposable stacks) and the Annex B String
//! HTML methods.

#![forbid(unsafe_code)]
use makepad_js::{JsBudget, JsException, JsRuntime};

/// The result of `src` as script would print it, or `Uncaught <error>`.
fn show(rt: &mut JsRuntime, src: &str) -> String {
    match rt.eval(src, "test.js") {
        Ok(v) => rt.to_rust_string(v).unwrap_or_else(|_| "<unprintable>".into()),
        Err(e) => format!("Uncaught {}", rt.describe_exception(&e)),
    }
}

/// Runs each case in a fresh runtime, collecting at every safepoint, and
/// compares its printed result.
fn check(cases: &[(&str, &str)]) {
    for (src, expected) in cases {
        let mut rt = JsRuntime::new();
        rt.set_stress_gc(true);
        let got = show(&mut rt, src);
        assert_eq!(&got, expected, "script: {src}");
    }
}

#[test]
fn w5_collator_numeric_keeps_text_after_digits() {
    check(&[
        // The text after a digit run still decides.
        ("new Intl.Collator('en', { numeric: true, sensitivity: 'base' }).compare('a1b', 'a1c') < 0", "true"),
        ("new Intl.Collator('en', { numeric: true }).compare('x1a2', 'x1b1') < 0", "true"),
        ("new Intl.Collator('en', { numeric: true }).compare('a1z', 'a1b9') > 0", "true"),
        ("new Intl.Collator('en', { numeric: true }).compare('v1.10', 'v1.9') > 0", "true"),
        ("new Intl.Collator('en', { numeric: true }).compare('a01b', 'a1b')", "0"),
        ("['f10.txt', 'f9.txt', 'f9a.txt', 'f1.txt'].sort(new Intl.Collator('en', { numeric: true }).compare).join()", "f1.txt,f9.txt,f9a.txt,f10.txt"),
        ("'a2b'.localeCompare('a10a', 'en', { numeric: true }) < 0", "true"),
    ]);
}

#[test]
fn w5_intl_budget() {
    // A list result past the string limit is a RangeError before any join.
    let big = "var s = 'x'.repeat(1 << 20), a = []; for (var i = 0; i < 2000; i++) a.push(s);
               var lf = new Intl.ListFormat('en');";
    let mut rt = JsRuntime::new();
    let got = show(&mut rt, &format!("{big} try {{ lf.format(a); 'no error' }} catch (e) {{ e.name }}"));
    assert_eq!(got, "RangeError", "the joined length is checked first");
    // One the heap budget cannot hold ends the script.
    let mut small = JsRuntime::with_budget(JsBudget { max_heap_bytes: 64 << 20, ..JsBudget::default() });
    let source = "var s = 'x'.repeat(1 << 20), a = []; for (var i = 0; i < 100; i++) a.push(s);
                  new Intl.ListFormat('en').format(a).length";
    assert_eq!(small.eval(source, "w5.js"), Err(JsException::BudgetExceeded), "the join is charged to the heap budget");
    // The parts keep each element's own string and never copy it.
    let parts = "var p = lf.formatToParts(a.slice(0, 3));
                 [p.length, p[0].type, p[0].value === s, p[1].type, p[1].value, p[3].value, p[4].value.length].join('|')";
    assert_eq!(show(&mut rt, parts), "5|element|true|literal|, |, and |1048576");

    // 50,000 distinct locales: one pass, one tick each.
    let locales = "var tags = []; for (var i = 0; i < 50000; i++) {
                       var n = i, t = ''; for (var k = 0; k < 5; k++) { t += String.fromCharCode(97 + n % 26); n = (n / 26) | 0; }
                       tags.push(t);
                   }";
    let mut rt = JsRuntime::new();
    let got = show(&mut rt, &format!("{locales} var out = Intl.getCanonicalLocales(tags.concat(tags)); out.length + ' ' + out[49999]"));
    assert_eq!(got, "50000 bzvca");
    let mut rt = JsRuntime::new();
    rt.eval(locales, "w5.js").expect("builds the tags");
    rt.set_budget(JsBudget { ops_remaining: 20_000, ..JsBudget::default() });
    let stopped = rt.eval("Intl.getCanonicalLocales(tags)", "w5.js");
    assert_eq!(stopped, Err(JsException::BudgetExceeded), "each locale costs fuel");

    // Reading `format` and `compare` makes bound functions, never natives.
    let mut rt = JsRuntime::new();
    let natives = |rt: &mut JsRuntime| rt.with_context(None, |cx| Ok(cx.vm.natives.len())).unwrap();
    let before = natives(&mut rt);
    let got = show(
        &mut rt,
        "var same = 0, total = 0;
         for (var i = 0; i < 1000; i++) {
             var nf = new Intl.NumberFormat('en'), f = nf.format;
             var c = new Intl.Collator('en'), g = c.compare;
             if (f === nf.format && g === c.compare) same++;
             total += f(i).length + g('a', 'b');
         }
         same + ' ' + total + ' ' + (new Intl.NumberFormat('en').format !== new Intl.NumberFormat('en').format)",
    );
    assert_eq!(got, "1000 1890 true");
    assert_eq!(natives(&mut rt), before, "no native is registered after install");
}

/// Runs `src`, drains the job queue, and prints the global `out`.
fn settled(src: &str) -> String {
    let mut rt = JsRuntime::new();
    rt.set_stress_gc(true);
    if let Err(e) = rt.eval(src, "test.js") {
        return format!("Uncaught {}", rt.describe_exception(&e));
    }
    rt.run_microtasks(None).expect("the jobs run");
    show(&mut rt, "String(out)")
}

const RES: &str = "var log = [];
    function res(name, fail) {
        return { [Symbol.dispose]() { log.push(name); if (fail) throw new Error(fail); } };
    }
    function ares(name, fail) {
        return { [Symbol.asyncDispose]() { log.push(name); if (fail) return Promise.reject(new Error(fail)); return Promise.resolve().then(() => log.push(name + '!')); } };
    }
    ";

#[test]
fn w5_using_disposes_in_reverse_on_every_exit() {
    let case = |body: &str| format!("{RES}{body}");
    check(&[
        (&case("{ using a = res('a'), b = res('b'); using c = res('c'); log.push('body'); } log.join()"), "body,c,b,a"),
        (&case("function f() { using a = res('a'); using b = res('b'); return log.push('r'); } f() + ':' + log.join()"), "1:r,b,a"),
        (&case("out: for (var i = 0; i < 3; i++) { using a = res('a' + i); if (i == 1) continue; if (i == 2) break out; log.push('i' + i); } log.join()"),
         "i0,a0,a1,a2"),
        (&case("try { { using a = res('a'); throw new Error('boom'); } } catch (e) { log.push(e.message); } log.join()"), "a,boom"),
        // Null and undefined are skipped; anything else must have the method.
        (&case("{ using a = null, b = undefined, c = res('c'); } log.join()"), "c"),
        (&case("try { { using a = res('a'), b = {}; } } catch (e) { log.push(e.name); } log.join()"), "a,TypeError"),
        (&case("try { { using b = 1; } } catch (e) { log.push(e.name); } log.join()"), "TypeError"),
        (&case("try { { using b = { [Symbol.dispose]: 1 }; } } catch (e) { log.push(e.name); } log.join()"), "TypeError"),
        // The binding is a const in its dead zone until initialised.
        (&case("try { { using a = (x, res('a')); using x = res('x'); } } catch (e) { log.push(e.name); } log.join()"), "ReferenceError"),
        (&case("try { { using a = res('a'); a = 1; } } catch (e) { log.push(e.name); } log.join()"), "a,TypeError"),
        // The dispose method is read once, at the declaration.
        (&case("{ using a = res('a'); a[Symbol.dispose] = function () { log.push('late'); }; } log.join()"), "a"),
        // Closures see the binding while the block's resources go.
        (&case("var f; { using a = res('a'); f = function () { return a; }; } typeof f() + log.join()"), "objecta"),
        (&case("function* g() { using a = res('a'); yield 1; yield 2; } var it = g(); it.next(); it.return(9).value + log.join()"), "9a"),
        (&case("function* g() { using a = res('a'); yield 1; } [...g()].join() + log.join()"), "1a"),
        (&case("switch (1) { case 1: { using a = res('a'); log.push('in'); } } log.join()"), "in,a"),
        (&case("class C { static { using a = res('a'); log.push('static'); } } log.join()"), "static,a"),
        (&case("var f = () => { using a = res('a'); return 5; }; f() + log.join()"), "5a"),
        ("var using = 3; using\n= 4; var o = { using: using }; o.using + using", "8"),
        ("var using = [1, 2], x = 0; using[x]", "1"),
        ("var n = 0, using; for (using of [1, 2, 3]) n += using; n", "6"),
    ]);
}

#[test]
fn w5_using_suppressed_errors_and_loops() {
    let case = |body: &str| format!("{RES}{body}");
    check(&[
        // Each disposal error wraps the one before it.
        (&case("var e; try { { using a = res('a', 'ea'), b = res('b', 'eb'); throw new Error('body'); } } catch (x) { e = x; }
                [e instanceof SuppressedError, e.error.message, e.suppressed instanceof SuppressedError, e.suppressed.error.message,
                 e.suppressed.suppressed.message, log.join(''), Object.keys(e).length, e.hasOwnProperty('message')].join()"),
         "true,ea,true,eb,body,ba,0,false"),
        (&case("var e; try { { using a = res('a'), b = res('b', 'eb'); } } catch (x) { e = x; } e.message + log.join('')"), "ebba"),
        // A disposal error replaces a pending return or break.
        (&case("function f() { using a = res('a', 'ea'); return 1; } var r; try { r = f(); } catch (x) { r = x.message; } r"), "ea"),
        (&case("var r = 'none'; try { for (;;) { using a = res('a', 'ea'); break; } } catch (x) { r = x.message; } r"), "ea"),
        // `for (using x of ...)` disposes each value before the next step.
        (&case("for (using x of [res('a'), res('b')]) log.push('body'); log.join()"), "body,a,body,b"),
        (&case("var n = 0; for (using x of [res('a'), null, res('c')]) { n++; if (n == 2) continue; } log.join() + n"), "a,c3"),
        (&case("function* src() { try { yield res('a'); yield res('b'); } finally { log.push('closed'); } }
                for (using x of src()) { log.push('body'); break; } log.join()"), "body,a,closed"),
        // A `for (using x = ...;;)` head lives for the whole loop.
        (&case("for (using x = res('head'), i = { n: 0 }; i.n < 2; i.n++) log.push('it' + i.n); log.join()"), "Uncaught TypeError: The resource has no [Symbol.dispose] method"),
        (&case("var i = 0; for (using x = res('head'); i < 2; i++) log.push('it' + i); log.join()"), "it0,it1,head"),
        (&case("function f() { for (using x = res('head'); ; ) return 7; } f() + log.join()"), "7head"),
    ]);
}

#[test]
fn w5_using_early_errors() {
    let errors = [
        "using x = null;",
        "{ using x; }",
        "{ using x = null, y; }",
        "{ using {a} = null; }",
        "{ using x = null, [a] = null; }",
        "switch (0) { case 0: using x = null; }",
        "switch (0) { default: using x = null; }",
        "for (using x in {}) ;",
        "for (using of of []) ;",
        "if (1) using x = null;",
        "label: using x = null;",
        "{ using x = null; var x; }",
        "{ using x = null; let x; }",
        "{ using let = null; }",
        "function f() { await using x = null; }",
        "async function f() { for (await using x in {}) ; }",
        "async function f() { { await using x; } }",
        "{ using x = null; { var x; } }",
    ];
    for source in errors {
        let mut rt = JsRuntime::new();
        let got = show(&mut rt, &format!("try {{ eval({source:?}); 'no error' }} catch (e) {{ e.name }}"));
        assert_eq!(got, "SyntaxError", "source: {source}");
        let mut rt = JsRuntime::new();
        assert!(rt.eval(source, "early.js").is_err(), "nothing runs: {source}");
    }
    // Newlines and other tokens leave `using` an identifier.
    check(&[
        ("var using = 1, x = 2; using\nx = 5; using + x", "6"),
        ("var using = { a: 1 }; using.a", "1"),
        ("function using() { return 4; } using()", "4"),
        ("async function f() { var using = 1; return await using; } typeof f()", "object"),
        ("function f() { using x = null; return 1; } f()", "1"),
        ("eval('{ using x = null; 3 }')", "3"),
    ]);
}

#[test]
fn w5_await_using_and_disposable_stacks() {
    let case = |body: &str| format!("var out; {RES}{body}");
    let cases = [
        // Async disposal awaits each result, last declared first.
        ("(async function () { { await using a = ares('a'), b = ares('b'); log.push('body'); } log.push('after'); })().then(() => out = log.join());",
         "body,b,b!,a,a!,after"),
        // `@@dispose` is the fallback; its result is not awaited.
        ("(async function () { { await using a = res('a'); log.push('body'); } log.push('after'); })().then(() => out = log.join()); log.push('sync');",
         "body,a,sync,after"),
        // `null` still awaits once.
        ("(async function () { { await using a = null; log.push('body'); } log.push('after'); })().then(() => out = log.join()); log.push('sync');",
         "body,sync,after"),
        ("(async function () { try { { await using a = ares('a', 'ea'), b = res('b', 'eb'); throw new Error('body'); } } catch (e) {
              out = [e.error.message, e.suppressed.error.message, e.suppressed.suppressed.message, log.join('')].join(); } })();",
         "ea,eb,body,ba"),
        ("(async function () { for (await using x of [ares('a'), ares('b')]) log.push('body'); out = log.join(); })();", "body,a,a!,body,b,b!"),
        ("(async function () { for await (using x of [res('a'), res('b')]) log.push('body'); out = log.join(); })();", "body,a,body,b"),
        ("(async function () { await using a = ares('a'); using b = res('b'); return 1; })().then(v => out = v + log.join());", "1b,a,a!"),
        ("async function* g() { await using a = ares('a'); yield 1; yield 2; } (async function () { var r = []; for await (var v of g()) r.push(v); out = r.join() + log.join(); })();",
         "1,2a,a!"),
        ("(async function () { try { { await using a = 1; } } catch (e) { out = e.name; } })();", "TypeError"),
        // AsyncDisposableStack: order, awaiting, and rejection.
        ("var s = new AsyncDisposableStack(); s.use(ares('a')); s.defer(() => { log.push('d'); }); s.adopt('v', v => { log.push(v); return Promise.reject(new Error('ev')); });
          s.use(null); s.use(res('r'));
          var p = s.disposeAsync(); log.push('sync:' + s.disposed);
          p.then(() => out = 'resolved', e => out = e.message + '|' + log.join());",
         "ev|r,sync:true,v,d,a,a!"),
        ("var s = new AsyncDisposableStack(); s.disposeAsync().then(() => s.disposeAsync()).then(v => out = String(v) + s.disposed);", "undefinedtrue"),
        ("AsyncDisposableStack.prototype.disposeAsync.call({}).then(() => out = 'resolved', e => out = e.name);", "TypeError"),
        ("out = [AsyncDisposableStack.prototype[Symbol.asyncDispose] === AsyncDisposableStack.prototype.disposeAsync,
                 DisposableStack.prototype[Symbol.dispose] === DisposableStack.prototype.dispose,
                 Object.prototype.toString.call(new DisposableStack()), Object.prototype.toString.call(new AsyncDisposableStack()),
                 DisposableStack.length, DisposableStack.prototype.use.length, DisposableStack.prototype.adopt.length].join();",
         "true,true,[object DisposableStack],[object AsyncDisposableStack],0,1,2"),
        // DisposableStack: use, adopt, defer, move, dispose.
        ("var s = new DisposableStack(); var a = res('a'); out = [s.use(a) === a, s.adopt(5, v => log.push('v' + v)), s.defer(() => log.push('d')), s.use(null), s.disposed];
          s.dispose(); s.dispose(); out = out.join() + '|' + log.join() + '|' + s.disposed;",
         "true,5,,,false|d,v5,a|true"),
        ("var s = new DisposableStack(); s.use(res('a')); var t = s.move(); out = [s.disposed, t.disposed, log.length, t instanceof DisposableStack];
          try { s.use(res('x')); } catch (e) { out.push(e.name); } try { s.move(); } catch (e) { out.push(e.name); } s.dispose(); t.dispose(); out = out.join() + log.join();",
         "true,false,0,true,ReferenceError,ReferenceErrora"),
        ("var s = new DisposableStack(); s.defer(() => { throw new Error('one'); }); s.defer(() => { throw new Error('two'); });
          try { s.dispose(); } catch (e) { out = [e instanceof SuppressedError, e.error.message, e.suppressed.message].join(); }",
         "true,one,two"),
        ("out = []; for (var f of [() => DisposableStack(), () => new DisposableStack().use(1), () => new DisposableStack().use({}), () => new DisposableStack().adopt(1),
              () => new DisposableStack().defer(), () => DisposableStack.prototype.dispose.call(new AsyncDisposableStack()), () => DisposableStack.prototype.disposed])
              try { f(); out.push('ok'); } catch (e) { out.push(e.name); } out = out.join();",
         "TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,TypeError"),
        ("{ using s = new DisposableStack(); s.defer(() => log.push('stack')); } out = log.join();", "stack"),
        // An async iterator disposes through return().
        ("async function* g() { try { yield 1; } finally { log.push('fin'); } } var it = g(); it.next().then(() => it[Symbol.asyncDispose]()).then(v => out = String(v) + log.join());",
         "undefinedfin"),
        ("var proto = Object.getPrototypeOf(Object.getPrototypeOf((async function* () {}).prototype));
          proto[Symbol.asyncDispose].call({}).then(v => out = String(v) + typeof proto[Symbol.asyncDispose]);", "undefinedfunction"),
    ];
    for (body, expected) in cases {
        assert_eq!(settled(&case(body)), expected, "script: {body}");
    }
}

#[test]
fn w5_dispose_async_reentrant_resolves_undefined() {
    let stack = "var out, log = [], release, s = new AsyncDisposableStack();";
    let cases = [
        // While the first call awaits `f2`, a second one resolves at once
        // and leaves `f1` to the first, which runs it after `f2` settles.
        ("a second call runs no entry and resolves with undefined",
         "s.defer(() => { log.push('f1'); });
          s.defer(() => { log.push('f2'); return new Promise(r => release = r).then(() => log.push('f2!')); });
          var p1 = s.disposeAsync(), p2 = s.disposeAsync(); log.push('sync:' + (p1 !== p2));
          p2.then(v => { log.push('p2:' + v); release(); });
          p1.then(v => out = log.join() + '|p1:' + v);",
         "f2,sync:true,p2:undefined,f2!,f1|p1:undefined"),
        ("a call from inside an entry runs no entry",
         "var inner; s.defer(() => { log.push('f1'); });
          s.defer(() => { log.push('f2'); inner = s.disposeAsync(); log.push('f2 end'); });
          s.disposeAsync().then(() => inner).then(v => out = log.join() + '|' + v);",
         "f2,f2 end,f1|undefined"),
        ("an entry's error rejects the call that ran it",
         "s.defer(() => { throw new Error('e1'); }); s.defer(() => Promise.resolve());
          Promise.allSettled([s.disposeAsync(), s.disposeAsync()])
              .then(r => out = r.map(x => x.status + ':' + (x.reason ? x.reason.message : x.value)).join());",
         "rejected:e1,fulfilled:undefined"),
    ];
    for (property, body, expected) in cases {
        assert_eq!(settled(&format!("{stack}{body}")), expected, "{property}: {body}");
    }
}

#[test]
fn w5_string_html_methods() {
    check(&[
        (r#"['anchor', 'big', 'blink', 'bold', 'fixed', 'fontcolor', 'fontsize', 'italics', 'link', 'small', 'strike', 'sub', 'sup'].map(function (n) { return 'x'[n]('v') + String.prototype[n].length; }).join('|')"#, r#"<a name="v">x</a>1|<big>x</big>0|<blink>x</blink>0|<b>x</b>0|<tt>x</tt>0|<font color="v">x</font>1|<font size="v">x</font>1|<i>x</i>0|<a href="v">x</a>1|<small>x</small>0|<strike>x</strike>0|<sub>x</sub>0|<sup>x</sup>0"#),
        (r#"var r = ['a<b>&'.bold(), 'x'.anchor('q"u"o'), 'x'.link(), 'x'.fontsize(7), String.prototype.sub.call(42), String.prototype.link.call({ toString: function () { return 'obj'; } }, { toString: function () { return 'u'; } }), ''.big(), 'x'.fontcolor(null)]; ['bold', 'link'].forEach(function (n) { [null, undefined].forEach(function (t) { try { String.prototype[n].call(t, 'v'); } catch (e) { r.push(e.name); } }); }); var d = Object.getOwnPropertyDescriptor(String.prototype, 'anchor'); r.push(d.enumerable, d.writable, d.configurable, String.prototype.anchor.name); var order = []; String.prototype.anchor.call({ toString: function () { order.push('this'); return 't'; } }, { toString: function () { order.push('arg'); return 'a'; } }); r.push(order.join('>')); try { String.prototype.sup.call(Symbol()); } catch (e) { r.push(e.name); } r.join('|')"#, r#"<b>a<b>&</b>|<a name="q&quot;u&quot;o">x</a>|<a href="undefined">x</a>|<font size="7">x</font>|<sub>42</sub>|<a href="u">obj</a>|<big></big>|<font color="null">x</font>|TypeError|TypeError|TypeError|TypeError|false|true|true|anchor|this>arg|TypeError"#),
    ]);
}

#[test]
fn string_normalize_forms_and_canonical_collation() {
    check(&[
        ("var s = '\\u1E9B\\u0323'; [s.normalize() === s, s.normalize('NFD').length, s.normalize('NFKC') === '\\u1E69', s.normalize('NFKD').length, 'abc'.normalize('NFKD'), '\\uAC01'.normalize('NFD').length, '\\u1100\\u1161\\u11A8'.normalize().charCodeAt(0), '\\uFB01'.normalize('NFKC'), String.prototype.normalize.length].join('|')",
         "true|3|true|3|abc|3|44033|fi|0"),
        ("var r = []; ['nfc', null, 'NFC1'].forEach(function (f) { try { 'a'.normalize(f); } catch (e) { r.push(e.name); } }); try { String.prototype.normalize.call(null); } catch (e) { r.push(e.name); } r.join()",
         "RangeError,RangeError,RangeError,TypeError"),
        // Canonically equivalent strings collate as equal.
        ("['o\\u0308'.localeCompare('\\u00F6'), 'A\\u030A'.localeCompare('\\u212B'), 'q\\u0307\\u0323'.localeCompare('q\\u0323\\u0307'), 'a'.localeCompare('b'), new Intl.Collator().compare('\\uAC00', '\\u1100\\u1161')].join()",
         "0,0,0,-1,0"),
    ]);
}

#[test]
fn references_resolve_before_the_values_they_take() {
    check(&[
        // A destructuring target is evaluated before its value is read.
        ("var log = [], src = { get a() { log.push('get'); return 1; } }; function target() { log.push('target'); return {}; } ({ a: target().x } = src); [target().y] = { [Symbol.iterator]: function () { log.push('iterate'); return [][Symbol.iterator](); } }; log.join()",
         "target,get,iterate,target"),
        // An array pattern closes its iterator when a target throws.
        ("var closed = 0, it = { [Symbol.iterator]: function () { return { next: function () { return { done: false, value: 1 }; }, return: function () { closed++; return {}; } }; } }; try { [(function () { throw new Error('t'); })().x] = it; } catch (e) { e.message + ':' + closed }",
         "t:1"),
        // The binding is found before the right-hand side declares a nearer one.
        ("var x = 0; function f() { x = (eval('var x = 1'), 2); return x; } function g() { x += (eval('var x = 5'), 1); return x; } [f(), x, g(), x].join()",
         "1,2,5,3"),
        // A `with` binding that went away since it was resolved: undefined, or a ReferenceError in strict code.
        ("var n = 0, env = { b: 0, get [Symbol.unscopables]() { n++; delete env.b; return null; } }, r = []; with (env) { r.push(b); } env.b = 0; with (env) { (function () { 'use strict'; try { b; } catch (e) { r.push(e.name); } })(); } r.join() + ':' + n",
         ",ReferenceError:2"),
        // The closures a loop head makes keep the head's bindings, not an iteration's.
        ("let x = 'outside'; var probe, before, test, run = true, r = []; for (let x in { i: probe = function () { return typeof x; } }) ; try { probe(); } catch (e) { r.push(e.name); } for (let x of (probe = function () { return x; }, [1])) ; try { probe(); } catch (e) { r.push(e.name); } for (let x = 'first', _ = before = function () { return x; }; run && (x = 'inside', test = function () { return x; }); ) run = false; r.concat(before(), test()).join()",
         "ReferenceError,ReferenceError,first,inside"),
        // A script or a sloppy eval checks all its global declarations before it makes one.
        ("var r = []; try { (0, eval)('var fresh; function NaN() {}'); } catch (e) { r.push(e.name); } r.push(typeof fresh); Object.defineProperty(this, 'f', { value: 1, configurable: true }); (0, eval)('function f() { return 2; }'); var d = Object.getOwnPropertyDescriptor(this, 'f'); r.push(d.writable, d.enumerable, d.configurable, f()); Object.preventExtensions(this); try { (0, eval)('var other'); } catch (e) { r.push(e.name); } try { (0, eval)('function other() {}'); } catch (e) { r.push(e.name); } r.join()",
         "TypeError,undefined,true,true,true,2,TypeError,TypeError"),
    ]);
    // A sync iterator under `for await` is closed when one of its values rejects.
    assert_eq!(
        settled("var closed = 0, out, it = { [Symbol.iterator]: function () { return { next: function () { return { value: Promise.reject('no'), done: false }; }, return: function () { closed++; return {}; } }; } }; (async function () { try { for await (var v of it); } catch (e) { out = e + ':' + closed; } })();"),
        "no:1"
    );
}

#[test]
fn wave3_lone_surrogates_and_utf16_semantics() {
    check(&[
        // Pair folding vs lone preservation, well-formedness, and UTF-16 code units.
        ("var hi = '\\uD83D', lo = '\\uDCA9', pair = hi + lo; [hi.isWellFormed(), lo.isWellFormed(), pair.isWellFormed(), pair === '💩', hi.toWellFormed() === '\\uFFFD', hi.codePointAt(0), lo.codePointAt(0), '💩'.slice(0, 1) === hi, '💩'.slice(1, 2) === lo].join('|')",
         "false|false|true|true|true|55357|56489|true|true"),
        // String iteration, relational order, Map keys, and property keys distinguish lone surrogates.
        ("var a = '\\uD800', b = '\\uD801', m = new Map([[a, 1], [b, 2], ['\\uFFFD', 3]]), o = {}; o[a] = 10; o[b] = 20; [[...'\\uD800💩\\uDC00'].map(s => s.codePointAt(0)).join(','), a < b, b < '\\uFFFD', a === '\\uFFFD', m.get(a), m.get(b), m.get('\\uFFFD'), o[a], o[b]].join('|')",
         "55296,128169,56320|true|true|false|1|2|3|10|20"),
        // A template substitution is the string value itself.
        ("var a = '\\uD800', b = { toString() { return '\\uDFFF'; } }; var s = `x${a}${b}`; [s.length, s.charCodeAt(1), s.charCodeAt(2)].join()",
         "3,55296,57343"),
        // JSON, URI, RegExp.escape, and eval regexp literals.
        ("var s = '\\uD800', err = []; for (var fn of [encodeURI, encodeURIComponent]) { try { fn(s); } catch (e) { err.push(e.name); } } [JSON.stringify(s), JSON.parse('\"\\\\ud800\"') === s, err.join(','), decodeURI(s) === s, decodeURIComponent(s) === s, RegExp.escape(s), eval('/' + s + '/').source === s].join('|')",
         "\"\\ud800\"|true|URIError,URIError|true|true|\\ud800|true"),
    ]);
}

#[test]
fn wave3_spec_order_caller_and_singletons() {
    check(&[
        // super[expr]: GetSuperBase precedes ToPropertyKey on read and write.
        ("var log = []; var o = { m() { Object.setPrototypeOf(o, null); try { super[{ toString() { log.push('key'); return 'x'; } }]; } catch (e) { log.push(e.name); } } }; o.m(); log.join()",
         "TypeError"),
        ("var log = []; var base = { x: 1 }; var o = { m() { super[{ toString() { log.push('key'); return 'x'; } }] = (log.push('rhs'), 2); } }; Object.setPrototypeOf(o, base); o.m(); [log.join(), base.x].join('|')",
         "rhs,key|1"),
        // Legacy sloppy Function.prototype.caller vs strict/async/generator.
        ("function inner() { return inner.caller; } function outer() { return inner(); } function strictFn() { 'use strict'; return inner(); } [outer() === outer, inner() === null, strictFn() === null].join()",
         "true,true,true"),
        // Singletons: parenthesized LHS name, try/finally completion, Function.prototype property order, using-for.
        ("var fn; (fn) = function () {}; var c = eval('1; try { 2; } finally { 3; }'); var ord = Object.getOwnPropertyNames(Function.prototype).slice(0, 2).join(','); var n = 0; for (using of = null; n < 1; n++) {} [fn.name, c, ord, n].join('|')",
         "|2|length,name|1"),
    ]);
    // Promise.try avoids re-wrapping a promise of the same constructor.
    assert_eq!(
        settled("var out, p = Promise.resolve(7), q = Promise.try(() => p); q.then(v => out = (q === p) + ':' + v);"),
        "true:7"
    );
}
