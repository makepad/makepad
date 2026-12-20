#![forbid(unsafe_code)]

use makepad_js::regexp::{compile, exec::exec};
use makepad_js::{JsBudget, JsException, JsRuntime};

fn check_in(rt: &mut JsRuntime, source: &str, expected: &str) {
    let v = rt.eval(source, "s3.js").unwrap_or_else(|e| {
        panic!("{} while evaluating {source}", rt.describe_exception(&e))
    });
    assert_eq!(rt.to_rust_string(v).unwrap(), expected, "{source}");
}

fn check(source: &str, expected: &str) {
    let mut rt = JsRuntime::new();
    rt.set_stress_gc(true);
    check_in(&mut rt, source, expected);
}

fn syntax_errors(sources: &[&str]) {
    let mut rt = JsRuntime::new();
    for &source in sources {
        let e = rt.eval(source, "s3.js").expect_err(source);
        assert!(rt.describe_exception(&e).starts_with("SyntaxError:"), "{source}: {e:?}");
    }
}

#[test]
fn regex_literal_vs_division_and_parse_errors() {
    check(r#"
        const r = /a\/b[c/d]/gi;
        function equals() { return /=\d+/g; }
        let previous, hits = [];
        for (let i=0; i<2; ++i) {
            let fresh = /a/g;
            hits.push(fresh !== previous && fresh.lastIndex === 0);
            fresh.test("a");
            previous = fresh;
        }
        let ok = false;
        if (hits.length) /ok/.test("ok") && (ok=true);
        function* gen() { yield /z/; }
        [36/6/2, r.test("A/B/"), equals().exec("x=123")[0], hits, ok, gen().next().value.source].join("|")
    "#, "3|true|=123|true,true|true|z");
    syntax_errors(&[r"if (false) /[/;", r"if (false) /(/;", r"/a/gg", r"/a/z", r"/a/\u0067",
        "/a\nb/", r"if(false) /(?<x>a)(?<x>b)/", r"/[z-a]/", r"/[\d-z]/u",
        r"if(false) /a{4294967296,4294967295}/"]);
}

#[test]
fn core_syntax_quantifiers_greedy_lazy_and_backrefs() {
    check(r#"
        const m = /(?:(a)|(b))+/.exec("ab");
        [ /^\b[A-Z][a-z0-9_-]+\b\s\d\D\W\S$/.test("Ab-3 7a!x"),
          /\Ba\B/.test("cat"), /[^x]{2,3}/.exec("xabcd")[0], /x{2,}/.exec("xxxx")[0],
          /a+?/.exec("aaa")[0], /a.*?b/.exec("abb")[0], /a??/.exec("a")[0],
          /a{2,3}?/.exec("aaa")[0], /^(?:a|b)(.)\1$/.test("axx"),
          /\2(a)(b)/.test("ab"), m[0], m[1]===undefined, m[2], /[\b\x41\u0042]{3}/.test("\bAB")
        ].join("|")
    "#, "true|true|abc|xxxx|a|ab||aa|true|true|ab|true|b|true");
}

#[test]
fn zero_width_quantifier_loops_terminate() {
    check(r#"
        [/(a*)*b/.exec("aaaa")===null, /(?:a?)+/.exec("a")[0], /(?=a)+/.exec("a")[0]==="",
         JSON.stringify("".match(/(?:)/g)), "ab".replace(/(?:)/g,"-"),
         /(?:){3}/.test(""), JSON.stringify("😀".match(/(?:)/gu))].join("|")
    "#, r#"true|a|true|[""]|-a-b-|true|["",""]"#);
}

#[test]
fn lookahead_and_es2018_lookbehind_with_captures() {
    check(r#"
        const a = /(?<=(\d+))(\d+)$/.exec("1053");
        const b = /(?<=(\d+))(\d)$/.exec("1053");
        const c = /(?<=\1(\w))/.exec("abb");
        const d = /(?=(a))b|a/.exec("a");
        [a.join(","),a.index,b.join(","),b.index,c.index,c[1],d[1]===undefined,
         /(?<=\$)\d+/.exec("$42")[0], /(?<!z)a(?!b)/.exec("zaxac").index,
         /(?<=a(?=b))b/.exec("ab").index, /a(?=b)/.test("ab"), /(?<=\1(\w))/.exec("aba")===null].join("|")
    "#, "053,1,053|1|3,105,3|3|3|b|true|42|3|1|true|true");
}

#[test]
fn named_groups_named_backrefs_and_has_indices_flag() {
    check(r#"
        let date = /(?<year>\d{4})-(?<month>\d{2})-(?<day>\d{2})/d;
        let s = "2026-12-05", m = date.exec(s);
        let optional = /(?<missing>x)?y/d.exec("y");
        [Object.getPrototypeOf(m.groups)===null, Object.getPrototypeOf(m.indices.groups)===null,
         m.groups.year, m.groups.month, m.groups.day, JSON.stringify(m.indices),
         m.indices.groups.month===m.indices[2],optional.indices.groups.missing===undefined,
         /<(?<tag>\w+)>.*<\/\k<tag>>/.test("<em>ok</em>"), s.replace(date,"$<day>/$<month>/$<year>")].join("|")
    "#, "true|true|2026|12|05|[[0,10],[0,4],[5,7],[8,10]]|true|true|true|05/12/2026");
}

#[test]
fn flags_g_i_m_s_y_and_last_index_semantics() {
    check(r#"
        let r = /a/g, y = /a/y;
        let a = r.test("ba") && r.lastIndex===2 && !r.test("ba") && r.lastIndex===0;
        y.lastIndex=1;
        let b = y.test("ba") && y.lastIndex===2 && !y.test("ba") && y.lastIndex===0 && !y.test("ba");
        let s=/a/; s.lastIndex=99;
        let desc=Object.getOwnPropertyDescriptor(s,"lastIndex");
        [a,b,s.test("a"),s.lastIndex,desc.writable,!desc.enumerable,!desc.configurable,
         ["\n","\r","\u2028","\u2029"].every(sep=>/^a$/m.test(sep+"a"+sep)),
         /^.$/s.test("\n"),/a/i.test("A"),new RegExp("").source,new RegExp("a/b").source,
         new RegExp(".","yusmigd").flags].join("|")
    "#, r"true|true|true|99|true|true|true|true|true|true|(?:)|a\/b|dgimsuy");
}

#[test]
fn flags_respect_own_and_redefined_prototype_accessors() {
    check(r#"
        let r = /x/ygiv, p = RegExp.prototype, reads = [];
        let original = r.flags;
        Object.defineProperty(p, "global", {get() { reads.push("g"); return false; }});
        Object.defineProperty(p, "unicodeSets", {get() { reads.push("v"); return false; }});
        Object.defineProperty(p, "sticky", {get() { reads.push("y"); return true; }});
        let changed = r.flags;
        Object.defineProperty(r, "global", {value:true});
        [original, changed, r.flags, reads.join("")].join("|")
    "#, "givy|iy|giy|gvyvy");
    check(r#"
        let r = /a/g, p = RegExp.prototype;
        Object.defineProperty(p, "global", Object.getOwnPropertyDescriptor(p, "sticky"));
        [r.flags, "aa".replace(r, "z"), r.lastIndex].join("|")
    "#, "|za|1");
}

#[test]
fn unicode_flag_surrogate_pairs_and_property_escapes() {
    let text = "😀😀";
    let units: Vec<_> = text.encode_utf16().collect();
    let re = compile(r"^(.)(.)\1\2$", "d").unwrap();
    let spans = exec(&re, text, 0, &mut 1000).unwrap().unwrap().captures;
    assert_eq!(spans, [Some((0,4)),Some((0,1)),Some((1,2))]);
    for (group, unit) in [(1,0xd83d),(2,0xde00)] {
        let (lo,hi) = spans[group].unwrap();
        assert_eq!(&units[lo..hi], &[unit]);
    }
    check(r#"
        let r=/./dg, first=r.exec("😀"), last=r.lastIndex, second=r.exec("😀");
        [/^.$/.test("😀"), /^.$/u.test("😀"), /./u.exec("😀")[0], /(?<=😀)a/u.exec("😀a").index,
         /^\u{1F600}$/u.test("😀"), /^\p{Letter}\p{Decimal_Number}\p{White_Space}\P{ASCII}$/u.test("β٣\u00a0😀"),
         /^\p{Script=Greek}+$/u.test("Ωα"), /[a-z]/iu.test("K"), /\w/iu.test("ſ"), /\w/i.test("ſ"),
         first[0]==="\uD83D", second[0]==="\uDE00", first.index, last, second.index,r.lastIndex,
         first.indices[0],second.indices[0], /^(.)\1$/.test("😀")].join("|")
    "#, "false|true|😀|2|true|true|true|true|true|false|true|true|0|1|1|2|0,1|1,2|false");
    syntax_errors(&[r"/\p{Letter}/", r"/\p{Not_A_Property}/u",r"/\p{script=Greek}/u"]);
    // Scripts can agree with their extensions (Lao) or differ (prolonged sound mark).
    check(r#"
        [/\p{sc=Laoo}/u.test("\u0e81"), /\p{Script_Extensions=Lao}/u.test("\u0e81"),
         /\p{sc=Katakana}/u.test("\u30fc"), /\p{scx=Kana}/u.test("\u30fc")].join()
    "#, "true,true,false,true");
    // Properties of strings (`v` flag): the longest sequence matches first,
    // and the set operators take sequences as members.
    check(r#"
        [/^\p{RGI_Emoji}$/v.test("👨‍👩‍👧‍👦"), /^\p{RGI_Emoji_Flag_Sequence}$/v.test("🇳🇱"), /\p{Emoji_Keycap_Sequence}/v.exec("a1\uFE0F\u20E3b")[0].length,
         /^[\p{RGI_Emoji}--\q{🇳🇱}]$/v.test("🇳🇱"), /^[\p{RGI_Emoji}&&\q{🇳🇱|x}]$/v.test("🇳🇱"), /\p{RGI_Emoji}/v.exec("👍🏽!")[0] === "👍🏽",
         /^\p{RGI_Emoji}+$/v.test("😀👋🏿🏴󠁧󠁢󠁳󠁣󠁴󠁿"), /^[\q{abc|d|}x]+$/v.exec("xabcd")[0], /(?<=\p{RGI_Emoji_Flag_Sequence})a/v.exec("🇳🇱a").index].join("|")
    "#, "true|true|3|false|true|true|true|xabcd|4");
    syntax_errors(&[r"/\p{RGI_Emoji}/u", r"/\P{RGI_Emoji}/v", r"/[^\p{RGI_Emoji}]/v"]);
}

#[test]
fn regexp_constructor_factory_and_to_string() {
    check(r#"
        const R=RegExp, r=/a/g;
        class Derived extends R {}
        const d=new Derived("x","i");
        globalThis.RegExp=0;
        [R(r)===r,new R(r)!==r,new R(r,"i").flags,r.toString(),
         Object.prototype.toString.call(r), R.prototype.toString.call({source:"x",flags:"g"}),
         d instanceof Derived,d.test("X"),new R({[Symbol.match]:true,source:"abc",flags:"y"}).toString(),
         R[Symbol.species]===R].join("|")
    "#, "true|true|i|/a/g|[object RegExp]|/x/g|true|true|/abc/y|true");
}

#[test]
fn string_match_matchall_and_search() {
    check(r#"
        let s="a=1 b=22", r=/(\w+)=(\d+)/g;
        let it=s.matchAll(r), rows=[...it].map(m=>m.slice(1).join(":"));
        r.lastIndex=1;
        for (const m of s.matchAll(r)) rows.push(m.index);
        let e;
        try { s.matchAll(/a/); } catch (x) { e=x.name; }
        [s.match(/\d+/g).join(","),s.match(/(\d+)/)[1],rows.join(","),e,s.search(r),r.lastIndex,
         "abc".match("b").index,[..."xy".matchAll(".")].length,it[Symbol.iterator]()===it].join("|")
    "#, "1,22|1|a:1,b:22,4|TypeError|0|1|1|2|true");
}

#[test]
fn string_replace_replaceall_and_substitutions() {
    check(r#"
        let s="xabz";
        let template=s.replace(/(?<a>a)(b)/,"$$:$&:$1:$2:$01:$12:$99:$<a>:$<missing>:$`:$'");
        let seen=[];
        let value=s.replaceAll(/(?<a>a)(b)/g,(m,c1,c2,i,input,groups)=>{
            seen.push(m,c1,c2,i,input,groups.a); return "!";
        });
        let e; try { s.replaceAll(/ab/,""); } catch (x) { e=x.name; }
        let subject=String.prototype.replace.call({toString(){return "x"}},"x",(m,i,s)=>typeof s);
        [template,value,seen.join(","),e,"aa".replace(/(?:)/g,"-"),"a".replace(/(b)?a/,"<$1>"),subject].join("|")
    "#, "x$:ab:a:b:a:a2:$99:a::x:zz|x!z|ab,a,b,1,xabz,a|TypeError|-a-a-|<>|string");
}

#[test]
fn literal_replace_preserves_sticky_legacy_and_observable_exec() {
    check(r#"
        let r = /(?<a>😀)(b)?/duy, seen = [];
        r.lastIndex = {valueOf() { seen.push("index"); return 1; }};
        let hit = "x😀x".replace(r,"z"), end = r.lastIndex, capture = RegExp.$1;
        let miss = "x😀x".replace(r,"z"), reset = r.lastIndex;
        let custom = /a/;
        Object.defineProperty(custom, "exec", {get() {
            seen.push("exec"); return () => ({0:"b", length:1, index:1});
        }});
        [hit,end,capture,miss,reset,"ab".replace(custom,"*"),seen.join(),
            "a\ud800b".replace(/a/,"").charCodeAt(0)].join("|")
    "#, "xzx|3|😀|x😀x|0|a*|index,exec|55296");
    check(r#"
        let r = /a/;
        r.lastIndex = {valueOf() { r.compile("(b)","g"); return 1; }};
        ["abb".replace(r,"!"), r.lastIndex, RegExp.$1].join("|")
    "#, "a!b|2|b");
}

#[test]
fn literal_replace_preserves_capture_and_match_limits() {
    let mut rt = JsRuntime::with_budget(JsBudget { ops_remaining: 128, ..JsBudget::default() });
    let source = format!("'a'.replace(/{}a/, '!')", "()".repeat(160));
    assert_eq!(rt.eval(&source, "replace.js"), Err(JsException::BudgetExceeded));
    assert_eq!(rt.last_budget_limit(), Some(makepad_js::BudgetLimit::Operations));
    check_in(&mut rt, "'a'.replace(/(a)/, '!')", "!");
    let mut rt = JsRuntime::with_budget(JsBudget { max_regex_steps: 20, ..JsBudget::default() });
    assert_eq!(rt.eval("'xxxxxxxxxxxxxxxxxxxxxxxx'.replace(/x+/, '')", "replace.js"), Err(JsException::BudgetExceeded));
    assert_eq!(rt.last_budget_limit(), Some(makepad_js::BudgetLimit::RegExpSteps));
}

#[test]
fn string_split_with_regexp_and_captures() {
    check(r#"
        let r=/(\d)/g; r.lastIndex=3;
        let parts="a,b".split(/(x)?,/);
        ["a, b;  c".split(/[,;]\s*/), "a1b2c".split(r), "a1b2c".split(r,3),
         parts.length,parts[1]===undefined,"abc".split(/(?:)/), "".split(/a/).length,
         "".split(/(?:)/).length, "abc".split(/./,0).length,r.lastIndex].join("|")
    "#, "a,b,c|a,1,b,2,c|a,1,b|3|true|a,b,c|1|0|0|3");
}

#[test]
fn split_skips_only_impossible_sticky_starts() {
    use makepad_js::regexp::StartHint;
    assert!(matches!(compile("~?(=)", "y").unwrap().start_hint, StartHint::AsciiBitmap(_)));
    assert!(matches!(compile("~?", "y").unwrap().start_hint, StartHint::None));
    check(r#"
        let r = /~?(=)(x)?/g, clone;
        r.lastIndex = 42;
        r.constructor = { [Symbol.species]: function(p,f){ return clone = new RegExp(p,f); } };
        let out = ["head~=xtail".split(r,2), clone.lastIndex, RegExp.lastMatch];
        let parts = "abc=tail".split(r);
        out.push(parts, parts[2]===undefined, clone.lastIndex, RegExp.$1, r.lastIndex);
        out.push("abc=".split(r), clone.lastIndex, "xyz".split(/x?/), "😀B".split(/(?:)/u));
        out.push("oneATtwoTthree".split(/a?t/i), "a~q=b".split(/~?=/));
        out.join("|")
    "#, "head,=|7|~=x|abc,=,,tail|true|0|=|42|abc,=,,|4|,y,z|😀,B|one,,wo,,hree|a~q,b");
}

#[test]
fn split_rechecks_exec_after_limit_coercion() {
    check(r#"
        const intrinsic = RegExp.prototype.exec, seen = [], r = /#/;
        let clone, inner;
        r.constructor = { [Symbol.species]: function(p,f){ return clone = new RegExp(p,f); } };
        const limit = { valueOf() {
            Object.defineProperty(RegExp.prototype,"exec",{get(){
                if (this === clone) {
                    seen.push(this.lastIndex);
                    inner = "a:b".split(/:/).length;
                }
                return intrinsic;
            }});
            return 10;
        }};
        ["abc#z".split(r,limit), seen, inner, clone.lastIndex].join("|")
    "#, "abc,z|0,1,2,3,4|2|0");
    check(r#"
        const r = /#/;
        r.constructor = { [Symbol.species]: function(p,f){
            return Object.defineProperty(new RegExp(p,f),"lastIndex",{writable:false});
        }};
        try { "miss".split(r); } catch(e) { e.name; }
    "#, "TypeError");
}

#[test]
fn split_preserves_operation_and_match_limits() {
    let mut rt = JsRuntime::with_budget(JsBudget { ops_remaining: 1024, ..JsBudget::default() });
    let source = format!("'{}'.split(/~?=/)", "k".repeat(2048));
    assert_eq!(rt.eval(&source, "split.js"), Err(JsException::BudgetExceeded));
    assert_eq!(rt.last_budget_limit(), Some(makepad_js::BudgetLimit::Operations));
    let mut rt = JsRuntime::with_budget(JsBudget { max_regex_steps: 20, ..JsBudget::default() });
    assert_eq!(rt.eval("'abc!xxxxxxxxxxxxxxxxxxxxxxxx'.split(/!x+/)", "split.js"), Err(JsException::BudgetExceeded));
    assert_eq!(rt.last_budget_limit(), Some(makepad_js::BudgetLimit::RegExpSteps));
    check_in(&mut rt, "'abc!def'.split(/!x*/).join(',')", "abc,def");
}

#[test]
fn custom_symbol_match_replace_search_split_dispatch() {
    check(r#"
        const raw={toString(){throw "premature conversion"}}, p=String.prototype, log=[];
        let o={flags:"g"};
        for (let name of ["match","matchAll","search","replace","split"]) {
            o[Symbol[name]]=function(subject,extra){
                log.push(name+":"+(subject===raw)+":"+(this===o)+":"+arguments.length); return extra;
            };
        }
        p.match.call(raw,o); p.matchAll.call(raw,o); p.search.call(raw,o);
        p.replace.call(raw,o,"R"); p.replaceAll.call(raw,o,"A"); p.split.call(raw,o,2);
        let generic={global:false,exec(s){return {0:s,index:3}}};
        let proto=RegExp.prototype;
        log.push(proto.test.call(generic,"v"),proto[Symbol.search].call(generic,"v"));
        log.join("|")
    "#, "match:true:true:1|matchAll:true:true:1|search:true:true:1|replace:true:true:2|replace:true:true:2|split:true:true:2|true|3");
}

#[test]
fn redos_fuel_abort_and_compile_dos_caps() {
    let mut rt = JsRuntime::with_budget(JsBudget { max_regex_steps: 50_000, ..JsBudget::default() });
    let start = std::time::Instant::now();
    assert_eq!(rt.eval(r#"/(a+)+$/.test("a".repeat(30)+"!")"#, "fuel.js"), Err(JsException::BudgetExceeded));
    eprintln!("50,000-step RegExp budget abort: {:?}", start.elapsed());
    check_in(&mut rt, "/ok/.test('ok')", "true");
    let nested = format!("{}x{}", "(".repeat(300), ")".repeat(300));
    assert!(compile(&nested, "").is_err(), "deep nesting must stop during compilation");
    let large = compile("a{1000000}", "").unwrap();
    assert!(large.ops.len() < 10, "a large count compiles into a counter loop");
    assert!(exec(&large, "aaa", 0, &mut 100).unwrap().is_none());
    assert!(compile(&"a".repeat(65537), "").is_err(), "pattern size limit");
}

#[test]
fn real_world_js_patterns_url_markdown_and_tokenizer() {
    check(r##"
        const html="# Heading\n**bold** and **text**"
            .replace(/^# (.+)$/gm,"<h1>$1</h1>")
            .replace(/\*\*(?<body>[^*]+)\*\*/g,(m,b)=>"<b>"+b+"</b>");
        const tokens=[..."alpha + 12".matchAll(/(?<word>[a-z]+)|(?<number>\d+)|[+]/g)]
            .map(t=>t.groups.word || t.groups.number || t[0]);
        const path="/items?x=3&y=red";
        const query=path.split(/\?/)[1].split(/&/).map(x=>x.split(/=/).join(":"));
        [html,tokens.join(","),query.join(","),/(?<=\?)\w+/.exec(path)[0]].join("|")
    "##, "<h1>Heading</h1>\n<b>bold</b> and <b>text</b>|alpha,+,12|x:3,y:red|x");
}

#[test]
fn gc_stress_regexp_and_map_set_tombstone_compaction() {
    let mut rt = JsRuntime::with_budget(JsBudget { max_heap_bytes: 4 << 20, ..JsBudget::default() });
    rt.set_stress_gc(true);
    check_in(&mut rt, r#"
        let it="a1b2".matchAll(/(?<letter>[a-z])(\d)/dg);
        let run=()=>[...it].map(m=>m.groups.letter+m.indices[2][0]).join(",");
        let replaced="a1b2".replace(/([a-z])(\d)/g,(m,a,n)=>a+n.repeat(2));
        let m=new Map(), s=new Set(), visits=[];
        for (let i=0;i<24;i++) {m.set(i,i);s.add(i);}
        let mi=m.keys(), si=s.values(); mi.next();si.next();
        for (let i=0;i<23;i++) {m.delete(i);s.delete(i);}
        m.set(24,24);s.add(24);
        let tail=[...mi]+"/"+[...si];
        m.forEach((v)=>{
            if (v===23) {
                for (let i=25;i<55;i++){m.set(i,i);m.delete(i);}
                m.forEach(w=>visits.push("n"+w)); m.set(55,55);
            }
            visits.push(v);
        });
        try {m.forEach(()=>{throw 0})} catch(e){}
        [run(),replaced,tail,visits].join("|")
    "#, "a1,b3|a11b22|23,24/23,24|n23,n24,23,24,55");
    rt.set_stress_gc(false);
    check_in(&mut rt, r#"
        m.clear(); s.clear();
        function churn(n) {
            for(let i=0;i<n;++i){
                m.set(i,i);s.add(i);m.delete(i);s.delete(i);
                m.set(i,i);s.add(i);m.clear();s.clear();
            }
            return m.size+s.size;
        }
        churn(32)
    "#, "0");
    rt.collect_garbage(None);
    let baseline = rt.heap_stats().allocated_bytes;
    check_in(&mut rt, "churn(50000)", "0");
    rt.collect_garbage(None);
    assert!(rt.heap_stats().allocated_bytes <= baseline + 2 * 16 * std::mem::size_of::<Option<(makepad_js::JsValue,makepad_js::JsValue)>>(),
        "only the small uncompacted tail can remain after a full collection");
}

#[test]
fn js_s2_p2_fixforwards_super_async_arrow_and_seal() {
    check(r#"
        let calls=0, key={toString(){++calls; return "x"}};
        class Base { get x(){return this.n} set x(v){this.n=v} method(){return this.n} }
        class Child extends Base {
            go(){ this.n=4; let a=super.x++, b=++super[key], k="method"; return [a,b,super[k]?.(),calls]; }
        }
        let obj={__proto__:Object.defineProperty({},"ro",{value:1}),write(){return super.ro=2}};
        let t=new Uint8Array(1), e;
        try {Object.seal(t)}catch(err){e=err.name}
        [new Child().go(),obj.write(),obj.ro,e,Object.isExtensible(t),Object.isSealed(Object.seal(new Uint8Array(0)))].join("|")
    "#, "4,6,6,1|2|1|TypeError|false|true");
    syntax_errors(&["async (...a,b)=>{}", "async (...a,)=>{}"]);
    check("async (...a)=>a; (function(...args){return args.length})(...[1,2],)", "2");
}
