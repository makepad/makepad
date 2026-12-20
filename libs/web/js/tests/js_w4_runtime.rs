//! Wave 4: the collector's weak references and finalization registries, and
//! locale formatting through `Intl` without `DateTimeFormat`.

#![forbid(unsafe_code)]
use makepad_js::JsRuntime;

fn runtime() -> JsRuntime {
    let mut rt = JsRuntime::new();
    rt.set_stress_gc(true);
    rt
}

/// The result of `src` as script would print it, or `Uncaught <error>`.
fn show(rt: &mut JsRuntime, src: &str) -> String {
    match rt.eval(src, "test.js") {
        Ok(v) => rt.to_rust_string(v).unwrap_or_else(|_| "<unprintable>".into()),
        Err(e) => format!("Uncaught {}", rt.describe_exception(&e)),
    }
}

/// Runs each case in a fresh runtime and compares its printed result.
fn check(cases: &[(&str, &str)]) {
    for (src, expected) in cases {
        let mut rt = runtime();
        let got = show(&mut rt, src);
        assert_eq!(&got, expected, "script: {src}");
    }
}

#[test]
fn gc_cycle_reclamation_and_stress_gc() {
    let mut rt = runtime();
    rt.collect_garbage(None);
    let baseline = rt.heap_stats();
    let v = rt
        .eval(
            "var kept = null;
             for (var i = 0; i < 10000; i++) {
                 var a = { id: i }; var b = { id: -i };
                 a.b = b; b.a = a;
                 if (i === 5000) kept = a;
             }
             kept.b.a === kept && kept.id",
            "gc.js",
        )
        .expect("the loop runs");
    assert_eq!(v.as_int(), Some(5000), "an object kept across 5000 collections is intact");
    let during = rt.heap_stats();
    assert!(during.gc_runs >= baseline.gc_runs + 10000, "stress mode collected at every safepoint");
    rt.eval("a = b = kept = null;", "gc.js").expect("clears the globals");
    rt.collect_garbage(None);
    let after = rt.heap_stats();
    assert!(
        after.objects <= baseline.objects + 8,
        "20000 cyclic objects were reclaimed: {} live, baseline {}",
        after.objects,
        baseline.objects
    );
    assert!(after.strings <= baseline.strings + 16, "strings were reclaimed: {} vs {}", after.strings, baseline.strings);
    assert!(after.functions <= baseline.functions + 1, "finished scripts' bytecode was reclaimed");

    // Without stress mode the allocation threshold alone triggers collection.
    let mut rt = JsRuntime::new();
    rt.eval("var keep = []; for (var i = 0; i < 200000; i++) { var o = { i: i, s: 'v' + i }; if (i % 1000 === 0) keep.push(o); }", "gc.js")
        .expect("the loop runs");
    let stats = rt.heap_stats();
    assert!(stats.gc_runs >= 2, "the threshold triggered collections: {}", stats.gc_runs);
    assert!(stats.objects < 150000, "garbage did not accumulate: {} objects", stats.objects);
    let v = rt.eval("keep.length * 1000 + keep[199].i / 1000", "gc.js").expect("survivors are intact");
    assert_eq!(v.as_int(), Some(200199));

    // Closures, bound functions, accessors and strings built during callbacks
    // all stay rooted while a collection runs under them.
    check(&[
        ("function mk(i) { var s = 'item' + i; return function () { return s + '!'; }; } var fs = []; for (var i = 0; i < 50; i++) fs.push(mk(i)); fs.map(function (f) { return f(); }).filter(function (s) { return s.length === 7; }).length", "40"),
        ("var words = []; for (var i = 0; i < 40; i++) words.push('w' + (i % 7)); words.sort(function (a, b) { return a < b ? -1 : a > b ? 1 : 0; }); words[0] + words[39] + words.join('').length", "w0w680"),
        ("var o = { get v() { return [1, 2, 3].map(function (x) { return { x: x }; }); } }; var t = 0; for (var i = 0; i < 20; i++) t += o.v[2].x; t", "60"),
        ("function add(a, b) { return a + b; } var inc = add.bind(null, 'k'); var out = ''; for (var i = 0; i < 20; i++) out = inc(i); out", "k19"),
        ("var r = JSON.parse(JSON.stringify({ a: [{ b: 'c'.repeat(20) }, { toJSON: function () { return { made: ['x', 'y'].map(function (s) { return s + s; }) }; } }] })); r.a[0].b.length + r.a[1].made.join('')", "20xxyy"),
        ("var o = {}; for (var i = 0; i < 30; i++) { o['key' + i] = { n: i }; if (i % 3 === 0) delete o['key' + (i - 1)]; } Object.keys(o).length", "21"),
        ("var s = ''; for (var i = 0; i < 100; i++) s += String.fromCharCode(65 + i % 26); s.length + s.slice(-3)", "100TUV"),
    ]);
}

#[test]
fn w4_weakref_kept_then_cleared() {
    let mut rt = runtime();
    // Within one script a WeakRef made or read keeps its target.
    assert_eq!(
        show(&mut rt, "var strong = { tag: 'kept' }; var weak = new WeakRef({ tag: 'gone' }); var held = new WeakRef(strong);
            var sym = new WeakRef(Symbol('s')); var known = new WeakRef(Symbol.iterator); var same = true;
            for (var i = 0; i < 50; i++) { same = same && weak.deref() !== undefined && weak.deref().tag === 'gone' && typeof sym.deref() === 'symbol'; }
            [same, new WeakRef({}).deref() !== undefined, held.deref() === strong, Object.prototype.toString.call(weak), WeakRef.length, WeakRef.prototype.deref.length].join()"),
        "true,true,true,[object WeakRef],1,0"
    );
    rt.collect_garbage(None);
    assert_eq!(
        show(&mut rt, "[weak.deref(), held.deref() === strong, held.deref().tag, sym.deref(), known.deref() === Symbol.iterator].join()"),
        ",true,kept,,true",
        "after the script only the strongly held targets remain"
    );
    // A `deref()` that returned the target keeps it to the end of the script,
    // and no longer.
    assert_eq!(
        show(&mut rt, "var t = held.deref(); strong = null; t = null; var kept = true;
            for (var i = 0; i < 50; i++) { kept = kept && held.deref() !== undefined && held.deref().tag === 'kept'; } kept"),
        "true"
    );
    rt.collect_garbage(None);
    assert_eq!(show(&mut rt, "held.deref()"), "undefined");
    // A microtask is a job of its own.
    assert_eq!(show(&mut rt, "var inJob, later; Promise.resolve().then(function () { later = new WeakRef({}); inJob = later.deref() !== undefined; }); 0"), "0");
    rt.run_microtasks(None).expect("jobs");
    rt.collect_garbage(None);
    assert_eq!(show(&mut rt, "[inJob, later.deref()].join()"), "true,");
    check(&[
        ("var out = []; for (var bad of [1, 'x', null, undefined, true, 1n, Symbol.for('registered')]) { try { new WeakRef(bad); } catch (e) { out.push(e.name); } }
          try { WeakRef({}); } catch (e) { out.push(e.name); } try { WeakRef.prototype.deref.call({}); } catch (e) { out.push(e.name); } out.join()",
         "TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,TypeError"),
        ("class W extends WeakRef {} var o = {}; var w = new W(o); [w instanceof W, w instanceof WeakRef, w.deref() === o, Object.getPrototypeOf(w) === W.prototype].join()", "true,true,true,true"),
        // A WeakRef does not keep a WeakMap entry or a cycle alive.
        ("var wm = new WeakMap(); var refs = []; (function () { for (var i = 0; i < 20; i++) { var a = { i: i }; a.self = a; wm.set(a, { back: a }); refs.push(new WeakRef(a)); } })(); refs.length", "20"),
    ]);
}

#[test]
fn w4_finalization_registry_cleanup_jobs() {
    let mut rt = runtime();
    // Three targets, one unregistered, all dropped.
    assert_eq!(
        show(&mut rt, "var seen = []; var reg = new FinalizationRegistry(function (held) { seen.push(typeof held === 'object' ? 'obj' + held.id : held); });
            var unreg = (function () { var token = {}; reg.register({}, 'a'); reg.register({}, 'b', token); reg.register({}, { id: 7 }); reg.register(Symbol('s'), 'sym');
                return [reg.unregister(token), reg.unregister(token), reg.unregister({})].join(); })();
            [unreg, seen.length, Object.prototype.toString.call(reg), FinalizationRegistry.length, reg.register.length, reg.unregister.length].join('|')"),
        "true,false,false|0|[object FinalizationRegistry]|1|2|1",
        "register and unregister never call the callback"
    );
    for _ in 0..3 {
        rt.collect_garbage(None);
    }
    assert_eq!(show(&mut rt, "seen.length"), "0", "the callback waits for a job");
    assert_eq!(rt.run_microtasks(None), Ok(1), "one cleanup job however many collections ran");
    assert_eq!(show(&mut rt, "seen.slice().sort().join()"), "a,obj7,sym", "each live cell's held value once");
    rt.collect_garbage(None);
    assert_eq!(rt.run_microtasks(None), Ok(0), "nothing is reported twice");

    // A throwing callback surfaces; the rest arrive in a later job.
    assert_eq!(
        show(&mut rt, "var got = []; var reg2 = new FinalizationRegistry(function (held) { got.push(held); if (got.length === 1) throw new Error('boom ' + held); });
            (function () { reg2.register({}, 'x'); reg2.register({}, 'y'); reg2.register({}, 'z'); })(); got.length"),
        "0"
    );
    rt.collect_garbage(None);
    let thrown = rt.run_microtasks(None).expect_err("the callback's error");
    assert_eq!(rt.describe_exception(&thrown), "Error: boom x");
    assert_eq!(show(&mut rt, "got.join()"), "x");
    assert_eq!(rt.run_microtasks(None), Ok(1));
    assert_eq!(show(&mut rt, "got.join()"), "x,y,z");

    // A registry nothing reaches never calls back, and a live target does not either.
    assert_eq!(
        show(&mut rt, "var never = []; var keep = {}; var alive = {};
            (function () { new FinalizationRegistry(function (h) { never.push(h); }).register(keep, 'lost'); })();
            var reg3 = new FinalizationRegistry(function (h) { never.push(h); }); reg3.register(alive, 'alive'); 0"),
        "0"
    );
    rt.collect_garbage(None);
    assert_eq!(show(&mut rt, "keep = null; 0"), "0");
    rt.collect_garbage(None);
    assert_eq!(rt.run_microtasks(None), Ok(0));
    assert_eq!(show(&mut rt, "never.join()"), "");
    assert_eq!(show(&mut rt, "alive = null; 0"), "0");
    rt.collect_garbage(None);
    assert_eq!(rt.run_microtasks(None), Ok(1));
    assert_eq!(show(&mut rt, "never.join()"), "alive");

    check(&[
        ("var out = []; var reg = new FinalizationRegistry(function () {}); var t = {};
          for (var call of [function () { FinalizationRegistry(function () {}); }, function () { new FinalizationRegistry(); }, function () { new FinalizationRegistry({}); },
              function () { reg.register(1, 'h'); }, function () { reg.register(Symbol.for('r'), 'h'); }, function () { reg.register(t, t); }, function () { reg.register(t, 'h', 1); },
              function () { reg.unregister(1); }, function () { reg.unregister(); }, function () { reg.register.call({}, t, 'h'); }, function () { reg.unregister.call(new WeakRef(t), t); }]) {
              try { call(); out.push('ok'); } catch (e) { out.push(e.name); } }
          out.push(reg.register(t, 'h', t), reg.register(t, undefined, Symbol('tok')), reg.unregister(t)); out.join()",
         "TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,,,true"),
        ("class R extends FinalizationRegistry {} var r = new R(function () {}); [r instanceof R, r instanceof FinalizationRegistry, Object.getPrototypeOf(r) === R.prototype].join()", "true,true,true"),
    ]);
}

/// `f(options, value)` formats with `en-US`; `types(options, value)` lists
/// the part types.
const NUMBER_HELPERS: &str = "function f(o, v) { return new Intl.NumberFormat('en-US', o).format(v); }
    function types(o, v) { return new Intl.NumberFormat('en-US', o).formatToParts(v).map(function (p) { return p.type + ':' + p.value; }).join(' '); }
    function usd(o) { return Object.assign({ style: 'currency', currency: 'USD' }, o); }";

fn check_with(prelude: &str, cases: &[(&str, &str)]) {
    for (src, expected) in cases {
        let mut rt = runtime();
        let got = show(&mut rt, &format!("{prelude}\n{src}"));
        assert_eq!(&got, expected, "script: {src}");
    }
}

#[test]
fn w4_intl_number_format_matrix() {
    check_with(NUMBER_HELPERS, &[
        // The pinned rows. Only English data exists: every locale resolves to en-US.
        ("[f({}, 1234567.891), f({ maximumFractionDigits: 2 }, 0.125), f({ maximumFractionDigits: 0 }, 2.5), f({ maximumFractionDigits: 0 }, -2.5), f({ style: 'percent' }, 0.256)].join('|')",
         "1,234,567.891|0.13|3|-3|26%"),
        ("[f(usd(), 1234.5), f({ style: 'currency', currency: 'JPY' }, 1234.5), f(usd({ currencySign: 'accounting' }), -5), f(usd({ currencyDisplay: 'code' }), 5)].join('|')",
         "$1,234.50|¥1,235|($5.00)|USD\u{a0}5.00"),
        ("[1234, 12345, 1500000, 999999].map(function (v) { return f({ notation: 'compact' }, v); }).concat(f({ notation: 'compact', compactDisplay: 'long' }, 1234)).join('|')",
         "1.2K|12K|1.5M|1M|1.2 thousand"),
        ("[f({ useGrouping: 'min2' }, 1000), f({ useGrouping: 'min2' }, 10000), f({}, -0), f({}, NaN), f({}, -Infinity), f({ signDisplay: 'always' }, 5), f({ signDisplay: 'exceptZero' }, 0)].join('|')",
         "1000|10,000|-0|NaN|-∞|+5|0"),
        // Digits: fraction and significant limits, padding, exact ties.
        ("[f({ maximumSignificantDigits: 3 }, 123456), f({ minimumSignificantDigits: 3 }, 1), f({ minimumSignificantDigits: 3 }, 0), f({ maximumSignificantDigits: 2 }, 0.001234), f({ minimumFractionDigits: 2 }, 1),
           f({ minimumIntegerDigits: 3 }, 7), f({ maximumSignificantDigits: 1 }, 0.96), f({}, 0.1 + 0.2), f({}, 1e21), f({}, 1e-7), f({}, 0.0005), f({}, 999.9995), f({ maximumFractionDigits: 1 }, 0.25), f({ maximumFractionDigits: 20 }, 0.1)].join('|')",
         "123,000|1.00|0.00|0.0012|1.00|007|1|0.3|1,000,000,000,000,000,000,000|0|0.001|1,000|0.3|0.1"),
        ("[f({ useGrouping: false }, 1234567), f({ useGrouping: 'always' }, 1000), f({ useGrouping: true }, 1000), f({ useGrouping: 'false' }, 1000), f({ useGrouping: '' }, 1000), f({}, 999), f({}, 1000), f({}, 123456789012)].join('|')",
         "1234567|1,000|1,000|1,000|1000|999|1,000|123,456,789,012"),
        // Sign display.
        ("[f({ signDisplay: 'always' }, 0), f({ signDisplay: 'always' }, -0), f({ signDisplay: 'exceptZero' }, -0), f({ signDisplay: 'never' }, -5), f({ signDisplay: 'negative' }, -0), f({ signDisplay: 'negative' }, -5),
           f({}, -0.0001), f({ signDisplay: 'exceptZero' }, NaN), f({ signDisplay: 'always' }, NaN), f({ style: 'percent', signDisplay: 'always' }, 0.5), f({ style: 'percent' }, -0.256), f({ signDisplay: 'exceptZero' }, -0.0001)].join('|')",
         "+0|-0|0|5|0|-5|-0|NaN|+NaN|+50%|-26%|0"),
        // Currency: symbols, codes, names, minor units, accounting.
        ("[f({ style: 'currency', currency: 'EUR' }, 1.5), f({ style: 'currency', currency: 'gbp' }, -1.5), f({ style: 'currency', currency: 'CHF' }, 5), f({ style: 'currency', currency: 'XYZ' }, 5),
           f(usd({ currencyDisplay: 'name' }), 1), f(usd({ currencyDisplay: 'name', maximumFractionDigits: 0 }), 1), f({ style: 'currency', currency: 'CAD' }, 5), f({ style: 'currency', currency: 'CAD', currencyDisplay: 'narrowSymbol' }, 5),
           f({ style: 'currency', currency: 'KWD' }, 5), f({ style: 'currency', currency: 'EUR', currencyDisplay: 'name' }, 2), f({ style: 'currency', currency: 'XYZ', currencyDisplay: 'name' }, 2), f(usd({ currencySign: 'accounting', signDisplay: 'always' }), 5),
           f(usd({ currencySign: 'accounting' }), 5), f(usd(), 0.005), f(usd({ maximumFractionDigits: 0 }), 1234.5)].join('|')",
         "€1.50|-£1.50|CHF\u{a0}5.00|XYZ\u{a0}5.00|1.00 US dollars|1 US dollar|CA$5.00|$5.00|KWD\u{a0}5.000|2.00 euros|2.00 XYZ|+$5.00|$5.00|$0.01|$1,235"),
        // Compact, scientific and engineering notation.
        ("[999, 999.6, 0.05, 1e15, -1500, 7e12, 15, 0, 99950, 999499].map(function (v) { return f({ notation: 'compact' }, v); }).concat(
              f({ notation: 'compact', compactDisplay: 'long' }, 2500000), f({ notation: 'compact', compactDisplay: 'long' }, 3e9), f({ notation: 'compact', maximumFractionDigits: 2 }, 1234567)).join('|')",
         "999|1K|0.05|1000T|-1.5K|7T|15|0|100K|999K|2.5 million|3 billion|1.23M"),
        ("[f({ notation: 'scientific' }, 123456), f({ notation: 'engineering' }, 123456), f({ notation: 'scientific' }, 0.00012), f({ notation: 'scientific' }, 0), f({ notation: 'scientific' }, 9999.6),
           f({ notation: 'engineering' }, 999999), f({ notation: 'engineering' }, 0.00012), f({ notation: 'scientific' }, -1500)].join('|')",
         "1.235E5|123.456E3|1.2E-4|0E0|1E4|999.999E3|120E-6|-1.5E3"),
        // BigInts and strings.
        ("[f({}, 12345678901234567890n), f({}, -5n), f({ style: 'percent' }, 2n), f({ notation: 'compact' }, 10n ** 30n), f({}, '1234.5'), f({}, true), f({}, null), f({}, { valueOf: function () { return 7; } })].join('|')",
         "12,345,678,901,234,567,890|-5|200%|1,000,000,000,000,000,000T|1,234.5|1|0|7"),
        // formatToParts: the part types.
        ("types(usd(), -1234.5)", "minusSign:- currency:$ integer:1 group:, integer:234 decimal:. fraction:50"),
        ("types({ notation: 'compact', compactDisplay: 'long' }, 1234)", "integer:1 decimal:. fraction:2 literal:  compact:thousand"),
        ("types({ notation: 'scientific' }, 0.00012)", "integer:1 decimal:. fraction:2 exponentSeparator:E exponentMinusSign:- exponentInteger:4"),
        ("[types({ style: 'percent' }, 0.5), types(usd({ currencySign: 'accounting' }), -5), types({ signDisplay: 'always' }, Infinity), types({}, NaN), types(usd({ currencyDisplay: 'name' }), 2)].join(' | ')",
         "integer:50 percentSign:% | literal:( currency:$ integer:5 decimal:. fraction:00 literal:) | plusSign:+ infinity:∞ | nan:NaN | integer:2 decimal:. fraction:00 literal:  currency:US dollars"),
        // The format getter, resolvedOptions, and the constructor.
        ("var nf = new Intl.NumberFormat('en-US'); var g = nf.format; [g === nf.format, g.length, g.name, [1234.5, 0.5].map(g).join(' '), typeof Object.getOwnPropertyDescriptor(Intl.NumberFormat.prototype, 'format').get,
           Intl.NumberFormat().format(1e3), Intl.NumberFormat.length, Object.prototype.toString.call(nf), nf instanceof Intl.NumberFormat].join('|')",
         "true|1||1,234.5 0.5|function|1,000|0|[object Intl.NumberFormat]|true"),
        ("JSON.stringify(new Intl.NumberFormat('de', { style: 'currency', currency: 'jpy', notation: 'compact' }).resolvedOptions())",
         "{\"locale\":\"de\",\"numberingSystem\":\"latn\",\"style\":\"currency\",\"currency\":\"JPY\",\"currencyDisplay\":\"symbol\",\"currencySign\":\"standard\",\"minimumIntegerDigits\":1,\"minimumFractionDigits\":0,\"maximumFractionDigits\":0,\"minimumSignificantDigits\":1,\"maximumSignificantDigits\":2,\"useGrouping\":\"min2\",\"notation\":\"compact\",\"compactDisplay\":\"short\",\"signDisplay\":\"auto\",\"roundingIncrement\":1,\"roundingMode\":\"halfExpand\",\"roundingPriority\":\"morePrecision\",\"trailingZeroDisplay\":\"auto\"}"),
        ("var r = new Intl.NumberFormat('en', { maximumSignificantDigits: 3, useGrouping: false }).resolvedOptions(); var d = new Intl.NumberFormat().resolvedOptions();
          [r.minimumSignificantDigits, r.maximumSignificantDigits, 'maximumFractionDigits' in r, r.useGrouping, d.minimumFractionDigits, d.maximumFractionDigits, d.useGrouping, d.style, 'currency' in d,
           new Intl.NumberFormat('en', usd()).resolvedOptions().minimumFractionDigits, new Intl.NumberFormat('en', { style: 'percent' }).resolvedOptions().maximumFractionDigits,
           new Intl.NumberFormat('en', { minimumFractionDigits: 5 }).resolvedOptions().maximumFractionDigits, new Intl.NumberFormat('en', usd({ maximumFractionDigits: 0 })).resolvedOptions().minimumFractionDigits].join()",
         "1,3,false,false,0,3,auto,decimal,false,2,0,5,0"),
        ("var out = []; for (var o of [{ style: 'unit', unit: 'furlong' }, { style: 'bogus' }, { style: 'currency' }, { style: 'currency', currency: 'US' }, { currency: '$$$' }, { minimumFractionDigits: 3, maximumFractionDigits: 1 },
              { maximumFractionDigits: 101 }, { minimumIntegerDigits: 0 }, { minimumSignificantDigits: 5, maximumSignificantDigits: 2 }, { notation: 'tiny' }, { signDisplay: 'x' }, { useGrouping: 'sometimes' }, { currencyDisplay: 'x' }, { localeMatcher: 'x' }]) {
              try { new Intl.NumberFormat('en', o); out.push('ok'); } catch (e) { out.push(e.name); } }
          for (var bad of [null]) { try { new Intl.NumberFormat('en', bad); } catch (e) { out.push(e.name); } } try { Intl.NumberFormat.prototype.formatToParts.call({}, 1); } catch (e) { out.push(e.name); }
          try { f({}, Symbol()); } catch (e) { out.push(e.name); } out.join()",
         "RangeError,RangeError,TypeError,RangeError,RangeError,RangeError,RangeError,RangeError,RangeError,RangeError,RangeError,RangeError,RangeError,RangeError,TypeError,TypeError,TypeError"),
    ]);
}

#[test]
fn w4_intl_plural_relative_list_collator() {
    const HELPERS: &str = "function rel(o, v, u) { return new Intl.RelativeTimeFormat('en-US', o).format(v, u); }
        function list(o, items) { return new Intl.ListFormat('en-US', o).format(items); }
        function sorted(o, items) { return items.sort(new Intl.Collator('en-US', o).compare).join(); }
        function names(call) { var out = []; for (var i = 1; i < arguments.length; i++) { try { call(arguments[i]); out.push('ok'); } catch (e) { out.push(e.name); } } return out.join(); }";
    check_with(HELPERS, &[
        // PluralRules.
        ("var ord = new Intl.PluralRules('en-US', { type: 'ordinal' }); var card = new Intl.PluralRules('en-US');
          [[1, 2, 3, 4, 11, 22, 101, 111, 112, 113, 23, 0, 1.5, -1].map(function (n) { return ord.select(n); }).join(), [0, 1, 2, 1.5, -1, '1', NaN, Infinity, 1.0004].map(function (n) { return card.select(n); }).join(),
           new Intl.PluralRules('en', { minimumFractionDigits: 1 }).select(1), new Intl.PluralRules('en', { maximumFractionDigits: 0 }).select(1.4), new Intl.PluralRules('en', { minimumIntegerDigits: 2 }).select(1)].join('|')",
         "one,two,few,other,other,two,one,other,other,other,few,other,other,one|other,one,other,other,one,one,other,other,one|other|one|one"),
        ("var r = new Intl.PluralRules('fr', { type: 'ordinal', minimumFractionDigits: 2 }).resolvedOptions(); var c = new Intl.PluralRules().resolvedOptions();
          [r.locale, r.type, r.minimumFractionDigits, r.maximumFractionDigits, r.pluralCategories.join('/'), c.type, c.pluralCategories.join('/'), Object.keys(c).join(), Object.prototype.toString.call(new Intl.PluralRules()), Intl.PluralRules.prototype.select.length].join('|')",
         "fr|ordinal|2|3|one/other|cardinal|one/other|locale,type,notation,minimumIntegerDigits,minimumFractionDigits,maximumFractionDigits,pluralCategories,roundingIncrement,roundingMode,roundingPriority,trailingZeroDisplay|[object Intl.PluralRules]|1"),
        ("[names(function (o) { new Intl.PluralRules('en', o); }, { type: 'x' }, null, { maximumFractionDigits: -1 }), names(function () { Intl.PluralRules(); }, 0), names(function (t) { Intl.PluralRules.prototype.select.call(t, 1); }, {}, new Intl.NumberFormat())].join('|')",
         "RangeError,TypeError,RangeError|TypeError|TypeError,TypeError"),
        // RelativeTimeFormat.
        ("[rel({}, 3, 'day'), rel({}, -1, 'day'), rel({}, 1, 'hour'), rel({ numeric: 'auto' }, -1, 'day'), rel({ numeric: 'auto' }, 0, 'second'), rel({ numeric: 'auto' }, 1, 'month'), rel({ style: 'short' }, 3, 'month')].join('|')",
         "in 3 days|1 day ago|in 1 hour|yesterday|now|next month|in 3 mo."),
        ("[rel({}, -0, 'day'), rel({}, 1000, 'days'), rel({}, 1.5, 'hour'), rel({}, '2', 'weeks'), rel({}, -3, 'quarters'), rel({}, 1, 'years'), rel({}, 0, 'second'), rel({}, -1.0, 'minute')].join('|')",
         "0 days ago|in 1,000 days|in 1.5 hours|in 2 weeks|3 quarters ago|in 1 year|in 0 seconds|1 minute ago"),
        ("var auto = { numeric: 'auto' }; [rel(auto, 0, 'minute'), rel(auto, 0, 'hour'), rel(auto, -1, 'week'), rel(auto, 0, 'quarter'), rel(auto, 1, 'year'), rel(auto, 2, 'day'), rel(auto, -0, 'day'), rel(auto, 1, 'day'),
           rel(auto, 1, 'second'), rel(auto, -1, 'hour'), rel(auto, 0.5, 'day'), rel(auto, 0, 'month'), rel(auto, -1, 'year')].join('|')",
         "this minute|this hour|last week|this quarter|next year|in 2 days|today|tomorrow|in 1 second|1 hour ago|in 0.5 days|this month|last year"),
        ("var s = { style: 'short' }; [rel(s, -2, 'quarter'), rel(s, 1, 'quarter'), rel(s, 5, 'year'), rel(s, -1, 'week'), rel(s, 2, 'hour'), rel(s, 2, 'minute'), rel(s, 2, 'second'), rel(s, 2, 'day'),
           rel({ style: 'short', numeric: 'auto' }, -1, 'month'), rel({ style: 'short', numeric: 'auto' }, 1, 'year'), rel({ style: 'narrow' }, 3, 'month')].join('|')",
         "2 qtrs. ago|in 1 qtr.|in 5 yr.|1 wk. ago|in 2 hr.|in 2 min.|in 2 sec.|in 2 days|last mo.|next yr.|in 3mo"),
        ("var rtf = new Intl.RelativeTimeFormat('en-US'); [JSON.stringify(rtf.formatToParts(-1234, 'day')), JSON.stringify(new Intl.RelativeTimeFormat('en', { numeric: 'auto' }).formatToParts(1, 'day')), JSON.stringify(rtf.formatToParts(2, 'hours')), JSON.stringify(rtf.resolvedOptions())].join(' ')",
         "[{\"type\":\"integer\",\"value\":\"1\",\"unit\":\"day\"},{\"type\":\"group\",\"value\":\",\",\"unit\":\"day\"},{\"type\":\"integer\",\"value\":\"234\",\"unit\":\"day\"},{\"type\":\"literal\",\"value\":\" days ago\"}] [{\"type\":\"literal\",\"value\":\"tomorrow\"}] [{\"type\":\"literal\",\"value\":\"in \"},{\"type\":\"integer\",\"value\":\"2\",\"unit\":\"hour\"},{\"type\":\"literal\",\"value\":\" hours\"}] {\"locale\":\"en-US\",\"style\":\"long\",\"numeric\":\"always\",\"numberingSystem\":\"latn\"}"),
        ("[names(function (u) { rel({}, 1, u); }, 'fortnight', 'dayss', 's', '', undefined, 'Day'), names(function (v) { rel({}, v, 'day'); }, NaN, Infinity, undefined, 1n), names(function (o) { new Intl.RelativeTimeFormat('en', o); }, { style: 'x' }, { numeric: 'x' }, null, 1, 'str'),
           names(function () { Intl.RelativeTimeFormat('en'); }, 0), Intl.RelativeTimeFormat.prototype.format.length, Intl.RelativeTimeFormat.prototype.formatToParts.length].join('|')",
         "RangeError,RangeError,RangeError,RangeError,RangeError,RangeError|RangeError,RangeError,RangeError,TypeError|RangeError,RangeError,TypeError,ok,ok|TypeError|2|2"),
        // ListFormat.
        ("var A = ['A', 'B', 'C'], B = ['A', 'B']; [list({}, A), list({}, B), list({ style: 'short' }, A), list({ style: 'short' }, B), list({ style: 'narrow' }, A), list({ style: 'narrow' }, B), list({ type: 'disjunction' }, A),
           list({ type: 'disjunction' }, B), list({ type: 'disjunction', style: 'short' }, A), list({ type: 'unit' }, A), list({ type: 'unit', style: 'short' }, A), list({ type: 'unit', style: 'narrow' }, A), list({ type: 'unit', style: 'narrow' }, B),
           list({}, ['A']), list({}, []), list({}, undefined), list({}, 'ab'), list({}, new Set(['x', 'y', 'z', 'w']))].join('|')",
         "A, B, and C|A and B|A, B, & C|A & B|A, B, C|A, B|A, B, or C|A or B|A, B, or C|A, B, C|A, B, C|A B C|A B|A|||a and b|x, y, z, and w"),
        ("var lf = new Intl.ListFormat('en-US'); function* gen() { yield 'x'; yield 'y'; }
          [JSON.stringify(lf.formatToParts(['A', 'B', 'C'])), JSON.stringify(lf.formatToParts(gen())), JSON.stringify(lf.resolvedOptions()), JSON.stringify(new Intl.ListFormat('en', { type: 'unit', style: 'narrow' }).resolvedOptions())].join(' ')",
         "[{\"type\":\"element\",\"value\":\"A\"},{\"type\":\"literal\",\"value\":\", \"},{\"type\":\"element\",\"value\":\"B\"},{\"type\":\"literal\",\"value\":\", and \"},{\"type\":\"element\",\"value\":\"C\"}] [{\"type\":\"element\",\"value\":\"x\"},{\"type\":\"literal\",\"value\":\" and \"},{\"type\":\"element\",\"value\":\"y\"}] {\"locale\":\"en-US\",\"type\":\"conjunction\",\"style\":\"long\"} {\"locale\":\"en\",\"type\":\"unit\",\"style\":\"narrow\"}"),
        ("var closed = 0; var it = { [Symbol.iterator]: function () { var i = 0; return { next: function () { return { done: false, value: i++ ? 5 : 'a' }; }, return: function () { closed++; return {}; } }; } };
          [names(function (v) { list({}, v); }, ['a', 1], [null], 1, {}, it), closed, names(function (o) { new Intl.ListFormat('en', o); }, { type: 'x' }, { style: 'x' }, null, 'str'), names(function () { Intl.ListFormat(); }, 0)].join('|')",
         "TypeError,TypeError,TypeError,TypeError,TypeError|1|RangeError,RangeError,TypeError,TypeError|TypeError"),
        // Collator.
        ("[sorted({}, ['b', 'a', 'B', 'A']), sorted({ numeric: true }, ['10', '2', '1']), sorted({ caseFirst: 'upper' }, ['b', 'a', 'B', 'A']), sorted({}, ['z', 'Z', 'a', 'A', 'aa', 'Ab', 'ab']), sorted({}, ['10', '2', '1']),
           sorted({ numeric: true }, ['a10', 'a9', 'a009', 'b1', 'a', 'a10b', 'a10a']), sorted({ numeric: true }, ['12345678901234567890123', '12345678901234567890122', '99'])].join('|')",
         "a,A,b,B|1,2,10|A,a,B,b|a,A,aa,ab,Ab,z,Z|1,10,2|a,a9,a009,a10,a10a,a10b,b1|99,12345678901234567890122,12345678901234567890123"),
        ("function cmp(o, x, y) { return new Intl.Collator('en-US', o).compare(x, y); }
          [cmp({ sensitivity: 'base' }, 'a', 'A'), cmp({}, 'a', 'A'), cmp({ sensitivity: 'accent' }, 'a', 'A'), cmp({ sensitivity: 'case' }, 'a', 'A'), cmp({}, 'A', 'a'), cmp({}, 'a', 'a'), cmp({}, 'a', 'b'), cmp({}, 'b', 'a'), cmp({}, '', 'a'),
           cmp({}, 'abc', 'ab'), cmp({ ignorePunctuation: true }, 'a-b c', 'abc'), cmp({}, 'a-b', 'ab'), cmp({}, 1, '1'), cmp({}, undefined, 'undefined'), cmp({ sensitivity: 'base' }, 'Résumé', 'résumé')].join()",
         "0,-1,0,-1,1,0,-1,1,-1,1,0,-1,0,0,0"),
        ("var c = new Intl.Collator('en-US'); var g = c.compare; var o = new Intl.Collator('de', { numeric: 1, caseFirst: 'upper', sensitivity: 'base', usage: 'search', ignorePunctuation: 'yes' }).resolvedOptions();
          [g === c.compare, g.length, g.name, JSON.stringify(c.resolvedOptions()), [o.numeric, o.caseFirst, o.sensitivity, o.usage, o.ignorePunctuation].join(), Intl.Collator('en').compare('a', 'b'), Object.prototype.toString.call(c),
           names(function (o) { new Intl.Collator('en', o); }, { usage: 'x' }, { sensitivity: 'x' }, { caseFirst: 'x' }, null), names(function (t) { Object.getOwnPropertyDescriptor(Intl.Collator.prototype, 'compare').get.call(t); }, {}, new Intl.ListFormat())].join('|')",
         "true|2||{\"locale\":\"en-US\",\"usage\":\"sort\",\"sensitivity\":\"variant\",\"ignorePunctuation\":false,\"collation\":\"default\",\"numeric\":false,\"caseFirst\":\"false\"}|true,upper,base,search,true|-1|[object Intl.Collator]|RangeError,RangeError,RangeError,TypeError|TypeError,TypeError"),
        // The namespace and locale tags.
        ("[Object.prototype.toString.call(Intl), typeof Intl, Object.keys(Intl).length, Object.getOwnPropertyNames(Intl).sort().join(), Intl.getCanonicalLocales.length, Intl.NumberFormat.supportedLocalesOf.length].join('|')",
         "[object Intl]|object|0|Collator,DateTimeFormat,DisplayNames,DurationFormat,ListFormat,Locale,NumberFormat,PluralRules,RelativeTimeFormat,Segmenter,getCanonicalLocales,supportedValuesOf|1|1"),
        ("[Intl.getCanonicalLocales('EN-us').join(), Intl.getCanonicalLocales(['en-latn-us', 'DE-de', 'en-Latn-US']).join(), Intl.getCanonicalLocales().length, Intl.getCanonicalLocales('zh-hant-tw-u-nu-latn-x-priv').join(), Intl.getCanonicalLocales('sl-ROZAJ-1994').join(),
           Intl.getCanonicalLocales('es-419').join(), Intl.NumberFormat.supportedLocalesOf(['en-GB', 'EN-us', 'zz']).join(), Intl.Collator.supportedLocalesOf('fr').length, Intl.ListFormat.supportedLocalesOf('en', { localeMatcher: 'lookup' }).join()].join('|')",
         "en-US|en-Latn-US,de-DE|0|zh-Hant-TW-u-nu-latn-x-priv|sl-1994-rozaj|es-419|en-GB,en-US|1|en"),
        ("[names(function (t) { Intl.getCanonicalLocales(t); }, 'en_US', 'e', '', 'en-', 'en--US', 'en-u', 'en-rozaj-rozaj', 'en-a-bb-a-cc', 'toolonglanguage', 'en-US-US', 'en-x', 'i-klingon'), names(function (t) { Intl.getCanonicalLocales(t); }, null, [1], [null], [true]),
           names(function (t) { new Intl.PluralRules(t); }, 'x-bad', ['en', '!']), names(function (o) { Intl.NumberFormat.supportedLocalesOf('en', o); }, { localeMatcher: 'x' }, null)].join('|')",
         "RangeError,RangeError,RangeError,RangeError,RangeError,RangeError,RangeError,RangeError,RangeError,RangeError,RangeError,RangeError|TypeError,TypeError,TypeError,TypeError|RangeError,RangeError|RangeError,TypeError"),
        // Subclasses take their prototype from new.target; format objects survive collection.
        ("class Money extends Intl.NumberFormat { constructor() { super('en-US', { style: 'currency', currency: 'USD' }); } } var m = new Money(); var f = m.format; m = null;
          var junk = []; for (var i = 0; i < 200; i++) junk.push(new Intl.Collator().compare, new Intl.NumberFormat().format); [f(2), junk[398]('a', 'b'), junk[399](1e6), Object.getPrototypeOf(new Money()) === Money.prototype].join('|')",
         "$2.00|-1|1,000,000|true"),
    ]);
}

#[test]
fn w4_locale_wiring_number_bigint_string() {
    check(&[
        ("typeof Intl.DateTimeFormat + '|' + ('DateTimeFormat' in Intl)", "function|true"),
        ("[(1234.5).toLocaleString('en-US'), (1234.5).toLocaleString(), (0.256).toLocaleString('en', { style: 'percent' }), (1234.5).toLocaleString(['de', 'en'], { style: 'currency', currency: 'EUR' }), (1e21).toLocaleString(),
           (-0).toLocaleString(), NaN.toLocaleString(), new Number(1e6).toLocaleString(undefined, { notation: 'compact' }), Number.prototype.toLocaleString.length, [1234.5, 1e6].toLocaleString()].join('|')",
         "1,234.5|1,234.5|26%|1.234,50\u{a0}€|1,000,000,000,000,000,000,000|-0|NaN|1M|0|1,234.5,1,000,000"),
        ("[(12345678901234567890n).toLocaleString(), (-1234n).toLocaleString('en-US', { style: 'currency', currency: 'USD' }), Object(5n).toLocaleString('en', { minimumFractionDigits: 2 }), 10n.toLocaleString(), BigInt.prototype.toLocaleString.length].join('|')",
         "12,345,678,901,234,567,890|-$1,234.00|5.00|10|0"),
        ("var out = []; for (var call of [function () { (1).toLocaleString('x-bad!'); }, function () { (1).toLocaleString('en', { style: 'currency' }); }, function () { (1n).toLocaleString('en', { style: 'nope' }); },
              function () { Number.prototype.toLocaleString.call('1'); }, function () { BigInt.prototype.toLocaleString.call(1); }, function () { (1).toLocaleString(null); }, function () { 'a'.localeCompare('b', 'not a tag'); },
              function () { 'a'.localeCompare('b', 'en', { sensitivity: 'x' }); }, function () { 'a'.toLocaleUpperCase('en_US'); }, function () { 'a'.toLocaleLowerCase(5); }, function () { String.prototype.toLocaleUpperCase.call(null); },
              function () { String.prototype.localeCompare.call(undefined, 'a'); }]) { try { call(); out.push('ok'); } catch (e) { out.push(e.name); } } out.join()",
         "RangeError,TypeError,RangeError,TypeError,TypeError,TypeError,RangeError,RangeError,RangeError,ok,TypeError,TypeError"),
        // localeCompare is the collator's compare.
        ("var words = ['b', 'a', 'B', 'A', 'ab', 'Ab', 'a1', 'a10', 'a2', '', 'z', 'Z', '10', '9', 'a02']; var c = new Intl.Collator('en-US'); var n = new Intl.Collator('en-US', { numeric: true, caseFirst: 'upper' }); var bad = [];
          for (var x of words) for (var y of words) { if (x.localeCompare(y) !== c.compare(x, y) || x.localeCompare(y, 'en-US', { numeric: true, caseFirst: 'upper' }) !== n.compare(x, y) || x.localeCompare(y) !== -y.localeCompare(x)) bad.push(x + '/' + y); }
          [bad.join(), words.slice().sort(function (x, y) { return x.localeCompare(y); }).join(), words.slice().sort(n.compare).join(), 'a'.localeCompare('B'), 'a'.localeCompare('A'), 'a'.localeCompare('a'), 'a'.localeCompare(), 'undefined'.localeCompare(),
           'a'.localeCompare('A', undefined, { sensitivity: 'base' }), 'a2'.localeCompare('a10', 'en', { numeric: true }), String.prototype.localeCompare.length].join('|')",
         "|,10,9,a,A,a02,a1,a10,a2,ab,Ab,b,B,z,Z|,9,10,A,a,a1,a2,a02,a10,Ab,ab,B,b,Z,z|-1|-1|0|-1|0|0|-1|1"),
        ("['İstanbul ΣΑΣ'.toLocaleLowerCase(), 'straße ǆ'.toLocaleUpperCase('de'), 'ABC'.toLocaleLowerCase(['tr', 'en']), 'abc'.toLocaleUpperCase(undefined), String.prototype.toLocaleUpperCase.call(12.5), String.prototype.toLocaleLowerCase.call(true),
           'x'.toLocaleUpperCase.length, 'x'.toLocaleLowerCase.name, 'ǅ'.toLocaleLowerCase() === 'ǅ'.toLowerCase(), 'ß'.toLocaleUpperCase() === 'ß'.toUpperCase()].join('|')",
         "i̇stanbul σας|STRASSE Ǆ|abc|ABC|12.5|true|0|toLocaleLowerCase|true|true"),
        ("var d = new Date(0); [typeof d.toLocaleString(), typeof d.toLocaleDateString(), typeof d.toLocaleTimeString(), [new Date(NaN)].toLocaleString()].join()", "string,string,string,Invalid Date"),
    ]);
}
