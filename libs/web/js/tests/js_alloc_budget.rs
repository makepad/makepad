//! Heap allocations of the lexer's literals and of `JsContext::to_str_buf`,
//! and what the paths that avoid them return.

use makepad_js::atom::AtomTable;
use makepad_js::lexer::Lexer;
use makepad_js::token::Tok;
use makepad_js::value::number_to_string;
use makepad_js::{JsRuntime, JsValue};

#[path = "../../../../platform/src/test_alloc.rs"]
mod test_alloc;

/// Allocations of lexing `src`, whose names are already interned.
fn lexing(src: &str) -> usize {
    let mut atoms = AtomTable::new();
    let mut lex = || {
        let mut lx = Lexer::new(src);
        while lx.next_token(&mut atoms).unwrap().tok != Tok::Eof {}
    };
    lex();
    test_alloc::measured(lex)
}

const BUNDLE: &str = r##"!function(e,t){"use strict";var n=1e3,r=.5,i=0xff,o=1.e5,a=1_000_000;class s{#q=0;
constructor(e){this.#q=e*16+3.25,this.k="ytd-app",this.u='https:\/\/example.test\/watch'}
step(){return this.#q+=60,`step\n`}}for(var c=0;c<4096;c+=4)e[c>>2]=255&t[c]|t[c+1]<<8;
var l={w:1280,h:720,r:16/9,eps:1e-7,big:9007199254740991,sep:1_0.2_5,n:10n,s:"caf\u00e9"};return l}(window,[0,1,2,3,.25,2.5e-3])"##;

#[test]
fn literals_stay_within_their_allocation_budget() {
    // The text a string, BigInt or template token keeps is one allocation;
    // the first literal that needs the scratch buffer makes it.
    for (what, src, budget) in [
        ("integers", "0,1,42,65535,4294967295,9007199254740993,1_000_000", 0),
        ("radix integers", "0xff,0XDEAD_BEEF,0o17,0b1010_1010,0777,089", 0),
        ("floats", "0.5,.25,1.,3.14159,1e3,1.e5,1.E+5,6.02e23,5e-324,123456789012345678901234567890", 0),
        ("separated floats", "1_0.2_5,1_00.e1_0,.1_2,1_2e-1", 1),
        ("names", "class T{#x=1;get(){return this.#x+this.#x}}", 0),
        ("plain strings", r#""a",'href',"a longer plain string of the bundle","café""#, 4),
        ("escaped strings", r#""a\n",'it\'s',"\x41\u0042""#, 4),
        ("BigInts", "10n,0xffn,123456789012345678901234567890n", 3),
        ("plain templates", "`a`,`some longer text\nover two lines`", 2),
        ("escaped template", r"`a\tb`", 3),
        // Four strings, a BigInt, a template raw and cooked, and the scratch
        // buffer growing twice to the longest text.
        ("bundle", BUNDLE, 10),
    ] {
        assert_eq!(lexing(src), budget, "{what}");
    }
}

#[test]
fn literals_keep_their_values() {
    let mut atoms = AtomTable::new();
    let mut one = |src: &str| Lexer::new(src).next_token(&mut atoms).map(|t| (t.tok, t.strict_error.is_some())).map_err(|e| e.message);
    for (src, value, strict_error) in [
        ("9007199254740993", 9007199254740992.0, false),
        ("9999999999999999999", 1e19, false),
        ("18446744073709551616", 18446744073709551616.0, false),
        ("1_0.2_5e-1_0", 10.25e-10, false),
        ("1.e5", 1e5, false),
        ("1.", 1.0, false),
        (".5E+1", 5.0, false),
        ("0XF_f", 255.0, false),
        ("0777", 511.0, true),
        ("089.5", 89.5, true),
    ] {
        assert_eq!(one(src), Ok((Tok::Num(value), strict_error)), "{src}");
    }
    for (src, text) in [("1_0n", "10"), ("0XaBn", "0xaB"), ("0b1_1n", "0b11"), ("0n", "0")] {
        assert_eq!(one(src), Ok((Tok::BigInt(text.into()), false)), "{src}");
    }
    for src in ["1_", "1__0", "1_.5", "1._5", "0_1", "07_1", "0x", "0x_1", "1e", "1e+", "3in", "07n", "1.5n", "0b12"] {
        assert!(one(src).is_err(), "{src}");
    }
    assert_eq!(one("'a\u{2028}\\\r\n\\u{1F600}\\101'"), Ok((Tok::Str("a\u{2028}\u{1F600}A".into()), true)));
    let Ok((Tok::Template { raw, cooked, tail: true }, _)) = one("`a\r\nb\rc\\\r\nd`") else { panic!() };
    assert_eq!((&*raw, cooked.is_some()), ("a\nb\nc\\\nd", true));
    let Ok((Tok::Template { cooked: None, tail: false, .. }, _)) = one("`\\x4${") else { panic!() };
}

#[test]
fn str_buf_is_to_string_without_the_allocation() {
    let mut rt = JsRuntime::new();
    let object = rt.eval("({ toString() { return 'from an object' } })", "a.js").ok().unwrap();
    let long = "a string longer than its slot holds";
    let values = [
        (JsValue::UNDEFINED, "undefined"),
        (JsValue::NULL, "null"),
        (JsValue::TRUE, "true"),
        (JsValue::FALSE, "false"),
        (JsValue::from_f64(-42.0), "-42"),
        (JsValue::from_f64(-0.0), "0"),
        (JsValue::from_f64(0.1 + 0.2), "0.30000000000000004"),
        (JsValue::from_f64(1e21), "1e+21"),
        (JsValue::from_f64(-1.5e-7), "-1.5e-7"),
        (JsValue::from_f64(f64::NAN), "NaN"),
        (JsValue::from_f64(f64::NEG_INFINITY), "-Infinity"),
        (rt.new_string("exactly twenty-one by"), "exactly twenty-one by"),
        (rt.new_string(long), long),
    ];
    let done = rt.with_context(None, |cx| {
        for (v, text) in values {
            let mut buf = None;
            assert_eq!(test_alloc::measured(|| buf = cx.to_str_buf(v).ok()), 0, "{text}");
            let buf = buf.unwrap();
            assert!(buf == *text && *buf.as_ref() == *cx.to_string(v)?, "{buf:?}");
        }
        assert!(cx.to_str_buf(object)? == *"from an object");
        // Every magnitude formats as `Number::toString` does.
        let mut bits = 0x9e37_79b9_7f4a_7c15u64;
        for i in 0..20_000 {
            bits = bits.wrapping_mul(0xd134_2543_de82_ef95).wrapping_add(1);
            let n = if i % 2 == 0 { f64::from_bits(bits) } else { (bits as i64 >> (i % 60)) as f64 / 1024.0 };
            assert_eq!(cx.to_str_buf(JsValue::from_f64(n))?.as_str(), number_to_string(n));
        }
        Ok(())
    });
    assert!(done.is_ok());
    let symbol = rt.eval("Symbol('s')", "b.js").ok().unwrap();
    assert!(rt.with_context(None, |cx| cx.to_str_buf(symbol)).is_err());
}
