//! The fast paths of the string, array, keyed-collection and JSON built-ins
//! answer as the general paths do.

#![forbid(unsafe_code)]
use makepad_js::JsRuntime;

/// Runs each case in a fresh runtime, collecting at every safepoint, and
/// compares its printed result.
fn check(cases: &[(&str, &str)]) {
    for (src, expected) in cases {
        let mut rt = JsRuntime::new();
        rt.set_stress_gc(true);
        let got = match rt.eval(src, "test.js") {
            Ok(v) => rt.to_rust_string(v).unwrap_or_else(|_| "<unprintable>".into()),
            Err(e) => format!("Uncaught {}", rt.describe_exception(&e)),
        };
        assert_eq!(&got, expected, "script: {src}");
    }
}

#[test]
fn string_search_preserves_conversions_and_unit_positions() {
    check(&[
        (r#"
            let log = "";
            let receiver = { toString() { log += "r"; return "x".repeat(40) + "needle" } };
            let needle = {
                get [Symbol.match]() { log += "m"; return false },
                toString() { log += "s"; return ["nee", "dle"].join("") }
            };
            let position = { valueOf() { log += "p"; return 40 } };
            [String.prototype.includes.call(receiver, needle, position), log,
             String.prototype.indexOf.call(receiver, needle, position), log].join()
        "#, "true,rmsp,40,rmsprsp"),
        (r#"
            let s = "abcdefgh".repeat(8) + "ijk";
            [s.indexOf("fghabcde", 6), s.includes("fghijk", 61), s.indexOf("", 100),
             s.startsWith("abc", -1), s.endsWith("abc", 11.5), s.slice(-3),
             s.indexOf("\uD800"), s.endsWith("\uD800"), s.startsWith("é")].join()
        "#, "13,true,67,true,true,ijk,-1,false,false"),
        (r#"
            let s = "a😀b😀";
            [s.indexOf("😀", 2), s.includes("\ude00", 2), s.startsWith("\ude00", 2),
             s.endsWith("\ud83d", 2), s.slice(2, 3).charCodeAt(0)].join()
        "#, "4,true,true,true,56832"),
    ]);
}

#[test]
fn lone_surrogate_searches_respect_both_edges_of_each_pair() {
    check(&[(r#"
        const s = 'x😀y'.repeat(100), high = '\ud83d', low = '\ude00';
        for (let i=0; i<s.length; i+=4) {
            let next = i===396 ? -1 : i+5, previous = i===0 ? -1 : i-2;
            if (s.indexOf(low, i+2)!==i+2 || s.indexOf(high, i+2)!==next
             || s.lastIndexOf(high, i+1)!==i+1 || s.lastIndexOf(low, i+1)!==previous
             || !s.startsWith(low, i+2) || !s.endsWith(high, i+2)) throw i;
        }
        [s.lastIndexOf(high), s.indexOf(low, s.length), s.endsWith(low, 0),
         s.startsWith(high, s.length), s.includes(high+'q'), '\ud83dx'.indexOf(high)].join()
    "#, "397,-1,false,false,false,0")]);
}

#[test]
fn string_replace_split_concat_trim() {
    check(&[
        ("'abcabc'.replace('z', 'y') + 'abcabc'.replaceAll('b', '[$&]')", "abcabca[b]ca[b]c"),
        ("'aXbXc'.replaceAll('X', \"$`|$'|$$|$1\")", "aa|bXc|$|$1baXb|c|$|$1c"),
        ("'abc'.replaceAll('', '-') + 'abc'.replace('', '-') + ''.replaceAll('', '-')", "-a-b-c--abc-"),
        ("'é.é.é'.replaceAll('é', (m, at, s) => m + at + s.length)", "é05.é25.é45"),
        ("'😀éx😀éx😀x'.replaceAll('x', (m, at) => at)", "😀é3😀é7😀10"),
        ("'😀😀a😀'.replaceAll('😀', (m, at) => at)", "02a5"),
        ("var o = { toString() { return 'x-y' } }; String.prototype.replace.call(o, '-', (m, at) => at)", "x1y"),
        ("'\\uD800ab'.replace('z', '').charCodeAt(0) + ',' + '\\uD800ab'.replace('a', 'c').length", "55296,3"),
        ("JSON.stringify('a,b,,c,'.split(',')) + 'a,b'.split(',', 1) + 'abc'.split(',', 0).length", "[\"a\",\"b\",\"\",\"c\",\"\"]a0"),
        ("JSON.stringify('héllo::wörld::'.split('::')) + 'whole'.split('é')[0]", "[\"héllo\",\"wörld\",\"\"]whole"),
        ("var long = 'x'.repeat(40); long.concat(1, null, long).length + ':' + 'a'.concat()", "85:a"),
        ("'\\uD83D'.concat('\\uDCA9') === '💩'", "true"),
        ("var s = 'kept'; s.trim() + s.trimStart() + s.trimEnd() + '[' + ' \\t é '.trim() + '|' + ' a '.trimStart() + '|' + ' a '.trimEnd() + ']'", "keptkeptkept[é|a | a]"),
        ("'abcabc'.indexOf('c') + ',' + 'abcabc'.lastIndexOf('c') + ',' + 'é💩é'.indexOf('é', 1) + ',' + 'é💩é'.lastIndexOf('é', 2)", "2,5,3,0"),
    ]);
}

#[test]
fn array_search_mutation_and_reduce() {
    check(&[
        ("var two = 4 * 0.5, a = [1, two, NaN, -0, 'ab', null, undefined]; [a.indexOf(2), a.indexOf(NaN), a.indexOf(0), a.indexOf('a' + 'b'), a.indexOf(null), a.indexOf(undefined), a.lastIndexOf(2)].join()", "1,-1,3,4,5,6,1"),
        ("var a = [1, NaN, 'ab', 2n ** 70n]; [a.includes(NaN), a.includes('a' + 'b'), a.includes(2n ** 70n), a.indexOf(2n ** 70n), a.includes('1')].join()", "true,true,true,3,false"),
        ("var o = {}; var a = [{}, o, o]; a.indexOf(o) + ',' + a.lastIndexOf(o)", "1,2"),
        ("var a = Array(80).fill(3); a[47] = -0; a[68] = -9; [a.indexOf(0),a.indexOf(-9,33),a.includes(-9,69)].join()", "47,68,false"),
        (
            "var a = Array(8193).fill(1); a[4095] = 2; a[4096] = NaN; a[4097] = 2;
             [a.indexOf(2, 4096), a.lastIndexOf(2, -4097), a.lastIndexOf(2, -Infinity),
              a.includes(NaN), a.indexOf(NaN), a.lastIndexOf(2, undefined)].join()",
            "4097,4095,-1,true,-1,-1",
        ),
        (
            "var a = Array(8193).fill(0); delete a[4096]; var count = 0;
             Object.setPrototypeOf(a, { __proto__: Array.prototype, get 4096() { count++; return 7 } });
             [a.indexOf(7), a.lastIndexOf(7), a.includes(7), count].join()",
            "4096,4096,true,3",
        ),
        (
            "var log = [];
             var p = new Proxy({ length: 3, 0: 'x' }, {
               get(o, k) { log.push('get ' + k); return o[k] },
               has(o, k) { log.push('has ' + k); return k in o }
             });
             [Array.prototype.lastIndexOf.call(p, 'x'), Array.prototype.includes.call(p, undefined),
              log.join(',')].join('|')",
            "0|true|get length,has 2,has 1,has 0,get 0,get length,get 0,get 1",
        ),
        ("var a = Array(70).fill(-1); a[54]=7; delete a[33]; var n=0; Object.setPrototypeOf(a,{__proto__:Array.prototype,get 33(){n++; return 7}}); [a.indexOf(7),a.includes(7),n].join()", "33,true,2"),
        // A hole reads through the prototype, before a later match.
        ("Array.prototype[1] = 'p'; var a = [0, , 'p']; a.indexOf('p') + ',' + a.lastIndexOf('p') + ',' + [ 'p', , 0].lastIndexOf('p') + ',' + a.includes('p')", "1,2,1,true"),
        ("var a = [1, , 3]; a.shift(); JSON.stringify(a) + a.length + (0 in a)", "[null,3]2false"),
        ("var a = [1, , 3]; a.reverse(); var r = a.splice(0, 2); [a.length, r.length, 1 in r, 0 in r].join()", "1,2,false,true"),
        ("var a = []; a.push(1, 2); a.push(3); a.shift() + a.join() + a.length", "12,32"),
        ("var a = [1, 2, 3]; a.reduce((s, x) => s + x) + ',' + a.reduceRight((s, x) => s + x, 'r') + ',' + [ , 5].reduceRight((s, x) => s + x)", "6,r321,5"),
        ("var seen = []; [ , 1, , 2].reduce((s, x, i) => (seen.push(i), s), 0); seen.join()", "1,3"),
        ("[].reduce(Math.max)", "Uncaught TypeError: Reduce of empty array with no initial value"),
    ]);
}

#[test]
fn keyed_collections_compare_by_same_value_zero() {
    check(&[
        ("var two = 4 * 0.5, m = new Map([[2, 'i'], [-0, 'z'], [NaN, 'n'], ['ab', 's'], [10n, 'b']]); [m.get(two), m.get(0), m.get(0 / 0), m.get('a' + 'b'), m.get(5n + 5n), m.has('2')].join()", "i,z,n,s,b,false"),
        ("var keys = [], s = new Set(); for (var i = 0; i < 300; i++) { keys.push({ i }); s.add(keys[i]); s.add(i); s.add(i + 0.5); } for (var i = 0; i < 300; i += 2) { s.delete(keys[i]); s.delete(i); } var n = 0; for (var i = 0; i < 300; i++) n += s.has(keys[i]) + s.has(i) + s.has(i + 0.5); n + ',' + s.size", "600,600"),
    ]);
}

#[test]
fn json_numbers_print_as_number_to_string() {
    check(&[
        (
            "['é', 9.999999999999997e-7, 1.0000000000000002e-6, -9.999999999999999e20,
              1e21, -1.0000000000000001e21, -5e-324].join('|')",
            "é|9.999999999999997e-7|0.0000010000000000000002|-999999999999999900000|1e+21|-1.0000000000000001e+21|-5e-324",
        ),
        (
            "JSON.stringify(['e☃', -2147483648, -999999999999999, 1e15, 1e15 + 0.125, -1e308, 1e21])",
            r#"["e☃",-2147483648,-999999999999999,1000000000000000,1000000000000000.1,-1e+308,1e+21]"#,
        ),
        ("var v = [0.1, -0.1, 1 / 3, 1e-6, 1.5e-6, 1e-7, 123456.789, 1e15, 1e15 + 0.5, 1e20, -1.25e20, 1e21, 5e-324, 1.7976931348623157e308, 100.5, 2 ** 53]; v.every(x => JSON.stringify([x]) === '[' + String(x) + ']' && [x, 1].join() === String(x) + ',1')", "true"),
        ("var x = 1.1, ok = true; for (var i = 0; i < 2000; i++) { x = (x * 7.3) % 1e9 + 1e-3 / (i + 1); ok = ok && JSON.stringify(x) === String(x) && Number(JSON.stringify(x)) === x; } ok", "true"),
        ("JSON.stringify([0.5, 1e15, 1e20, 1e21, 1e-7, 0.000001])", "[0.5,1000000000000000,100000000000000000000,1e+21,1e-7,0.000001]"),
    ]);
}

#[test]
fn json_nested_arrays_and_indent() {
    check(&[
        ("JSON.stringify(JSON.parse('[1,[2,[],[3,4]],{\"a\":[5,[6]]},7]'))", "[1,[2,[],[3,4]],{\"a\":[5,[6]]},7]"),
        ("JSON.stringify({ a: [1, { b: [] }], c: {} }, null, 1)", "{\n \"a\": [\n  1,\n  {\n   \"b\": []\n  }\n ],\n \"c\": {}\n}"),
        ("JSON.parse('[[1,2],[3', 0)", "Uncaught SyntaxError: Expected ',' or ']' in JSON at position 9"),
    ]);
}
