(function () {
    function check(ok, label) { if (!ok) throw new Error(label); }
    function call(o, x) { return o.sqrt(x); }
    function globalCall(x) { return Math.sqrt(x); }
    const original = Math, sqrt = Math.sqrt;
    for (let i = 0; i < 32; ++i) check(globalCall(i*i) === i, "warmup");

    // The extra argument selects the generic call for these unary builtins.
    for (const f of [Math.sqrt, Math.abs, Math.floor, Math.sin, Math.cos, Math.fround]) {
        for (const x of [-0, 0, -0.5, 0.5, -1, 2 ** -149, 2 ** -150, NaN, Infinity, -Infinity]) {
            check(Object.is(f(x), f(x, 0)), "unary " + f.name);
        }
    }
    for (const f of [Math.min, Math.max]) {
        for (const x of [-0, 0, 3, NaN, Infinity, -Infinity]) {
            for (const y of [-0, 0, -3, NaN, Infinity, -Infinity]) {
                check(Object.is(f(x, y), f(x, y, y)), "binary " + f.name);
            }
        }
    }
    check(Object.is(Math.min(0, -0), -0) && Object.is(Math.max(-0, 0), 0), "signed zero");
    let order = "";
    check(Number.isNaN(Math.min({valueOf() { order += "a"; return NaN; }},
                                {valueOf() { order += "b"; return 2; }})) && order === "ab", "ToNumber order");
    let threw = false;
    try { Math.sqrt(1n); } catch (e) { threw = e instanceof TypeError; }
    check(threw, "BigInt conversion");
    threw = false;
    try { new sqrt(9); } catch (e) { threw = e instanceof TypeError; }
    check(threw, "constructor check");

    Math.sqrt = function (x) { return this === original ? x + 7 : -1; };
    check(globalCall(9) === 16 && sqrt(9) === 3, "replaced method");
    Math = {sqrt(x) { return x * 2; }};
    check(globalCall(9) === 18, "replaced binding");
    Math = original;
    let reads = 0;
    Object.defineProperty(Math, "sqrt", { get() { ++reads; return sqrt; }, configurable: true });
    check(globalCall(9) === 3 && reads === 1, "method getter");
    const proxy = new Proxy({sqrt}, {get(o, k) { ++reads; return o[k]; }});
    check(call(proxy, 16) === 4 && reads === 2, "receiver proxy");

    return true;
})()
