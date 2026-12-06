const harness = await import("makepad-web-test").catch(() => null);
const {test} = harness ?? await import("node:test");
const assert = harness?.assert ?? (await import("node:assert/strict")).default;
const read = harness?.read_text ?? (await import("node:fs")).readFileSync;
const source = read(new URL("./a11y.js", import.meta.url), "utf8").replace(/^export /gm, "");
const load = new Function("window", "document", "location", "ResizeObserver", "performance", "setTimeout", "clearTimeout",
    source + "\nreturn MakepadA11y;");

test("a11y_js_bounds_only_update_skips_attributes_and_getBoundingClientRect", () => {
    let rectReads = 0, attributeWrites = 0, attributesCalls = 0;
    const doc = {hasFocus: () => true, createElement: tag => new Element(tag)};
    class Element extends EventTarget {
        constructor(tag) {
            super();
            this.tagName = tag.toUpperCase();
            this.style = {};
            this.dataset = {};
            this.attrs = new Map();
        }
        appendChild(el) { el.parentElement = this; }
        replaceChildren(el) { this.textContent = el?.textContent ?? ""; }
        remove() { this.parentElement = null; }
        contains(el) { return !!el && (el === this || this.contains(el.parentElement)); }
        setAttribute(name, value) { attributeWrites++; this.attrs.set(name, value); }
        removeAttribute(name) { attributeWrites++; this.attrs.delete(name); }
        hasAttribute(name) { return this.attrs.has(name); }
        getAttribute(name) { return this.attrs.get(name) ?? null; }
        focus() { doc.activeElement = this; }
    }
    doc.body = new Element("body");
    const win = Object.assign(new EventTarget(), {scrollX: 0, scrollY: 0});
    const canvas = new Element("canvas");
    const rect = {left: 20, top: 10, width: 300, height: 200};
    canvas.getBoundingClientRect = () => { rectReads++; return rect; };

    // Advance only the mirror's clock so the throttle boundaries are deterministic.
    let now = 0, timer = null;
    const Mirror = load(win, doc, {search: ""}, undefined, {now: () => now}, (callback, delay) => {
        assert.equal(timer, null, "one outstanding trailing flush");
        timer = {callback, at: now + delay};
        return timer;
    }, handle => { if (handle === timer) timer = null; });
    const app = {canvas, msg_class: {a11y: {states: {}, actions: {}, roles: [""], roleNames: ["static_text"]}},
        to_wasm: {ToWasmA11yState() {}}, do_wasm_pump() {}, bind_keyboard() {}};
    const mirror = new Mirror(app, true);
    const attributes = mirror.attributes.bind(mirror);
    mirror.attributes = (...args) => { attributesCalls++; attributes(...args); };
    const row = y => ({id: 1n, children: [], role: 0, states: 0n, actions: 0, name: "Row",
        bounds: {x: 0, y, w: 80, h: 16}, text: {content: "Row", selection: [0, 0], glyph_x: [], lines: []},
        range: {min: 0, max: 10, now: 1, step: 1}, table: {row: 0, col: 1},
        relations: {2: [2n, 3n]}});
    const apply = (nodes, fields) => mirror.apply(0, {nodes, root: 1n, removed: [], focus: 0n, notifications: [], ...fields});
    apply([row(0)], {full: true});
    const el = mirror.elements.get(1n), writes = [];
    el.style = new Proxy(el.style, {set(target, key, value) {
        writes.push([key, value]);
        target[key] = value;
        return true;
    }});
    rectReads = attributeWrites = attributesCalls = 0;

    apply([row(1)]);
    for (now = 1; now < 80; now++) apply([row(now + 1)]);
    assert.deepEqual(writes, [["top", "1px"]], "only y is written on the leading edge");
    assert.equal(timer.at, 80);
    timer.callback();
    assert.deepEqual(writes, [["top", "1px"], ["top", "80px"]], "the trailing write uses the latest bounds");
    assert.deepEqual([rectReads, attributeWrites, attributesCalls], [0, 0, 0]);

    now++;
    apply([row(81)], {notifications: [{tag: 8, live: 1, text: "Delivered"}]});
    assert.equal(mirror.live[1].textContent, "Delivered");
    win.dispatchEvent(new Event("scrollend"));
    assert.equal(el.style.top, "81px", "scrollend immediately drains the last offset");
    assert.equal(timer, null);
    apply([row(82)]);
    apply([], {focus: 1n});
    assert.equal(doc.activeElement, el);
    assert.equal(el.style.top, "82px", "focus uses the current bounds");

    const edited = row(83);
    edited.relations[2].reverse();
    edited.table.row = 2;
    apply([edited]);
    assert.equal(attributesCalls, 1);
    assert.equal(el.getAttribute("aria-controls"), "makepad-a11y-0-3 makepad-a11y-0-2");
    assert.equal(el.getAttribute("aria-rowindex"), "3");
    assert.equal(el.style.top, "83px", "semantic edits are immediate");

    rect.width = 400;
    win.dispatchEvent(new Event("resize"));
    assert.equal(mirror.layer.style.width, "400px");
    win.scrollY = 5;
    win.dispatchEvent(new Event("scroll"));
    assert.equal(mirror.layer.style.top, "15px");
    assert.equal(rectReads, 2, "window events refresh the canvas box without ResizeObserver");

    apply([{...edited, bounds: row(84).bounds}]);
    assert.ok(timer);
    mirror.setEnabled(false);
    assert.equal(timer, null, "disabling the mirror cancels the queued write");
    mirror.setEnabled(true);
    apply([row(90)]);
    assert.equal(mirror.elements.get(1n).style.top, "90px", "the rebuilt row has fresh bounds");
});
