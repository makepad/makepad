(function () {
    function check(ok, label) { if (!ok) throw new Error(label); }
    function get(v, i) { return v[i]; }
    function put(v, i, x) { v[i] = x; }

    const shared = new SharedArrayBuffer(8);
    const growing = new ArrayBuffer(16, {maxByteLength: 32});
    const immutable = new Uint8Array([19]).buffer.transferToImmutable();

    for (const T of [Float32Array, Float64Array, Int32Array, Uint32Array, Uint16Array, Uint8Array]) {
        const all = new T([17, 0, 0, 23]), view = new T(all.buffer, T.BYTES_PER_ELEMENT, 2);
        for (let i = 0; i < 32; ++i) put(view, i & 1, i);
        check(get(all, 1) === 30 && get(view, 1) === 31, T.name);
        for (const key of [-1, 0.5, NaN, Infinity, -Infinity, 2, "-0"]) {
            put(view, key, 100);
            check(get(view, key) === undefined, "invalid index " + key);
        }
        check(get(all, 0) === 17 && get(all, 3) === 23, "subview guards");
        put(view, -0, 42);
        check(get(view, 0) === 42, "numeric negative zero key");
        let coerced = 0;
        put(view, 2, {valueOf() { ++coerced; return 3; }});
        put(view, 1, {valueOf() { ++coerced; return 5; }});
        check(coerced === 2 && get(view, 1) === 5, "ToNumber order");
    }

    const f = new Float32Array(2), words = new Uint32Array(f.buffer);
    for (const [x, bits] of [[2 ** -149, 1], [2 ** -150, 0], [-(2 ** -150), 0x80000000],
                             [1 + 2 ** -24, 0x3f800000], [1 + 3 * 2 ** -24, 0x3f800002]]) {
        put(f, 0, x);
        check(get(words, 0) === bits, "Float32 bits");
    }
    for (const x of [2 ** -149, 2 ** -150, -(2 ** -150), 1 + 2 ** -24, 1 + 3 * 2 ** -24,
                     NaN, Infinity, -Infinity, -0]) {
        put(f, 0, x);
        check(Object.is(get(f, 0), Math.fround(x)), "Float32 round-trip");
    }
    let gets = 0, sets = 0;
    Object.defineProperty(Float32Array.prototype, "meta", {
        get() { ++gets; return 7; }, set(_) { ++sets; }, configurable: true
    });
    Object.defineProperty(Float32Array.prototype, "2", {
        get() { throw new Error("invalid index getter"); },
        set(_) { throw new Error("invalid index setter"); }, configurable: true
    });
    check(get(f, "meta") === 7 && get(f, 2) === undefined, "prototype lookup");
    put(f, "meta", 9);
    put(f, 2, 9);
    check(gets === 1 && sets === 1, "prototype accessor calls");

    const d = new Float32Array([11, 12]);
    let moved;
    for (let i = 0; i < 16; ++i) {
        if (i === 8) moved = d.buffer.transfer();
        put(d, 1, i);
        check(get(d, 1) === (i < 8 ? i : undefined), "mid-loop detach");
    }
    check(new Float32Array(moved)[1] === 7, "transferred bytes");
    const c = new Uint16Array([13]);
    put(c, 0, {valueOf() { moved = c.buffer.transfer(); return 99; }});
    check(get(c, 0) === undefined && new Uint16Array(moved)[0] === 13, "detach during conversion");

    const fixed = new Int32Array(growing, 4, 2), tracking = new Int32Array(growing);
    put(fixed, 0, 11);
    growing.resize(8);
    put(fixed, 0, 22);
    check(get(fixed, 0) === undefined && get(tracking, 1) === 11, "partial fixed view");
    growing.resize(20);
    check(get(fixed, 0) === 11 && tracking.length === 5, "regrown views");
    const atomic = new Int32Array(shared);
    put(atomic, 0, 47);
    check(Atomics.load(atomic, 0) === 47, "shared store");
    Atomics.store(atomic, 0, 53);
    check(get(atomic, 0) === 53, "shared load");
    const locked = new Uint8Array(immutable);
    put(locked, 0, 99);
    check(get(locked, 0) === 19, "immutable write");
    return true;
})()
