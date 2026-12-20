// Every check runs often enough for caches, native code and direct calls to take over, then
// changes what they rely on. The result lists the checks that failed.
var failed = [];
function check(name, expected, body) {
    let got;
    try { got = body() } catch (e) { got = e instanceof Error ? e.name : "threw " + String(e) }
    if (got !== expected) failed.push(name + ": " + String(got) + ", not " + expected);
}
function attempt(f, ...args) {
    try { return f(...args) } catch (e) { return e instanceof Error ? e.name : "threw " + String(e) }
}
function hot(f, ...args) {
    let last;
    for (let i = 0; i < 24; i++) last = f(...args);
    return last;
}

// Builtins computed in place.
function push(a, v) { return a.push(v) }
function pop(a) { return a.pop() }
function codeAt(s, i) { return s.charCodeAt(i) }
function charAt(s, i) { return s.charAt(i) }
function fromCode(c) { return String.fromCharCode(c) }

check("push and pop", "40 39 36 3 0,1,2 undefined 0", () => {
    let a = [], pushed, popped;
    for (let i = 0; i < 40; i++) pushed = push(a, i);
    let top = pop(a);
    for (let i = 0; i < 3; i++) popped = pop(a);
    while (a.length > 3) pop(a);
    let left = a.length, rest = a.join();
    for (let i = 0; i < 4; i++) pop(a);
    return [pushed, top, popped, left, rest, String(pop(a)), a.length].join(" ");
});
check("push and pop on special arrays", "TypeError,TypeError,TypeError,TypeError,2,1,1,p,1,7,8,9", () => {
    let frozen = Object.freeze([1, 2]), fixed = [1, 2], sealed = Object.seal([1, 2]);
    Object.defineProperty(fixed, "length", { writable: false });
    let out = [attempt(push, frozen, 3), attempt(pop, frozen), attempt(push, fixed, 3), attempt(pop, sealed)];
    out.push(frozen.length);
    let closed = Object.preventExtensions([1]);
    out.push(attempt(push, closed, 2) === "TypeError" ? closed.length : "extended");
    let holed = [1, , ];
    out.push(holed[0]);
    Array.prototype[1] = "p";
    try { out.push(pop(holed)) } finally { delete Array.prototype[1] }
    out.push(holed.length);
    class Stack extends Array { push(v) { return super.push(v) + 5 } }
    let stack = new Stack();
    push(stack, 1);
    out.push(push(stack, 2));
    let own = [];
    own.push = v => v;
    out.push(push(own, 8), push(new Proxy([1, 2, 3, 4, 5, 6, 7, 8], {}), 1));
    return out.join();
});
check("push to what is no array", "1,2,x 2,TypeError,TypeError", () => {
    let like = { push: Array.prototype.push };
    let first = push(like, "w"), second = push(like, "x");
    return [first, second, like[1] + " " + like.length, attempt(push, null, 1), attempt(push, 5, 1)].join();
});
check("a replaced builtin", "replaced,1,-1,97", () => {
    let { push: own } = Array.prototype, { charCodeAt } = String.prototype;
    let a = [], out = [];
    Array.prototype.push = () => "replaced";
    try { out[0] = push(a, 1) } finally { Array.prototype.push = own }
    out[1] = push(a, 1);
    String.prototype.charCodeAt = () => -1;
    try { out[2] = codeAt("abc", 0) } finally { String.prototype.charCodeAt = charCodeAt }
    out[3] = codeAt("abc", 0);
    return out.join();
});
check("characters", "98,NaN,NaN,97,97,98,233,55357,120,53,TypeError|b,,,a,a,b,é,\ud83d,x,5,TypeError", () => {
    let at = read => {
        hot(read, "abc", 1);
        let rope = "0123456789012345678901234567890123456789";
        rope += "x" + rope;
        return [read("abc", 1), read("abc", 3), read("abc", -1), read("abc", NaN), read("abc"), read("abc", "1"),
            read("é", 0), read("\u{1f600}", 0), read(rope, 40), read(new String(451), 1), attempt(read, null, 0)].join();
    };
    return at(codeAt) + "|" + at(charAt);
});
check("strings from codes", "A,é,A,￿,\0,B,\0,true", () => {
    hot(fromCode, 65);
    let pair = fromCode(0xd83d) + fromCode(0xde00);
    return [fromCode(65), fromCode(233), fromCode(0x10041), fromCode(-1), fromCode(0), fromCode("66"), fromCode(NaN),
        pair === "\u{1f600}" && pair.length === 2].join();
});

// Operators on strings and other primitives.
function add(a, b) { return a + b }
function same(a, b) { return a === b }
function loosely(a, b) { return a == b }
function kind(v) { return typeof v }

check("concatenation", "ab,1b,a1,aundefined,null1,3,a-0.5,x1,2,[y],TypeError", () => {
    hot(add, "a", "b");
    let o = { toString() { return "[y]" } };
    return [add("a", "b"), add(1, "b"), add("a", 1), add("a", undefined), add(null, "1"), add(1, 2), add("a", -0.5),
        add("x", [1, 2]), add("", o), attempt(add, "a", Symbol())].join();
});
check("string equality", "true,true,false,true,true,false,true,2", () => {
    let long = "";
    for (let i = 0; i < 40; i++) long = add(long, "word" + (i % 10));
    let flat = "word0word1word2word3word4word5word6word7word8word9".repeat(4);
    let half = add("\ud83d", "\ude00");
    hot(same, "q", "q");
    return [same(long, flat), same(add("a", "b"), "ab"), same(long, flat + "!"), same(half, "\u{1f600}"),
        same("\ud83d", "\ud83d"), same("\ud83d", "\ude00"), same("é", "é".normalize("NFC")), half.length].join();
});
check("equality of other kinds", "true,false,true,false,true,false,false|true,true,true,true,false,true", () => {
    let o = {}, big = 10n ** 20n;
    hot(same, 1, 1);
    return [same(0, -0), same(NaN, NaN), same(big, 10n ** 20n), same(1, "1"), same(o, o), same({}, o), same(null, undefined)].join()
        + "|" + [loosely(1, "1"), loosely(null, undefined), loosely(big, "100000000000000000000"), loosely("a", { toString: () => "a" }),
            loosely(null, 0), loosely(true, "1")].join();
});
check("typeof", "undefined,object,boolean,number,number,string,symbol,bigint,object,function,function,function,object", () => {
    hot(kind, 1);
    return [undefined, null, true, 1, 1.5, "s", Symbol(), 1n, {}, kind, class {}, new Proxy(kind, {}), new Proxy({}, {})].map(v => kind(v)).join();
});
check("instanceof", "true,false,false,true,TypeError,TypeError,true,true,false", () => {
    function C() {}
    let is = (v, c) => v instanceof c, c = new C();
    hot(is, c, C);
    let out = [is(c, C), is(1, C), is(Object.create(null), C), is(c, C.bind(null)), attempt(is, c, {}), attempt(is, c, 1)];
    out.push(is([], Array), is(Object.create(c), C));
    C.prototype = {};
    out.push(is(c, C));
    return out.join();
});

// Property caches.
function getX(o) { return o.x }
function setX(o, v) { o.x = v; return o.x }
function callM(o) { return o.m() }

check("reads of few and of many shapes", "1,2,3,4,600,7,undefined", () => {
    let shapes = [{ x: 1 }, { a: 0, x: 2 }, { b: 0, x: 3 }, { c: 0, d: 0, x: 4 }], out = [];
    for (let i = 0; i < 80; i++) out[i % 4] = getX(shapes[i % 4]);
    let many = [], sum = 0;
    for (let i = 0; i < 30; i++) { let o = {}; o["p" + i] = i; o.x = i % 5; many.push(o) }
    for (let round = 0; round < 10; round++) for (let o of many) sum += getX(o);
    many[7].x = 7;
    let seven = getX(many[7]);
    delete many[7].x;
    return [...out, sum, seven, String(getX(many[7]))].join();
});
check("receivers of one shape with other prototypes", "A,B,own,A,C,TypeError", () => {
    let A = { m() { return "A" } }, B = { m() { return "B" } };
    let a = Object.create(A), b = Object.create(B);
    for (let i = 0; i < 24; i++) { callM(a); callM(b) }
    let out = [callM(a), callM(b)];
    a.m = () => "own";
    out.push(callM(a));
    delete a.m;
    out.push(callM(a));
    Object.setPrototypeOf(a, { m() { return "C" } });
    out.push(callM(a));
    delete B.m;
    out.push(attempt(callM, b));
    return out.join();
});
check("accessors, proxies and primitives", "1,10,11,x!,undefined,string,TypeError", () => {
    let o = { x: 1 }, out = [hot(getX, o)], n = 10;
    Object.defineProperty(o, "x", { get() { return n++ } });
    out.push(getX(o), getX(o), getX(new Proxy({}, { get: (_, key) => key + "!" })), String(getX(5)));
    Object.defineProperty(String.prototype, "x", { get() { "use strict"; return typeof this }, configurable: true });
    try { out.push(hot(getX, "s")) } finally { delete String.prototype.x }
    out.push(attempt(getX, undefined));
    return out.join();
});
check("string methods", "3,ABC,changed,ABC", () => {
    let upper = s => s.toUpperCase(), size = s => s.length, own = String.prototype.toUpperCase;
    let out = [hot(size, "abc"), hot(upper, "abc")];
    String.prototype.toUpperCase = () => "changed";
    try { out.push(upper("abc")) } finally { String.prototype.toUpperCase = own }
    out.push(upper("abc"));
    return out.join();
});
check("properties that appear on the prototypes of primitives", "ABC,1,ABC,2,3,4,1,1", () => {
    let upper = s => s.toUpperCase(), x = v => v.x, out = [hot(upper, "abc")];
    let protos = [String.prototype, Number.prototype, Boolean.prototype];
    Object.prototype.x = 1;
    try {
        hot(x, "s"); hot(x, 5);
        out.push(hot(x, true));
        // The storage of the methods moves.
        for (let i = 0; i < 20; i++) String.prototype["more" + i] = i;
        out.push(upper("abc"));
        protos.forEach((proto, i) => proto.x = i + 2);
        out.push(x("s"), x(5), x(true));
    } finally {
        for (let i = 0; i < 20; i++) delete String.prototype["more" + i];
        for (let proto of protos) delete proto.x;
        out.push(x("s"), x(5));
        delete Object.prototype.x;
    }
    return out.join();
});
check("writes", "2,1,TypeError,9,5,18,0", () => {
    let strict = (o, v) => { "use strict"; o.x = v; return o.x }, o = { x: 1 };
    hot(setX, o, 1);
    hot(strict, o, 1);
    let out = [setX(o, 2)];
    Object.freeze(o);
    let frozen = Object.freeze({ x: 1 });
    out.push(setX(frozen, 3), attempt(strict, frozen, 3));
    let seen = 0, viaProto = Object.create({ set x(v) { seen = v }, get x() { return seen } });
    out.push(setX(viaProto, 9), strict(viaProto, 5), setX(Object.create({ get x() { return 18 } }), 3));
    out.push(Object.keys(viaProto).length);
    return out.join();
});
check("added properties", "0,1,2,3,4,5,6,7,8,9|b,c,x|28|set 28|true", () => {
    function Big(n) { this.a = n; this.b = n + 1; this.c = n + 2; this.d = n + 3; this.e = n + 4; this.f = n + 5; this.g = n + 6; this.h = n + 7; this.i = n + 8; this.j = n + 9 }
    function XY(v) { this.b = 1; this.c = 2; this.x = v }
    let big, o;
    for (let i = 0; i < 30; i++) { big = new Big(i); o = new XY(i) }
    let out = [Object.values(new Big(0)).join(), Object.keys(o).join(), o.x - 1], seen;
    // A setter that appears on the prototype takes the write that used to add.
    Object.defineProperty(XY.prototype, "x", { set(v) { seen = "set " + v }, configurable: true });
    o = new XY(28);
    out.push(seen, !Object.hasOwn(o, "x"));
    return out.join("|");
});

// Globals.
globalThis.shared = 1;
function getShared() { return shared }
function setShared(v) { shared = v; return shared }
function getLate() { return late }
function setFixed() { fixedValue = 2 }
check("globals", "1,5,6,getter 1,ReferenceError,undefined,back,7,7", () => {
    let out = [hot(getShared), hot(setShared, 5)];
    globalThis.shared = 6;
    out.push(getShared());
    for (let i = 0; i < 100; i++) globalThis["grown" + i] = i;
    Object.defineProperty(globalThis, "shared", { get: () => "getter 1", configurable: true });
    out.push(getShared());
    delete globalThis.shared;
    out.push(attempt(getShared), typeof shared);
    globalThis.shared = "back";
    out.push(getShared());
    Object.defineProperty(globalThis, "shared", { value: 7, writable: false });
    out.push(getShared(), setShared(8));
    for (let i = 0; i < 100; i++) delete globalThis["grown" + i];
    return out.join();
});
check("a variable before its declaration", "ReferenceError", () => hot(attempt, getLate));
let late = 3;
const fixedValue = 1;
check("declared variables", "3,4,TypeError,1", () => {
    let out = [hot(getLate)];
    late = 4;
    out.push(getLate(), hot(attempt, setFixed), fixedValue);
    return out.join();
});

// Elements.
function at(a, i) { return a[i] }
function second(a) { return a[1] }
function put(a, i, v) { a[i] = v; return a[i] }
function putSecond(a, v) { a[1] = v; return a[1] }
function size(a) { return a.length }

check("element reads", "2,undefined,undefined,undefined,p,2,2,b,b,2.5,key,TypeError", () => {
    let a = [1, 2, 3];
    hot(at, a, 1);
    let out = [at(a, 1), String(at(a, 3)), String(at(a, -1)), String(at([1, , 3], 1))];
    Array.prototype[1] = "p";
    try { out.push(at([1, , 3], 1)) } finally { delete Array.prototype[1] }
    out.push(at(a, "1"), at({ 1: 2 }, 1), at("abc", 1), at(new String("abc"), 1), at(new Float64Array([1, 2.5]), 1));
    a.key = "key";
    return [...out, at(a, "key"), attempt(at, null, 1)].join();
});
check("elements at constants", "2,undefined,b,7,4,p,9,TypeError", () => {
    let out = [hot(second, [1, 2]), String(second([1])), second("abc"), second({ 1: 7 }), second(new Uint8Array([3, 4]))];
    Array.prototype[1] = "p";
    try { out.push(second([1])) } finally { delete Array.prototype[1] }
    hot(putSecond, [1, 2], 3);
    return [...out, putSecond([], 9), attempt(second, undefined)].join();
});
check("element writes", "5,40,x,undefined,1,1,200,101,undefined,seen", () => {
    let a = [1, 2, 3];
    hot(put, a, 0, 5);
    let out = [a[0]];
    for (let i = 3; i < 40; i++) put(a, i, i);
    out.push(a.length, put(a, 41, "x"), String(a[40]));
    let frozen = Object.freeze([1]);
    out.push(put(frozen, 0, 2), size(frozen));
    out.push(put(new Uint8Array(1), 0, 200), put([], 100, 1) + 100, String(put(new Uint8Array(1), 1, 1)));
    let seen;
    Object.defineProperty(Array.prototype, 0, { set(v) { seen = v }, configurable: true });
    try { put([], 0, "seen") } finally { delete Array.prototype[0] }
    return [...out, seen].join();
});
check("lengths", "3,2,1 2,0,4,undefined,RangeError", () => {
    let cut = (a, n) => { a.length = n; return a }, a = [1, 2, 3], out = [hot(size, a)];
    hot(cut, [1, 2, 3], 3);
    cut(a, 2);
    out.push(size(a), a.join(" "), size(cut(a, 0)), size("four"), String(size({})));
    return [...out, attempt(cut, a, -1)].join();
});

// Calls.
check("missing, extra and captured arguments", "1 undefined 0,1 2 2,1 2 3,9 2,6,55", () => {
    function count(a, b) { return a + " " + b + " " + (arguments.length - (b === undefined)) }
    function plain(a, b) { return a + " " + b }
    function mapped(a, b) { arguments[0] = 9; return a + " " + b }
    function counter() { let n = 0; return () => ++n }
    let out = [hot(() => count(1)), hot(() => count(1, 2)), hot(() => plain(1, 2, 3) + " 3"), hot(mapped, 1, 2)];
    let next = counter();
    for (let i = 0; i < 5; i++) next();
    out.push(next());
    let adders = [], sum = 0;
    for (let i = 1; i <= 10; i++) adders.push(() => sum += i);
    for (let f of adders) f();
    return [...out, sum].join();
});
check("receivers", "object,number,true,true,undefined", () => {
    function sloppy() { return typeof this }
    function strict() { "use strict"; return typeof this }
    function self() { return this === globalThis }
    Number.prototype.sloppy = sloppy;
    Number.prototype.strict = strict;
    try {
        return [hot(() => (5).sloppy()), hot(() => (5).strict()), hot(() => self()), hot(() => self.call(null)), hot(() => strict())].join();
    } finally {
        delete Number.prototype.sloppy;
        delete Number.prototype.strict;
    }
});
check("constructors", "1,7,1,true,TypeError,3 4,undefined true,TypeError", () => {
    function Plain(v) { this.v = v }
    function Other(v) { this.v = v; return { v: 7 } }
    function Ignored(v) { this.v = v; return 7 }
    class Base { constructor(a) { this.a = a } }
    class Derived extends Base { b = 4; constructor() { super(3) } }
    function target() { return new.target === target }
    function Target() { this.seen = new.target === Target }
    let make = (C, v) => new C(v), out = [];
    for (let C of [Plain, Other, Ignored]) out.push(hot(make, C, 1).v);
    out.push(hot(make, Plain, 1) instanceof Plain, hot(attempt, () => Base(1)));
    let d = hot(make, Derived);
    out.push(d.a + " " + d.b);
    out.push((target() ? "called" : undefined) + " " + hot(make, Target).seen, hot(attempt, make, () => 1));
    return out.join();
});
check("a callee that changes", "a,b,native 3,a,TypeError,proxied,bound", () => {
    let a = () => "a", b = () => "b", call = f => f(1, 2, 3);
    hot(call, a);
    let out = [call(a), call(b), "native " + call(Math.max), call(a), attempt(call, {})];
    return [...out, call(new Proxy(a, { apply: () => "proxied" })), call((x => x).bind(null, "bound"))].join();
});
check("exceptions through frames", "finally 2 caught 1,24,ok", () => {
    let log = "", total = 0;
    function inner(n) { if (n) throw n; return "ok" }
    function middle(n) { try { return inner(n) } finally { log = "finally " + (n + 1) } }
    function outer(n) { try { return middle(n) } catch (e) { total += e; return log + " caught " + e } }
    return [hot(outer, 1), total, outer(0)].join();
});
check("the depth limit", "RangeError,RangeError,RangeError,RangeError,RangeError,20", () => {
    function down(n) { return n < 0 ? down(n) + 1 : n ? down(n - 1) + 1 : 0 }
    function ping() { return pong() + 1 }
    function pong() { return ping() + 1 }
    function Nest() { this.inner = new Nest() }
    function again() { return again.call(this) + 1 }
    function forward() { return forward.apply(this, arguments) + 1 }
    return [attempt(down, -1), attempt(ping), attempt(() => new Nest()), attempt(again), attempt(forward, 1), down(20)].join();
});

// Calls through `call` and `apply`.
function Receiver(v) { this.v = v }
function sum(a, b) { return this.v + (a || 0) + (b === undefined ? 100 : b) }
check("calls through call", "103,6,101,113,TypeError,own,TypeError", () => {
    let r = new Receiver(1), none = () => sum.call({ v: 13 }), one = () => sum.call(r), all = (f, a, b) => f.call(r, a, b);
    let two = a => sum.call(r, a);
    let out = [hot(two, 2), hot(all, sum, 2, 3), hot(one), hot(none), attempt(all, {}, 1, 2)];
    let own = () => 1;
    own.call = () => "own";
    return [...out, all(own), attempt(all, undefined)].join();
});
check("receivers through call", "true,true,object,number,false", () => {
    function self() { return this === globalThis }
    function sloppy() { return typeof this }
    function strict() { "use strict"; return typeof this }
    let arrow = () => typeof this === "string";
    let via = (f, r) => f.call(r);
    hot(via, self, {});
    return [via(self), via(self, null), via(sloppy, 1), via(strict, 1), via(arrow, "s")].join();
});
check("callees through call", "3,2 1 z,true,bound 1,proxied,5,TypeError,threw 4,7", () => {
    let via = (f, r, a) => f.call(r, a), a = [1];
    hot(via, sum, { v: 1 }, 1);
    let out = [via(Math.max, null, 3), via(a.push, a, "z") + " " + a.join(" ")];
    out.push(via({}.hasOwnProperty, { k: 1 }, "k"), via(function (a, b) { return this + " " + b }.bind("bound", 0), 0, 1));
    out.push(via(new Proxy(sum, { apply: () => "proxied" })), via(via.call, (f, g) => 5, {}), attempt(via, class {}, {}));
    out.push(attempt(via, () => { throw 4 }));
    // `call` itself, called through itself.
    return [...out, hot(() => sum.call.call(sum, { v: 4 }, 1, 2))].join();
});
check("call after it is replaced", "102,replaced,102", () => {
    let own = Function.prototype.call, via = () => sum.call({ v: 1 }, 1), out = [hot(via)];
    Function.prototype.call = () => "replaced";
    try { out.push(via()) } finally { Function.prototype.call = own }
    return [...out, via()].join();
});
check("constructors through call", "1 2 3,4 5 6", () => {
    function A(a, b) { this.a = a; this.b = b }
    function B(a, b, c) { A.call(this, a, b); this.c = c }
    function C(a, b, c) { A.apply(this, arguments); this.c = c }
    let show = o => o.a + " " + o.b + " " + o.c;
    return [show(hot(() => new B(1, 2, 3))), show(hot(() => new C(4, 5, 6)))].join();
});
check("a receiver only a handler reads", "object,object,TypeError", () => {
    function caught(o) { try { return o.x.y } catch (e) { return typeof this } }
    function strict(o) { "use strict"; try { return o.x.y } catch (e) { return this.z } }
    let call = f => f({});
    return [hot(call, caught), hot(() => caught.call(undefined, {})), attempt(hot, call, strict)].join();
});
check("calls through apply", "1 2 3 3,1  ,9 2,x 2,1 2,same,own,TypeError,1 1", () => {
    function show() { return [].join.call(arguments, " ") + " " + arguments.length }
    function two(a, b) { return a + " " + b }
    function all() { return show.apply(this, arguments) }
    function mapped(a, b) { a = 9; return two.apply(this, arguments) }
    function strict(a, b) { "use strict"; a = 9; return two.apply(this, arguments) }
    function written(a, b) { arguments[0] = "x"; return two.apply(this, arguments) }
    function first() { return arguments }
    function twice() { let a = first.apply(this, arguments); return two.apply(this, arguments) && a.length === arguments.length ? "same" : "other" }
    function target(f) { return f.apply(this, arguments) }
    function shadowed(arguments) { return two.apply(this, arguments) }
    let own = () => 1;
    own.apply = () => "own";
    return [hot(all, 1, 2, 3), hot(() => two.apply(null, [1, ""])) + " ", hot(mapped, 1, 2), hot(written, 1, 2), hot(strict, 1, 2), hot(twice, 1, 2),
        target(own), attempt(target, {}), hot(shadowed, [1, 1])].join();
});
check("the object behind forwarded arguments", "true,2 z,1,3", () => {
    let seen;
    function keep() { seen = arguments; return arguments.length }
    function both() { keep.apply(this, arguments); let a = arguments; a[0] = "z"; return (seen !== a) + "," + a.length + " " + a[0] }
    function inner() { let f = () => keep.apply(this, arguments); return f(2, 3) }
    function many() { return keep.apply(this, arguments) }
    return [hot(both, 1, 2), hot(inner, 1), hot(many, 1, 2, 3)].join();
});

// Numbers.
check("Math", "true,-1,NaN,3,2,true,NaN,Infinity,1,replaced,1", () => {
    let floor = x => Math.floor(x), round = x => Math.round(x), least = (a, b) => Math.min(a, b), most = (a, b) => Math.max(a, b);
    let root = x => Math.sqrt(x), own = Math.floor;
    hot(floor, 1.5); hot(round, 1.5); hot(least, 1, 2); hot(most, 1, 2); hot(root, 4);
    let out = [Object.is(floor(-0), -0), floor(-0.5), floor("a"), round(2.5), least("2", 3), Object.is(least(0, -0), -0)];
    out.push(most(1, NaN), 1 / most(-0, 0), hot(x => Math.abs(x), -1));
    Math.floor = () => "replaced";
    try { out.push(floor(1.5)) } finally { Math.floor = own }
    return [...out, floor(1.5)].join();
});
check("arguments that are no numbers", "threw 1,3,2", () => {
    let thrower = { valueOf() { throw 1 } }, order = [], noted = n => ({ valueOf() { order.push(n); return n } });
    let most = (a, b) => Math.max(a, b);
    hot(most, 1, 2);
    return [attempt(most, 1, thrower), most(noted(3), noted(2)), order[1]].join();
});

failed.join("\n");
