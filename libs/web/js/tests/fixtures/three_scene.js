(function () {
    function check(ok, label) { if (!ok) throw new Error(label); }
    function read(o) { return o.x; }
    const a = {x: 2}, b = {tag: true, x: 7}, c = Object.create({x: 11});
    let gets = 0;
    const d = {get x() { ++gets; return 13; }};
    for (let i = 0; i < 32; ++i) {
        check(read(a) + read(b) + read(c) + read(d) === 33, "mixed slots and getter");
    }
    Object.defineProperty(a, "x", {get() { ++gets; return 17; }});
    check(read(a) === 17 && gets === 33, "data to accessor");
    Object.setPrototypeOf(c, {get x() { return this.y; }});
    c.y = 23;
    check(read(c) === 23, "new prototype");

    function dirty(o, value) { "use strict"; o.dirty = value; return o.dirty; }
    const node = {dirty: false};
    for (let i = 0; i < 16; ++i) dirty(node, i);
    Object.seal(node);
    check(dirty(node, 17) === 17, "sealed writable slot");
    Object.freeze(node);
    let threw = false;
    try { dirty(node, 23); } catch (e) { threw = e instanceof TypeError; }
    check(threw && node.dirty === 17, "frozen slot");
    const base = {get dirty() { return this.saved; }, set dirty(v) { this.saved = v; }};
    check(dirty(Object.create(base), 19) === 19, "inherited setter and getter");
    return true;
})()
